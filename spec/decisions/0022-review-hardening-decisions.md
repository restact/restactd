# ADR-0022 — Security & robustness hardening from the first full review

- Status: accepted
- Date: 2026-05-31

## Context

The first comprehensive review of the (un-pushed) reference host surfaced a set of
security, robustness, and performance issues whose fixes involved non-obvious design
decisions. Per the repo convention (record non-obvious decisions as ADRs), they are
captured here together rather than as one ADR each, since they share a theme:
**converting properties that were maintained by convention into ones enforced by
structure**, against the standing threat model of untrusted, possibly malicious uploads
([ADR-0003](0003-untrusted-upload-trust-model.md)).

> **Note (ADR-0024).** Decision 1 below (SEC-C1) hardened the core-module `restact` byte ABI, and
> decision 8 (PERF-C2) records a `VerbForm` with a `Module` variant for that path. That core-module
> execution path has since been **retired** ([ADR-0024](0024-js-scripting-embed-interpret.md)) — every
> verb is now a wasip2 component (the JavaScript tier is *interpreted* by a shared component runner).
> Those two items are therefore historical for the byte-ABI specifics; the remaining decisions are
> unaffected.

## Decisions

1. **Clamp guest-supplied ABI lengths before host allocation (SEC-C1).** The core
   `restact` byte-ABI host functions read `(ptr, len)` from the guest. `len` is
   untrusted, and the wasm `ResourceLimiter` governs only guest linear memory, not
   host-side buffers — so a guest-chosen `len` (e.g. `i32::MAX`) drove an unbounded host
   allocation / OOM. `read_guest_bytes` now clamps every read to
   `min(len, guest_memory_size, MAX_ABI_BYTES = 64 MiB)`. (`clamp_abi_len` is a pure,
   unit-tested fn.) *(This guarded the core-module byte ABI, which ADR-0024 has since
   retired; components have no such guest-supplied host-buffer length.)*

2. **Policy parsing fails closed (SEC-H3).** `Visibility::from_str` mapped any
   unrecognized token to `Public` (fail-open). A typo in a `PUT …/policy` body
   (`"Owner"`, `"private"`) could silently make a verb world-executable/writable. Now
   `Visibility::try_parse` returns `None` for unknown tokens (the management path → 400),
   and the lenient `from_str` (persisted records) defaults unknown → `Owner` (the more
   restrictive value), never `Public`.

3. **Fuel quota is enforced under process isolation (SEC-H2).** The worker reports the
   fuel its whole composition tree consumed (`WireResponse.consumed_fuel`) and the parent
   debits the tenant. Previously the isolation backend debited 0 fuel — the
   denial-of-wallet cap held only in-process. The parent owns the quota ledger; the
   worker's own quota state is ephemeral and is not consulted. (`WasmtimeExecutor::invoke`
   was split into `invoke` (debits) and `invoke_metered` (returns consumed fuel, no
   debit) so the worker can report without touching its own ledger.)

4. **Hard parent-side worker timeout (PERF-C1).** The in-worker epoch thread bounds
   runaway *wasm*, but a worker wedged *outside* wasm (slow store, stalled pipe) could
   pin a Tokio blocking thread forever. `run_in_worker` now drains the worker's stdout on
   a dedicated thread and kills the child past `RESTACT_WORKER_TIMEOUT_MS` (default 30 s).

5. **Poison-free locks (SEC-H1).** A panic while holding a `std` `Mutex`/`RwLock` poisons
   it, after which every `.lock().unwrap()` panics too — turning one transient panic into
   a permanent, host-wide DoS. `host/src/sync.rs` provides `lock_safe`/`read_safe`/
   `write_safe` that recover the guard (`into_inner`) on poison; all lock sites use them.
   Our critical sections never leave shared state logically corrupt on panic.

6. **Bounded idempotency & operations caches; route-scoped idempotency key (SEC-M1).**
   Both maps are now `BoundedMap` (FIFO eviction at a fixed cap) so distinct
   attacker-chosen keys / async POSTs can't grow host memory without limit. The
   idempotency key is scoped to `principal\0route\0key` (was `principal\0key`), so a key
   reused on a *different* route re-executes rather than replaying an unrelated verb's
   result. (Body is intentionally NOT part of the key — same key on the same route
   replays per the idempotency contract.)

