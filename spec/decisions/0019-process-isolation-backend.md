# ADR-0019 — Process-isolation Executor backend

- Status: accepted
- Date: 2026-05-29

## Context

[ADR-0018](0018-per-tenant-isolation.md) hardened the in-process runtime but deferred strong
cross-tenant isolation (a separate address space — the only real defense against a Wasmtime sandbox
escape, and what bounds a Spectre side channel) to an alternate `Executor` backend. The hard part it
named: composition and the single shared budget are in-process concepts — a worker that calls
`compose.invoke` still needs the registry and the shared per-request budget — so a naive
process-per-verb design needs a bidirectional IPC protocol.

## Decision

Add a **`ProcessExecutor`** (`host/src/process_exec.rs`) that runs **each invocation — the entire
composition tree — in a fresh worker subprocess** that **shares the durable store**:

- The parent keeps the state/management plane in-process (deploy, the registry, quotas) and
  implements `Executor::invoke` by spawning a worker.
- The worker is the **same binary** re-executed with `RESTACT_WORKER=1`; it opens the **same
  `FsStore`** (`RESTACT_DATA_DIR`), loads the verbs, and runs the root invocation with the ordinary
  in-process executor — so composition, the shared budget, resource limits, capability attenuation,
  and the execute policy are all enforced locally in the worker, unchanged.
- IPC is tiny: the parent sends `{root, input, principal, required}` on stdin; the worker replies
  with the output or a pre-mapped `{status, code, detail}` on stdout. Errors cross back as
  `InvokeError::Remote`, which the HTTP layer emits verbatim.
- Enabled by `RESTACT_ISOLATION=process` (requires `RESTACT_DATA_DIR`); otherwise the host stays
  in-process. The worker runs Wasmtime on a **plain OS thread**, not the `#[tokio::main]` thread,
  because `wasmtime-wasi`'s sync shims `block_on` internally (a guest panic writing to WASI stderr
  would otherwise abort).

## Rationale

- **Sharing the store, not shipping a closure**, is what makes composition tractable: the store is
  already the verb source of truth, so the worker reuses the entire in-process execution path
  (composition/budget/limits/attenuation/policy) with zero new logic — no verb-transfer IPC, no
  cross-process budget protocol.
- Per-request worker isolation gives a separate address space per request: a verb cannot reach the
  host or another request's worker. This is the posture ADR-0018 reserved.

## Consequences

- Requires a durable data dir (the worker reaches verbs through the store) — reasonable, since
  isolation is a production posture and production uses durable storage.
- **Cost:** a process spawn + engine init per request. Verb compilation is now **lazy** (see
  [ADR-0022](0022-review-hardening-decisions.md) / PERF-C2): the worker indexes deployment records
  without compiling and compiles only the verb(s) the request actually invokes (root + composed),
  so cost is O(verbs touched), not O(all deployed). Production pools/reuses workers.
- **Quota** is enforced parent-side for both the call count **and fuel**. The worker reports the
  fuel its whole tree consumed (`WireResponse.consumed_fuel`) and the parent debits the tenant, so
  the denial-of-wallet cap holds under isolation (SEC-H2; see [ADR-0022](0022-review-hardening-decisions.md)).
  Earlier this was count-only; that was a denial-of-wallet gap and has been closed.
- The worker has a **hard parent-side wall-clock deadline** (`RESTACT_WORKER_TIMEOUT_MS`, default
  30 s): a worker wedged *outside* wasm (a slow store, a stalled pipe) is killed so it can't pin a
  blocking thread indefinitely (PERF-C1).
- This is genuine address-space isolation but still shares a kernel; the strongest posture
  (microVM, e.g. Hyperlight-Wasm) remains a further `Executor` backend.
- Verified by `scripts/isolation-test.sh` (11/11): invocation, composition (whole tree in the
  worker), memory/fuel limits, error-code fidelity, **and per-tenant fuel-quota enforcement** all
  cross the process boundary. The default in-process path is unchanged.
