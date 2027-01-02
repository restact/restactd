# HostBuilder — distilled API reference

Verified against `docs/building-applications.md` and `host/src/lib.rs`, `host/src/custom_routes.rs` /
`host/src/wasm_exec/native.rs`. This is the embedding surface (ADR-0052 Phase 3). It is a
0.x API: `NativeVerbSpec`, `RouteContext`, `RouteResponse`, `RouteError` are all
`#[non_exhaustive]` — construct with the provided constructor, then set fields.

## Crate + entry points

The `restactd` crate provides both the library and the stock binary. Point a
`path` dependency at the checkout’s `host/` directory or pin a Git dependency
to a commit.

```rust
restactd::run(builder: HostBuilder) -> Result<(), restactd::BootError>   // embed: your builder
restactd::run_default()             -> Result<(), restactd::BootError>   // stock extension set
```

`run(builder)` opens the configured backends (same `RESTACT_DATA_DIR` /
`RESTACT_DATABASE_URL` / isolation / auth env vars as the stock host), applies the builder,
bootstraps, and serves. `run_default()` is `run(configure_host())`. A refusal is logged once and
returned as the `BootError` (`exit_code()` 1); map it with `fn main() -> ExitCode`, not by returning
the `Result` from `main`, which prints a second `Error:` line.

Public items re-exported from `restactd`:
`HostBuilder`, `NativeCtx`, `NativeVerbSpec`, `NativeHandler`, `InvocationError`,
`ScriptTier`, `VerbKind`, `Limits`, `Policy`, `PropertyDef`, `Principal`, `PageTokenError`, `QueryObject`, plus
`RouteContext`, `RouteResponse`, `RouteError`, `RouteHandler` (defined in `custom_routes.rs`).
(`InvocationError` is a recent addition — on an older checkout without it, write handlers
as closures so the error type is inferred from the `NativeHandler` alias.)

## HostBuilder

```rust
HostBuilder::new() -> Self                        // Default; cheap to Clone (handlers are Arc)
  .register_native_verb(route: impl Into<String>, spec: NativeVerbSpec, handler: NativeHandler) -> Self
  .register_route(method: &str, path: impl Into<String>, handler: RouteHandler) -> Self
  .reserve_subject_prefix(prefix: impl Into<String>) -> Self   // ADR-0121
  .require_script_tier(tier: ScriptTier) -> Self   // JavaScript | Python: refuse to start without that runner
  .compile_child_exe(path: impl Into<PathBuf>) -> Self        // ADR-0164 D1: the binary re-executed as the compile child
  .secret_lookup(lookup: impl SecretLookup + 'static) -> Self // ADR-0087: your own source of secrets
```

- `route` is a REST:ACT route id (`"feed:candidates"`, `"users/{id}/avatar:get"`). Its verb name is camelCase
  (`[a-z][a-zA-Z0-9]*`), else the host refuses to start.
- `register_route` `method` is one of `GET`/`POST`/`PUT`/`PATCH`/`DELETE`/`HEAD`/`OPTIONS`;
  an unparseable or unsupported method (e.g. `CONNECT`/`TRACE`) is **warned to stderr and
  skipped**, never silently downgraded. `path` is an axum route pattern
  (`/.well-known/webfinger`, `/users/{id}`). A `path` at or under `/act` would
  shadow an object, so the host refuses to start and names it. A request carrying a credential that
  fails verification gets `401` before the handler runs.
- `compile_child_exe(path)`: uploaded Wasm is compiled in a child that is your binary re-executed (default: the running
  binary), so `main` must call `restactd::run` before it writes anything to stdout. A binary that cannot (a test
  harness) names one that can, such as the stock `restactd`. The path is resolved once at boot, an unresolvable path
  refuses boot, and a binary that gives no probe answer refuses boot.
