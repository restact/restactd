# Reference host

`restactd` — the Rust reference server (axum + Wasmtime). It implements the REST:ACT protocol:
a **management plane** (upload, the `:verb/{code,policy,meta,props}` sub-resources, discovery), an
**invocation plane** (run a verb as `GET` function / `POST` action, under hard limits, with
composition and runs-as-caller), and the bare-object **data plane** (`GET`/`PUT /v1/<obj>` — the
noun). Verbs can read and write that object data through the gated `object` capability
([ADR-0023]). It can also serve the static [site](https://github.com/stackumi/restactd/tree/main/site) same-origin — including the project's
docs, rendered live by the `docs:renderHTML` verb — opt-in via `RESTACT_BUILTIN_SITE=1`
([ADR-0106]); off by default.

## Run

```sh
cargo run -p restactd          # serves the API on http://127.0.0.1:8080
curl localhost:8080/healthz
```

Configuration is by environment variable (all optional):

| Var | Effect |
|---|---|
| `RESTACT_DATA_DIR` | Durable filesystem store (content-addressed blobs + `deployments.json` + per-object `state/`, all under `<data-dir>/store/`). Absent → in-memory, ephemeral. |
| `RESTACT_JWT_SECRET` | Enable HS256 bearer auth. Absent → anonymous-only. |
| `RESTACT_TRUSTED_IDENTITY_HEADER` (+ `_ROLES_HEADER` / `_SCOPES_HEADER`) | Trust a perimeter proxy's forwarded-identity header as the principal, consulted **before** the bearer path ([ADR-0026], Phase 1 — no signature). **Only safe when restact is reachable *only* via that proxy and it strips client-supplied copies.** Absent → off. |
| `RESTACT_ISOLATION=process` | Run each invocation in an isolated worker subprocess ([ADR-0019]); requires `RESTACT_DATA_DIR`. |
| `RESTACT_DEMO_WASM` | Path to a demo component bootstrapped on startup. |
| `RESTACT_JS_RUNNER_WASM` | The shared QuickJS runner component for the `text/javascript` tier ([ADR-0024]). Default the built `examples/js-runner` path; absent → no JavaScript tier (discovery omits it; `PUT text/javascript` → 415). |
| `RESTACT_DOCS_DIR`, `RESTACT_RENDER_WASM` | `bootstrap_docs` seeds the listed docs pages (`SEEDED_DOCS` in host/src/bootstrap.rs) as object data and deploys `docs:renderHTML` if the renderer wasm is present (ADR-0023); else skipped. |
| `RESTACT_SITE_DIR` | Static-site root (default `site`) — where the site's files are read from when it's on, and where the example-verb bootstrap finds `examples/` in every mode. |
| `RESTACT_BUILTIN_SITE` | Set `1`/`true` to mount the built-in static site + the `repo_doc` in-repo-docs fallback ([ADR-0106]). Off by default; stock binary only — an embedding binary uses `HostBuilder::with_builtin_site()` instead. |
| `RESTACT_QUOTA_FUEL`, `RESTACT_QUOTA_CALLS` | Per-tenant quota caps. |

## Source map (`src/`)

| Module | Responsibility |
|---|---|
| `main.rs` | HTTP layer: routing/dispatch (`handle_v1`), discovery, the verb-property management plane, async operations, RFC 9457 error mapping, static-site + in-repo doc serving, verb bootstrap. |
| `wasm_exec.rs` | `WasmtimeExecutor`. **One execution path** — every verb is a wasip2 **component** (`bindgen!` on the superset `plugin-object-compose` WIT world). Fuel/epoch/memory limits, composition, the gated `object` data capability (`get`/`set`/`get-at`, deadlock-safe), and data-property enforcement (`prop_read`/`prop_write_check`). The **JavaScript tier** ([ADR-0024]) registers a shared QuickJS runner: a `text/javascript` verb's stored source is framed with the request input and *interpreted* under the same limits/capabilities (no per-upload compilation). |
| `registry.rs` | Verb resolution — keyed on `(object-path-pattern, verb)` with an ancestor walk; `Binding` Entity/Collection/Unbound. A `DeployedVerb` carries the component `hash` (for a `text/javascript` verb, the shared runner + a `source_sha256` for the stored script, [ADR-0024]), `imports`, `allowed_calls`, `PropertyDef` declarations + capability grants; `resolve_property` (declaration + owner + def-path) backs the data plane and `get-at`. |
| `store.rs` | The `Store` trait: `MemStore` (ephemeral) and durable `FsStore` (under `<data-dir>/store/`: blobs, deployment records, per-object attribute state incl. `@shared/` keys). |
| `policy.rs` | Authorization: the MOO `public`/`owner` verb policy + canonical subject matchers (`role:`/`scope:`/`claim:`…) for per-property ACLs. |
| `auth.rs` | HS256 bearer-JWT verification → `Principal`. |
| `quota.rs` | Per-tenant quotas (fuel + invocation count). |
| `executors.rs` | The `Executor` trait seam (lets a process/microVM/cloud backend replace the in-process one without touching the HTTP layer). |
| `process_exec.rs` | The process-isolation `Executor` backend ([ADR-0019]): a worker subprocess over a small wire protocol. |

The host is the stable target the [conformance suite](https://github.com/stackumi/restactd/tree/main/conformance) asserts against, and the
design decisions behind it are recorded in [`spec/decisions/`](https://github.com/stackumi/restactd/tree/main/spec/decisions) (indexed in its README). For the full developer workflow see [`CLAUDE.md`](https://github.com/stackumi/restactd/blob/main/CLAUDE.md).

[ADR-0019]: https://github.com/stackumi/restactd/blob/main/spec/decisions/0019-process-isolation-backend.md
[ADR-0024]: https://github.com/stackumi/restactd/blob/main/spec/decisions/0024-js-scripting-embed-interpret.md
[ADR-0026]: https://github.com/stackumi/restactd/blob/main/spec/decisions/0026-frontend-agnostic-identity-seam.md
[ADR-0106]: https://github.com/stackumi/restactd/blob/main/spec/decisions/0106-builtin-site-off-by-default.md
