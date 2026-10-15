---
status: accepted
summary: >-
  The reference host is written in Rust on Wasmtime (axum/hyper for HTTP), using Cranelift rather
  than Winch so fuel and epoch metering work. The HTTP layer stays independent of the execution
  backend behind the Executor seam.
---
# ADR-0002 — Rust + Wasmtime for the reference implementation

## Context

The reference host must execute untrusted WebAssembly with strict, auditable resource controls
(wall-clock, CPU, memory) and a capability-scoped host interface. Candidate host stacks:
Rust + Wasmtime, Go + wasmtime-go, TypeScript/Node, Python + wasmtime-py.

## Decision

Implement the reference host in **Rust** on **Wasmtime** (axum/hyper for HTTP). The tier-1 guest
language is **Rust** (`cargo-component`, or the `restact-sdk` crate per
[ADR-0036](0036-rust-guest-sdk.md)).

## Rationale

- Wasmtime is the reference implementation of WASI 0.2 and the Component Model, the most
  security-audited runtime, and has the best instantiation performance (pooling allocator +
  copy-on-write + `InstancePre`).
- The Rust embedding API is first-class and receives every feature first:
  `ResourceLimiter`/`StoreLimitsBuilder` (memory), epoch interruption and fuel (time/CPU),
  `WasiCtxBuilder` (deny-by-default capabilities), the pooling allocator, and component
  `bindgen!`.
- Use **Cranelift, not Winch**: Winch is incompatible with fuel/epoch metering and has had a
  higher escape-CVE density. Compilation cost is
  paid once per content hash and cached ([ADR-0022](0022-review-hardening-decisions.md)), so
  Winch's fast compilation buys little.

## Consequences

- Steeper contribution curve for non-Rust developers; mitigated by the guest SDK, by server-side
  **JavaScript** and **Python** tiers the host *interprets* through shared embedded runner
  components ([ADR-0024](0024-js-scripting-embed-interpret.md),
  [ADR-0025](0025-python-scripting-tier-monty.md)), and by future tier-2 guest languages
  (TinyGo, C/C++; tracked as restact#225).
- The runtime (compiler + host) is part of the trusted computing base; we commit to a fast
  patch cadence and keep pooling-allocator settings at their secure defaults.
- The HTTP/protocol layer is kept independent of the execution backend via the `Executor` seam
  (see concepts §10), so cloud executors can be added without touching protocol code.