- **Script runners:** Cargo does not deliver `js_runner.wasm` / `py_runner.wasm`; without them a script upload is `415`. A
  release dependency takes that release's `restactd-runners` archive (copy its `restactd-runners-v<V>/share/` beside `bin/`); any other commit takes runners built from the same
  commit (`make build-js-runner`, `make build-py-runner`). Put them in `share/restactd/runners/` beside the directory of
  the executable (`bin/app` or `target/debug/app` → sibling `share/`), or set `RESTACT_{JS,PY}_RUNNER_WASM` (`off` turns
  one off). A source build has no baked hash: pin with `RESTACT_{JS,PY}_RUNNER_SHA`. Without a pin, a data directory that
  holds a script verb keeps its stored runner when the runner file is missing from its default place. Check
  `service.acceptedSourceLanguages`, or call `require_script_tier` (or set `RESTACT_REQUIRE_SCRIPT_TIERS=js,python`) so the
  server refuses to start when the runner does not load; a stored runner does not count.
- **Debug builds:** Cargo ignores a dependency's `[profile]`, so your crate does not get restactd's
  `[profile.dev.package.*]` overrides (the Cranelift compile path at `opt-level = 3`). Without them a cold debug boot can
  hit `RESTACT_COMPILE_CPU_SECONDS` (30 s) compiling the JS or Python runner: a boot warning, that tier off, `415` on
  script uploads. Copy the block from restactd's root `Cargo.toml` into your workspace root (listed in
  `docs/building-applications.md`). Release builds are unaffected.
- `reserve_subject_prefix("agent:")` makes an OIDC or trusted-header subject that starts with the prefix
  fail `401`; an HS256 bearer is exempt, so it is how your own principals in that namespace
  authenticate. End the prefix with its separator. An empty prefix, or one holding whitespace or a
  control character, stops the host at boot. Same effect as `RESTACT_RESERVED_SUBJECT_PREFIXES`.
- `secret_lookup`: connectors and verified webhooks ask `fn lookup(&self, &SecretRequest) -> Result<SecretValue, SecretRefusal>`
  instead of the server's own secrets. `SecretRequest` has `name` (untrusted), `principal` and `usage`
  (`SecretUse::Connector { path, .. }` or `Webhook { route, owner, .. }`). Your code decides permission **and** binding; the server
  checks neither again, asks at every use and caches nothing. Refuse with `Denied` (also for an unknown name), `NotBound`,
  `NoValue` or `Failed`; any error converts into `Failed` and its text is dropped (the log gets one fixed `secret-lookup:` line). Set your own time
  limit: a waiting connector call holds one of the `RESTACT_EGRESS_MAX_INFLIGHT` slots, and an unsigned delivery can cause a lookup.
  Test yours with `SecretRequest::new(name, &principal, SecretUse::connector(path))` or `SecretUse::webhook(route, owner)`. Two lookups, or one
  beside `RESTACT_SECRETS_URL`, refuse the boot. `secrets-management` is then not advertised and `/secrets` is `404`. Only the server process
  asks, never an isolation worker.
- **Determinism rule:** under `RESTACT_ISOLATION=process` the worker re-execs the binary and
  rebuilds the builder — registrations must be identical to the parent's. Reading inherited
  env vars is fine; random/wall-clock decisions are not.

## Site checks

Rules on what leaves an address. Full text and an example: `docs/building-applications.md`, section Site checks.

```rust
  .register_site_check(scope: site_checks::Scope, revision, hook: impl Into<Hook>) -> Self
  .register_site_prepare(route, revision, prepare: Fn(&mut PrepareCall) -> impl IntoPreparation) -> Self
  .site_check_time_ms(ms: u32) -> Self
```

- `Scope::route("club/rules:pick")` / `Scope::under("club")` / `Scope::under("/")`: concrete, written without `/act`, matched
  on the called address (deeper addresses included, whose text the caller chooses).
