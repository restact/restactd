---
status: accepted
amends: [10, 22]
summary: >-
  JavaScript verbs are interpreted, never compiled: one trusted embedded-QuickJS runner component is
  framed with the stored script and request input and run under the normal limits. Every verb is a wasip2
  component; the core-module/AssemblyScript path is gone. Syntax is checked at upload in a compile-only mode.
---
# ADR-0024 — JavaScript scripting tier: embed-and-interpret, not compile

Amended by [ADR-0202](0202-js-runner-web-platform-subset.md) (2026-12-15): the runner provides a pure-computation subset of the web platform as lazy native globals.

Amended by [ADR-0161](0161-http-shaped-verbs-in-the-reference-host.md): the runner frame gains mode `0x03`, which runs an HTTP verb's `handle` and applies its return as the response.

Amended by [ADR-0167](0167-js-runner-tick-cap-from-the-embedder.md): an embedder without wasm fuel can lower the tick cap in sub-decision 4 through one WASI environment value.

Amended by [ADR-0171](0171-js-runner-per-call-heap-cap.md): the runner frame gains an options flag (bit `0x80` of the mode byte) that adds a per-call heap cap, which can only lower the 24 MiB heap.

Amended by [ADR-0179](0179-js-heap-exhaustion-is-memory-limit.md): a script that exhausts the heap answers `memory-limit` (`507`) instead of `script-error`.

