# Phase 1 Spike — Findings

The security-aware tracer-bullet spike (ADR-0004) is complete. It exists to de-risk the
Internet-Draft by proving the hard parts against hostile input *before* they are written as
normative requirements. This document records what was built, what was verified, the observed
behavior that should seed the spec's defaults, and the deliberate simplifications to revisit in
Phase 4.

## What was built

- **Host** (`host/`, Rust + axum + Wasmtime 45): management plane (`POST /v1/modules`) and
  invocation plane (`POST /v1/<resource>:<verb>`) over the [`Executor`](../host/src/executors.rs)
  seam's in-process [`WasmtimeExecutor`](../host/src/wasm_exec.rs).
- **Guests** (`examples/`): `demo` (a multi-mode verb) and `netizen` (a socket-using verb that
  exists to be rejected).
- **Smoke test** (`scripts/spike-smoke.sh`): 19 black-box assertions; the seed for the Phase 5
  conformance suite.

## Verified exit criteria (`./scripts/spike-smoke.sh` → 19/19)

| Property | Mechanism | Observed |
|---|---|---|
| Pure compute / payload round-trip | guest `invoke` | `count` → `4`, `echo` round-trips |
| Capability deny-by-default | empty `WasiCtx` | guest can `log`; no fs/net |
| Memory bomb contained | `ResourceLimiter` | `grow 100` (>32 MiB cap) → `507 memory-limit` |
| Infinite loop contained | fuel metering | `loop` → `429 cpu-budget` in ~13 ms |
| Wall-clock backstop | epoch interruption | high-fuel/short-wall `loop` → `408 timeout` at ~500 ms |
| URL grammar | `:verb` parse | missing `:` → `400`; unknown verb → `404` |
| Untrusted upload | compile + content-address | upload → `201` + sha256; uploaded verb runs |
| Import allow-list | component-type introspection | `wasi:sockets` import → `403 disallowed-import` |
| Composition (happy) | host-mediated `compose.invoke` | 1- and 2-level chains return correctly |
| Declared call graph | per-verb `allowed_calls` | undeclared edge → `not-declared` |
| Cycle detection | shared call stack | self-call → `composition: cycle detected` |
| Shared budget down the tree | shared fuel pool | sub-verb `loop` → `cpu-budget` |

All error responses are RFC 9457 `application/problem+json` with `restact_code` / `restact_verb`
members.

## Observed behavior → recommended spec defaults

These spike defaults are reasonable starting points for the Internet-Draft's RECOMMENDED values
(servers MAY tune them):

| Knob | Spike value | Notes |
|---|---|---|
| Default fuel (CPU budget) | 200,000,000 | a tight busy-loop burns this in ~13 ms |
| Default memory cap | 32 MiB | per-invocation linear-memory ceiling |
| Default wall-clock | 2,000 ms | epoch backstop; fires when a guest stalls without burning fuel |
| Epoch tick | 10 ms | wall-clock granularity |
| Max composition depth | 8 | host-enforced |
| Max fan-out per invocation | 16 | host-enforced |
| Module upload size cap | 10 MiB | rejected before the parser |

Two limits are intentionally independent: **fuel** (deterministic CPU accounting) trips first
for compute-bound guests, while **epoch** (wall-clock) is the backstop for guests stalled in a
host call or otherwise not burning fuel. Both are always active.

## Deliberate simplifications (Phase 4 hardening)

The spike's security spine is real; these are the explicitly-deferred refinements:

1. **Instantiation cost** — the linker is rebuilt per invocation. Phase 4: cache `InstancePre`
   per component + use the pooling allocator + COW, and AOT-serialize `.cwasm` to a
   content-addressed store (verifying SHA-256 before the `unsafe` `deserialize`).
2. **Capability attenuation** — every verb currently gets the same minimal capability set
   (`log` + gated `compose`). Phase 4: per-invocation intersection of caller authority ∩
   callee declared imports, plus the three-party authority model for the social case.
3. **Composition error fidelity** — a sub-verb failure surfaces to the *caller* as a structured
   error (so a cycle/budget failure deep in the tree reports as `422` at the top, with an
   accurate `restact_code`). Phase 4: trappable-error bindgen so the tree aborts with the
   precise HTTP status (`408`/`429`/`508`).
4. **Budget accounting** — the shared pool bounds the *sum of sub-call* fuel and rejects new
   sub-calls once drained; a verb's own compute is bounded by its store fuel. Phase 4: tighten
   to a single continuously-debited budget across the whole tree.
5. **Routing** — exact-route matching only. (`GET` for pure functions is now normative in the
   Internet-Draft; the remaining Phase 4 item is bound-verb pattern matching, e.g. `docs/{id}:verb`.)
6. **Isolation** — single in-process sandbox. Phase 4 hardened it in-process (pooling allocator +
   bounded stack + fresh store + empty WASI; ADR-0018) AND added an OS-process backend that runs
   each request in a worker subprocess (separate address space; `RESTACT_ISOLATION=process`,
   ADR-0019). microVM (Hyperlight) remains a further `Executor` backend.
7. **Persistence / quotas / signing** — none yet. Phase 4: content-addressed `.cwasm` store,
   per-tenant quotas + denial-of-wallet circuit breakers, Sigstore provenance.

## Run it

```sh
./scripts/spike-smoke.sh        # builds host + guests, starts host, asserts 19 checks
```
