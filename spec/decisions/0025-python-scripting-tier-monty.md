# ADR-0025 — Python scripting tier: a second embed-and-interpret runner (monty)

- Status: accepted
- Date: 2026-06-01

## Context

[ADR-0024](0024-js-scripting-embed-interpret.md) added a JavaScript verb tier by **embedding an
interpreter in a trusted, shared runner component and interpreting the uploaded script** — never
compiling untrusted source on the host. In doing so it deliberately built the registration path as a
**language-agnostic seam**, not a JS-specific one: runtimes are held in a media-type-keyed table
(`ScriptRuntime` / `register_script_runtime(media_type, …)` / `script_languages()` in
`host/src/wasm_exec.rs`), `deploy_source` resolves a runtime by `source_media_type`, a script verb is
marked structurally by `DeployedVerb.source_sha256`, and discovery already advertises a *list*
(`acceptedSourceLanguages`). [ADR-0010](0010-language-agnostic-via-mime.md) reserved exactly this
multi-language story.

Python is the other language an AI assistant most readily writes and a non-expert is most likely to
paste. The question this ADR answers is whether a Python tier needs any *new mechanism* — and if not,
which interpreter can serve as the second runner under the standing threat model of untrusted,
possibly malicious uploads ([ADR-0003](0003-untrusted-upload-trust-model.md)).

The hard constraint is the same one that shaped ADR-0024: we will **not** compile untrusted Python on
the server. That rules out the CPython-to-wasm routes (`componentize-py`, Pyodide/emscripten): they
drag a full CPython + stdlib into the runner, are heavy, and (for code execution) lean on `exec`. We
need a Python *interpreter* that (a) compiles to a `wasm32-wasip2` component, (b) is sandboxed by
construction, and (c) exposes host functions so it can bridge to the existing `host` / `compose` /
`object` capabilities.

