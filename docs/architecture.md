# Architecture

This page maps the repository layout, the host's modules, and the execution and capability model.
[Request lifecycle](architecture/request-lifecycle.md) follows a request.

## Repository layout (components)

REST:ACT is a protocol *and* a Rust reference implementation. The repo is organized so the
protocol artifacts (spec, contract, schema, conformance) are independent of the particular server
that implements them.

| Path | Component | Role |
|---|---|---|
| `spec/` | **Decisions** | Maintainer design notes. The protocol specification (the draft, concepts, registries) lives in [restact/restact](https://github.com/restact/restact). |
| [`wit/`](../wit/) | **Contract** | The `rest-act:plugin@0.1.0` WIT world — the host/guest interface every verb implements. |
| [`openapi/`](../openapi/) | **Description format** | The `x-restact` OpenAPI 3.1 extension for describing verbs (kind, binding, capabilities, call graph), plus a strict JSON Schema and a validator. |
| [`host/`](../host/) | **Reference server** | The Rust implementation: axum HTTP layer + Wasmtime executor. The management and invocation planes. |
| [`sdk/`](../sdk/) | **Guest SDK** | `restact-sdk` (`sdk/rust/`), the Rust crate for *writing* verbs, plus guidance for other languages. |
| [`examples/`](../examples/) | **Sample verbs** | `word-count` (function), `summarize` (action + composition), and the test verbs the black-box suites use. |
| [`conformance/`](../conformance/) | **Conformance suite** | A black-box runner that drives *any* compliant server and is the executable definition of "compliant". |
| [`examples/playground/`](../examples/playground/) | **Playground** | A static page that calls a host across origins (`make playground`); the host serves no website. |
| [`scripts/`](../scripts/) | **Dev/test scripts** | Bootstrap, builds, and the black-box test suites. See [Development](development.md). |

## The host (`host/src/`)

The reference server has two planes — a **management plane** (deploy and configure verbs) and an
**invocation plane** (run them) — layered over a small set of pluggable subsystems.

```
                       ┌─────────────────────────────────────────────┐
   HTTP request  ───▶  │  server/  (axum: routing, dispatch, errors)  │
                       │   • /healthz, /readyz                        │
                       │   • /.well-known/restact  (discovery)        │
                       │   • /act/modules           (upload/deploy)    │
                       │   • /act/<obj>:<verb>      (invoke)           │
                       │   • /act/<obj>:<verb>/<prop> (code/policy/…)  │
                       │   • /operations/{id}      (async)            │
                       └───────┬───────────────┬───────────┬─────────┘
                               │               │           │
                    ┌──────────▼──┐   ┌─────────▼────┐  ┌───▼─────────┐
                    │ registry.rs │   │  policy.rs   │  │  quota.rs   │
                    │ verb lookup │   │ auth.rs      │  │ per-tenant  │
                    │ + binding   │   │ authorization│  │ caps        │
                    └──────┬──────┘   └──────────────┘  └─────────────┘
                           │
                ┌──────────▼───────────┐        ┌──────────────────────┐
                │  executors.rs (seam) │───────▶│  store.rs (Store)     │
                │   ├ wasm_exec.rs     │        │   ├ MemStore (ephemeral)│
                │   │  in-process      │        │   └ FsStore (durable,   │
                │   └ process_exec.rs  │        │      content-addressed) │
                │      worker subproc  │        └──────────────────────┘
                └──────────────────────┘
```

### Core modules

The table covers the core modules and the security-relevant ones. It is not an exhaustive list of `host/src/`.

| Module | Responsibility |
|---|---|
| **`lib.rs`** | The **library crate root**: the `run`/`run_default` entry points and `HostBuilder` (the embedding boundary — [Embed restactd in a Rust app](building-applications.md)), the curated `pub use` block and the re-exports of the modules below. **`main.rs`** is a thin binary that calls `restactd::cli::main()`, which runs the `--help`, `--version`, `healthcheck`, `checkpoint`, `restore`, `reown`, `audit ancestry` and `token mint` commands to completion and otherwise calls `restactd::run_default()`. See [HTTP surface](architecture/subsystems/http-surface.md). |
| **`server/`** | The axum HTTP layer: `serve.rs` (the boot sequence and graceful shutdown), `router.rs` (the route table, `/healthz` and `/readyz`), `middleware.rs` (body limit, the `http.server` span, CORS), `dispatch.rs` (`handle_act`, the `GET /act` listing, preconditions, accessor dispatch) and `access_log.rs`. Discovery, the `:verb/{code,policy,meta,props}` management plane and async operations are the per-concern handler modules `discovery.rs`, `management.rs`, `invoke.rs`, `data_plane.rs`, `object_list.rs` and `registrations.rs`. RFC 9457 problem mapping lives in `http_util.rs`, runner registration and startup wiring in `bootstrap.rs`, and the seed manifests in `seed.rs`. |
| **`boot.rs`**, **`edge_auth.rs`**, **`sse.rs`** | `boot.rs` turns the process environment into running backends (env parsing, the data-dir lock, coordinator selection, `open_backends`, the `fatal_*` boot refusals). `edge_auth.rs` is the per-request identity chain. `sse.rs` is SSE detection, framing and `sse_subscribe`. |
| **`custom_routes.rs`**, **`worker.rs`**, **`demo.rs`** | `custom_routes.rs` is the embedder route surface (`RouteContext`, `RouteResponse`, `RouteHandler`, the `custom_route_handler` adapter). `worker.rs` is the `RESTACT_WORKER` subprocess side of process isolation. `demo.rs` is `configure_host`, the example and demo content wiring. |
| **`wasm_exec.rs` + `wasm_exec/`** | `WasmtimeExecutor`. **One execution path** — every verb is a wasip2 **component** (`bindgen!` on the superset `plugin-object-compose-event-llm-http-handler` WIT world). Owns fuel/epoch/memory limits, composition (shared budget, runs-as-caller), the gated `object`/`event`/`identity` capabilities, and data-property enforcement. **Native (host-implemented) verbs** are a `DeployedVerb` kind `invoke_core` dispatches to a Rust fn via `wasm_exec/native.rs`'s `NativeCtx` — the trusted analogue of the sandbox host state, reusing the same capability cores. The **JavaScript/Python tiers** register a shared QuickJS / monty **runner** component and *interpret* the stored source under the same limits/capabilities (no per-upload compilation). |
| **`registry.rs`** | Verb resolution, keyed on `(object-path-pattern, verb)` with an ancestor walk. `Binding` = Entity (`{id}`) / Collection / Unbound. A `DeployedVerb` carries the component `hash` (or, for a script verb, the shared runner + a `source_sha256`; or a `native` handle), `imports`, `allowed_calls`, and the `PropertyDef` declarations. Native verbs are defaults registered by the embedder. |
| **`store.rs`** | The `Store` trait: `MemStore` (ephemeral) and the durable `FsStore` (content-addressed `blobs/`, `deployments.json`, `registrations.json`, `grants.json`, a `format.json` layout stamp, all under `<data-dir>/store/`, per-object attribute `state/` + the `objects.log` path index, an append-only log in `object_log.rs`; `@shared/<def-path>` keys hold `shared`-scoped properties). The ordered `query(prefix/order_by/predicate/cursor)` primitive backs `GET /act` + the native `query` capability — a default scan on Mem/Fs, an indexed SQL query on PostgreSQL (`pg/store.rs`, feature `postgres`). Binary **object values** reuse the blob store via a `$blob` attribute reference. |
| **`policy.rs`** | Authorization via canonical subject matchers (`public`/`owner`/`sub:`/`role:`/`group:`/`scope:`/`claim:`/`prop:`, plus the verb-policy-only `readers:<path>` and `inherited`, only in an object `read` list). Verb policy actions (`read`/`execute`/`write`) are OR-lists of matchers, as are per-property ACLs and object `$policy`. A verb deployed through `POST /act/modules` is born owner-only for every action; an object without a `$policy` is read, written and deleted by its owner only, and one that `anonymous` owns is public-read. See [Capability confinement](architecture/subsystems/capability-confinement.md). |
| **`auth.rs`** | The ordered identity chain → `Principal`: trusted forwarded-identity header + HS256 JWT. Absent secret → anonymous-only. |
| **`oidc.rs`** | Generic OIDC/JWKS verification of a forwarded RS256/ES256 bearer JWT: alg pinned from the JWK, audience mandatory, `iss`/`aud`/`exp`/`nbf`/`iat` fail-closed; JWKS fetched over HTTPS behind an injectable seam (TTL-cached, throttled, run off-reactor). Consulted between the trusted header and HS256. |
| **`quota.rs`** | Per-tenant fuel, call and egress (`egress_calls`, `egress_bytes`, `egress_wall_ms`) quotas, fail-closed — lifetime cumulative or windowed (`RESTACT_QUOTA_WINDOW_SECS`); names the tripped dimension + window rollover for the 429. The object-count and storage-bytes caps are held by the store (`Store::object_cap`), not here. |
| **`executors.rs`** | The `Executor` trait — the seam that lets the same verb run in-process or via process isolation. |
| **`process_exec.rs`** | The process-isolation backend: a worker subprocess carrying the full principal (`RESTACT_ISOLATION=process`). |
| **`sync.rs`** | Small synchronization helpers used across the planes. |
| **`egress.rs`** | The mediated outbound call (`RouteContext::mediated_call`, feature `mediated-egress`): one bounded request through a connector object, with the owner's secrets spliced in host-side. Reachable only from embedder routes. See [HTTP surface](architecture/subsystems/http-surface.md). |
| **`origin_guard.rs`** | The `Host` allowlist, the cross-origin request check and the non-loopback bind interlock. |
| **`grants.rs`** | The delegation grants API (`/act/tokens/grants`), the token exchange, and client-actor code redemption. Answers 404 while `delegated-tokens` is not advertised. |
| **`delegation.rs`** | The delegation record that rides beside a delegated principal, and the two refusals every edge draws from it. |
| **`sub_tokens.rs`** | Path-scoped sub-tokens: minting (`POST /act/tokens/sub`) and the deny-only gate consulted at every `/act` entry point. |
| **`secrets.rs`** | The external secrets backend seam. A value is written only by the server's `seal` verb (`server/seal.rs`). No verb or response ever resolves one; the mediated-egress splice and webhook verification are the only resolvers. |
| **`llm.rs`** | The `llm` typed connector's dispatch, sent through the same `egress.rs` machinery as the mediated call. |
| **`events.rs`** | The in-memory event bus: a bounded ring per topic for replay, plus a broadcast channel for live SSE fan-out. |
| **`checkpoint.rs`** | Durable checkpoints (`POST /admin/checkpoint`, off unless `RESTACT_ADMIN_CHECKPOINT` is set) and the `@host/checkpoint` events. |
| **`mcp_facet.rs`** | The optional remote MCP facet at `/mcp` (`RESTACT_MCP=1`): a stateless Streamable HTTP server on the host's own router. |

## Execution & capability model

Every verb runs as a sandboxed WebAssembly guest. There is **no ambient authority**: a verb can
only reach capabilities its WIT world *imports*.

- **Substrate.** [Wasmtime](https://wasmtime.dev) (Cranelift), running WASI 0.2 Component Model
  components. Components are validated and content-addressed at upload; a cached `InstancePre` is
  reused per invocation under a pooling allocator.
- **The worlds (capability manifest).** A verb targets `plugin` (the `host` interface: `log` and `api-root`), `plugin-compose`
  (adds gated `compose.invoke`), `plugin-object` (adds gated `object` data access), or
  `plugin-object-compose` (both). The `identity` import comes with the object worlds; `event` and
  `llm` have their own worlds. The host binds the superset world. The world *is* the declaration: the host links a
  gated interface only for a verb that imports it, and Wasmtime wires only declared imports — so
  deny-by-default falls out for free. See [`wit/`](../wit/) and
  [Authoring Verbs](authoring-verbs.md#the-worlds).
- **Native verbs & embedding.** Beside uploaded components, a `DeployedVerb` may be backed by a
  **host Rust function** — a
  TCB verb the embedding application registers through `HostBuilder`, resolved/composed/run-as-caller
  exactly like any verb (it consumes no fuel; it's trusted). This is how a platform exposes its own
  privileged primitives (an indexed cross-user query, a media transform) as composable verbs that
  untrusted uploads may call but not bypass. See [Embed restactd in a Rust app](building-applications.md).
- **Object-data capability.** The `object` interface (`get`/`set` on the bound object's declared
  data properties) is ACL- and scope-aware and attenuated like `compose`; the decision logic is the pure
  `prop_read`/`prop_write_check`. The bare-object **data plane** (`GET`/`PUT /act/<obj>`) is the same
  data viewed as the object's representation.
- **Resource limits (the triad).** Epoch interruption (wall-clock → `504`; time a verb spends sleeping or waiting on a WASI clock counts), fuel (deterministic
  CPU → `429`), and a `ResourceLimiter` (memory → `507`; the limit is the total across all of a verb's linear memories, and tables are capped by their total element count). These are normative regardless of which
  executor backend runs the verb.
- **Import allow-list.** At upload the host inspects the component's imports and refuses anything
  outside the world (e.g. a verb importing `wasi:sockets` is rejected `403 disallowed-import`).
- **Script tiers (interpreted, not compiled).** A `text/javascript` upload is stored as the
  verb's *source* and **interpreted** at invoke time by one trusted, shared QuickJS **runner**
  component the host ships: the
  host frames the stored script + request input into the runner's `invoke(payload)`, and the runner
  bridges the host capabilities (`log`, `apiRoot`, `compose`, `obj.get`/`set`/`getAt`) to JS globals — so a JS
  verb has the same behaviors, gating, and limits as a wasm verb. There is no per-upload compilation
  (no compiler attack surface), and no second execution path: the runner is itself a component. A `text/x-python` upload is interpreted the same way by a shared monty runner component, with `log`, `api_root`, `compose`, `publish`, `obj`, `caller` and `llm` bridged to the matching imports.

### Composition

A `plugin-compose` verb may invoke another verb via `compose.invoke` (by route id, resolving up
the tree). The host mediates every edge, deny-by-default:

1. **Declared call graph** — every callable edge is declared at deploy time (`?calls=a,b`) and its kind is
   recorded when the caller is written; undeclared edges are refused before execution, a function-kind edge whose
   target became an action is refused until the caller is written again, and the graph is statically auditable.
2. **Authority attenuates, never escalates** — the callee runs with a *subset* of the caller's
   authority (consistent with runs-as-caller).
3. **One shared budget** — the entire call tree debits a single resource pool (the primary
   denial-of-wallet defense). A callee that traps hands its stale fuel reading back to the pool so the caller
   can catch the error; the tree is then bounded by its wall, fan-out and depth, and the tenant's quota is
   charged each trapped frame up to a per-nanosecond ceiling on its run time.
4. **Bounds** — max depth, max fan-out, and host-side cycle detection (depth over the bound,
   a cycle, and fan-out over the bound each answer `508 composition-cycle`).
5. **Side-effect rule** — functions chain freely; actions chain only when declared.
6. **Cross-server composition** is just REST:ACT calling REST:ACT over HTTP — the protocol is
   recursive.

### Identity: runs-as-caller

A verb runs with the **caller's** principal. The invariant:

> A verb's effective authority = caller's permissions ∩ the verb's declared capabilities ∩ the
> target's policy.

Cost is charged to the caller. A verb may opt into running with its **owner's** subject-only
authority instead (setuid-style, `?runs_as=owner`) — the execute check still runs against the real
caller, billing stays the caller's, and it's the deliberate exception for a privileged primitive a
platform exposes.

## Storage

The `Store` trait abstracts persistence. `RESTACT_DATA_DIR` selects the durable `FsStore`;
without it the host uses the ephemeral `MemStore`.

The filesystem store's files live in `<data-dir>/store/`, the only part of the data directory an
isolation worker opens. Files only the server process uses stay at the data-directory root:
`locks/data-dir.lock`, `snapshots/`, `RESTORE-IN-PROGRESS.json`, `webhook-replay.log` and
`identity.key`. The names
below are relative to `store/` unless they say otherwise.

- **`blobs/`** — content-addressed component/module bytes, original source and binary object values (dedup by hash); a data blob is deleted when nothing references it.
- **`blob-refs/`, `blob-pins/`** — derived reference counts and pending-write pins for `blobs/`; rebuilt at boot, not in snapshots.
- **`deployments.json`** — the verb registry (route id → binding, kind, code hash, policy, call
  graph).
- **`registrations.json`** — schedules and topic subscriptions.
- **`grants.json`** — delegation grants.
- **`webhook-replay.log`** (data-directory root, not in `store/`) — the webhook replay guard: one fixed-size record per accepted delivery identity, appended and `fdatasync`ed before the response, compacted when it doubles. Boot drops expired and torn records; pending claims are not stored, so a restart forgets them. It is created at the first accepted identity. A reset leaves it in place; a live snapshot copies it after `state/`, so a delivery that commits during the copy may be missing from the snapshot, and its identity is copied after its effect, so only a delivery caught between its commit and its identity append can replay after a restore; a restore of a snapshot without it starts an empty guard. PostgreSQL keeps the same identities in the `webhook_replay` table, timed by the database's clock.
- **`format.json`** — the layout stamp the host checks before it loads the store.
- **`page-token.key`** — the 32-byte key (mode 0600) that seals listing page tokens and verb query
  cursors. The server creates it at first boot; checkpoints do not copy it. On
  PostgreSQL it is the `host_keys` row `page-token`.
- **`identity.key`** (data-directory root, not in `store/`) — the 32-byte key (mode 0600) that
  derives pairwise caller identifiers. Checkpoints never copy it and isolation workers never open it.
  On PostgreSQL it is the `host_keys` row `identity`.
- **`identity.key-id`** — the id of the key this store's data was written under; checkpoints carry it,
  so a restore beside a different key refuses to start. On PostgreSQL it is the `host_keys` row
  `identity-id`.
- **`identity.mode`** — whether this store's data was written under pairwise or real identifiers;
  checkpoints carry it, and a boot whose disclosure setting disagrees refuses to start. On PostgreSQL it
  is the `identity_mode` row.
- **`locks/stripe.key`** — under `RESTACT_ISOLATION=process`, the 32-byte seed (mode 0600) that
  keys the hash mapping a storage key to its write-lock stripe. The server creates it at first
  boot and isolation workers load it, so every process on the directory maps a key to the same
  stripe. Without process isolation, and on PostgreSQL, the host draws a random seed per process
  and writes no file.
- **`state/`** — per-object attribute state written by verbs through the data-property ABI;
  `@shared/<def-path>` keys hold `shared`-scoped properties. An `objects.log` path index backs
  the ordered listing.

Two data-plane enablers sit on this store:

- **The query primitive (collections).** An ordered (by a property value), prefix-scoped,
  predicate-filtered, keyset-paginated read that backs `GET /act` object listing and the native `query`
  capability (ACL-filtered above the store, so listing ⊆ readable); a verb's query prefix outside the listing grammar fails the invocation with `invalid-input` before any store read. It takes a page's sort keys
  first (`Store::page_keys`) and the records a few MiB at a time (`Store::load_rows`), so it does not
  hold every row it examines at once. A default scan on Mem/Fs; a real indexed SQL query with a
  `(order, path)` keyset on PostgreSQL.
- **Binary object values.** A property whose value is binary (an avatar, post media) stores the bytes
  in the content-addressed blob store and keeps a small `$blob` reference in the attribute map — so
  the per-object size cap and whole-map rewrite apply only to the reference, not the media. Served
  back with the stored `Content-Type` + an opaque `ETag`; read by verbs via `get-bytes`.

The active-active **PostgreSQL backend** (feature `postgres`, `RESTACT_DATABASE_URL`) is a third `Store` letting N stateless nodes share one
database. Durability survives restart: an uploaded verb and its compiled module are re-loaded from the
store (verified by `scripts/checkpoint-test.sh`).

## Executor abstraction & portability

The host does not hard-wire in-process Wasmtime. The `Executor` seam (`executors.rs`) lets the
*same* component run in-process (`wasm_exec.rs`) or under per-request process isolation
(`process_exec.rs`, `RESTACT_ISOLATION=process`), with identical observable behavior — proven by
running the full conformance suite against both backends. A verb's declared limits are normative regardless of backend.

> **Worker stdout is sacred.** On the `RESTACT_WORKER` subprocess path, only the response goes to
> stdout; all diagnostics use stderr. See [Development → Conventions](development.md#conventions--constraints).

## Conformance & optionality

The protocol is a **small mandatory core + independently-advertised optional features**. A host
advertises what it supports in `service.features` of the discovery document; a client never
assumes an unadvertised feature, and a verb may require a feature (the host returns `501` if it
can't satisfy it). The [conformance suite](../conformance/) gates each check on the discovery
document — so the same suite validates a thin stateless gateway and a full transactional world
server.