- A check judges function results, the answers of actions (before their held writes are saved), HTTP verb answers of any status (before the verb's writes are saved; `status()` and `headers()` too), raised errors and stored objects on a plain read (`GET`, `HEAD`, MCP `get_object`; JSON and
  binary; route `<path>:get`) and the values of a listing with a `filter` or `readMask` (same route; a refused object shows no
  values, or is left out of a filtered page; a binary object is judged by its members) and the events of a stream (`Scope::under` only; per subscriber, live and replayed; `name()` is the event's name, `route()` the object's path; a refused, failed or late one is left out with no `gap`), as `fn(&SiteResult) -> bool` or `Result<bool, E>`. `Skip::Actions`, `Skip::Responses`, `Skip::Objects`, `Skip::Errors`, `Skip::Listings` and `Skip::Events`
  in `Hook::skip` are optional.
- A refused, failed or late action answer drops the held writes and frees the `Idempotency-Key`. For an action that is not an HTTP verb, a finished child's writes and events, outbound calls and native host changes stay, and at the `conditional` level so do its published events, writes to other objects and any `set-at-if`, `update-at-if` or `remove-at-if`, with the hooks they fired.
- `prepare` takes an uploaded, caller-running function that is not an HTTP verb and answers `application/json`, alone or with an unquoted `charset=utf-8`; it may `read` one member once, replace the
  input and set `max_bytes`; `None` refuses. Over `:get`, a plain read of stored data is refused and a listing withholds the values.
