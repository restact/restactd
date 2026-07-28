# ADR-0072 — Cross-process object-write coordination under `RESTACT_ISOLATION=process`

- Status: accepted
- Date: 2026-07-28
- Amends: [ADR-0019](0019-process-isolation-backend.md) (the process-isolation backend),
  [ADR-0050](0050-postgres-active-active-backend.md) (the `Coordinator` seam),
  [ADR-0061](0061-atomic-conditional-writes-and-cas.md) (`atomic-conditional` / `object-cas`)
- Feature tokens: **none added, none withdrawn** — `atomic-conditional` and `object-cas` stay
  advertised unconditionally, because after this change the guarantee is true on both legs
- Env flags: none added. Selection is derived from the existing `RESTACT_ISOLATION` /
  `RESTACT_WORKER` / `RESTACT_DATA_DIR`

## Context

`RESTACT_ISOLATION=process` (ADR-0019) runs every verb invocation in a separate OS process:
`process_exec.rs` spawns `current_exe()` with `RESTACT_WORKER=1`, pipes one request in on stdin,
and reads one response back on stdout. The worker re-opens the same durable store the parent uses,
so the verb's `object` capability writes land in the parent's data dir.

All object-write atomicity in the host flows through **one** seam: `Coordinator::with_locks`
(`host/src/coordinator.rs`, ADR-0050). Its default implementation, `InProcessCoordinator`, is
4096 `Arc<Mutex<()>>` stripes — **process-local by construction**. Under process isolation the
writer is in another process, so `with_locks` locks nothing that any other writer can see. The
mutual exclusion the host relies on, and advertises, is simply absent.

The defect was not one bug but a stack of them, each measured:

- **Concurrent verb writes failed ~50–60% of the time** with
  `HTTP 500 {"restact_code":"trap","detail":"No such file or directory (os error 2)"}`.
- **`write_atomic` published a torn file.** It named its temp file
  `path.with_extension("tmp")` — one deterministic name shared by *every* writer of the object.
  A forced interleave published a concurrent writer's short bytes **200 out of 200 times**. The
  ENOENT above is the loser's `rename` of a temp file the winner already renamed away:

  ```text
  A: create+write <tmp>       B: create+TRUNCATE the same <tmp>
  A: rename <tmp> -> path         (publishes B's short bytes — a TORN state file)
  B: rename <tmp> -> path         (ENOENT: A already renamed it away)
  ```

- **The failure is fail-open on access control.** An object's `$policy` (ADR-0031) is stored as
  the JSON value of a reserved attribute in the *same per-object state file* as any other
  attribute, so an access-control document rides this exact write path. And every degradation
  path points at the permissive default: a torn state file makes
  `FsStore::get_attrs` return `Err` (it deliberately propagates a parse failure rather than
  masking it as "no data"), every executor read site swallows that with `unwrap_or_default()`
  (`host/src/wasm_exec/data.rs:172`, `:260`, `:570`), and `ObjectPolicy` resolution then answers
  `ObjectPolicy::default()` — `read: [Public]`. **A restricted object reads as world-readable**,
  and a lost `$policy` write is a silently-dropped revoke. This was observed directly, with the
  parse error quoted in the failing assertion.
- **`obj.setAtIf` lost updates**, so `atomic-conditional` and `object-cas` were advertised but
  not provided.

### The spec position

§Consistency of the draft (`spec/draft-byrd-restact-protocol-00.md`) is normative and needs no
change:

> a server MUST NOT claim a level it does not provide.

and, for the token itself:

> a server advertising that token guarantees that a single-resource `If-Match` check-and-write is
> performed as one atomic compare-and-swap, so at most one of two concurrent conditional writers
> to the same resource succeeds (the other receives `412`) even at the `conditional` level.

The host was non-conformant against text it already satisfies elsewhere. **No spec change is
needed or made** — this ADR restores conformance to the existing requirement.

### The coverage hole — the most useful part of this record

`scripts/cas-test.sh` had 49 passing assertions, ran its whole matrix **twice** (in-process and
under `RESTACT_ISOLATION=process`), and included an explicit two-writers-race-one-ETag assertion.
It passed. So did the conformance suite, which also runs both legs. Why?

