---
status: accepted
amends: [19, 50, 61]
summary: >-
  Under RESTACT_ISOLATION=process, object-write mutual exclusion spans processes via
  FileLockCoordinator (flock over per-stripe lock files in the data dir); the host refuses to boot
  if required locks cannot be established, and write_atomic uses a unique temp name per call.
---
# ADR-0072 — Cross-process object-write coordination under `RESTACT_ISOLATION=process`

- Feature tokens: none added or withdrawn by this ADR. `atomic-conditional` stays advertised
  unconditionally; `object-cas` is withdrawn at `RESTACT_CONSISTENCY=atomic-invocation` by
  ADR-0046, which this ADR does not touch.
- Env flags: none added. Selection derives from `RESTACT_ISOLATION` / `RESTACT_WORKER` /
  `RESTACT_DATA_DIR`.

## Context

`RESTACT_ISOLATION=process` (ADR-0019) runs every verb invocation in a separate OS process:
`process_exec.rs` spawns `current_exe()` with `RESTACT_WORKER=1`, pipes one request in on stdin and
reads one response on stdout. The worker re-opens the durable store the parent uses, so the verb's
`object` capability writes land in the parent's data dir.

All object-write atomicity flows through **one** seam: `Coordinator::with_locks`
(`host/src/coordinator.rs`, ADR-0050). Its default, `InProcessCoordinator`, is 4096
`Arc<Mutex<()>>` stripes, **process-local by construction**. Under process isolation the writer is
in another process, so `with_locks` locks nothing any other writer can see. The mutual exclusion the
host relies on, and advertises, is absent. The defect was a stack of failures:

- **Concurrent verb writes failed** with `HTTP 500 {"restact_code":"trap","detail":"No such file or
  directory (os error 2)"}`.