7. **`repo_doc` serves a documentation allowlist only (SEC-H4).** The in-repo doc server
   (a convenience for the static site) is the axum fallback. It now serves only an
   allowlist of doc/markup/example-source extensions; lockfiles and build scripts
   (`.lock`, `.sh`, `.py`) and anything else return 404 even inside a safelisted dir.

8. **Lazy verb compilation (PERF-C2).** The registry records a `VerbForm`
   (then `Component | Module`; `Module` retired with the core-module path in ADR-0024, so a verb is
   now always a component) rather than a compiled artifact; the runnable artifact is
   compiled on first invocation and cached by content hash. `imports` is persisted on the
   `DeploymentRecord` so a verb can be indexed without compiling (backward compatible: an
   older record without `imports` is recovered by a one-time compile). This makes host
   startup and an isolation worker O(records) / O(verbs-invoked) instead of
   O(compile all deployed verbs). See [ADR-0019](0019-process-isolation-backend.md).

9. **Removed the global FsStore `state_lock`; atomic shared-fuel debit (PERF-H3 / A-H4).**
   The store-level lock that serialized *all* attribute I/O was redundant (each write is
   atomic temp+rename, each object is its own file, and the read-modify-write cycle is
   serialized by the executor's per-storage-key lock) — removed, so different objects'
   attribute I/O proceeds concurrently. The shared composition fuel pool is debited with
   an atomic `fetch_update` (was a non-atomic load+store) so concurrent debits within a
   tree can't overspend the budget.

## Operational consequences

- New env vars: `RESTACT_WORKER_TIMEOUT_MS` (worker kill deadline, default 30 000),
  `RESTACT_BIND` (bind address, default `127.0.0.1:8080`), `RESTACT_REQUEST_TIMEOUT_MS`
  (outer HTTP request timeout, default 60 000; 0 disables), `RESTACT_MAX_INFLIGHT` (global
  in-flight request cap, default 256; 0 disables).
- The default configuration remains **open / anonymous-only** (no `RESTACT_JWT_SECRET`) —
  this is documented as a loud warning in the README (SEC-L4). It is intended for the
  localhost spike, not exposure.
- Lints now enforce `unsafe_code = forbid` and clippy `unwrap_used`/`expect_used`/`panic`
  = deny on production code (tests excepted via `clippy.toml`), so the panic-/unsafe-free
  property is checked, not just maintained.

## Verification

Rust unit tests cover the auth core (`policy.rs`, `auth.rs` incl. the SEC-M3 clock edge),
the ABI clamp, `BoundedMap` eviction, registry resolution, and content addressing. The
black-box suites gained regression checks for SEC-H3 (fail-closed policy), SEC-M1
(different-route re-execution), SEC-H2 (fuel quota across the worker boundary), and the
PERF-C2 backward-compat path. All suites stay green on **both** executor backends.

## Still deferred

CI/CD + security scanning (cargo-deny, cargo-fuzz, secret scanning), AOT `.cwasm` cache,
structured logging/metrics + `/readyz`, containerization, the per-key-lock granularity
(PERF-H2), and routing quota through a structural choke point (A-C1). Tracked in the
review output (`.full-review/`) and `DEFERRED.md`.

## Amendment (2026-09-22) — the structured-logging deferral is closed

The "Still deferred" list above names *"structured logging/metrics + `/readyz`"*. `/readyz`
shipped. Structured logging, metrics and traces are decided by
[ADR-0100](0100-observability-tracing-otlp.md): `tracing` as the unconditional instrumentation
API, OpenTelemetry export behind an `otel` Cargo feature that is off by default, and — in the same
program and landing first — the two hardening items this review's successor found on the
diagnostic channel itself: `host.log` escaping with the per-tenant limiter the WIT already
promises, and the access log escaped before its scope is widened. Read that ADR's binding
principle before treating any telemetry record as evidence: telemetry is never the system of
record.