Because **every pre-existing concurrency assertion raced the DATA PLANE** — an HTTP `PUT` with
`If-Match`, or a `DELETE`. The data plane runs **parent-side on both legs**: only the *verb tree*
is shipped to a worker, never the HTTP handler. Parent-side, `InProcessCoordinator`'s stripes
genuinely serialize those writers, so the assertions were correct *and* correct for the wrong
reason. The suite's own section header said so, accurately:

> Under process isolation (the data plane runs in the parent — lock still serializes)

That sentence is the gap, stated out loud and mistaken for reassurance. `obj.setAtIf` is not like
that: **it runs wherever the VERB runs** — in the parent in-process, but in the *worker
subprocess* under isolation, on the far side of the boundary where the stripes are void.

Laid out as a matrix, exactly one cell was uncovered:

| | data plane, concurrent | verb tier, sequential | **verb tier, concurrent** |
|---|---|---|---|
| in-process | covered (§3) | covered (§4) | *(newly covered, §6)* |
| **isolation** | covered (§5) — parent-side | covered (§5) — passes by luck: no contention | **UNCOVERED ← the defect** |

The lesson is not "add more concurrency tests." It is that a test matrix must be indexed by
**where the code under test executes**, not by which knob the harness set. Two axes (`in-process` /
`isolation`) multiplied by the surfaces was not the right product; the right product multiplies by
*execution site*, and under isolation the data plane and the verb tier are different sites.

That insight is preserved in-tree as a `PROVENANCE` comment above `cas-test.sh`'s isolation `say`
line, deliberately attached to the sentence that was right-and-insufficient rather than filed
somewhere a future reader would have to go looking for it.

## Decision

### D-1 — A real cross-process coordinator: `flock` over per-stripe lock files

Add `FileLockCoordinator` (`host/src/coordinator.rs`), a `Coordinator` whose `with_locks` mutual
exclusion spans **processes**:

- Lock files live in `<RESTACT_DATA_DIR>/locks/stripe-<n>.lock`, one per lock stripe, zero-length
  by design — the file is a *name for the kernel's lock*, never a data carrier.
- **The same `stripe_index` as `InProcessCoordinator`** (delegated, not re-derived), so the parent
  and every worker hash a storage key to the same lock *file*.
- Stripes are acquired in **sorted + deduped stripe-index order**, the discipline
  `InProcessCoordinator` already follows. Here both halves are load-bearing: sorted, so two write
  sets naming the same keys in opposite order cannot deadlock; **deduped, because `flock` is
  per open-file-description — one stripe taken twice would block on itself forever**, with no
  self-deadlock detection to save it. In-process a double-acquire is merely redundant; as a file
  lock it is fatal.
- **A fresh open file description per acquisition.** Since `flock` is per-OFD, a fresh handle makes
  the lock exclude other *threads* of this process exactly as it excludes other processes. A
  cached, shared handle would not: re-locking one OFD is an upgrade, not a wait, so two threads
  would both believe they held the stripe.
- **Release is by fd close, therefore by process death.** `Drop` unlocks explicitly, but the
  decisive path is the kernel dropping the lock when the last descriptor closes — including on
  `SIGKILL`. This is why a worker killed by `process_exec`'s `RESTACT_WORKER_TIMEOUT_MS` deadline
  cannot wedge the host: there is no lease to expire and no cleanup to run.
- **Reads take no file lock.** `lock_for` (the deadlock-safe snapshot read) delegates to the inner
  in-process coordinator, matching `PgCoordinator`'s long-standing posture. `write_atomic`
  publishes by `rename`, which is atomic, so a reader sees either the old file or the new one,
  never a mix. Putting an exclusive cross-process lock on the read path would add a syscall pair
  and a contention point to every object read for no correctness gain.
- `claim_schedule` / `claim_subscription_fire` / the notify hooks also delegate: schedules and
  subscription delivery fire in the **parent** only (a worker serves one invocation and exits), so
  there is no second claimant to arbitrate. Spanning multiple *hosts* remains the PostgreSQL
  backend's job — a filesystem data dir is not a cluster backend.

