# ADR-0002 — Rust + Wasmtime for the reference implementation

- Status: accepted
- Date: 2026-05-28

## Context

The reference host must execute untrusted WebAssembly with strict, auditable resource controls
(wall-clock, CPU, memory) and a capability-scoped host interface. Candidate host stacks:
Rust + Wasmtime, Go + wasmtime-go, TypeScript/Node, Python + wasmtime-py.

## Decision

Implement the reference host in **Rust** on **Wasmtime** (axum/hyper for HTTP). Tier-1 guest
language is **Rust** via `cargo-component`.

## Rationale

- Wasmtime is the reference implementation of WASI 0.2 and the Component Model, the most
  security-audited runtime, and has the best instantiation performance (pooling allocator +
  copy-on-write + `InstancePre`).
- The Rust embedding API is first-class and receives every feature first:
  `ResourceLimiter`/`StoreLimitsBuilder` (memory), epoch interruption and fuel (time/CPU),
  `WasiCtxBuilder` (deny-by-default capabilities), the pooling allocator, and component
  `bindgen!`.
- Use **Cranelift, not Winch**: Winch is incompatible with fuel/epoch metering and has had a
  higher escape-CVE density. AOT precompilation at upload removes the need for Winch's fast
  compilation on the hot path.

## Consequences

- Steeper contribution curve for non-Rust developers; mitigated by clear guest SDK docs, by a
  server-side **JavaScript** tier the host *interprets* through a shared embedded-QuickJS runner
  component ([ADR-0024](0024-js-scripting-embed-interpret.md)), and by eventual tier-2 guest
  languages (TinyGo, C/C++).
- The runtime (compiler + host) is part of the trusted computing base; we commit to a fast
  patch cadence and keep pooling-allocator settings at their secure defaults.
- The HTTP/protocol layer is kept independent of the execution backend via the `Executor` seam
  (see concepts §9), so cloud executors can be added without touching protocol code.