- **`write_atomic` could publish a torn file.** It named its temp file `path.with_extension("tmp")`,
  one deterministic name shared by every writer of the object: writer B truncates the temp file
  after A wrote it, A renames it into place (publishing B's short bytes), and B's rename fails
  ENOENT.
- **The failure is fail-open on access control.** An object's `$policy` (ADR-0031) is a reserved
  attribute in the same per-object state file as any other attribute, so an access-control document
  rides this write path. A torn state file makes `FsStore::get_attrs` return `Err` (it deliberately
  propagates a parse failure), every executor read site swallows that with `unwrap_or_default()`,
  and `ObjectPolicy` resolution then answers `ObjectPolicy::default()` with `read: [Public]`. **A
  restricted object reads as world-readable**, and a lost `$policy` write is a silently dropped
  revoke.
- **`obj.setAtIf` lost updates**, so `atomic-conditional` and `object-cas` were advertised but not
  provided under isolation.

The draft's §Consistency is normative and needs no change: a server MUST NOT claim a level it does
not provide, and a server advertising `atomic-conditional` guarantees that at most one of two
concurrent conditional writers to a resource succeeds (the other receives `412`) even at the
`conditional` level. This ADR restores conformance to that existing requirement.

**Test-matrix rule.** The data plane runs parent-side on both legs (only the verb tree ships to a
worker), where the in-process stripes genuinely serialize writers; `obj.setAtIf` runs wherever the
VERB runs, which under isolation is the worker, past the boundary where the stripes are void. So
concurrency coverage must be indexed by **execution site**, not by which harness knob was set; the
lesson is recorded as a `PROVENANCE` comment in `scripts/cas-test.sh`.

## Decision

### D-1 — A real cross-process coordinator: `flock` over per-stripe lock files

`FileLockCoordinator` (`host/src/coordinator.rs`) is a `Coordinator` whose `with_locks` mutual
exclusion spans **processes**:

- Lock files live in `<RESTACT_DATA_DIR>/store/locks/stripe-<n>.lock`, one per stripe, zero-length (the
  file is a name for the kernel's lock, never a data carrier).
- **The same `stripe_index` as `InProcessCoordinator`** (delegated), so parent and every worker hash
  a storage key to the same lock file.
- Stripes are acquired in **sorted and deduped stripe-index order**. Sorted, so two write sets
  naming the same keys in opposite order cannot deadlock; **deduped, because `flock` is per
  open-file-description and one stripe taken twice would block on itself forever**.
- **A fresh open file description per acquisition**, so the lock excludes other *threads* of this
  process as well as other processes (re-locking one shared OFD is an upgrade, not a wait).
- **Release is by fd close, therefore by process death.** A worker killed by
  `RESTACT_WORKER_TIMEOUT_MS` (even `SIGKILL`) cannot wedge the host: no lease, no cleanup.
- **A read of one row takes no file lock.** `lock_for` (the deadlock-safe snapshot read) delegates to the inner
  in-process coordinator, as `PgCoordinator` does; `write_atomic` publishes by atomic `rename`, so a
  reader sees the old file or the new one, never a mix. A read that needs two rows as of one moment compares a
  counter: `with_locks` moves the stripe's counter in `store/locks/marks` when it starts and when it ends, so a
  read that finds the same even count before and after had no writer beside it. It takes the stripe's file lock
  when the count keeps changing, stays odd because a writer died or the file is new, or cannot be read; a writer
  that cannot move the count removes the file.
- `claim_schedule` / `claim_subscription_fire` / the notify hooks delegate: schedules and
  subscription delivery fire in the parent only. Spanning multiple *hosts* remains PostgreSQL's job;
  a filesystem data dir is not a cluster backend.

**Locking primitive: `rustix::fs::flock`.** `unsafe_code = "forbid"` is a workspace lint, so a raw
`libc` call is unavailable. `rustix` is already in the dependency tree (via wasmtime and tempfile)
and accepted by `cargo deny`, and it is a safe wrapper. It is declared under
`[target.'cfg(unix)'.dependencies]`; off Unix the boot probe reports `ErrorKind::Unsupported`, which
D-2 turns into a refusal to start. Release targets are Linux and macOS. std `File::lock()` is now also available (the toolchain pin is past 1.89); switching to it is open, not decided.

### D-2 — Where cross-process locks are REQUIRED but cannot be established, the host REFUSES TO BOOT

`FileLockCoordinator::open` returns `Err` when the lock directory cannot be created *or* a lock
cannot actually be taken there, and its callers exit `1` with a diagnostic. The probe is deliberate:
`create_dir_all` succeeds on mounts where `flock` then does not, so locking is *proved* at boot
rather than discovered on the first write. The probe is non-blocking (`WouldBlock` is itself proof
the lock is real), so a peer holding stripe 0 cannot stall startup.

The alternative of **withdrawing the `atomic-conditional` / `object-cas` tokens** when locks are
unavailable was rejected:

1. **It fixes the sentence, not the corruption.** The tokens describe behavior; withdrawing them
   makes the claim honest while state, including `$policy`, keeps tearing and failing open.
2. **Precedent.** `open_backends` already exits fatally on a bad `RESTACT_DATABASE_URL`, because
   silently falling back to a per-node store would split a cluster's state.
3. **A worker serves no discovery**, so it cannot withdraw anything; the worker would run silently
   unlocked while the parent's document looked fine.
4. **Discovery is cached**, so a mid-life degradation (a lock directory that goes read-only) is
   uncommunicable to clients holding a cached document. Boot refusal has no such window.

**Scoped tightly.** The refusal fires only when cross-process locks are *wanted* and opening them
fails: a filesystem data dir and (`RESTACT_ISOLATION=process` or `RESTACT_WORKER` set). A plain
single-process host, a PostgreSQL deployment and an in-memory host keep `InProcessCoordinator`
byte-identically.

### D-3 — Selection keys on `RESTACT_WORKER`, not only `RESTACT_ISOLATION`

`process_exec.rs` does `.env_remove("RESTACT_ISOLATION")` before spawning a worker, so a worker
cannot see that isolation is on. A predicate keyed on `RESTACT_ISOLATION` alone would leave the
parent on file locks and every worker on process-local ones: no shared lock at all, with no symptom
until data is lost. The rule is a pure function, `wants_cross_process_locks(isolation, worker,
data_dir)`, so both selection sites evaluate it identically and a unit test pins every combination.

### D-4 — A unique `write_atomic` temp filename per call, unconditionally

`write_atomic` names its temp file `<stem>.<pid>.<seq>.tmp`, removing the torn-write/ENOENT class
regardless of any lock. This is defence in depth under D-1 and covers the case no in-host lock can:
two hosts over one data dir. Preserved: the fsync-of-temp-before-rename ordering (a crash between
write and rename must not leave the renamed file pointing at unflushed content) and the best-effort
parent-dir fsync. The temp file is removed on either error path, since a unique name is never
reused.

## Alternatives considered

Withdrawing the discovery tokens (D-2), a `RESTACT_ISOLATION`-only predicate (D-3), and a cached
shared lock handle (D-1) are rejected above. Putting an exclusive cross-process lock on the read
path was rejected: a syscall pair and a contention point on every read for no correctness gain.

## Consequences

- `atomic-conditional` and `object-cas` are true under process isolation. A `$policy` write storm
  cannot open a gate: with a restrictive `$policy` committed, no concurrent write leaves a reader
  resolving the public default.
- Cost is one `open` + `flock` + `close` and two 8-byte writes per stripe per write critical section, microseconds against
  verb latencies; a read of one row is untouched; non-isolation deployments take no syscall.
- PostgreSQL is untouched: its branches return before coordinator selection, keeping
  `PgCoordinator` and its advisory locks.
- A lock directory appears at `<data_dir>/store/locks/` (up to 4096 zero-length files and one 32 KiB file of counters). It is not an
  `FsStore` artifact: `checkpoint` never snapshots it and `wipe_all` (ADR-0047) never deletes live
  locks.
- `WasmtimeExecutor::new` is `#[cfg(test)]`: its coordinator is an `InProcessCoordinator`, which
  was the defect, so the isolation worker is built through `with_backends` with the selected
  coordinator, compiler-enforced.
- No WIT or js-runner change.
- Not addressed: schedule/subscription single-firing across hosts sharing one data dir (PostgreSQL's
  job, ADR-0050) and the `objects.json` index's rare cross-process interleave.
- Invariants to keep: four processes x 25 locked read-modify-writes total exactly 100; a waiter
  blocks while another process holds a stripe and proceeds after the holder is `SIGKILL`ed;
  colliding or opposite-order write sets do not deadlock; `open` errors rather than downgrading;
  `wants_cross_process_locks` is true for a worker and for the parent under isolation and false
  otherwise; `write_atomic` never publishes bytes a concurrent writer truncated; a restrictive
  `$policy` is never observed as the default during concurrent writes. Coverage:
  `coordinator::tests::*`, `store::tests::write_atomic_*`,
  `store::tests::concurrent_writes_never_publish_a_policy_that_fails_open`, `scripts/cas-test.sh`
  (both legs), and `scripts/conformance-test.sh` (in-process and isolation).

## Channel reach

Every object write on a filesystem-backed host under process isolation (data plane, verb
`object` capability, lifecycle hooks), in the parent and in every worker.

## Residual risk

Multiple hosts over one filesystem data dir: D-4 removes torn writes and D-1 spans processes on one
machine, but cross-host coordination is the PostgreSQL backend's.

## The stripe hash is keyed (restactd#956)

With an unkeyed hash, D-1's shared `stripe_index` would map a storage key to the same stripe on every
host, and a caller who can create objects could choose keys that land on one stripe and slow every
write that shares it. That is contention, not deadlock: the sorted, deduped acquisition order is
unchanged.

- `stripe_index` uses a keyed hash (HMAC-SHA256 of the storage key under a 32-byte key, truncated
  to the stripe count) whose key is scoped to the data directory. The server creates the key and
  every worker uses the server's; a worker never generates one. The stripe count, the lock files
  and the acquisition order are unchanged.
- Under `RESTACT_ISOLATION=process` the seed is `<RESTACT_DATA_DIR>/store/locks/stripe.key` (mode 0600).
  The server creates it at boot when absent and otherwise loads it. It also refuses to boot on
  an invalid file and never rewrites one. A worker only loads it and refuses to start on the
  same conditions. The file is invalid when it is absent (for a worker), not exactly 32 bytes,
  not a regular file, a symlink, owned by another user, or has a mode looser than 0600. Every
  process on the directory, and every restart, therefore maps a key to the same stripe, which D-1
  requires.
- Without process isolation, and on PostgreSQL, the stripes never leave the process, so the host
  draws a random seed per process and writes no file.
- Deleting `stripe.key` is safe while no server and no worker runs on the directory: the next boot
  creates a new seed. A worker holds no handle on the data-directory lock (ADR-0125 D1). On Linux the
  kernel kills a worker when its server dies; elsewhere a leftover worker must exit first.

## References

ADR-0019, ADR-0031, ADR-0046, ADR-0047, ADR-0050, ADR-0061; draft §Consistency.