**Locking primitive: `rustix::fs::flock`.** `unsafe_code = "forbid"` is a workspace lint, so a raw
`libc` call is not available; `std::fs::File::lock()` stabilized in Rust 1.89 while the workspace
declares `rust-version = "1.85"`, so it would be an MSRV bump — not something to take as a side
effect of a security fix. `rustix` was already in the dependency tree (via wasmtime and tempfile),
so this adds no new vendored crate and `cargo deny` already accepts it. It is declared under
`[target.'cfg(unix)'.dependencies]`; off Unix the coordinator's boot probe reports
`ErrorKind::Unsupported`, which D-2 turns into a refusal to start rather than a silent downgrade.
The host's release targets are Linux and macOS.

### D-2 — Where cross-process locks are REQUIRED but cannot be established, the host REFUSES TO BOOT

`FileLockCoordinator::open` returns `Err` when the lock directory cannot be created *or* when a
lock cannot actually be taken there — and its callers treat that as fatal, exiting `1` with a
diagnostic on stderr. The probe is deliberate: `create_dir_all` succeeds on filesystems and mounts
where `flock` then does not, so locking is *proved* at boot rather than discovered on the first
object write, when the only honest response left is a 500. The probe is non-blocking, so a peer
already holding stripe 0 cannot stall startup — `WouldBlock` is itself proof the lock is real.

The considered alternative was **withdrawing the `atomic-conditional` / `object-cas` discovery
tokens** when locks are unavailable. Rejected, on four grounds:

1. **It fixes the sentence, not the corruption.** The tokens are a claim *about* behavior.
   Withdrawing them makes the claim honest while object state, including `$policy`, keeps tearing
   and keeps failing open. A conformant description of a broken server is not the goal.
2. **Precedent.** `open_backends` already exits fatally on a bad `RESTACT_DATABASE_URL`, for
   exactly this reason: "silently falling back to a per-node store would split a cluster's state."
   Silent state divergence is already a boot-refusal condition here.
3. **A worker serves no discovery.** It has no HTTP surface, so it could not withdraw anything.
   Withdrawal is structurally unable to protect the very process where the defect lives — the
   worker would run silently unlocked while the parent's document looked fine.
4. **Discovery is cached.** A degradation that begins mid-life (a lock directory that goes
   read-only, a remount) is uncommunicable to clients holding a cached document. Boot refusal has
   no such window.

**Scoped tightly, so no existing deployment newly fails to boot.** The refusal fires only when
cross-process locks are *wanted* **and** opening them fails. Wanted means: a filesystem data dir
*and* (`RESTACT_ISOLATION=process` **or** `RESTACT_WORKER` set). A plain single-process host, a
PostgreSQL deployment, and an in-memory host all keep `InProcessCoordinator` with byte-identical
semantics — no lock directory, no syscalls, no new failure mode.

### D-3 — Selection must key on `RESTACT_WORKER`, not only `RESTACT_ISOLATION`

`process_exec.rs` does `.env_remove("RESTACT_ISOLATION")` before spawning a worker, so **a worker
cannot see that isolation is on.** A predicate keyed on `RESTACT_ISOLATION` alone would leave the
parent on file locks and every worker on process-local ones — that is, no shared lock at all, with
*no symptom whatsoever* until data is lost. The predicate therefore also keys on `RESTACT_WORKER`.

The rule is a pure function, `wants_cross_process_locks(isolation, worker, data_dir)`, taking the
raw env values rather than reading them, so both selection sites evaluate it identically and a unit
test can pin every combination.

### D-4 — A unique `write_atomic` temp filename per call, unconditionally

Independently of any locking, `write_atomic` now names its temp file `<stem>.<pid>.<seq>.tmp`. This
removes the torn-write/ENOENT class **regardless of whether a lock is held**, which matters because
one case no in-host lock can ever cover: **two hosts over one data dir**. It is defence in depth
under D-1 rather than an alternative to it.

