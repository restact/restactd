# CLAUDE.md

Guidance for working in this repo. See [`README.md`](README.md) for the pitch and
[`spec/concepts.md`](spec/concepts.md) for the conceptual model.

## What this is

**REST/ACT** — a protocol (and Rust reference implementation) that extends REST so clients invoke
sandboxed WebAssembly **verbs** over HTTP: `GET /v1/obj:fn` (function, safe/cacheable) and
`POST /v1/obj:action` (side-effecting). Verbs are capability-confined, metered (fuel/epoch/memory),
compose under one shared budget, run-as-caller, and — via the gated `object` capability (ADR-0023) —
**act on the server-side data of the object they're bound to** (`get`/`set`/`get-at`, ACL- and
scope-aware); that data is also a plain noun (`GET`/`PUT /v1/<obj>`). The threat model is
**untrusted, possibly malicious uploads** from day one.

## Toolchain gotchas (read first)

- **The pinned toolchain is in `rust-toolchain.toml`** (stable + `wasm32-wasip2`).
- **The host binds `127.0.0.1:8080`.** Only one instance at a time; `pkill -f target/debug/restact-host`
  before restarting. Run it in the background when you need it to persist across steps.
- **Guests build with `cargo-component`** (target `wasm32-wasip2`); `examples/` and `sdk/` are
  **excluded from the Cargo workspace** (the workspace is just `host` + `conformance`).
- **AssemblyScript** examples compile with `npx assemblyscript` (no global install) — see
  `scripts/build-as-examples.sh`; output lands in `examples/as-build/` (gitignored).
- **Spec rendering** (`scripts/render-draft.sh`) needs `kramdown-rfc` (a Ruby gem) and `xml2rfc` in a
  venv built from Homebrew python (the pyenv python here lacks `blake2`). The rendered
  `spec/*.{xml,html,txt}` are **gitignored build artifacts** — regenerate, don't hand-edit.
- **`curl` + bound-verb routes:** `{id}` must be passed with `-g` (globoff) or URL-encoded as
  `%7Bid%7D`, else curl's glob expansion mangles it.

## Build / run / test

```sh
cargo build -p restact-host
cargo run   -p restact-host                              # serves :8080 (site + API)
python3 openapi/scripts/validate.py                      # x-restact schema + examples + docs

./scripts/spike-smoke.sh        # ~77 black-box assertions; builds+starts its own host
./scripts/conformance-test.sh   # full conformance suite, run twice (in-process + process-isolation)
./scripts/auth-test.sh ./scripts/persistence-test.sh ./scripts/quota-test.sh ./scripts/isolation-test.sh
./scripts/build-examples.sh     # build the Rust example verbs (render-html, obj-probe, …) via cargo-component
./scripts/build-as-examples.sh  # compile the AssemblyScript example verbs (needs Node/npx)
./scripts/seed-docs.sh          # over REST: PUT docs/*.md as object data + deploy docs:renderHTML
./scripts/render-draft.sh       # regenerate the Internet-Draft (.txt/.html)
```

Host **env vars**: `RESTACT_DATA_DIR` (durable `FsStore`; absent → in-memory, ephemeral),
`RESTACT_JWT_SECRET` (enable HS256 bearer auth; absent → anonymous-only), `RESTACT_ISOLATION=process`
(per-request worker isolation, requires `RESTACT_DATA_DIR`), `RESTACT_DEMO_WASM` (demo bootstrap path),
`RESTACT_AS_EXAMPLES_DIR` (default `examples/as-build`; bootstraps the AS examples if present),
`RESTACT_DOCS_DIR` (default `docs`) / `RESTACT_RENDER_WASM` (default the built `render-html` path) —
`bootstrap_docs` seeds `docs/*.md` as object data and deploys `docs:renderHTML` if the renderer wasm
is present (ADR-0023), else skips,
`RESTACT_SITE_DIR` (default `site`), `RESTACT_QUOTA_FUEL` / `RESTACT_QUOTA_CALLS` (per-tenant
cumulative caps; enforced on both backends — fuel is debited under isolation too, ADR-0022),
`RESTACT_BIND` (bind address, default `127.0.0.1:8080`; set `0.0.0.0:8080` to expose),
`RESTACT_REQUEST_TIMEOUT_MS` (outer HTTP request timeout, default 60000; 0 disables),
`RESTACT_MAX_INFLIGHT` (global in-flight request cap, default 256; 0 disables),
`RESTACT_WORKER_TIMEOUT_MS` (process-isolation worker kill deadline, default 30000).

