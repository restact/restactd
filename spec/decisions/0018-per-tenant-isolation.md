# ADR-0018 — Per-tenant isolation strategy

- Status: accepted
- Date: 2026-05-29

## Context

The reference host runs all verbs in a single in-process Wasmtime engine, sharing one address
space. The Internet-Draft's Security Considerations treat the runtime as part of the trusted
computing base and **SHOULD** add OS-process or microVM isolation between tenants as defense in
depth, because (a) a bug in the WebAssembly compiler/runtime can yield host memory access and (b)
in-process isolation does not fully mitigate Spectre and other microarchitectural side channels.
Milestone E-4 must decide how far the reference host goes and record the strategy.

Options: (1) **in-process hardening** — Wasmtime sandbox + the pooling allocator (bounded,
pre-reserved pools with guard regions) + bounded guest stack + deny-by-default capabilities;
(2) **OS-process-per-tenant** — run a tenant's verbs in a separate process (separate address
space); (3) **microVM** (e.g. Hyperlight-Wasm) — strongest, heaviest.

## Decision

**Phase 4 reference host: in-process Wasmtime sandbox + defense in depth.** Concretely:

- the **pooling allocator** with bounded instance/memory/table pools and guard regions (DoS
  resistance, deterministic memory, bounded blast radius), with an automatic fallback to the
  on-demand allocator if the pool cannot initialize;
- a **bounded guest stack** (`max_wasm_stack`) to cap recursion;
- the existing per-invocation limits (wall-clock/CPU/memory), per-tenant quotas (C-3), a **fresh
  `Store` per invocation**, capability attenuation (E-3), and a **deny-by-default empty `WasiCtx`**
  — which, by granting no clocks, already withholds the high-precision timers that aid Spectre
  (the draft's "reduce timer precision" SHOULD).

**Strong cross-tenant isolation (separate address space) is the production posture, implemented as
an alternate `Executor` backend** (the seam in `host/src/executors.rs`): OS-process-per-tenant
first, microVM (Hyperlight-Wasm) as a further option. It is **deferred beyond Phase 4.**

## Rationale

- The pooling allocator is the allocator recommended for production multi-tenant Wasmtime hosts;
  it bounds memory and isolates instance slots with guard pages, addressing resource exhaustion
  and bounding in-process blast radius without an IPC protocol.
- Strong isolation is deferred (not skipped) because it is genuinely a larger, deployment-coupled
  effort: it needs an IPC/worker protocol, and composition with a single shared budget is an
  in-process concept (a worker that composes must still reach the registry and the shared budget),
  so it requires a cross-process design — exactly the kind of *where-verbs-run* choice the
  `Executor` seam (concepts §10) exists to accommodate. Adopting that seam is Milestone G.
- Memory protection keys (MPK) further harden in-process isolation but are x86-Linux only; they are
  unavailable on the aarch64/macOS dev host, so they are recommended-where-available rather than
  enabled here.

## Consequences

- `WasmtimeExecutor::new` configures the pooling allocator (generous, tunable limits) + bounded
  stack, with an on-demand fallback. Verified by the full black-box suite (instantiation,
  composition, limits all green under pooling).
- **This is not a Spectre mitigation:** in-process isolation does not fully defend against
  microarchitectural side channels. High-sensitivity deployments MUST use the process/microVM
  Executor backend; the host documents this honestly.
- The **OS-process backend is now implemented** ([ADR-0019](0019-process-isolation-backend.md)) on
  the `Executor` seam (Milestone G), giving a separate address space per request. The microVM
  backend (Hyperlight-Wasm) remains a further option for the strongest posture.
