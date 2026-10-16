---
status: accepted
summary: >-
  The default posture is an in-process Wasmtime sandbox hardened by the pooling allocator, a
  bounded stack, per-invocation limits and a fresh Store per call. Strong address-space isolation
  is the opt-in process backend of ADR-0019. Verbs currently see real host clocks.
---
# ADR-0018 — Isolation strategy: in-process hardening, process isolation opt-in

## Context

The reference host runs verbs in a single in-process Wasmtime engine, sharing one address space.
The Internet-Draft's Security Considerations treat the runtime as part of the trusted computing
base and **SHOULD** add OS-process or microVM isolation between tenants as defense in depth,
because (a) a bug in the WebAssembly compiler/runtime can yield host memory access and (b)
in-process isolation does not fully mitigate Spectre and other microarchitectural side channels.

Options: (1) **in-process hardening** — Wasmtime sandbox + the pooling allocator (bounded,
pre-reserved pools with guard regions) + bounded guest stack + deny-by-default capabilities;
(2) **OS-process isolation** — run verbs in a separate process (separate address space);
(3) **microVM** (e.g. Hyperlight-Wasm) — strongest, heaviest.

## Decision

**The default is an in-process Wasmtime sandbox with defense in depth:**

- the **pooling allocator** with bounded instance/memory/table pools and guard regions (DoS
  resistance, deterministic memory, bounded blast radius), with an automatic fallback to the
  on-demand allocator if the pool cannot initialize;
- a **bounded guest stack** (`max_wasm_stack`) to cap recursion;
- the per-invocation limits (wall-clock/CPU/memory), per-tenant quotas, a **fresh `Store` per
  invocation**, capability attenuation, and a **deny-by-default `WasiCtx`** (no preopened
  directories, no sockets, no inherited environment or stdio).

**Strong cross-tenant isolation (separate address space) is an alternate `Executor` backend**
(the seam in `host/src/executors.rs`): the OS-process backend of
[ADR-0019](0019-process-isolation-backend.md) is opt-in per deployment; a microVM backend
(Hyperlight-Wasm) remains a further option.

**Known gap — timer precision.** The draft SHOULD reduce timer precision. The host does **not**
do so: `WasiCtxBuilder::new()` keeps wasmtime's default wall and monotonic clocks, `wasi:clocks/`
is on the import allow-list, and `wasmtime_wasi::p2::add_to_linker_sync` links all of WASI p2. A
verb can therefore read host time at the host clock's resolution, which aids a Spectre-style
side channel. The empty `WasiCtx` withholds filesystem, network and environment authority, not
clocks or randomness. Closing the gap means coarsening or jittering the clocks through custom
`HostMonotonicClock`/`HostWallClock` implementations, or withholding the interfaces.

## Rationale

- The pooling allocator is the allocator recommended for production multi-tenant Wasmtime hosts;
  it bounds memory and isolates instance slots with guard pages, addressing resource exhaustion
  and bounding in-process blast radius without an IPC protocol.
- Strong isolation is a separate backend because it is a larger, deployment-coupled effort: it
  needs a worker protocol, and composition with a single shared budget is an in-process concept —
  exactly the kind of *where-verbs-run* choice the `Executor` seam (concepts §10) exists to
  accommodate.
- Memory protection keys (MPK) further harden in-process isolation but are x86-Linux only; they
  are recommended where available.

## Consequences

- `WasmtimeExecutor::new` configures the pooling allocator (generous, tunable limits) + bounded
  stack, with an on-demand fallback (`wasm_exec/lifecycle.rs`).
- **The in-process default is not a Spectre mitigation:** in-process isolation does not fully
  defend against microarchitectural side channels, and the timer gap above leaves a precise clock
  available. High-sensitivity deployments MUST use the process or microVM Executor backend; the
  host documents this honestly.