## Architecture (`host/src/`)

- **`main.rs`** — axum HTTP layer: routing/dispatch (`handle_v1`), discovery (`/.well-known/restact`),
  the `:verb/{code,policy,meta,props}` management plane, the bare-object **data plane** (`GET`/`PUT
  /v1/<obj>` — the noun, ADR-0023), per-verb `produces` response content-type, async operations,
  RFC 9457 error mapping, the static site + curated in-repo doc serving, and verb bootstrap
  (`bootstrap_demo` / `bootstrap_examples` / `bootstrap_docs`).
- **`wasm_exec.rs`** — `WasmtimeExecutor`. **Two execution paths under the same limits:** wasip2
  **components** (`bindgen!` on the superset `plugin-object-compose` WIT world) and plain **core
  modules** via the tiny `restact` byte ABI (browser-compiled AssemblyScript; leaf-only, no compose).
  Fuel/epoch/memory limits, composition (shared budget, runs-as-caller), the gated `object` data
  capability (ADR-0023: `get`/`set`/`get-at`, deadlock-safe snapshot+merge), and the data-property
  enforcement shared with the core `attr_*` ABI (`prop_read`/`prop_write_check`: scope/`final`/ACL).
- **`registry.rs`** — verb resolution: keyed on `(object-path-pattern, verb)` with an ancestor walk;
  `Binding` = Entity (`{id}`) / Collection / Unbound; `VerbCode` = `Component | Module`; carries the
  `PropertyDef` declarations and `granted_compose`/`granted_data` grants. `resolve_property` walks the
  ancestry to find a property's declaration + owner + def-path (for the data plane and `object.get-at`).
- **`store.rs`** — `Store` trait: `MemStore` (ephemeral) and durable `FsStore` (content-addressed
  `blobs/`, `deployments.json`, per-object attribute `state/`; `@shared/<def-path>` keys hold
  `shared`-scoped properties).
- **`policy.rs`** — verb policy is the MOO `public`/`owner` subset; **canonical subject matchers**
  (`public`/`owner`/`sub:`/`role:`/`scope:`/`claim:`) back per-property ACLs. `auth.rs` = HS256 JWT →
  `Principal`. `quota.rs` = per-tenant quotas. `executors.rs` = the `Executor` trait seam.
  `process_exec.rs` = the process-isolation backend (worker subprocess; carries the full principal).

**`conformance/`** is a black-box suite that gates each check on the discovery document's advertised
features and runs against any compliant server.

## Conventions & constraints

- **Frozen contract.** The WIT world `rest-act:plugin@0.1.0` (`wit/world.wit`) is frozen — don't
  break it. New capabilities are added **additively** in the same package (e.g. `wit/object.wit`'s
  `object` interface + `plugin-object`/`plugin-object-compose` worlds, ADR-0023) so existing
  components keep linking; `world.wit` itself stays byte-unchanged. The host binds the superset world.
- **x-restact schema** (`openapi/x-restact-extension.schema.json`) is strict (`additionalProperties:
  false`); extend via new `$defs`, then `python3 openapi/scripts/validate.py`.
- **Decisions** live in `spec/decisions/` (ADRs 0001–0023); deferred work in `DEFERRED.md`. When you
  make a non-obvious design decision, add/extend an ADR.
- **Worker stdout is sacred:** in the `RESTACT_WORKER` subprocess path, only the response goes to
  stdout — all diagnostics use `eprintln!` (stderr). Don't `println!` on that path.
- **Optional features are discovery-gated** and advertised in `service.features`; a verb may require a
  feature and the host returns `501` if unsupported. Keep new features optional + advertised.
- Tests are the source of truth: extend `scripts/spike-smoke.sh` (fast, local) and the conformance
  suite when you change observable behavior; both must stay green on **both** executor backends.
