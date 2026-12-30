---
status: accepted
summary: >-
  An opt-in operator endpoint, POST /admin/reset (RESTACT_ADMIN_RESET, subject matchers; unset means 404), wipes all tenant state and re-runs the startup bootstrap, equivalent to stopping the process, deleting durable state and restarting. The event seq counter, the loaded script runners, the disk compile cache and the per-key lock stripes survive. Feature admin-reset.
---
# ADR-0047 — Operator clean-reset (`POST /admin/reset`, feature `admin-reset`)

See also [ADR-0164](0164-compile-child-process-ceiling.md): the reset takes a compile slot after its quiesce and before its wipe, answers `503 unavailable` having changed nothing when none comes in time, and is exempt from the request timeout.

See also [ADR-0168](0168-loaded-component-cache-byte-bound.md): the reset drops every unpinned loaded component and every ghost; the registered script runners stay loaded and the disk compile cache survives.

See also [ADR-0193](0193-startup-seeding.md) (D6): a reset plans the `RESTACT_SEED_DIRS` manifests before it wipes and re-applies them after; a plan error refuses the reset with `500` and wipes nothing.

## Context

A long-lived demo or reference host accumulates tenant state across sessions: uploaded verbs and
their blobs, object data, schedules/subscriptions, event replay rings, quota tallies. The only way
to discard it all was to stop the process and delete the data dir — disruptive for a host that is
also serving other users, and sometimes impossible for an operator (or an agent acting for one)
without kill authority over the process. Objects could only be groomed away one `DELETE` at a time,
and the un-deletable residue (event rings, the idempotency cache, quota tallies) had no wipe path.

This is a generic operator need, not a demo-specific one: any host used for development, demos,
CI fixtures, or playground deployments wants "make it like a fresh start" without losing the
process (its auth config, its warm caches, its uptime).

## Decision

Add an **opt-in** operator endpoint, **`POST /admin/reset`** (top-level, beside `/healthz` — host
operator surface, not a `/act` protocol resource), whose contract is **equivalence to "stop the
process, delete the durable state, start the process"** — without restarting:

- **Wiped**: the store in full (`Store::wipe_all`: blobs, deployments, object state + index,
  registrations), the in-memory verb registry, the live registration maps, every per-topic event
  ring **and** the durable event log (both the in-memory ring and the persisted key — `append`
  re-persists the whole ring per publish, so wiping only one side would resurrect old events),
  the idempotency cache, the async-operations table, per-tenant quota tallies, and the script
  runtime/source caches. Then the **same idempotent startup bootstrap re-runs**: a boot and
  a reset call the same two steps, `start_runners` and `apply_seeds`, so both register the runners and
  seed alike. Only a boot refuses when a required script tier did not register
  ([ADR-0135](0135-install-layout-runner-lookup.md) D7).
