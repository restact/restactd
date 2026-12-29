---
slug: wasm-runner
name: 'wasm-runner: Pulley artifacts and the host contract'
sources:
  - path: examples/wasm-runner/src/lib.rs
  - path: examples/wasm-runner/src/frame.rs
  - path: examples/wasm-runner/src/compile.rs
  - path: examples/wasm-runner/src/run.rs
  - path: examples/wasm-runner/src/artifact.rs
  - path: examples/wasm-runner/src/config.rs
  - path: examples/wasm-runner/src/policy.rs
  - path: host/src/wasm_exec/component_count.rs
  - path: examples/wasm-runner/src/limits.rs
  - path: examples/wasm-runner/src/forward.rs
  - path: examples/wasm-runner/src/fuel.rs
  - path: examples/wasm-runner/wit-runner/fuel.wit
  - path: examples/wasm-runner/harness/src/tree.rs
  - path: examples/wasm-runner/src/codes.rs
  - path: examples/wasm-runner/src/platform.rs
  - path: examples/wasm-runner/wasm-runner.json
  - path: spec/decisions/0162-wasm-runner-pulley-artifacts.md
---

# wasm-runner: Pulley artifacts and the host contract

The crate in `examples/wasm-runner/` builds two `wasm32-wasip2` components. It sits outside the Cargo workspace and has its own lockfile. These components let a host that cannot run Wasmtime natively, such as a JavaScript runtime, run an uploaded Wasm verb as data. restactd runs Wasm verbs natively and never loads these components. See [the reference page](../../reference/wasm-runner.md) for the host contract and ADR-0162 for the design decisions.

## Two builds, one frame

| Build | Features | Mode | Entry |
|---|---|---|---|
| compiler | `compiler` (default): Cranelift and Pulley | VALIDATE `0x02` | `compile::validate` |
| runtime | none: runtime and Pulley | RUN `0x01`, RUN HTTP `0x03` | `run::run` |

`lib.rs` parses the ADR-0024 outer frame (`frame.rs`) and dispatches on the mode. Each build compiles only its own arm, so the compiler has no deserialize and no forwarding, and the runtime build has no Cranelift. The mode of the other build answers `internal`. The two builds target different worlds: the compiler the minimal `plugin` world, the runtime build `restactd:wasm-runner/runner`, which is the runner's import contract with the host: the imports of `plugin-object-compose-event-llm-http-handler` minus `compose`, plus the runner-private `fuel` interface (`wit-runner/fuel.wit`). That is not the verb's world: the verb world, `plugin-object-compose-event-llm-http-handler`, is the one a verb is checked and run against, so a verb that imports `compose` links.

## VALIDATE

`compile.rs` runs the checks in a fixed order: size cap, restactd's compiled-unit count and instance cap, a walk of the component's top-level sections, restactd's import allowlist (`policy.rs`) before any compile, the compile, the pool-limit parity check, a link against the stub host over the HTTP handler world, then serialize and hash. The count is restactd's own source file, `host/src/wasm_exec/component_count.rs`, included by path, so the runner and restactd cannot count differently; the runner applies restactd's default limit. The envelope (version 2: sha256, import names, the functions those imports declare, artifact) is built in `frame.rs`; `compile.rs` reads the function list from Wasmtime's component type, after the link, and refuses when it and the walk name the imports differently. The refusal codes and their wording follow restactd's, and a shared vector of import names keeps the runner and restactd's allowlist from drifting.

## RUN

`run.rs` parses the run header, loads the artifact through `artifact.rs`, refuses, in a `0x01` RUN, an artifact that imports `request` or `response`, applies the store limits from `limits.rs`, instantiates against the forwarding linker (`forward.rs` sends `host`, `object`, `event`, `llm` and `identity` to the runner's own imports, and in mode `0x03` also `request` and `response`; the linker adds them one interface at a time) plus the inert WASI in `wasi/`, and calls `invoke`. The verb's `compose` is bound by hand in `fuel.rs`, both `invoke` and `invoke-limited`: it zeroes the store, lends its whole fuel to the host through `fuel.compose` or `fuel.compose-limited`, and resumes with the fuel the host gives back, clamped to what it lent. Once the store exists, in either mode, `run.rs` classifies the outcome with `codes.rs` and then ends every path with one `fuel.settle` of what the store has left. Fuel exhaustion is `cpu-budget`, a refused growth `memory-limit`, any other trap `trap`. A verb that returns one of the runner's own codes without a forwarded import having handed it that pair gets `invalid-input`.

## The fuel ledger

The runner meters only its own frame. The tree's count, the pool and what each frame holds, lives in the host, because every RUN is a fresh instance and a parent and child never share one. `fuel.rs` and `wit-runner/fuel.wit` are the runner's half of that contract: the lend and settle calls and the clamps on the way back. The runner passes a limited call's limits on unread; the host applies them, with a pool and a deadline for the call, and owns the `call-limit` code. The host's half, the algorithm and its invariant, is in the reference page, and `harness/src/tree.rs` is an executable copy of it that the harness tests run the runner against. A host can run in per-frame mode, answering `fuel.compose` with a fresh budget and ignoring `settle`. It then refuses a limited call's `fuel` with `unsupported-feature` and advertises no `maxComputeUnits` (H19).

## The unsafe boundary

The crate denies `unsafe_code` and allows it in two places. `artifact.rs` holds the one `Component::deserialize`, which runs only after the sha256 of the runner's own copy of the artifact equals the header's expected hash. `platform.rs` holds the custom-platform C API that Wasmtime needs on `wasm32-wasip2`. The hash runs on every RUN, with no cache and no skip flag. `make check-unsafe` counts both allows and the deserialize call.

## One engine config

`config.rs` builds the engine for both builds: `pulley32`, fuel, no signal-based traps, no memory reservation or guard, no copy-on-write images, no parallel compilation. The custom platform's memory protection is a no-op, so this config is what keeps out-of-bounds accesses as traps. `wasm-runner.json` records the config, and unit tests fail when the code and the file disagree.

## Where the host's responsibility starts

The runner enforces fuel and the header's memory cap and mints four error codes. Each build declares a maximum linear memory (1024 MiB for the compiler, 2112 MiB for the runner), which is the memory bound a host that cannot cap an instance from outside gets. The runner does not preempt itself or choose grants. A host does those through the contract in the reference page: a fresh instance per call, a CPU deadline (and a component size cap for time), the host's own mapping of a trapped VALIDATE, the recorded artifact hash in the header, and grants and per-function feature tokens taken from the VALIDATE import list and function list (H8, H15).
