# Example verbs

Start with the word count function to see how a Rust verb receives input and
returns a result. The summarizer shows how one verb calls another. Both examples
have versions that use the Rust SDK and versions that use generated bindings
directly. See [`sdk/`](../sdk/) for the authoring guide.

The examples build separately from the root Cargo workspace because they target
WebAssembly. For examples that use generated bindings directly, run
`cargo component build --release` in the example's directory.

For examples with checked-in bindings, cargo-component regenerates
`<example>/src/bindings.rs` from [`../wit`](../wit) on every build. Git tracks
these files. When `wit/` changes, regenerate and commit every affected file
in the same change.

Run `make check-bindings` (`scripts/check-bindings.sh`) to regenerate the files
in a temporary tree and see any differences. CI runs this in the `static` job.
Five files once fell five weeks behind `wit/`, which prompted the check.
Running `./scripts/build-examples.sh` updates the files as it builds.
Use `cargo component
bindings` to regenerate without compiling.

## Clean per-verb examples

- **[`word-count/`](word-count)** — a pure **function** (`GET /…:wordCount`) on the minimal
  `plugin` world. No side effects, cacheable; the simplest end-to-end example.
- **[`summarize/`](summarize)** — a side-effecting **action** (`POST /…:summarize`) on
  `plugin-compose` that **composes** `word-count` (the composition pair): it exercises the declared
  call graph, shared budget, and capability attenuation. `scripts/spike-smoke.sh` deploys both
  (`docs:wordCount`, `docs:summarize`) and asserts the composed result.
- **[`word-count-sdk/`](word-count-sdk)** and **[`summarize-sdk/`](summarize-sdk)** — the same
  pair written with the [`restact-sdk`](../sdk/rust) crate ([ADR-0036](../spec/decisions/0036-rust-guest-sdk.md)):
  a `Verb` impl and one `export_verb!` line. Built with plain `cargo build --target wasm32-wasip2`.
- **[`obj-probe-sdk/`](obj-probe-sdk)** — a test fixture on the SDK's `object` and `event` features (the
  `plugin-object-event` world): bound and foreign reads and writes, the caller's identity, the object's own path and
  `event::publish`. `scripts/spike-smoke.sh` and `scripts/isolation-test.sh` drive it.
- **[`obj-probe-wscope-sdk/`](obj-probe-wscope-sdk)** — the write-scope conformance probe on the SDK's `object` feature
  alone: only `set`, `setat`, `get` and `getat`, so a server without `event` or the gated object functions still takes
  the upload. `scripts/verb-contract-test.sh` and `scripts/conformance-test.sh` drive it.
- **[`bytes-sdk/`](bytes-sdk)** — a test fixture on the SDK's `object` feature that reads and writes binary
  values through `object::get_bytes_at`, `set_bytes` and `set_bytes_at`. `scripts/binary-test.sh` drives it.
- **[`http-sdk/`](http-sdk)** — a verb on the SDK's `http` feature (the `plugin-http-handler` world): it imports
  `request` and `response` and nothing else, and answers `201` with a plain-text body. Deploy it with
  `http=true&produces=text/plain`; `scripts/http-verbs-test.sh` drives it.

## Object-data capability

- **[`render-html/`](render-html)** — a pure **function** (`GET /…:renderHTML`) on the
  `plugin-object` world that reads its object's `document` property (Markdown) via the gated
  `object` capability ([ADR-0023](../spec/decisions/0023-object-data-capability.md)) and returns a
  styled HTML page (`produces=text/html`). `examples/restact-seed.json` deploys it on `docs:renderHTML`, and
  `docs/restact-seed.json` seeds the docs pages as objects, so the project's own documentation is rendered live by this verb (`GET /act/docs/README:renderHTML`). Built by `scripts/build-examples.sh`.
- **[`render-pdf/`](render-pdf)** — the same shape as `render-html`, rendering the `document`
  property to a PDF (`application/pdf`) with a small hand-written PDF writer.

## Test and diagnostic verbs

- **`demo/`** — a multi-mode verb the spike deploys under several routes to exercise the whole
  security spine (count/echo/log/loop/grow/call): limits, composition, cycle detection, attenuation.
- **`netizen/`** — a verb that attempts `wasi:sockets`; uploaded only to prove the import
  allow-list rejects it (`403 disallowed-import`).
- **`obj-probe/`** — a small command language over the `object` capability and composition
  (`plugin-object-compose`), used to test data access and nested invocation.
- **`identity-probe/`** — echoes the runs-as-caller principal through the ambient `identity`
  capability (`plugin-identity`, [ADR-0027](../spec/decisions/0027-caller-identity-capability.md)).
- **`lifecycle-hook/`** — an `onCreate`/`onChange`/`onDelete` hook that records its event payload on
  a separate object ([ADR-0035](../spec/decisions/0035-lifecycle-hooks-on-crud.md)).

## Language runners

- **`js-runner/`** — the trusted QuickJS component that interprets uploaded JavaScript
  ([ADR-0024](../spec/decisions/0024-js-scripting-embed-interpret.md)); build it with `scripts/build-js-runner.sh`; hosting notes are in [`js-runner/README.md`](js-runner/README.md).
- **`py-runner/`** — the trusted monty component that interprets uploaded Python
  ([ADR-0025](../spec/decisions/0025-python-scripting-tier-monty.md)); build it with `scripts/build-py-runner.sh`.
- **`wasm-runner/`** — a pair of trusted components, a compiler and a runner, that let a host without
  native Wasmtime run an uploaded Wasm verb on Pulley
  ([ADR-0162](../spec/decisions/0162-wasm-runner-pulley-artifacts.md)); build it with
  `make build-wasm-runner`. It ships in the runners tarball and restactd does not load it. The
  contract is [the reference page](../docs/reference/wasm-runner.md).