- **Deliberately survives**: the event `seq` counter (replay filters on `seq > after`; resetting
  it would make every client holding an old `Last-Event-ID` silently skip all post-reset events —
  the same reason `EventBus::with_store` resumes it past the persisted max), the async-op counter
  (id uniqueness), the registered script runners, which stay loaded, and the disk compile cache (keyed by hash of
  immutable bytes, so it can never serve wrong code; [ADR-0168](0168-loaded-component-cache-byte-bound.md)), and the
  per-key lock stripes (`coordinator.rs`'s fixed striped array, ADR-0053; it is never cleared, so
  an in-flight frame's lock stays valid), and the list of refused subjects, which is the operator's
  and not a tenant's ([ADR-0225](0225-an-operator-can-refuse-a-subject.md)). Auth config, feature flags, and
  limiters are untouched.
- **Gating**: OFF by default — without `RESTACT_ADMIN_RESET` the route (OPTIONS included) answers
  404, indistinguishable from no route. The env var's value is a comma-separated OR-list of the
  one canonical subject-matcher vocabulary (`role:…`, `sub:…`, `group:…`, `scope:…`,
  `claim:k=v`, `public`); `owner`/`prop:` have no resource context here and any unparseable
  token leaves the feature OFF (fail-closed, never half-configured). `public` serves the
  intentionally-open localhost posture; the M3 rule still applies — once ANY auth is configured,
  an anonymous POST is 401 before the matcher is consulted; a non-matching principal is 403.
- **Discovery**: advertised as the feature token **`admin-reset`** only when configured.
- **In-flight work**: a quiesce first holds the whole `RESTACT_MAX_WASM_INFLIGHT` permit budget
  (bounded, ~10 s) so running wasm drains before the wipe, then the registry clears; until
  it matches the store again every request but the exempt ones gets `503 unavailable` with `Retry-After: 1`;
  a reset that cannot quiesce refuses (*A reset that cannot quiesce refuses*, below). The reset also waits, within its quiesce limit, for a
  running property write, verb removal or ownership move on its node, which hold no in-flight permit. A schedule, a
  subscription or a delegation grant whose creation overlaps the reset can remain afterwards, as if it had been created
  just after it. Live SSE streams end when their topic senders drop;
  `EventSource` clients auto-reconnect with `Last-Event-ID` and replay only post-reset events.
- **Beside a checkpoint** ([ADR-0125](0125-data-directory-lock-checkpoint-restore.md) D5).
  A reset and every checkpoint share one admin-operation lock. A reset that finds a
  checkpoint or another reset running is refused 409 (`conflict`, naming the operation in
  progress) and never queued, so a reset never deletes blobs under a live copy (restact#551). The
  reset takes the lock before its quiesce, so a refused reset drains no permits, and holds it in
  the blocking task that wipes and reseeds, so a dropped request cannot release it mid-wipe.

## Consequences

- An operator resets a world with one authenticated POST and re-runs its seed — no process kill,
  no lost auth/warm-up. On PostgreSQL the reset truncates the shared tables
  ([ADR-0050](0050-postgres-active-active-backend.md)); peer nodes converge on reconnect.
- The reset is **best-effort, not crash-consistent**: a data-plane write racing the wipe (already
  past the registry check and its own lock) can land after the wipe and leave residue — the
  FsStore index read-merge-write will faithfully re-index it. Closing this would need a global
  write lock the reference host deliberately does not have; the residue self-heals on the next
  reset and is acceptable for an operator/demo tool. After a 500 from a failed wipe step the store
  serves either every object and `shared` value or none of them. When it serves none, the event rings
  and the durable event log are empty and live SSE streams end. On the filesystem store verbs,
  schedules, grants and blobs may be partly removed, and the host runs only the schedules and
  subscriptions the store still holds; on PostgreSQL the whole wipe is one transaction. The operator
  corrects the cause the log names, then runs the reset again or, once the objects are gone, restarts
  the server.
- Blobs are wiped for full fresh-data-dir equivalence; bootstrap re-puts the demo/runner blobs
  from their on-disk artifacts, re-checking the `RESTACT_*_RUNNER_SHA` TCB pins — the same
  integrity guarantee as a restart. A deployment whose artifacts are absent simply comes back
  without those tiers, as a restart would that requires none of them (ADR-0135 D7).
- Coverage: in-crate unit + HTTP tests (gating matrix, wipe semantics on MemStore and FsStore,
  seq preservation, durable-log clearing, registration clearing, idempotency forgetting),
  `scripts/checkpoint-test.sh` black-box on both executor backends (wired into `make suites` + CI),
  and conformance `OPT/ADMIN-RESET-01` (skips when not advertised; runs late because a `public`
  host really resets).

## A reset that cannot quiesce refuses

A reset that went on after its quiesce timed out, or with `RESTACT_MAX_WASM_INFLIGHT` at `0` (no permits to hold), would proceed while invocations can still run. A deploy of an already compiled component could then claim a built-in's route before the reseed registered it.

- **Refuse, change nothing.** A reset whose quiesce timed out, or was skipped because the wasm in-flight cap is unbounded (`RESTACT_MAX_WASM_INFLIGHT=0`), answers `503 unavailable` with `Retry-After: 1` before it wipes anything. The detail says the reset changed nothing; a timeout says to run it again, and the unbounded cap says that the reset cannot quiesce.
- **Same shape as the compile-lease refusal** (ADR-0164 D4): the admin lock and every permit held are released, and nothing is wiped.
- **An unbounded cap makes the reset unusable.** The cap is held in one acquire of at most 4294967295 permits, so `0` and any larger cap refuse the same way. An operator who needs `POST /admin/reset` sets `RESTACT_MAX_WASM_INFLIGHT` between 1 and 4294967295.
- **The cost.** A verb still running past 10 s makes a reset refuse. Permits are handed out in request order, so each refused attempt queues new invocations behind it for up to 10 s, and a `Retry-After` loop repeats that.
- The residual race of a data-plane write that is already past the registry check stays as the Consequences record it.
