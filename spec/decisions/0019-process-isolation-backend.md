---
status: accepted
summary: >-
  ProcessExecutor runs each invocation, its whole composition tree, in a fresh worker subprocess
  that shares the durable store (a data dir or PostgreSQL). Quota and fuel are debited parent-side,
  and the worker has a hard wall-clock deadline.
---
# ADR-0019 — Process-isolation Executor backend

Amended by [ADR-0016](0016-persistence-content-addressed-store.md) (2026-11-21 amendment): a store fault during the worker's restore crosses back as a host-typed field and the parent serves its own answer, not as `InvokeError::Remote`.

Amended by [ADR-0185](0185-commit-grant-before-a-worker-batch.md) (2026-11-24 amendment): the worker's kill deadline moves later, within a cap, when the parent grants the worker's `commit` request before an atomic batch write.

## Context

[ADR-0018](0018-per-tenant-isolation.md) hardened the in-process runtime and left strong
cross-tenant isolation (a separate address space — the only real defense against a Wasmtime sandbox
escape, and what bounds a Spectre side channel) to an alternate `Executor` backend. The hard part:
composition and the single shared budget are in-process concepts — a worker that calls
`compose.invoke` still needs the registry and the shared per-request budget — so a naive
process-per-verb design needs a bidirectional IPC protocol.

## Decision

Add a **`ProcessExecutor`** (`host/src/process_exec.rs`) that runs **each invocation — the entire
composition tree — in a fresh worker subprocess** that **shares the durable store**:

- The parent keeps the state/management plane in-process (deploy, the registry, quotas) and
  implements `Executor::invoke` by spawning a worker.
- The worker is the **same binary** re-executed with `RESTACT_WORKER=1`; it opens the **same
  store** the parent uses — the `FsStore` (`RESTACT_DATA_DIR`) or the PostgreSQL database
  (`RESTACT_DATABASE_URL`, [ADR-0050](0050-postgres-active-active-backend.md)) — loads the verbs,
  and runs the root invocation with the ordinary in-process executor, so composition, the shared
  budget, resource limits, capability attenuation, and the execute policy are all enforced
  locally in the worker, unchanged. Cross-process write locks are
  [ADR-0072](0072-cross-process-write-coordination.md).
- IPC: the parent sends the request plus the full principal on stdin; the worker replies with the
  output or a pre-mapped `{status, code, detail}` on stdout. Errors cross back as
  `InvokeError::Remote`, which the HTTP layer emits verbatim. Worker stdout carries only the
  response; diagnostics go to stderr.
- Enabled by `RESTACT_ISOLATION=process` (requires `RESTACT_DATA_DIR` or `RESTACT_DATABASE_URL`);
  otherwise the host stays in-process. The worker runs Wasmtime on a **plain OS thread**, not the
  `#[tokio::main]` thread, because `wasmtime-wasi`'s sync shims `block_on` internally (a guest
  panic writing to WASI stderr would otherwise abort).

## Rationale

- **Sharing the store, not shipping a closure**, is what makes composition tractable: the store is
  already the verb source of truth, so the worker reuses the entire in-process execution path
  (composition/budget/limits/attenuation/policy) with zero new logic — no verb-transfer IPC, no
  cross-process budget protocol.
- Per-request worker isolation gives a separate address space per request: a verb cannot reach the
  host or another request's worker. This is the posture ADR-0018 reserved.

## Consequences

- Requires a durable store (the worker reaches verbs through it) — reasonable, since isolation is
  a production posture and production uses durable storage.
- **Cost:** a process spawn + engine init per request; there is no worker pool. Verb compilation
  is lazy ([ADR-0022](0022-review-hardening-decisions.md)): the worker indexes deployment records
  without compiling and compiles only the verb(s) the request invokes, so cost is O(verbs
  touched), not O(all deployed).
- **Quota** is enforced parent-side for both the call count **and fuel**: the worker reports the
  fuel its whole tree consumed (`WireResponse.consumed_fuel`) and the parent debits the tenant,
  so the denial-of-wallet cap holds under isolation.
- The worker has a **hard parent-side wall-clock deadline** (`RESTACT_WORKER_TIMEOUT_MS`, default
  30 s): a worker wedged *outside* wasm (a slow store, a stalled pipe) is killed so it can't pin a
  blocking thread indefinitely.
- This is genuine address-space isolation but still shares a kernel; the strongest posture
  (microVM, e.g. Hyperlight-Wasm) remains a further `Executor` backend.