- Refusal = `422` `result-refused`; hook failure = `500`; late = `504` (a stored read's checks have 2,000 ms; so does one listing page, which then ends early with a `nextPageToken`, and one event); oversize prepared input = `413`.
- Hooks block the call's thread, cannot be interrupted, must not call the server, are charged to no quota.
- `site_check_time_ms`: extra ms for checks, 0 (default) to 30,000, more refuses to start. Added to the 2,000 ms of a stored read and of a listing page (once per page); a call's checks may run that long past the verb's wall, never past a calling verb's wall or the request deadline. The save after an accepted action or HTTP answer may use it; guests, `prepare`, events and the lifecycle hooks that save fires get none. A waiting call keeps its wasm permit and slot longer, a listing its blocking-read permit. Event checks hold at most half of those permits.
- Under `RESTACT_ISOLATION=process` every hook runs in the server process and the worker waits for each verdict. A hook still running when the worker's time is up ends the call `504` and keeps its permit and slot until it returns; one that aborts or overflows its stack ends the server. `main` runs in every worker with the allowlisted environment: open a hook's connections on first use.

## Native verbs

```rust
NativeVerbSpec::new(kind: VerbKind, policy: Policy) -> NativeVerbSpec  // no grants, default limits; limits.wall_clock_ms (default 2 s) is the verb's wall, enforced: after it, set_at/set_value_at/set_subject_at, update_at/update_at_if and their update_value_* forms, remove_at, remove_at_if/remove_value_at_if, delete_at, remove_bytes_at, publish, publish_ephemeral, compose, compose_limited and block_on are refused with timeout (bound set/set_value/set_subject/remove still return Ok and are dropped with the buffer at the verdict), and a handler returning after it, with a success or an error, answers 504 and commits nothing; a native is exempt from the memory and compute limits, so its descriptor carries maxDurationSeconds and omits maxComputeUnits and maxMemoryBytes
// then set any of the public fields:
//   kind, limits, imports, allowed_calls, policy,
//   granted_compose, granted_data, granted_event,
//   produces, data_properties, runs_as_owner,
// or chain .shadow(Shadow::Allow) (default Shadow::Deny; `restactd::Shadow`)

VerbKind::Function   // GET, pure/cacheable
VerbKind::Action     // POST, side-effecting

Policy::default_for(owner: &str) -> Policy   // read=public, execute=public, write=owner
```

`NativeHandler` is `Arc<dyn Fn(&mut NativeCtx) -> Result<Vec<u8>, InvocationError> + Send + Sync>`.
Return the response bytes on success. An `Err(InvocationError { code, message })`
becomes an RFC 9457 problem response. For example, `not-found` gives HTTP 404
and an unrecognized code gives 422.

A native handler can pass along `quota`, `timeout`, `object-binding`,
`request-in-flight`, `trap` or `script-error` only if the host raised that
code in the same request, including a nested call or a commit. Otherwise
the host returns `422` `invalid-input` and names the rejected code. For a busy
or slow upstream service, return `unavailable` (503).

### NativeCtx methods

| Method | What it does |
|---|---|
| `input() -> &[u8]` | the request payload bytes |
| `object_path() -> &str` | the bound object's path (for accessor verbs) |
| `get(name) -> Result<Option<String>, InvocationError>` / `set(name, value) -> Result<(), _>` | bound-object data (`this`), buffered; commits on success; a non-string reads as its canonical text. `get_value`/`set_value`/`get_value_at`/`set_value_at` carry `serde_json::Value` (typed values) |
| `get_at(path, name) -> Result<Option<String>, InvocationError>` / `set_at(path, name, value)` | another object's data (ACL-/policy-gated as the caller); `Ok(None)` for absent or unreadable, `unavailable` on a store fault. `get_value_at` is the typed form |
| `get_many_at(path, &[name]) -> Result<Vec<(String, serde_json::Value)>, InvocationError>` | several properties of one object in one read, a pair for each name `get_value_at` would give a value for, by name; over 2048 names `invalid-input`, inherited and `shared` values too large together `memory-limit` |
| `delete()` / `delete_at(path)` | delete `this` / another object, authorized as a data-plane `DELETE` (a verb never removes a verb under strict binding) |
| `remove_bytes()` / `remove_bytes_at(path)` | remove a binary value only |
| `remove(name)` / `remove_at(path, name)` | remove a property of `this` / another object (authorized as the matching write) |
| `remove_at_if(path, name, expected: Option<&str>, compare: Option<&str>)` | `remove_at` only if property `compare` (defaults to `name`) equals `expected` (`None` = not set), else `precondition-failed`; `remove_value_at_if` takes a `serde_json::Value` |
| `update_at(path, name, value)` / `update_at_if(path, name, value, expected: Option<&str>, compare: Option<&str>)` | write only if an object is stored, and compare a property first (`compare` defaults to `name`); `update_value_at`/`update_value_at_if` carry `serde_json::Value` |
| `get_bytes(path) -> Result<Option<(String, Vec<u8>)>, InvocationError>` | read a binary object value `(content_type, bytes)`; `Ok(None)` for absent or unreadable, `unavailable` on a store fault, `internal` for a dangling or corrupt blob |
| `query(prefix, order_by: Option<&str>, descending: bool, predicate: Option<(&str,&str)>, limit: usize, cursor: Option<&str>) -> Result<(Vec<QueryObject>, Option<String>), InvocationError>` | ordered, prefix-scoped, ACL-filtered collection query; the prefix is empty or ends in `/` and could begin an object path, any other fails with `invalid-input`; ordering by a property whose read access depends on the row examines the whole prefix and fails `unsupported-feature` past 10,000 rows |
| `compose(verb, input: Vec<u8>) -> Result<Vec<u8>, _>` | invoke another verb under the shared budget |
| `compose_limited(verb, input: Vec<u8>, limits: CallLimits) -> Result<Vec<u8>, _>` | `compose` with `CallLimits { fuel: Option<u64>, wall_ms: Option<u32> }` for this call: at least one, none zero, else `invalid-input`; `call-limit` when the call passes one (returned by this handler it becomes `cpu-budget` or `timeout`); what the callee committed stays; set `wall_ms` as well as `fuel` for a verb you do not trust |
| `publish(topic, name, data) -> Result<(), _>` | emit an event (needs `granted_event`); name 1-128 bytes, no ASCII control chars, and not `onCreate`/`onChange`/`onDelete`/`gap` (`forbidden`); data empty or one JSON object with no top-level `$` member, else `invalid-input`; the host adds a `$publisher` member naming the verb's route; topic at most 1024 bytes (`invalid-input`); data over 64 KiB stamped, or over 4 MiB published in one invocation, is `413 payload-too-large`; the topic object's `$policy.publish` list must admit it, and a native verb matches no `code:` entry, so with sign-in one run by anyone but the topic's owner needs a list or `RESTACT_EVENT_PUBLISH_DEFAULT` |
| `publish_ephemeral(topic, name, data) -> Result<(), _>` | `publish` for the streams open on the topic with `?ephemeral=1` only, never stored (feature `ephemeral-events`); same grant and checks, data at most 4096 bytes stamped |
| `subject() -> Result<Option<String>, _>` / `invoker()` / `claim(name)` / `actor()` / `subject_kind()` | run-as-caller identity as an uploaded verb of the same owner reads it: pairwise over the native verb's own owner by default, real when the operator discloses; `claim` passes only operator-listed names, `actor` reads `delegated` under a delegation, `invoker` fails the invocation with `forbidden` unless `invoker_grant`, and below another owner's `runs_as=owner` verb unless `invoker_via` lists that owner; a host with no identity key fails the invocation with `internal` and refuses the frame's later writes, publishes and composes, and `block_on` returns `None` (ADR-0173 D9) |
| `is_anonymous()` / `roles()` / `scopes()` / `groups()` | the caller's credential |
| `real_subject()` / `real_invoker()` / `real_claim(name)` / `real_actor()` / `real_principal()` | the REAL identity, server-side use only (`real_invoker` returns a `Result`, refused where `invoker` is): never let it reach a verb an untrusted party wrote (its output, a property such a verb may read, an event, a composed input); `header()` is raw, so an identity-bearing header falls under the same rule |
| `set_subject(name)` / `set_subject_at(path, name)` | write the caller's real subject to a property for a `prop:` matcher, under the checks of `set`/`set_at` (so `forbidden` on a list of names that the object's own `$policy` names); on a pairwise host also the caller's consent (`identity:disclose` scope, never delegated) unless the frame is on its verb owner's own chain |
| `accept()` / `header(name)` / `method()` / `set_content_type(ct)` | request context for representation negotiation; `set_content_type` has no effect in a lifecycle hook |
| `block_on(future) -> Option<F::Output>` | drive an async future (outbound HTTP) from the sync handler; in-process it shares the server's 512 blocking threads, so keep `RESTACT_MAX_WASM_INFLIGHT` plus `RESTACT_MAX_BLOCKING_READS` below 512, and never `0` |

