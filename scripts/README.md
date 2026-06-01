# Scripts

Developer, build, and black-box test scripts. Run them from the **repository root**
(e.g. `./scripts/spike-smoke.sh`). Most start their own copy of the host on `:8080`, so stop any
running instance first (`pkill -f target/debug/restact-host`).

## Setup & build

| Script | What it does |
|---|---|
| `bootstrap.sh` | Idempotent dev setup: installs the Rust toolchain + `wasm32-wasip2` target, `cargo-component`, and the RFC tooling. Run once. |
| `build-examples.sh` | Builds the Rust example verbs (`render-html`, `obj-probe`, `word-count`, `summarize`) to WASI 0.2 components with `cargo-component` → `examples/<name>/target/wasm32-wasip1/release/*.wasm` (gitignored). The host's `bootstrap_docs`/`bootstrap_demo` read these paths. |
| `build-js-runner.sh` | Builds the trusted **QuickJS runner** component (`examples/js-runner/`) for the server-side JavaScript tier ([ADR-0024](../spec/decisions/0024-js-scripting-embed-interpret.md)) → `examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm`. The host stores a `text/javascript` verb's source and *interprets* it through this one shared runner (no per-upload compilation). Kept separate from `build-examples.sh` because the `rquickjs` build fetches a WASI SDK + compiles QuickJS from C. Needs `cargo-component`; set `RESTACT_JS_RUNNER_WASM` to override the bootstrap path. |
| `seed-docs.sh` | Seeds a **running** host over the REST API (the dogfooding path; ADR-0023): `PUT`s each `docs/*.md` as object data at `/v1/docs/<name>` and uploads the markdown renderer on `docs:renderHTML` (`produces=text/html`). Builds `render-html` first if needed. |
| `render-draft.sh` | Renders the Internet-Draft (`spec/…-00.md` → `.xml` → `.txt` + `.html`) via `kramdown-rfc` and `xml2rfc`. Output is gitignored. |

## Tests (black-box, exit non-zero on failure)

| Script | Covers |
|---|---|
| `spike-smoke.sh` | The security spine end-to-end (~77 assertions): invocation, limits, routing/taxonomy, the upload allow-list, composition, auth, idempotency, async ops, discovery/OPTIONS, and the declared data-properties. |
| `conformance-test.sh` | The full black-box [conformance suite](../conformance/) (47 checks) run against **both** the in-process and process-isolation backends. |
| `auth-test.sh` | Authentication + authorization: HS256 bearer tokens, MOO `public`/`owner` policy, runs-as-caller ([ADR-0017](../spec/decisions/0017-auth-depth-reference-host.md)). |
| `persistence-test.sh` | Durable content-addressed store: an uploaded verb + its module survive a host restart ([ADR-0016](../spec/decisions/0016-persistence-content-addressed-store.md)). |
| `quota-test.sh` | Per-tenant invocation/compute quotas, fail-closed ([ADR-0016](../spec/decisions/0016-persistence-content-addressed-store.md)). |
| `isolation-test.sh` | The per-request process-isolation backend (`RESTACT_ISOLATION=process`, [ADR-0019](../spec/decisions/0019-process-isolation-backend.md)). |
| `bench-invoke.sh` | Informational micro-benchmark of the invocation hot path (ApacheBench). **Not** pass/fail. |

The conformance suite is the executable definition of "compliant"; the others target the reference
host specifically. Extend `spike-smoke.sh` (fast, local) and the conformance suite whenever observable
behavior changes — both must stay green on both executor backends.
