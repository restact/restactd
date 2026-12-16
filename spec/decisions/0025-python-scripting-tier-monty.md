---
status: accepted
amends: [10]
summary: >-
  Python verbs are interpreted like JS: a second trusted shared runner component (`examples/py-runner/`)
  embeds the pure-Rust `monty` interpreter under `text/x-python`, reusing the ADR-0024 frame and seam with
  no host mechanism change. There is no Python preamble; `log`/`compose`/`publish` are external
  functions and `obj`/`caller` are host dataclasses.
---
# ADR-0025 — Python scripting tier: a second embed-and-interpret runner (monty)

Amended by [ADR-0161](0161-http-shaped-verbs-in-the-reference-host.md): the runner frame gains mode `0x03`, which runs an HTTP verb's `handle` and applies its return as the response.

Amended by [ADR-0193](0193-startup-seeding.md) (D1): the example Python verbs are seed content from `examples/playground/examples/` ([ADR-0194](0194-no-builtin-site.md)), applied through `RESTACT_SEED_DIRS`; the host builds none of them.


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

The maturity risk of a young, single-maintainer dependency (crates.io `monty`, pinned exactly) in the untrusted-code TCB (sub-decision 6) is
accepted, with the mitigations in that sub-decision.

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
   `log()` → `host.log`; `compose(verb, input)` → `compose.invoke`; `publish(...)` →
   `event.publish`; `obj.get/set/get_at` (and the later object methods) → the gated `object` interface
   ([ADR-0023](0023-object-data-capability.md)); `caller.*` → the ambient `identity` interface
   ([ADR-0027](0027-caller-identity-capability.md)) — looping until `RunProgress::Complete`. No snapshot is serialized (monty's `postcard` snapshots target
   cross-process durability we do not need; we resume in the same instance). Values cross the boundary
   as `MontyObject`, coerced to/from response bytes on the same rules as the JS tier (string passes
   through; dict/list is JSON-serialized; `None` is an empty body). A host capability error surfaces as
   a catchable Python exception, an uncaught one as a structured invocation error — identical
   semantics to ADR-0024, gated by the **same** per-verb `allowed_calls` + declared-property ACLs +
   capability grants + verb policy. There is **no injected Python preamble**: `log`/`compose`/`publish` are bare external functions (coercion done host-side), `obj` and `caller` are host-provided
   dataclasses whose method calls dispatch back to the WIT imports, and `def invoke(input)` is driven
   by appending a trailing `invoke(__restact_input)` expression so monty's implicit module return
   carries the result. Deep recursion surfaces as a catchable `RecursionError`.

3. **Compile-only validation is parse-only, consistent with ADR-0024.** `MontyRun::new` parses (and
   would type-check, if enabled) before any execution, so constructing-without-running **is** the
   deploy-time validation: a parse error is rejected up front as `422 invalid-source` instead of a
   `201` that only fails at first invoke, mirroring ADR-0024 sub-decision 3. Validation runs the same
   runner inside the sandbox (no native Python parser is added to the host). It is deliberately
   syntax-only: monty's static type checker is the Astral `ty` layer (salsa-based) that lives in a
   **separate crate not part of the core build**, so the runner does parse-only
   validation with type checking disabled — the same "syntax check, not semantic check" contract the
   JS tier already documents.

