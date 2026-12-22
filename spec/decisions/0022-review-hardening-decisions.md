---
status: accepted
summary: >-
  Structural hardening invariants for the host. Policy parsing fails closed, caches are bounded,
  idempotency keys are route-scoped, locks are poison-free, the shared fuel pool is debited at every
  compose boundary, verbs compile lazily by content hash, and a trapped frame is charged its measure plus a
  forfeit capped by its run time.
---
# ADR-0022 — Structural hardening invariants

**Amended by [ADR-0168](0168-loaded-component-cache-byte-bound.md) (2026-11-17):** item 8's content-hash cache is byte-bounded: an entry can be evicted and is then reloaded, from the disk cache or, when it must compile, in a deploy-class turn.

**Amended (2026-12-05):** item 12 records how a trapped frame is charged on the tenant quota, and item 10's one-budget bound holds only while the frames return.

**Amended (2026-12-08):** item 12's forfeit also reaches a killed isolation worker's charge: the worker reports each forfeit to the parent as a frame ([ADR-0180](0180-workers-hold-no-compile-cache-key.md), amendment 2026-12-08).

## Context

Several security, robustness and performance properties of the host are enforced by structure
rather than by convention, against the standing threat model of untrusted, possibly malicious
uploads ([ADR-0003](0003-untrusted-upload-trust-model.md)). They share a theme and are recorded
together rather than as one ADR each.

## Decisions

1. **Guest-supplied ABI lengths (SEC-C1) — retired.** The core-module `restact` byte ABI clamped
   guest `(ptr, len)` reads before host allocation. That path no longer exists
   ([ADR-0024](0024-js-scripting-embed-interpret.md)): every verb is a wasip2 component, which has
   no guest-supplied host-buffer length. The label survives as an anchor only.

2. **Policy parsing fails closed (SEC-H3).** An unrecognized matcher must never widen access. On a
   write (`PUT …/policy`, deploy) an unknown matcher is rejected `400` (`Subject::try_parse` /
   `try_parse_verb`); when loading a persisted record the lenient `Subject::parse` maps it to
   `Never` (deny-all). A typo can therefore never make a verb world-executable or writable.

3. **Fuel quota is enforced under process isolation (SEC-H2).** The worker reports the fuel its
   whole composition tree consumed and the parent debits the tenant; the parent owns the quota
   ledger and the worker's own quota state is ephemeral and never consulted. The denial-of-wallet
   cap holds on both backends ([ADR-0019](0019-process-isolation-backend.md)).

4. **Hard parent-side worker timeout (PERF-C1).** The worker has a wall-clock deadline
   (`RESTACT_WORKER_TIMEOUT_MS`) enforced by the parent, so a worker wedged outside wasm cannot
   pin a blocking thread.

5. **Poison-free locks (SEC-H1).** A panic while holding a `std` `Mutex`/`RwLock` poisons it, after
   which every `.lock().unwrap()` would panic too — one transient panic becoming a permanent
   host-wide DoS. `host/src/sync.rs` provides `lock_safe`/`read_safe`/`write_safe`, which recover
   the guard on poison, and all lock sites use them. Critical sections never leave shared state
   logically corrupt on panic.