[**pydantic/monty**](https://github.com/pydantic/monty) fits: a minimal, secure Python interpreter
written in **pure Rust** (Ruff's parser + its own bytecode VM — no CPython, no C), sandboxed by
default (no filesystem/network/env unless the host grants it), with built-in memory/allocation/stack/
time limits and an external-function model in which the VM **suspends and yields control to the host**
for any outside interaction.

## Decision

Offer a Python verb tier by the **same embed-and-interpret pattern as ADR-0024**, registering a second
trusted shared runner component — `examples/py-runner/`, a `wasm32-wasip2` component embedding `monty`
— under the media type **`text/x-python`**. Reuse the entire existing language-agnostic seam; add
**no new host mechanism** beyond registering a second runtime and lifting the hard-coded
`"text/javascript"` media-type strings to per-language constants.

Accepted: the engineering path is verified (see *Verification* below) and the maturity risk of a
pre-1.0, git-only dependency in the untrusted-code TCB (sub-decision 6) is accepted, with the
mitigations in that sub-decision (exact `rev` pin + committed `Cargo.lock`, a SHA-pinnable runner,
sandbox containment, CI `RESTACT_REQUIRE_PY=1`, and a `DEFERRED.md` advisory-watch entry).

### Sub-decisions

1. **Why monty, and why it is a *better* structural fit than QuickJS.** `monty` is pure Rust, so the
   runner builds with a plain `cargo component build` — **no C toolchain and no WASI-SDK fetch**, the
   one piece of friction in `scripts/build-js-runner.sh` (which cross-compiles QuickJS from C via
   `rquickjs`). Its sandbox-by-default posture matches the threat model directly. As with the JS
   runner, the interpreter runs **inside** the wasmtime sandbox under the same fuel/epoch/memory
   limits, so monty's own resource limits are belt-and-suspenders, not the only line of defense —
   exactly the layering the JS runner uses for QuickJS's `set_memory_limit`.

2. **Host capabilities bridge through monty's suspend/resume model.** Where the JS runner installs
   synchronous JS globals, the Python runner drives monty's iterative execution: `MontyRun::start(…)`
   runs until the VM hits an external function and yields `RunProgress::FunctionCall`, at which point
   the runner dispatches to the matching frozen WIT import and resumes in place —
   `log()` → `host.log`; `compose(verb, input)` → `compose.invoke`; `obj.get/set/get_at` → the gated
   `object` interface ([ADR-0023](0023-object-data-capability.md)) — looping until
   `RunProgress::Complete`. No snapshot is serialized (monty's `postcard` snapshots target
   cross-process durability we do not need; we resume in the same instance). Values cross the boundary
   as `MontyObject`, coerced to/from response bytes on the same rules as the JS tier (string passes
   through; dict/list is JSON-serialized; `None` is an empty body). A host capability error surfaces as
   a catchable Python exception, an uncaught one as a structured invocation error — identical
   semantics to ADR-0024, gated by the **same** per-verb `allowed_calls` + declared-property ACLs +
   capability grants + verb policy. monty requires **type stubs** for external functions; the runner
   prepends a fixed stub block (`def compose(verb: str, input: bytes) -> bytes: ...`, etc.) — a static
   string baked into the runner, not user input.

3. **Compile-only validation is parse-only, consistent with ADR-0024.** `MontyRun::new` parses (and
   would type-check, if enabled) before any execution, so constructing-without-running **is** the
   deploy-time validation: a parse error is rejected up front as `422 invalid-source` instead of a
   `201` that only fails at first invoke, mirroring ADR-0024 sub-decision 3. Validation runs the same
   runner inside the sandbox (no native Python parser is added to the host). It is deliberately
   syntax-only: monty's static type checker is the Astral `ty` layer (salsa-based) that lives in a
   **separate crate not part of the core build** (see *Verification*), so the runner does parse-only
   validation with type checking disabled — the same "syntax check, not semantic check" contract the
   JS tier already documents.

4. **No frozen-contract change and no new host wiring.** The runner reuses the ADR-0024 input frame
   verbatim (`52 41` `RA` magic, mode byte, u32-LE source length, source bytes, request input), so the
   frozen `rest-act:plugin@0.1.0` package is untouched — *how the host assembles the guest's bytes* is
   a host-layer concern ([ADR-0021](0021-query-string-function-input.md)). The runner targets the
   `plugin-object-compose` superset world like the JS runner. Its only host-interface footprint beyond
   that world is `wasi:cli/*`, `wasi:io/*`, and `wasi:random/*` (entropy for the VM's hashing) — which
   the host **already** satisfies via `wasmtime_wasi::p2::add_to_linker_sync` with an authority-free
   empty `WasiCtx` and **already** allow-lists (`wasm_exec.rs`'s `ALLOWED_IMPORT_PREFIXES` includes
   `wasi:random/`). So the Python runner instantiates through the exact path the JS runner does, with
   **zero linker or allow-list changes**.

5. **A shared runner is still not a per-verb manifest.** As with ADR-0024 sub-decision 2, every Python
   verb shares the one superset-world runner, so a script's capability surface cannot be read off a
   per-verb WIT world; containment rests entirely on the runtime gates (`allowed_calls`, declared
   ACLs + `final` [ADR-0020](0020-declared-data-properties.md), `granted_data`, verb policy,
   runs-as-caller intersection). The future additive `script` WIT import noted in ADR-0024 would, when
   it lands, serve both runners identically.

6. **monty joins the untrusted-code TCB; pin it and watch it.** `monty` is pre-1.0 (`v0.0.18` at time
   of writing) and **git-only** — the crates.io `monty` is a placeholder stub, so the dependency is a
   pinned git commit. Like the vendored QuickJS C behind `rquickjs` ([DEFERRED.md](../../DEFERRED.md)),
   the embedded interpreter is the trusted computing base for untrusted Python, and the wasmtime
   sandbox + limits contain a VM bug to the guest. Two practical costs follow: API churn across
   monty bumps (the runner glue may break and must be re-pinned), and a new advisory-watch obligation
   analogous to the QuickJS one. **This maturity risk is accepted** with those mitigations (the exact
   `rev` pin lives in `examples/py-runner/Cargo.toml` + committed `Cargo.lock`; CI builds the runner
   and runs the Python suites under `RESTACT_REQUIRE_PY=1`; the advisory-watch entry is in `DEFERRED.md`).

## Rationale

- **The abstraction is already multi-language — verified, not assumed.** The host side of a second
  language is a `bootstrap_py_runner` + two env vars + one `register_script_runtime("text/x-python", …)`
  call; `deploy_source`, framing, invocation, content negotiation, persistence, discovery, and the
  capability/ACL enforcement all apply unchanged. The bulk of the work is the new self-contained
  runner crate.
- **Interpret > compile still holds, and pure Rust makes it cheaper.** Interpreting through one
  pre-built audited component removes the compile-untrusted-source attack surface entirely; monty
  being pure Rust removes even the C/WASI-SDK build friction the JS runner carries.
- **Same runtime confinement as any verb.** From the host's perspective a Python verb is an ordinary
  `plugin-object-compose` component invocation — gating, attenuation, the shared composition budget,
  data-property enforcement, and process-isolation parity ([ADR-0019](0019-process-isolation-backend.md))
  apply with no new execution path to secure.

## Verification

The feasibility-critical claims were checked by building monty for the target (a throwaway crate
depending on `monty` via git, built with the repo's pinned toolchain):

- **monty compiles to `wasm32-wasip2` cleanly, no patches** — resolved `monty v0.0.18` @ commit
  `4cae0789864668b6b642a02c1b06d352f5a67313` (pulling the `samuelcolvin/ruff` fork), ~40 s cold build,
  emitting a wasip2 **component** directly.
- **The core `crates/monty` dependency tree is wasm-safe** — pure Rust (`ruff_*`, `libm`,
  `fancy-regex`, `num-*`, `postcard`, `chrono`, `jiter`); **no salsa, threads, tokio, or rayon**. The
  salsa-based type checker is a *separate* crate, hence the parse-only validation in sub-decision 3.
- **Host-import surface is already satisfied** — a reachable `MontyRun::new(…).run(…)` call links
  imports `wasi:cli/*`, `wasi:io/*`, `wasi:random/{random,insecure-seed}` and **nothing else** (no
  `wasi:clocks`, no `wasi:filesystem`, no sockets); all are provided and allow-listed by the existing
  host (sub-decision 4).
- **Runner size** — ~5.5 MB unoptimized release (vs ~900 KB for the QuickJS runner); the full Python
  parser + VM is heavier. `opt-level="z"` + LTO + `wasm-opt -Oz` would reduce it. It is a one-time,
  content-addressed, shared blob, lazily compiled once into a cached `InstancePre`, so the cost is
  storage/cold-start, not per-request.

## Consequences

On acceptance and implementation:

- New `examples/py-runner/` component (frame parse → `MontyRun` start/resume dispatch loop bridging the
  WIT imports → `MontyObject` ⇄ bytes coercion → a `ResourceTracker` impl → a validate mode), built by
  a new `scripts/build-py-runner.sh` (pure-Rust `cargo component build`; pins the monty commit). It is
  **excluded from the Cargo workspace** like the other guests and `js-runner`.
- New env vars **`RESTACT_PY_RUNNER_WASM`** (default
  `examples/py-runner/target/wasm32-wasip2/release/py_runner.wasm`) and optional **`RESTACT_PY_RUNNER_SHA`**
  (sha256 pin; mismatch → refuse to register, Python tier stays off), mirroring the JS runner's
  configuration. Absent runner → the host starts **without** the Python tier (discovery omits it;
  `text/x-python` uploads return `415`), exactly as for JS.
- Host: a `bootstrap_py_runner`, one `register_script_runtime("text/x-python", …)` call, and the
  hard-coded `"text/javascript"` strings lifted to per-language constants. No change to `deploy_source`,
  framing, the data/compose plumbing, or the wasmtime linker.
- Discovery advertises `text/x-python` in `acceptedSourceLanguages` once the runtime is registered; the
  [source-languages registry](../registries/source-languages.md) gains a `text/x-python` row describing
  host-interpretation by the embedded monty runner (chosen to match the registry's existing `text/x-rust`
  `x-` convention; there is no IANA-registered `text/python`).
- Tests: `scripts/spike-smoke.sh` and the conformance suite gain Python cases cloned from the JS ones
  (deploy, compose, object data, authorization, error mapping), and both must stay green on **both**
  executor backends per the repo's "tests are the source of truth" convention.
- [DEFERRED.md](../../DEFERRED.md) gains (a) a monty version/advisory watch entry analogous to the
  vendored-QuickJS one, and (b) the Python **static type-checking** tier (the salsa/`ty` layer) as a
  possible future enhancement once it has a wasm-compatible story.

## Implementation notes

The tier shipped with **full capability parity** (`log` + `compose` + `obj.get/set/get_at`) — the
suspend/resume bridge was validated against the pinned commit, so the pure-compute-first fallback was
not needed. Two refinements from implementation: (a) there is **no injected Python preamble** — monty
has no `class` support, so `log`/`compose` are bare external functions (coercion done host-side) and
`obj` is a host-provided dataclass whose `get`/`set`/`get_at` method calls dispatch back to the
`object` interface; (b) `def invoke(input)` is driven by appending a trailing `invoke(__restact_input)`
expression so monty's implicit module return carries the result. Deep recursion surfaces as a
catchable `RecursionError` (cleaner than the JS runner's wasm stack trap).

## Still deferred / open

- **In-runner static type checking** — out of scope here (the type checker is not in the wasm build);
  parse-only validation is the contract, consistent with ADR-0024.
- The additive, separately-gated **`script` WIT import** (ADR-0024 sub-decision 1) would, when it
  lands, back both the JS and Python runners.

[ADR-0003]: 0003-untrusted-upload-trust-model.md
[ADR-0009]: 0009-layered-capability-interfaces.md
[ADR-0010]: 0010-language-agnostic-via-mime.md
[ADR-0019]: 0019-process-isolation-backend.md
[ADR-0020]: 0020-declared-data-properties.md
[ADR-0021]: 0021-query-string-function-input.md
[ADR-0023]: 0023-object-data-capability.md
[ADR-0024]: 0024-js-scripting-embed-interpret.md