Deliberately preserved: the fsync-of-temp-before-rename ordering (MIN-4 — a crash between write and
rename must not leave the renamed file pointing at unflushed content) and the best-effort parent-dir
fsync (so the rename's directory entry is itself durable). Both are documented durability
properties, not incidental. Newly added: best-effort removal of the temp file on either error path,
since a unique name is never reused and would otherwise leak.

## Consequences

- **`atomic-conditional` and `object-cas` become true under process isolation.** They stay
  advertised unconditionally, which is now a claim the server provides on both legs.
- **A `$policy` write storm can no longer open a gate.** The security assertion is direct: with a
  restrictive `$policy` committed, no concurrent write leaves a reader resolving the public
  default, and a closed `delete` gate is still closed after the storm.
- **Performance.** One `open` + `flock` + `close` per stripe per write critical section — single-
  digit microseconds against verb latencies in the hundreds of milliseconds. Reads are untouched:
  they take no file lock. Deployments not under isolation take no syscall at all.
- **PostgreSQL is untouched.** `open_backends` returns on the PG branch before coordinator
  selection, and `build_worker_executor`'s PG branch returns before the filesystem branch, so a
  PG deployment keeps `PgCoordinator` and its `pg_advisory_lock`s — already cross-process and
  cross-node.
- **A lock-file directory appears** at `<data_dir>/locks/`. Deliberately not one of `FsStore`'s
  artifacts: `checkpoint` enumerates only the known artifacts (so lock files are never snapshotted
  as tenant state) and `wipe_all` (ADR-0047's admin reset) clears only `blobs/`, `state/`, and the
  three JSON files (so a reset does not delete live locks). Up to 4096 zero-length files.
- **`WasmtimeExecutor::new` is now `#[cfg(test)]`.** It was both "used by tests" and how the
  isolation worker was built — and the coordinator it constructs is an `InProcessCoordinator`,
  which *was* the defect. The worker now goes through `with_backends` with the selected
  coordinator. Gating the old constructor to tests makes the constraint compiler-enforced rather
  than a comment.
- **No WIT change, no js-runner change, no wasm rebuild, no sha resync.** This is host-side
  coordination and store I/O only. Downstream consumers need a rev bump and nothing else.
- **Not addressed here:** multiple *hosts* sharing one filesystem data dir. D-4 removes the torn-
  write class for that case, and D-1's locks do in fact span any processes on the same host, but
  schedule/subscription single-firing across hosts remains PostgreSQL's job (ADR-0050) and the
  `objects.json` index's rare cross-process interleave remains as documented in `DEFERRED.md`.

## Acceptance criteria

1. Four separate OS processes each performing 25 locked read-modify-writes of one counter total
   exactly 100 — no lost updates. (Threads cannot test this; the second party must be a real
   process.)
2. While another process holds a stripe, this process **blocks** in the write critical section; and
   **`SIGKILL`ing the holder releases it** so the waiter proceeds — the `process_exec`
   worker-timeout kill path must not wedge the host.
3. Two `Coordinator` instances over one data dir exclude each other (the parent/worker shape, and
   the two-hosts-over-one-dir shape).
4. A write set whose keys collide on one stripe does not self-deadlock (dedup), and two write sets
   naming the same keys in opposite order do not deadlock (sorted acquisition).
5. `FileLockCoordinator::open` returns `Err` — not a silent downgrade — when locks cannot be
   established (e.g. a regular file where the data dir should be).
6. `wants_cross_process_locks` answers `true` for a worker that cannot see `RESTACT_ISOLATION`,
   `true` for the parent under isolation, and `false` for every non-isolation topology and for any
   topology without a filesystem data dir.
7. `write_atomic` publishes a complete payload with another writer's temp artifact in the way,
   never publishes bytes a concurrent writer truncated (forced interleave), and survives many
   concurrent writers of one path with zero errors and zero torn reads.
8. A restrictive `$policy` is never observed as `ObjectPolicy::default()` during concurrent writes
   to the same object, and is still restrictive at rest afterwards.
9. `cas-test.sh` §6/§7: under **both** legs, concurrent `obj.setAtIf` invocations return no 5xx,
   lose no appends, and two concurrent writers of one property resolve to exactly `{200, 412}`;
   and a concurrent write storm against an object whose `delete` gate is closed leaves it closed.

Coverage: `coordinator::tests::*` (8 new, incl. the re-exec'd child-process harness),
`store::tests::write_atomic_*` / `concurrent_writes_never_publish_a_policy_that_fails_open`
(4 new), and `scripts/cas-test.sh` §6–§7 (18 new assertions, run on both legs).
`scripts/conformance-test.sh` — which runs the whole suite twice, in-process and under process
isolation — is the direct regression check.

[ADR-0019]: 0019-process-isolation-backend.md
[ADR-0031]: 0031-object-policy-inheritance-accessors.md
[ADR-0047]: 0047-admin-clean-reset.md
[ADR-0050]: 0050-postgres-active-active-backend.md
[ADR-0061]: 0061-atomic-conditional-writes-and-cas.md