**The query cursor is an opaque, host-sealed token — always paginate via it, and never build one.** A cursor the host did not issue for this query and caller is `InvocationError { code: "invalid-input" }`. A `next` of `Some(cursor)`
means "call again from here" even when fewer than `limit` rows came back (the query caps the
candidates it scans per call); only `next == None` means the collection is exhausted.

**Default-vs-override:** no upload can write a native's own `(object, verb)` key: `POST /act/modules`, `PUT …/code`, `DELETE …/code`, `PUT …/policy`, `PUT …/props` and `POST …/rollback` there are `403`, whatever the native's policy. A record stored at a native's own key before the native was registered is dormant: never resolved, listed or served, and live again if the host stops registering the native. An upload at a more specific pattern (deeper, or the same depth with a literal where the native has `{id}`, same verb name) outranks the native on the paths it matches, but is refused `403` unless the native is registered with `.shadow(Shadow::Allow)`. Un-deploy an admitted upload and the native re-appears. A stored definition at a more specific route that already wins when the host starts keeps winning and can be removed, not replaced. List the verb names an application relies on before registering a native verb under one with the default.

## Custom routes

```rust
RouteContext {              // #[non_exhaustive]
    exec: RouteExecutor,    // narrowed: read/query/invoke, NOT the control plane
    method: String, path: String, query: String,
    headers: Vec<(String, String)>,   // names lowercased; use rc.header("user-agent")
    body: Vec<u8>,
}                           // the body counts against the host's request-body budget (`RESTACT_MAX_INFLIGHT_BODY_BYTES`, and for an anonymous caller under authentication the anonymous share, `RESTACT_MAX_INFLIGHT_BODY_BYTES_ANONYMOUS`) while the handler runs; a full budget → `503`, a full share → `429`, before it is called; a response body over 64 KiB is charged to the response budget (`RESTACT_MAX_INFLIGHT_RESPONSE_BYTES`) until the client has read it, a `GET`/`OPTIONS` that does not fit gets `503` and other methods wait
rc.caller() -> &Principal           // the host-verified caller (anonymous with no credential)
RouteResponse::ok(content_type, body) / ::json(body) / ::status(code, msg)
             .with_header(name, value)                          // builder style
RouteError::new(status: u16, detail: impl Into<String>)         // -> application/problem+json, restact_code `route-error`
          .with_code(code)                                       // a registered restact_code instead, e.g. "not-found"; an unregistered name, `application-error`, `cancelled` or `request-in-flight` is sent as `route-error`, with a warning in the log
```