Amended 2026-12-09 ([restactd#2111](https://github.com/restact/restactd/issues/2111), approved by Chris Byrd, 2026-12-09): the entry-point contract. `invoke` and `handle` may be `async` or return a promise, and queued promise jobs (a `.then` or `await` continuation, `queueMicrotask`, a `FinalizationRegistry` cleanup) run inside the call, under the same runtime, tick cap, heap cap, fuel and wall budget.

1. The runner runs the job queue dry once the script's top level has evaluated and before the entry is called, as a host does after evaluating a script, so work the top level queued has run when the entry starts. After the entry returns normally it runs the queue to completion, then reads the answer. A synchronous entry's answer is read after the queue ran, so a `toJSON` sees the final state. The read is script too: whatever a `toJSON`, a getter or a collector cleanup queued while it ran is run before the call answers, with the bytes already read kept as the answer, under the same stops and rules 2 and 3. An `async` entry, or one returning a promise, answers its resolved value; a rejection ends the call like a throw (a host-error tag on the reason keeps its code). A `handle`'s resolved value goes through the same response check as a synchronous return.
2. If the entry throws, no job runs and the call answers as for any throw.
3. A promise rejected and still unhandled when the queue is empty fails the call `script-error` (the reason keeps a host-error tag's code). A rejection handled before the queue empties is no failure. That holds for the top-level queue too: a rejection from the script's top-level work that is still unhandled when that queue is empty fails the call, even if the entry would handle it later.
4. An entry promise still pending when the queue is empty ends the call `script-error` with a fixed message that names nothing of the script.

A job that throws ends the drain and fails the call as an uncaught throw. The runner reads the stop flags (tick-cap trip, stack overflow, heap refusal) before every job, so no job starts after a stop and the answer is the stop's own; the host imports already refuse to act after one ([ADR-0179](0179-js-heap-exhaustion-is-memory-limit.md) D9). A `FinalizationRegistry` is the engine's own: a cleanup callback runs as an ordinary job when the collector queued it, and its timing is the engine's choice, so a script must not depend on it.

Amended by [ADR-0193](0193-startup-seeding.md) (D1): the example JavaScript verbs are seed content from `examples/playground/examples/` ([ADR-0194](0194-no-builtin-site.md)), applied through `RESTACT_SEED_DIRS`; the host builds none of them.

## Context

[ADR-0010](0010-language-agnostic-via-mime.md) reserved the language-agnostic story: the upload
`Content-Type` declares the source language and a host MAY accept non-`application/wasm` languages,
storing both a source and an executable representation. The earlier non-Rust on-ramp, AssemblyScript
compiled in the browser to a core module with a hand-rolled `(ptr, len)` byte ABI, was a second
execution path beside wasip2 **components**: leaf-only (no composition), with its own clamp/DoS
surface, and it required the author to run a toolchain before uploading.

JavaScript — the language an AI assistant most readily writes — should be a **first-class server-side
tier** with the *same* behaviors as a wasm verb (path inheritance, object data, composition, ACLs,
limits, runs-as-caller), without a per-upload **compiler**: compiling untrusted source on the server is
a large fresh attack surface against the standing threat model of untrusted, possibly malicious
uploads ([ADR-0003](0003-untrusted-upload-trust-model.md)).

## Decision

Offer a JavaScript verb tier by **embedding a QuickJS interpreter and interpreting the uploaded
script** — never compiling user source on the host.

- **One trusted, shared runner component.** `examples/js-runner/` is a wasm32-wasip2 *component*
  (Rust + the `rquickjs` crate, which vendors and cross-compiles QuickJS) built once by the
  maintainer via `scripts/build-js-runner.sh`. It is the only artifact that touches a C/QuickJS
  build; user uploads never trigger any compilation.
- **Script-as-source-representation.** A user uploads a single JavaScript file defining
  `function invoke(input) { ... }`. The host stores it as the verb's **source** representation in
  exactly the sense ADR-0010 already defines (`GET …:verb/code` with `Accept: text/javascript` — or
  `*/*` — returns it). There is *no* compiled-wasm twin to store — the executable representation is
  the shared runner, reused for every JS verb. `GET …:verb/code` with an explicit
  `Accept: application/wasm` therefore returns the shared **runner** bytes (the only wasm a JS verb
  has), not the script; the source is returned only for `text/javascript`/`*/*`.
- **Interpret at invoke time through input-framing.** At invocation the host frames the stored
  script together with the request input and hands the frame to the runner's frozen
  `invoke(payload)`. The frame is a small, length-prefixed envelope: the bytes `52 41` (ASCII `RA`),
  one **mode** byte (`01` = run, `02` = compile-only validate), a u32-LE script length, the script
  bytes, then the request input bytes. The runner parses the frame (fail-closed: a malformed frame is
  an error, never an out-of-bounds read), `eval`s the script, and calls its `invoke` with the input.
  Because the framing rides the existing `invoke(payload)` argument, the **frozen
  `rest-act:plugin@0.1.0` WIT package is untouched** — no new import is added.
- **Capabilities mirror a wasm verb.** The runner targets the superset world
  (`plugin-object-compose-event-llm`) and bridges every host capability to a JS global: `log()` / `console.log()` → `host.log`;
  `compose(verb, input)` → `compose.invoke`; `obj.get(k)` / `obj.set(k, v)` /
  `obj.getAt(path, k)` (and the later `setAt`/`shape`/`query`/`path`, `publish`, `caller.*`, `llm`) → the
  matching gated interfaces ([ADR-0023]). A returned string passes
  through as the response body; a returned object/array is JSON-stringified; `null`/`undefined`
  is an empty body. So a JS verb has the same behaviors as a hand-written wasm verb and is gated by
  the **same** per-verb `allowed_calls` + declared-property ACLs + capability grants + verb policy.
  A host capability error is thrown as a catchable JS exception; an uncaught one surfaces as a
  structured invocation error. A write refused under a declared property's `acl` or `final` ends the
  invocation even when the script catches it ([ADR-0020](0020-declared-data-properties.md)).
- **Discovery.** A non-`application/wasm` language is advertised by the `source-languages` feature
  token plus an `acceptedSourceLanguages` array in the discovery document (e.g.
  `["application/wasm", "text/javascript"]`). The feature is advertised only when a runtime is
  registered; `POST /v1/modules?…&lang=text/javascript` (or `PUT …/code` with
  `Content-Type: text/javascript`) returns **415** when the host has no runtime for the language.

### Sub-decisions worth recording

1. **Input-framing now; an additive `script` WIT import later.** Framing the script through
   `invoke(payload)` is the MVP expedient: it keeps the frozen package byte-for-byte unchanged and
   needs no new bindgen. The intended **end-state** is a small, separately-gated, additive `script`
   host import (in the same package, the way `object` was added in [ADR-0023]) through which the host
   hands the stored source to the runner — replacing the in-band frame with a first-class call. The
   frame's leading magic + mode byte give the envelope a stable, fail-closed shape and room for a
   future versioning convention, so that transition (or any framing change) is detectable.

2. **A shared runner means a script's WIT world is no longer a per-verb manifest.** For a
   hand-written wasm verb, the component's imported interfaces *are* an auditable, per-verb
   capability manifest ([ADR-0009], concepts §6) — the world it targets is the exhaustive list of
   what it can reach, enforced structurally by Wasmtime's import wiring. Every JS verb instead shares
   the **one** superset-world runner, so a *script's* capability surface can no longer be read off a
   per-verb WIT world. Containment for JS verbs therefore rests entirely on the **runtime gates** the
   runner and host already enforce against any verb: the per-verb declared call graph
   (`allowed_calls`), the declared-property read/write ACLs and `final` ([ADR-0020]), the `object`
   grant (`granted_data`), the verb policy, and runs-as-caller authority intersection — not on a
   structural, per-verb world. This is an explicit trade: structural per-verb auditability for the
   ergonomics of pasting a script, with the same *runtime* confinement as any other verb. (The
   intended `script` import in sub-decision 1 does not by itself restore the per-verb manifest — all
   JS verbs would still share the runner — but it makes the JS tier's own capability boundary an
   explicit, gated host interface rather than an in-band convention.)

3. **Compile-only syntax validation at upload.** A source upload (`POST /v1/modules` or
   `PUT …:verb/code`) is syntax-checked at deploy by running the runner in a `compile-only` frame
   mode: QuickJS parses and bytecode-compiles the script (`JS_EVAL_FLAG_COMPILE_ONLY`, via
   `Module::declare`) **without executing it**, so a parse error is rejected up front as
   `422 invalid-source` (carrying the engine's message) instead of a `201` that only fails at first
   invoke. Validation reuses the *same* engine that runs the script (consistent verdict) and runs
   **inside the wasm sandbox** under the normal limits — so even parsing hostile input is bounded, and
   the host gains no native JS parser (no new unsandboxed attack surface). It is deliberately *only* a
   syntax check: runtime faults (reference errors, thrown values, bad logic) still surface at invoke
   as `script-error`. Strict-module parsing is a superset of the strict-script syntax used at invoke,
   so validation never rejects a verb that would run — at worst it tolerates `import`/`export` (which
   then fail at invoke, as before).

4. **The runner bounds its own loops.** The runner installs a QuickJS interrupt handler that counts
   its calls (one tick is about 10,000 poll points) and, past `MAX_INTERRUPT_TICKS`, aborts the
   script and keeps aborting. Script code cannot catch the abort. A tripped bound surfaces as
   `cpu-budget` (`429`), the code the host already uses for fuel exhaustion; the runner checks a
   flag the handler sets, once after the run, rather than matching error text. A few QuickJS
   builtins (the Promise constructor, thenable lookup, `using` disposal) catch the abort without
   honouring its uncatchable flag and let the script resume. The handler therefore carries a
   backstop: once it has been called a handful of times after the trip, it traps the instance, and
   restactd answers that trap with `500`. Every handler call also reads the monotonic clock and
   discards the value, so a host with no fuel or epochs can end a runaway script by trapping in its
   clock import at a deadline. The bound covers script loops, not every builtin: one that loops
   natively without polling (`copyWithin`, `reverse` or `splice` over a huge array-like, or a string
   search) never reaches the handler. A host that meters no fuel (for example a jco host) therefore keeps
   its own wall-clock bound (ADR-0182 now makes the runner's native builtins poll the handler too; only its listed residuals still need that bound); this one stops ordinary runaway loops cleanly before that. The
   cap sits above the host's per-verb fuel ceiling: `MIN_FUEL_PER_TICK`, the fuel one tick costs on
   the cheapest measured workload halved, times the cap is at least `DEFAULT_MAX_VERB_FUEL`, and a
   host unit test pins that product. At the default ceiling the fuel and wall limits therefore
   fire first.

## Rationale

- **Interpret > compile, for untrusted source.** Compiling arbitrary uploaded source on the server
  means running a (large, optimizing, memory-unsafe-adjacent) compiler over hostile input on every
  upload — a fresh attack surface and a denial-of-wallet vector. Interpreting through one
  pre-built, audited component removes that surface entirely: there is nothing to compile, and the
  script runs inside the **same wasmtime sandbox under the same fuel/epoch/memory limits** as any
  verb. The runner is the trusted computing base; the script is just data it reads.
- **Reuse, not a parallel path.** By targeting the superset world and bridging the existing
  capabilities, a JS verb is — from the host's perspective — an ordinary component invocation. The
  gating, attenuation, composition budget, data-property enforcement, and process-isolation parity
  ([ADR-0019]) all apply unchanged, with no new host execution path to secure.
- **No contract change.** Framing the script into `invoke(payload)` keeps the frozen WIT package
  intact, consistent with how [ADR-0021] sourced function input from the query string without
  touching the ABI: *how the host assembles the bytes the guest receives* is a host-layer concern.

## Consequences

- **AssemblyScript and the core-module byte-ABI execution path are retired.** Every verb is a wasip2
  component with a single execution path. The data-property decision logic (`prop_read` /
  `prop_write_check`: scope / `final` / ACL, [ADR-0020]) is unchanged and reached only through the
  `object` capability and the bare-object data plane ([ADR-0023]). The "core module / browser-compiled
  AssemblyScript" execution-path prose of ADR-0020, 0021, 0022 and 0023 is corrected; their
  *decisions* stand. `text/x-assemblyscript` uploads return `415` (`unsupported-language`).
- **Operator migration.** A durable store may still hold AssemblyScript core-module deployment records.
  Such a record (no source binding, not a component) is **skipped at load**: `index_record` rejects it
  and the host logs `warning: skip '<route>': …` rather than indexing a verb that would trap at invoke.
  Those verbs must be re-deployed as `application/wasm` or `text/javascript`.
- New env var **`RESTACT_JS_RUNNER_WASM`** (default
  `examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm`) overrides the runner path; if the
  runner is absent the host starts **without** the JavaScript tier (discovery omits it; a
  `text/javascript` upload returns 415). The runner is built by `scripts/build-js-runner.sh`
  (separate from `build-examples.sh` because the `rquickjs` build fetches a WASI SDK and compiles
  QuickJS from C).
- Registry: the [source-languages registry](https://github.com/restact/restact/blob/main/registries/source-languages.md) `text/javascript`
  row now describes host-interpretation by the embedded runner; the registry intro is broadened to
  permit a language that is *interpreted by a host-provided runtime targeting a frozen
  `rest-act:plugin@0.1.0` world*, in addition to one compiled/transpiled to a component.
  `text/x-rust` stays aspirational (server-side Rust compilation is not offered).
- The `source-languages` feature token and `acceptedSourceLanguages` field are advertised in
  discovery; `415` (`restact_code: unsupported-language`) is returned for an unsupported language.

## Scope exclusion

Server-side Rust (or other AOT) source compilation is not offered: unlike interpreting JS it requires
compiling untrusted source, which needs a sandboxed compiler (container or microVM build step) first.

[ADR-0003]: 0003-untrusted-upload-trust-model.md
[ADR-0009]: 0009-layered-capability-interfaces.md
[ADR-0010]: 0010-language-agnostic-via-mime.md
[ADR-0019]: 0019-process-isolation-backend.md
[ADR-0020]: 0020-declared-data-properties.md
[ADR-0021]: 0021-query-string-function-input.md
[ADR-0022]: 0022-review-hardening-decisions.md
[ADR-0023]: 0023-object-data-capability.md