4. **No frozen-contract change and no new host wiring.** The runner reuses the ADR-0024 input frame
   verbatim (`52 41` `RA` magic, mode byte, u32-LE source length, source bytes, request input), so the
   frozen `rest-act:plugin@0.1.0` package is untouched — *how the host assembles the guest's bytes* is
   a host-layer concern ([ADR-0021](0021-query-string-function-input.md)). The runner targets the
   superset world (`plugin-object-compose-event-llm`) like the JS runner. Its only host-interface footprint beyond
   that world is `wasi:cli/*`, `wasi:io/*`, and `wasi:random/*` (entropy for the VM's hashing and an unseeded `random`) — which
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

6. **monty joins the untrusted-code TCB; pin it and watch it.** `monty` is a fast-moving
   interpreter, so the dependency is pinned to an exact version (originally a git commit; see the
   2026-10-19 amendment below). Like the vendored QuickJS C behind `rquickjs`,
   the embedded interpreter is the trusted computing base for untrusted Python, and the wasmtime
   sandbox + limits contain a VM bug to the guest. Two practical costs follow: API churn across
   monty bumps (the runner glue may break and must be re-pinned), and a new advisory-watch obligation
   analogous to the QuickJS one. **This maturity risk is accepted** with those mitigations (the exact
   version pin lives in `examples/py-runner/Cargo.toml` + committed `Cargo.lock`; CI builds the runner
   and runs the Python suites under `RESTACT_REQUIRE_PY=1`; a standing advisory watch on monty, as for QuickJS).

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
  component invocation — gating, attenuation, the shared composition budget,
  data-property enforcement, and process-isolation parity ([ADR-0019](0019-process-isolation-backend.md))
  apply with no new execution path to secure.

## Verification posture

- The core `crates/monty` dependency tree is pure Rust and wasm-safe (no salsa, threads, tokio or
  rayon); it builds to a `wasm32-wasip2` component unpatched.
- The runner's host-import surface is `wasi:cli/*`, `wasi:io/*`, `wasi:random/*` and `wasi:clocks/*`
  (no filesystem or sockets), all provided and allow-listed by the host; the clocks are served coarse by
  `verb_wasi_ctx`. Under the runner's `OsPolicy` monty reads the wall clock and the random source through
  them (see the amendment below); a sleep and `os.urandom` are refused.

## Consequences

- New `examples/py-runner/` component (frame parse → `MontyRun` start/resume dispatch loop bridging the
  WIT imports → `MontyObject` ⇄ bytes coercion → a `ResourceTracker` impl → a validate mode), built by
  `scripts/build-py-runner.sh` (pure-Rust `cargo component build`; monty pinned from crates.io to an exact version). It is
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
  [source-languages registry](https://github.com/restact/restact/blob/main/registries/source-languages.md) gains a `text/x-python` row describing
  host-interpretation by the embedded monty runner (chosen to match the registry's existing `text/x-rust`
  `x-` convention; there is no IANA-registered `text/python`).

## Scope exclusion

In-runner static type checking is out of scope (the type checker is not in the wasm build);
parse-only validation is the contract, consistent with ADR-0024.


## Amendments

- 2026-10-19 (restact#208): monty is now the published crate, pinned `monty = "=1.1.0"` with
  `monty-types` and `monty-alloc` at the same exact version, replacing the git rev; the Ruff git
  fork is gone from the lock, so `deny.toml` no longer allows any git source. The memory limit
  reads the allocator's live-byte count, so the runner installs `monty-alloc` as its global
  allocator and records a baseline at run start (the soft limit is unchanged at 24 MiB).
  monty no longer ships a JSON renderer for returned values; the runner renders the same
  natural form itself, with a size and depth cap.
  - Render caps: an integer over 14,000 bits is refused when rendered (the decimal
    conversion is quadratic), so `return 2**14100` is a `script-error`; a value nested more
    than 200 deep is refused, so a list nested 250 deep returned from `invoke` is a
    `script-error`. The rendered document is capped at 16 MiB.
  - Method calls on `obj`, `caller` and `llm` are routed by name and receiver; a method on the
    wrong host object raises `AttributeError`. Their arguments are read strictly: a missing
    or wrongly typed argument (most take strings; `llm.complete` takes one dict, and `query`
    also takes a bool, ints and a dict), an extra positional, an unknown keyword or an
    argument given both ways is `invalid-input`. A required argument may not be `None`; the
    optional arguments of `query` and `set_at_if` read `None` as left out.
    `compose` and `publish` read theirs the same way, except that the trailing `input` and
    `data` may be left out (they read as empty); a given one must be a string.
  - `eval()` and `exec()` stay available and are documented. They run inside the same VM,
    under the same limits and name resolution, so they add no reach beyond the script itself;
    the docs warn against passing caller input to them, since that hands the caller code
    execution under the verb's authority, including `runs_as=owner`.
  - The `BlueOak-1.0.0` license (minicbor, via monty-types) is accepted in `deny.toml`, and the
    wider language monty 1.1.0 implements (classes, `%` and `str.format`, `collections`,
    `itertools`, `functools`, `time`, seeded `random`) is accepted. The runner stays on `=1.1.0`
    (superseded by the 2026-10-28 amendment below).
- 2026-10-28: the runner moves to monty `=1.4.0`, with `monty-types`, `monty-alloc` and `monty-macros` at
  the same exact version (monty requires `monty-macros` with a caret range, so it is pinned too), and
  `scripts/build-py-runner.sh` builds with `--locked`. The 5-day minor cooldown was waived to 2 days
  as a one-off. Also decided:
  - The wider pure surface is accepted: `hashlib` (without `file_digest`/`scrypt`), the `os.path`
    string functions, `csv`, `bisect`, `tomllib`, `match` statements, dataclass `field` and `decimal`.
    `yield` and the other statements monty 1.4.0 refuses at parse (`del`, `yield from`, class
    inheritance and metaclasses, method decorators, `async for`/`async with`, async
    comprehensions, `try*`, t-strings) are still refused at upload.
  - An unknown import is a catchable `ModuleNotFoundError`. The runner resumes only
    `OsFunctionCall::Import`, answering with `on_no_handler()`; every other OS call, including any
    variant a later monty adds, keeps the uncatchable `unsupported operation (os/filesystem)` abort.
  - The runner's import list is unchanged. `eval`/`exec` are unchanged.
  - The py-runner `cargo deny` step is scoped to `wasm32-wasip2` and `x86_64-unknown-linux-gnu`, and
    the `atomic-polyfill` advisory ignore is removed, since it is gated out of both.
  Operators who pin `RESTACT_PY_RUNNER_SHA` must re-pin; the build script prints the new hash.
- 2026-12-15 (restactd#2199, approved by Chris Byrd): a Python verb reads the wall clock and entropy a
  JavaScript verb does. The runner's `OsPolicy` sets `DateTimeSource::System` and `RandomStart::System`, so
  `time.time()`, `datetime.datetime.now()` and the other clock reads go to `wasi:clocks/wall-clock` (served
  coarse, to 1 ms; `time.monotonic` follows it), and `random` without an explicit seed (the first draw,
  `random.seed()` and each unseeded `random.Random()`) takes its state from `wasi:random` `get-random-u64`, the
  interfaces QuickJS reads for `Date.now` and `Math.random`. The zone is UTC and `time.process_time()` is zero, both
  set explicitly. A sleep suspends as an `OsCall` and is refused, because the host's epoch deadline owns wall
  time, and so is `os.urandom`.

[ADR-0003]: 0003-untrusted-upload-trust-model.md
[ADR-0009]: 0009-layered-capability-interfaces.md
[ADR-0010]: 0010-language-agnostic-via-mime.md
[ADR-0019]: 0019-process-isolation-backend.md
[ADR-0020]: 0020-declared-data-properties.md
[ADR-0021]: 0021-query-string-function-input.md
[ADR-0023]: 0023-object-data-capability.md
[ADR-0024]: 0024-js-scripting-embed-interpret.md
