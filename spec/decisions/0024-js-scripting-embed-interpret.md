# ADR-0024 — JavaScript scripting tier: embed-and-interpret, not compile

- Status: accepted
- Date: 2026-06-01

## Context

[ADR-0010](0010-language-agnostic-via-mime.md) reserved the language-agnostic story: the upload
`Content-Type` declares the source language and a host MAY accept non-`application/wasm` languages,
storing both a source and an executable representation. Until now the reference host's only
non-Rust on-ramp was **AssemblyScript compiled in the browser** to a plain core wasm module, run
through a tiny `restact` byte ABI — a second execution path alongside wasip2 **components**
([ADR-0020], [ADR-0023]). That path had real costs: it was leaf-only (no composition), it carried a
hand-rolled `(ptr, len)` ABI with its own clamp/DoS surface ([ADR-0022] SEC-C1), and it required the
author to run a toolchain (in-browser `npx assemblyscript`) before uploading.

We want JavaScript — the language an AI assistant most readily writes, and the one a non-expert is
most likely to paste — to be a **first-class server-side tier** with the *same* behaviors as a wasm
verb (path inheritance, object data, composition, ACLs, limits, runs-as-caller), and we want it
without standing up a per-upload **compiler**, because compiling untrusted source on the server is a
fresh, large attack surface against the standing threat model of untrusted, possibly malicious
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
- **Capabilities mirror a wasm verb.** The runner targets the `plugin-object-compose` world and
  bridges every host capability to a JS global: `log()` / `console.log()` → `host.log`;
  `compose(verb, input)` → `compose.invoke`; `obj.get(k)` / `obj.set(k, v)` /
  `obj.getAt(path, k)` → the gated `object` interface ([ADR-0023]). A returned string passes
  through as the response body; a returned object/array is JSON-stringified; `null`/`undefined`
  is an empty body. So a JS verb has the same behaviors as a hand-written wasm verb and is gated by
  the **same** per-verb `allowed_calls` + declared-property ACLs + capability grants + verb policy.
  A host capability error is thrown as a catchable JS exception; an uncaught one surfaces as a
  structured invocation error.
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
   future versioning convention, so that transition (or any framing change) is detectable. This
   refinement is tracked in [`DEFERRED.md`](../../DEFERRED.md).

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

## Rationale

- **Interpret > compile, for untrusted source.** Compiling arbitrary uploaded source on the server
  means running a (large, optimizing, memory-unsafe-adjacent) compiler over hostile input on every
  upload — a fresh attack surface and a denial-of-wallet vector. Interpreting through one
  pre-built, audited component removes that surface entirely: there is nothing to compile, and the
  script runs inside the **same wasmtime sandbox under the same fuel/epoch/memory limits** as any
  verb. The runner is the trusted computing base; the script is just data it reads.
- **Reuse, not a parallel path.** By targeting `plugin-object-compose` and bridging the existing
  capabilities, a JS verb is — from the host's perspective — an ordinary component invocation. The
  gating, attenuation, composition budget, data-property enforcement, and process-isolation parity
  ([ADR-0019]) all apply unchanged, with no new host execution path to secure.
- **No contract change.** Framing the script into `invoke(payload)` keeps the frozen WIT package
  intact, consistent with how [ADR-0021] sourced function input from the query string without
  touching the ABI: *how the host assembles the bytes the guest receives* is a host-layer concern.

## Consequences

- **AssemblyScript and the core-module byte-ABI execution path are retired (superseded).**
  AssemblyScript was the *only* user of the plain core-module path and its `restact` `attr_*` byte
  ABI; with the JS tier interpreted by a component, **every verb is now a wasip2 component** and the
  host has a single execution path. The data-property *decision logic* that the core path once shared
  with components (`prop_read` / `prop_write_check`: scope / `final` / ACL, [ADR-0020]) is unchanged
  and now reached only through the `object` capability and the bare-object data plane
  ([ADR-0023]); the byte-ABI I/O and its length clamp ([ADR-0022] SEC-C1) are gone with the path.
  This supersedes the core-module descriptions in [ADR-0020], [ADR-0021], [ADR-0022], and
  [ADR-0023] (their *decisions* stand; only the now-false "core module / browser-compiled
  AssemblyScript" execution-path prose is corrected). The `RESTACT_AS_EXAMPLES_DIR` env var and
  `scripts/build-as-examples.sh` are removed, and `text/x-assemblyscript` uploads now return `415`
  (`unsupported-language`).
- **Operator migration.** A durable store written before this ADR may hold AssemblyScript
  core-module deployment records. Such a record (no source binding, not a component) is **skipped at
  load** — `index_record` rejects it with a clear message and the host logs `warning: skip
  '<route>': …` rather than indexing a landmine that would `500`-trap at invoke (the core-module
  execution path is gone). Those verbs must be **re-deployed** as `application/wasm` or
  `text/javascript`. The runner-path rename (`RESTACT_AS_EXAMPLES_DIR` → `RESTACT_JS_RUNNER_WASM`)
  and removed build script are summarized for operators in [`docs/configuration.md`](../../docs/configuration.md).
- New env var **`RESTACT_JS_RUNNER_WASM`** (default
  `examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm`) overrides the runner path; if the
  runner is absent the host starts **without** the JavaScript tier (discovery omits it; a
  `text/javascript` upload returns 415). The runner is built by `scripts/build-js-runner.sh`
  (separate from `build-examples.sh` because the `rquickjs` build fetches a WASI SDK and compiles
  QuickJS from C).
- Registry: the [source-languages registry](../registries/source-languages.md) `text/javascript`
  row now describes host-interpretation by the embedded runner; the registry intro is broadened to
  permit a language that is *interpreted by a host-provided runtime targeting a frozen
  `rest-act:plugin@0.1.0` world*, in addition to one compiled/transpiled to a component.
  `text/x-rust` stays aspirational (server-side Rust compilation is still deferred).
- The `source-languages` feature token and `acceptedSourceLanguages` field are advertised in
  discovery; `415` (`restact_code: unsupported-language`) is returned for an unsupported language.

## Still deferred

- **Server-side Rust (and other AOT) source compilation** remains deferred: unlike interpreting JS,
  it genuinely requires compiling untrusted source on the server, which needs a *sandboxed compiler*
  (a container or microVM build step) before it is safe to accept. Tracked in
  [`DEFERRED.md`](../../DEFERRED.md).
- The additive, separately-gated **`script` WIT import** (sub-decision 1) that would replace the
  in-band frame with a first-class host call.

[ADR-0003]: 0003-untrusted-upload-trust-model.md
[ADR-0009]: 0009-layered-capability-interfaces.md
[ADR-0010]: 0010-language-agnostic-via-mime.md
[ADR-0019]: 0019-process-isolation-backend.md
[ADR-0020]: 0020-declared-data-properties.md
[ADR-0021]: 0021-query-string-function-input.md
[ADR-0022]: 0022-review-hardening-decisions.md
[ADR-0023]: 0023-object-data-capability.md