6. **Bounded idempotency and operations caches; route-scoped idempotency key (SEC-M1).** Both maps
   are `BoundedMap` (a fixed cap; at the cap the oldest settled entry of the principal holding the most settled entries is evicted, so one principal's churn spends its own entries first and a lone principal still uses the whole table; in-flight entries are never evicted; a caller with k identities still pushes a victim down to about 1/(k+1) of the table) so attacker-chosen keys or async POSTs cannot
   grow host memory without limit. The idempotency key is scoped to `principal\0route\0key`, so a
   key reused on a *different* route re-executes instead of replaying an unrelated verb's result.
   The body is intentionally not part of the key: the same key on the same route replays, per the
   idempotency contract.

7. **`repo_doc` serves a documentation allowlist only (SEC-H4).** The in-repo doc server is an axum
   fallback that serves only doc/markup/example-source extensions; lockfiles and build scripts
   (`.lock`, `.sh`, `.py`) and anything else return 404 even inside a safelisted directory. It was
   mounted only when the built-in site was on ([ADR-0106](0106-builtin-site-off-by-default.md)); the
   site and `repo_doc` are gone ([ADR-0194](0194-no-builtin-site.md)).
   The safelisted directories are `docs`, `openapi`, `examples`, `conformance` and `wit`; `spec`
   was dropped before the first public release, since the site links nothing there. A request
   must resolve inside the safelisted directory it names, and that directory strictly inside the root.

8. **Lazy verb compilation (PERF-C2).** The registry indexes a deployment without compiling it:
   `imports` is persisted on the `DeploymentRecord`, and the runnable artifact is compiled on first
   invocation and cached by content hash. Host startup and an isolation worker are therefore
   O(records) and O(verbs invoked), not O(all deployed verbs)
   ([ADR-0019](0019-process-isolation-backend.md)).

9. **No global `FsStore` state lock; atomic shared-fuel accounting (PERF-H3).** Each attribute
   write is an atomic temp+rename on its own file and the read-modify-write cycle is serialized by
   the executor's per-storage-key lock, so different objects' I/O proceeds concurrently. The shared
   composition fuel pool is reserved and refunded with an atomic `try_update`, so concurrent debits
   within a tree cannot overspend the budget.

10. **Compose boundary-debit (C3).** The `compose.invoke` import is wrapped manually in
    `build_linker` rather than generated by bindgen, so the host can read the calling frame's live
    store fuel and debit the shared pool at each compose call (`HostState.sub_fuel` /
    `pre_debited`). A call tree is thereby bounded to about one budget instead of about depth times
    that budget, while its frames return. A frame that traps hands the pool its stale fuel reading back
    (item 12), so after a trapped child the root wall, the fan-out and the depth bound the tree instead.

11. **Expiring credentials fail closed on an unavailable clock (SEC-M3).** Token validation takes
    an injected `now`; with the wall clock unavailable (`now == 0`) a token carrying `exp` is
    rejected rather than silently accepted, in both the HS256 path (`auth.rs`) and the OIDC path
    (`oidc.rs`).

12. **A trapped frame is charged its measure plus a forfeit capped by its run time.** Compiled code saves the
    fuel counter to the store at calls, returns, `unreachable` and out-of-fuel, so after any other Wasmtime
    trap (a guard-page fault, a division by zero, the epoch stop that enforces the wall) the store reads the
    grant minus only what was burned before the last save: in a call-free loop, about the whole grant. A frame
    whose guest call ends in a `wasmtime::Trap` is therefore charged on the tenant quota what the pool
    measured plus min(its stale remainder, R times its elapsed time). R is one named constant, a ceiling on
    fuel per nanosecond above what any call-free loop reaches, and a test alarms when any call-free loop shape
    exceeds half of it. The elapsed time is the frame's own, on the monotonic clock, from just before its guest call to
    its return or trap, taken in the process that runs the frame (the worker, under isolation); it leaves
    out the time other trees ran inside the frame (its compose calls and the lifecycle hooks its writes fire),
    which each is charged for itself, so a parent that traps after catching trapped children, or a writer whose
    write ran a spinning hook, does not pay their time again. The waits a frame's own host calls make (an LLM
    call, egress, a lock) stay in its time: they are its own choice, and the forfeit is still bounded by its grant. What the frame really burned cannot exceed R times its
    elapsed time, so the part the pool did not measure is always covered, an instant trap (`unreachable`)
    forfeits almost nothing, and a wall stop is charged at most R times its wall. The guarantee is on CPU
    time: a frame that ran a call-free stretch before trapping is charged R fuel for each nanosecond it ran,
    even if a body dense in operators the compiler removes counted more.

    Under process isolation the worker also sends each forfeit to the parent as it happens (ADR-0180, amendment
    2026-12-08), so a worker the parent kills before its reply is charged its root fuel limit plus the forfeits
    it reported; a normal reply carries the sum in its own measure and is not charged twice.

    The shared invocation pool still takes the stale refund, so a caller receives a child's trap as an
    error and keeps the rest of the shared budget. The cost is that the shared budget no longer bounds a
    tree after a trapped child: the root wall, the fan-out (16) and the depth (8) do, and one call's quota
    charge can exceed the root budget, by at most R times the root wall. A verb that returns, even with an
    error of its own, or that a host call ended, was measured at a call that saved the counter, and is
    charged what it burned.

    Measured on odyssey (2026-12-05), peak over three runs: empty countdown 9.2, i32.add chain 36.6,
    local.get/local.set shuffles 33.1, i32.load/i32.store 27.8 fuel/ns. R is 120 fuel/ns, 3.3 times the peak,
    and the test alarms if any shape exceeds R/2 = 60. R times the 2 s default wall is 240G, past the 100G
    per-verb fuel ceiling, so in practice a wall stop is charged its whole grant and the cap mainly bounds
    instant and early traps.

## Operational consequences

- Host knobs this ADR introduced (`RESTACT_WORKER_TIMEOUT_MS`, `RESTACT_BIND`,
  `RESTACT_REQUEST_TIMEOUT_MS`, `RESTACT_MAX_INFLIGHT`) are documented with their defaults in
  [`docs/configuration.md`](../../docs/configuration.md).
- The default configuration is **open / anonymous-only** (no `RESTACT_JWT_SECRET`): intended for a
  localhost run, not exposure, and the README carries a loud warning to that effect (SEC-L4).
- Diagnostics are `tracing` events ([ADR-0100](0100-observability-tracing-otlp.md)); telemetry is
  never the system of record.
- Lints enforce `unsafe_code = forbid` in the host crate and clippy `unwrap_used`/`expect_used`/`panic`
  = deny on production code (tests excepted via `clippy.toml`), so the panic-/unsafe-free property is
  checked, not just maintained. Two reviewed `unsafe` sites exist, both in the small `restact-cwasm` crate (`host/cwasm`):
  `Component::deserialize`, reached only after an HMAC check, and the startup step that marks inherited descriptors
  close-on-exec ([ADR-0119](0119-verified-compile-cache.md) D7 and its 2026-11-18 amendment); `scripts/check-unsafe.sh` fails on any other.
