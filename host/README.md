# Reference host

`restact-host` — the Rust reference server (axum + Wasmtime). It implements the REST/ACT protocol:
a **management plane** (upload, the `:verb/{code,policy,meta,props}` sub-resources, discovery) and an
**invocation plane** (run a verb as `GET` function / `POST` action, under hard limits, with
composition and runs-as-caller). It also serves the static [site](../site/) same-origin.

## Run

```sh
# (work around the broken rustup shim)
export PATH="$(dirname "$(rustup which cargo)"):$PATH"
cargo run -p restact-host          # serves http://127.0.0.1:8080
curl localhost:8080/healthz
```

Configuration is by environment variable (all optional):

| Var | Effect |
|---|---|
| `RESTACT_DATA_DIR` | Durable filesystem store (content-addressed blobs + `deployments.json` + per-object `state/`). Absent → in-memory, ephemeral. |
| `RESTACT_JWT_SECRET` | Enable HS256 bearer auth. Absent → anonymous-only. |
| `RESTACT_ISOLATION=process` | Run each invocation in an isolated worker subprocess ([ADR-0019]); requires `RESTACT_DATA_DIR`. |
| `RESTACT_DEMO_WASM`, `RESTACT_AS_EXAMPLES_DIR` | Paths to bootstrap the demo / AssemblyScript example verbs on startup. |
| `RESTACT_SITE_DIR` | Static-site root (default `site`). |
| `RESTACT_QUOTA_FUEL`, `RESTACT_QUOTA_CALLS` | Per-tenant quota caps. |

## Source map (`src/`)

| Module | Responsibility |
|---|---|
| `main.rs` | HTTP layer: routing/dispatch (`handle_v1`), discovery, the verb-property management plane, async operations, RFC 9457 error mapping, static-site + in-repo doc serving, verb bootstrap. |
| `wasm_exec.rs` | `WasmtimeExecutor`. **Two execution paths under one set of limits:** wasip2 **components** (`bindgen!` on the frozen `plugin`/`plugin-compose` WIT world) and core **modules** via the tiny `restact` byte ABI (browser-compiled AssemblyScript). Fuel/epoch/memory limits, composition, and data-property enforcement. |
| `registry.rs` | Verb resolution — keyed on `(object-path-pattern, verb)` with an ancestor walk; `Binding` Entity/Collection/Unbound; `VerbCode` Component\|Module; carries `PropertyDef` declarations. |
| `store.rs` | The `Store` trait: `MemStore` (ephemeral) and durable `FsStore` (blobs, deployment records, per-object attribute state incl. `@shared/` keys). |
| `policy.rs` | Authorization: the MOO `public`/`owner` verb policy + canonical subject matchers (`role:`/`scope:`/`claim:`…) for per-property ACLs. |
| `auth.rs` | HS256 bearer-JWT verification → `Principal`. |
| `quota.rs` | Per-tenant quotas (fuel + invocation count). |
| `executors.rs` | The `Executor` trait seam (lets a process/microVM/cloud backend replace the in-process one without touching the HTTP layer). |
| `process_exec.rs` | The process-isolation `Executor` backend ([ADR-0019]): a worker subprocess over a small wire protocol. |

The host is the stable target the [conformance suite](../conformance/) asserts against, and the
design decisions behind it are recorded in [`spec/decisions/`](../spec/decisions/) (ADRs 0016–0020 are
the host-specific ones). For the full developer workflow see [`../CLAUDE.md`](../CLAUDE.md).

[ADR-0019]: ../spec/decisions/0019-process-isolation-backend.md