`RouteExecutor` (`rc.exec`) exposes `object_get` / `object_put` / `object_get_blob` /
`object_put_blob` / `query_objects` / `invoke` / `resolve_kind`, **each taking an explicit
`&Principal`** — so the route chooses the identity it acts as. A `query_objects` page can be shorter than asked and still carry a cursor, and it has no deadline of its own. `Principal::anonymous` is the
public default. A `$policy` given to `object_put` is JSON text judged by the data plane's rules: an invalid one is
`invalid-input` and nothing is stored, a valid one is stored canonical. The fallible methods (`object_get`, `object_put`, `object_put_blob`, `object_get_blob`, `invoke`) return the public `InvocationError` (`code`, `message`); the two reads answer `Ok(None)` for an absent or unreadable object and `unavailable` when the store cannot be read, and `query_objects` returns `PageTokenError` (a prefix that is not empty and does not end in `/`, or that no object path can begin with, is `PrefixRefused` with the listing's text, before any read; a route that forwards a client prefix maps it, usually to `400`). A federation route verifies its own signatures and picks the principal. The principal passed pays: `invoke` and `object_put` count against its call quota, and `object_put_blob` counts one call. Its stored bytes are charged by the store to the row's `$owner`, not to the passed principal, against the storage cap as on the data plane (ADR-0152), with no exemption for a route acting for the host. Pass `rc.caller()` (the host-verified caller) to charge the request's caller. A lifetime calls or fuel cap (the default) and a storage cap are not retryable: send no `Retry-After`; a windowed cap resets in the seconds its `quota` message names.

A `(path, method)` collision with a built-in route panics at startup. The host serves no website
(ADR-0194), so `GET /` and every path outside the protocol's prefixes are free for an embedder; an
unrouted path answers the host's one 404.

## Enablers (mostly ADR-0053)

- **Collection queries.** Native verbs call `NativeCtx::query`. When discovery lists
  `verb-object-query`, uploaded verbs with the `object` grant can call `object.query`
  directly (`obj.query` in JavaScript and Python). A verb with permission to
  compose can also call a native query verb you expose. Each page includes
  only data the verb may read. The separate `object-query` token covers
  filtering and field selection on `GET /act`.
  PostgreSQL supports indexed queries. The memory and filesystem stores
  can resume a path-ordered query at its cursor. Ordering by a property
  requires them to scan the prefix on each page.
- **Binary / media values** — a property value can be a content-addressed blob; the
  canonical pattern is a read-time transform (`avatar:get` reads bytes, transforms, returns
  new bytes — no second stored copy, no write capability).
- **Representation negotiation** — one object, many representations; inspect `accept()` and
  `set_content_type(...)` per invocation (HTML vs `application/activity+json` vs JSON:API). A
  type the host cannot send as written (a non-ASCII parameter) is served as
  `application/octet-stream`, as an attachment. A function that reads `accept()` answers with
  `Vary: Authorization, Accept` and a weak `ETag` that covers the content type; under process isolation a
  native verb is not given `Accept`.
- **Run-as-caller** — every capability is evaluated against the caller's principal; a
  platform verb that must act with its *owner's* authority opts in with `runs_as_owner`
  (setuid-style, ADR-0044).
