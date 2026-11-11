---
status: accepted
summary: >-
  The engine pins six wasm proposals off (gc, function-references, exception-handling, wide-arithmetic,
  component-model-async, threads) plus GC support; an upload using one is refused invalid-component
  (400), as is one over RESTACT_MAX_COMPONENT_FUNCTIONS compiled units or 2048 flattened component
  instances. New proposals enter by an ADR plus a config flip.
---
# ADR-0082 — The accepted wasm proposal surface is pinned, not inherited

## Context

The reference host's engine configuration (`host/src/wasm_exec/lifecycle.rs`) set three options —
`wasm_component_model(true)`, `epoch_interruption(true)`, `consume_fuel(true)` — and inherited every
WebAssembly *proposal* toggle from wasmtime's defaults. Wasmtime flips proposals on by default as
they stabilize upstream: 46.0.0 enabled component-model-async (WASI 0.3) by default, and 47.0.0
enabled the garbage-collection and exception-handling proposals by default, and 49.0.0 enabled
wide-arithmetic.

A dependency bump therefore *silently widened* what an untrusted upload may contain: a component whose core module uses GC types or exception handling was
refused at deploy validation on 45 and accepted on 47 — without this repository ever deciding that.
The threat model is **untrusted, possibly malicious uploads** from day one; none of the existing
defenses covers this seam. The import allow-list gates *imports* (`wasi:*`, `rest-act:plugin/*`),
but GC and exceptions are core wasm features, not imports. Fuel, epochs, and the `ResourceLimiter`
bound execution, but the GC machinery is new, separately-collected heap surface (46/47's own
changelogs fix GC heap-corruption, collector-translation, and fiber-stack-tracing bugs, and 46
swapped the default collector wholesale).

There is also a correctness edge: the host's linker and `bindgen!` bindings are fully synchronous.
With component-model-async enabled by default, an async-lifted component passes validation and
fails only later, at instantiation or call time, with a much less accountable error.

## Decision

**Pin the accepted wasm proposal surface explicitly in the engine config.** The host disables the
six proposals it has not decided to support (`wasm_gc`, `wasm_function_references`,
`wasm_exceptions`, `wasm_wide_arithmetic`, `wasm_component_model_async`, `wasm_threads`):

~~~rust
config.wasm_gc(false);
config.wasm_function_references(false); // gc's prerequisite; its own default — both are pinned
config.wasm_exceptions(false);
config.wasm_wide_arithmetic(false);      // on by default since wasmtime 49
config.wasm_component_model_async(false); // the host's linker/bindgen are fully synchronous
config.wasm_threads(false);               // shared memories and atomics; see the amendment below
~~~

An upload using a pinned-off proposal is refused at deploy validation as `invalid-component`
(HTTP 400) — the same refusal as a malformed component, because from this host's standpoint that is
what it is. **New proposals enter by decision, not by dependency bump**: enabling one requires the
config flip, an ADR recording the reasoning (sandbox-surface review, limiter interaction, error
mapping), and tests. A future wasmtime that default-enables something new does not
change this host's accepted surface.

## Consequences

- A hostile or merely modern upload using GC, typed function references, exceptions, wide
  arithmetic, shared memories or atomics, or an async-lifted component gets a clean `invalid-component` deploy refusal, not a novel runtime
  surface. Pinned by the in-crate probe test (`wasm_proposal_surface_is_pinned`, one WAT-built
  probe component per pinned-off core proposal; `wasm_threads_tests.rs` for threads) and a black-box spike-smoke check (an embedded base64 GC probe → 400
  `invalid-component`).
- The guest toolchains this project supports (Rust `wasm32-wasip2`, the QuickJS and monty runner
  components) emit none of the pinned-off features; nothing deployable today is affected.
- SDK/verb authors who someday *want* a pinned-off feature (e.g. a Rust guest compiled with
  wasm-gc) will get the 400 up front; the unlock is a deliberate ADR, which is the point.
- The pin lists proposals *newly enabled since the surface was last reviewed*; long-stable defaults
  the deployed corpus relies on (bulk memory, SIMD, multi-value, funcref reference types) stay at
  wasmtime's defaults; GC reference types (`externref`) are off with GC support. If a later review wants a fully-enumerated allowlist instead, that is an extension of
  this decision, not a reversal.

## Amendment (2026-11-04, restactd#1041): the threads proposal is pinned off

Accepted by Chris Byrd. The threads proposal (shared memories, atomics) is pinned off. Components cannot spawn threads today, so it adds no capability, and a shared memory grows outside the per-store memory accounting. Re-enabling it needs an ADR that brings per-thread CPU and memory accounting.

## Amendment (2026-11-11, Chris Byrd): GC support is off, and uploads are capped by compiled units

- **GC support is off.** `config.gc_support(false)` sits beside `wasm_gc(false)`. With only the proposal flag off the engine accepts GC reference types such as an `externref` table; with both off validation refuses them as `invalid-component` (400), the message naming "gc types".
- **A compiled-unit cap, checked before compiling.** Compile memory grows with what Cranelift is asked to build, and a small upload can ask for a great deal of it. `RESTACT_MAX_COMPONENT_FUNCTIONS` bounds a count of units: the defined (not imported) functions of each core module, every function type in a core type section (each gets a wasm-to-array trampoline whether or not it is used; every rec group member counts), and two functions per component canonical entry (the wasm and array ABI trampolines). Wasmtime compiles a core module once however often it is instantiated, so modules and core types count once. It inlines the component graph, so component-level work counts once per flattened instantiation: a component's cost is its own canonical entries plus the cost of each component it instantiates, resolved through nested definitions and outer aliases. A component nothing instantiates still counts once; an imported component that is instantiated is a leaf with no units, and one reached through an instance export is costed as the dearest component seen so far. The whole binary is counted before any refusal, so the message names the total. The default is 50,000 and the accepted range is 1 to 1,000,000.
- **A fixed cap on flattened component instances.** Nested instantiation also costs roughly the square of the instance count in compile memory, which the unit count alone does not bound for a graph of small components. A constant host limit, `MAX_COMPONENT_INSTANCES` = 2048 (not configurable, like wasmparser's own limits), refuses a component whose instantiation graph flattens to more instances, the root counting one. Real components (cargo-component, `wasm-tools compose`) instantiate a handful of nested components once each.
- **What the defaults hold.** Measured on a debug build with the compile cache off, at about 49,000 units: empty functions cost about 310 MiB, function types about 380 MiB (signatures of up to 16 parameters), and canonical entries (24,500 distinct lowerings) about 345 MiB, 6 to 8 KiB per unit, with no category needing a weight. At the instance cap the worst of three shapes (a binary chain, a 32-wide by 31-deep tree, and a chain whose leaf carries 62 string adapters) peaked at about 350 MiB, while the next power of two, 4096, reached about 1.2 GiB; so the counted work stays near 400 MiB. The largest real components count about 2,500 (the QuickJS runner) and 7,900 (the monty runner).
- **Where it applies.** An upload over either limit is refused `400 invalid-component` before any compile, naming which limit fired and both numbers, on every upload path (`POST /v1/modules`, `PUT :code`, runner registration at boot). Stored modules are not re-checked at boot.
