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
- **Cost:** a process spawn + engine init + load/compile of the store's verbs per request. Fine for
  a reference; production pools/reuses workers (and a per-tenant, long-lived worker would also let
  fuel-quota be attributed across the boundary).
- **Quota** stays parent-side and is **count-based** under isolation; fuel attribution (the worker
  reporting consumed fuel) is a refinement.
- This is genuine address-space isolation but still shares a kernel; the strongest posture
  (microVM, e.g. Hyperlight-Wasm) remains a further `Executor` backend.
- Verified by `scripts/isolation-test.sh` (9/9): invocation, composition (whole tree in the worker),
  memory/fuel limits, and error-code fidelity all cross the process boundary. The default in-process
  path is unchanged (smoke 64/64).
