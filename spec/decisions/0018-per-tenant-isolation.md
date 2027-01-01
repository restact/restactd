---
status: accepted
summary: >-
  The default posture is an in-process Wasmtime sandbox hardened by the pooling allocator, a
  bounded stack, per-invocation limits and a fresh Store per call. Strong address-space isolation
  is the opt-in process backend of ADR-0019. Verbs see only 1 ms-coarse wall and monotonic clocks.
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

**Timer precision (closed, restact#306).** The draft SHOULD reduce timer precision, and the host
does: every verb `WasiCtx` is built by one helper (`wasm_exec/clocks.rs`, used at the `invoke_core`
site, so both executor backends get it) that installs wall and monotonic clocks floored to **1 ms**
with no jitter, and whose `resolution()` reports 1 ms. A verb cannot read a nanosecond
timer, which removes the cheap Spectre-style timing source. Granularity is a fixed constant, not an
env knob. Trusted native verbs keep the default clocks (the deploy-time validation probe uses the coarse ones);
`wasi:clocks/` stays on the import allow-list.

The chain is verified per tier. JS: `Date.now` reads `gettimeofday` and `performance.now` reads
`clock_gettime(CLOCK_MONOTONIC)`, both of which wasi-libc maps to the WASI clocks (the rquickjs-sys
time shim applies only to `wasm32-unknown-unknown`, not this target), so they inherit the coarse
clocks. Python: monty reads the clock through chrono's `Utc::now`, which is std's `SystemTime` and
so `wasi:clocks/wall-clock`; `time.monotonic` and `time.perf_counter` read the same 1 ms wall clock,
and `time.process_time` is always zero (ADR-0025). Accepted residual: with
no jitter, a verb that spins to a tick edge and counts iterations can still recover sub-millisecond
timing; the 1 ms floor raises the cost of that attack, it does not remove it. Randomness is still
not withheld.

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
- The pool holds one memory and two tables, what an ordinary verb has, for every frame of
  `RESTACT_MAX_WASM_INFLIGHT` calls (at least 256, at most 1024) composed to `MAX_DEPTH`, since a caller keeps its
  instance while its callee runs. What one store may create (1000 core instances, 256 memories, 256 tables) and the
  operator's memory ceiling are held by the store's own limiter, so they are the same on the pool, on the fallback and
  in a worker (restactd#2856).
- A verb may have more memories and tables than that, and a lifecycle hook's frames run while the writer's wait, so each
  frame's memories and tables are counted against the account it is billed to. An account holds at most a quarter of the
  pool, and anonymous callers on a host with authentication share half: the shares of
  [ADR-0144](0144-per-principal-inflight-cap.md), counted in slots. A larger per-principal or anonymous cap raises the
  share to that many calls at full depth. A frame past the share is refused `429` `quota`, and a frame that finds the
  pool empty `503` `unavailable`, both with `Retry-After: 1` and neither recorded as the verb's failure. Several
  accounts together can still empty the pool. The fallback and a worker have no pool and count nothing (restactd#2891).
- An isolation worker ([ADR-0019](0019-process-isolation-backend.md)) uses the on-demand allocator. It runs one call
  tree and exits, so there are no neighbours for a pool to bound, and a pool of any size costs it milliseconds.
- **The in-process default is not a Spectre mitigation:** in-process isolation does not fully
  defend against microarchitectural side channels, and the 1 ms clock floor above only raises the cost
  of a timing attack. High-sensitivity deployments MUST use the process or microVM Executor backend; the
  host documents this honestly.
