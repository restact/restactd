# Embed restactd in a Rust app

Use restactd as a Rust library: register native verbs and custom HTTP routes in your own binary, and let users extend your platform with uploaded verbs.

This page is for platform builders. [Authoring verbs](authoring-verbs.md) is written for the people who upload verbs to your platform.

## The two-tier model

A REST:ACT application has two kinds of code, with a hard trust boundary between them:

| | Trusted platform | Untrusted experience layer |
|---|---|---|
| Who writes it | You (the operator) | Your users / third parties |
| What it is | Native Rust verbs + custom HTTP routes, compiled into your binary | Sandboxed verbs uploaded over HTTP (wasm / JavaScript / Python) |
| Trust | TCB, full authority of the process | Confined to what its world imports and what the caller could do |
| How it runs | A host function | Wasmtime sandbox, fuel/epoch/memory metered |
| Examples | `feed:candidates`, a WebFinger route, federation delivery | a user's custom feed ranking, a profile widget, a redaction filter |

The platform exposes primitives; users compose them. A native `feed:candidates` verb does the
privileged, expensive work (an indexed query over everyone's posts, run as the caller); an uploaded
`timeline:rank` verb a user wrote calls it and re-orders the result however they like. The user's
code never touches the database directly and is bounded by fuel, but the behavior is theirs. It runs
with that user's authority, so every read is checked against what the user may read.

> [!NOTE]
> If everything your platform does can be expressed as uploaded
> verbs over object data, you don't need to. Run the stock `restactd` binary and deploy verbs to it.
> Embed when the platform itself needs to do something untrusted code can't be given directly:
> talk to another server (federation, outbound HTTP), serve a non-`/act` URL (WebFinger, an
> ActivityPub actor document), or expose a privileged primitive (a cross-user indexed query) as a
> verb users may compose but not bypass.

## The embedding API

The `restactd` crate provides both the Rust library and the stock server.
This example assumes your application and the `restactd` checkout are
sibling directories. Adjust the path to your checkout or use a Git
dependency pinned to a commit.

```toml
# Cargo.toml of your platform crate
[dependencies]
restactd = { path = "../restactd/host" }
```

```rust
// src/main.rs of your platform crate: a thin entry, exactly like the stock binary.
use std::sync::Arc;
use restactd::{HostBuilder, NativeCtx, NativeVerbSpec, Policy, VerbKind};

fn main() -> std::process::ExitCode {
    let builder = HostBuilder::new()
        .register_native_verb(
            "feed:candidates",
            NativeVerbSpec::new(VerbKind::Function, Policy::default_for("anonymous")),
            Arc::new(|ctx: &mut NativeCtx| {
                // ...privileged work, run as the caller (see below)...
                Ok(b"[]".to_vec())
            }),
        );
    match restactd::run(builder) {
        Ok(()) => std::process::ExitCode::SUCCESS,
        // The host already logged a refusal; mapping the error keeps the exit status and prints nothing more.
        Err(e) => e.into(),
    }
}
```

`restactd::run(builder)` is the embedding entry point: it opens the configured backends (the same
`RESTACT_DATA_DIR` / `RESTACT_DATABASE_URL` / isolation / auth env vars as the stock host), applies
your `HostBuilder`, bootstraps, and serves. The stock binary calls `restactd::cli::main()`, which
parses the command line: `--help`, `--version` and the `healthcheck`, `checkpoint`, `restore`, `reown`,
`audit ancestry`, `identity-key create` and `token mint` subcommands run to completion without starting a server, and with
no subcommand it calls `restactd::run_default()`. `cli::main()` returns `anyhow::Result<ExitCode>`.
`run_default()` is `run(configure_host())` with the default extension set, and both it and `run` return
`Result<(), restactd::BootError>`. The host never ends the process itself: a boot refusal (a bad
setting, an unusable store, an interlock) or a runtime failure (a bind that fails) is logged once
and comes back as the error, whose `exit_code()` is 1. Call `run` once per process: telemetry and the
isolation label are process-global, so a second call after a failure keeps the first call's. Map the error with `fn main() -> ExitCode`, as above. Returning the `Result` from `main`
would make Rust print a second `Error:` line after the one the host logged.
Both print the build line on stdout before the host's own boot output (a process-isolation worker
never prints it). Your binary keeps every operational knob in [Configuration](configuration.md).
Embedding only adds native verbs and routes. The reference host serves no website, so `GET /` and
every other path outside the API are free for your own routes.

### `HostBuilder`

A builder collected before serving. Three chainable methods:

```rust
HostBuilder::new()
    .register_native_verb(route, spec, handler)   // a host-implemented verb
    .register_route(method, path, handler)        // a custom non-/act HTTP route
    .reserve_subject_prefix("agent:")             // keep a subject namespace for your own HS256 principals
```

`HostBuilder` is `Clone` and cheap to clone (handlers are `Arc`s). That matters for process isolation. Under `RESTACT_ISOLATION=process` the per-request worker re-execs your binary and re-runs `main`, which rebuilds the same builder, so your native verbs resolve identically in the parent and the worker. The only rule: build the `HostBuilder` deterministically (the worker must produce
the same registrations the parent did). The worker receives only an allowlisted environment, so decide what to
register from code or from allowlisted variables, and never from a random seed or the wall-clock.

Uploaded Wasm components are compiled in a child process, and the child is your binary re-executed with
`RESTACT_COMPILE_CHILD` set. So `main` must call `restactd::run` before it writes anything to stdout. A binary that
cannot do that (a test harness, for example) names one that can with `HostBuilder::compile_child_exe(path)`, such as the
stock `restactd`. The path is resolved once at boot, and a path that does not resolve refuses boot. The boot probe runs the named binary exactly as it runs the default, and a binary that gives no
answer refuses boot.

### Debug builds and the scripting tiers

Cargo reads `[profile]` settings only from the root manifest of the workspace it is building, so your crate does not
inherit the `[profile.dev.package.*]` overrides in restactd's `Cargo.toml`. Those overrides optimize the Cranelift
compile path, which a debug build otherwise leaves unoptimized. Without them, a debug build of your binary can need more
than the compile child's CPU limit (`RESTACT_COMPILE_CPU_SECONDS`, 30 seconds by default) to compile the JavaScript or
Python runner on a cold compile cache. The host then logs a warning that names the limit and boots with that tier off, so
`PUT text/javascript` or `text/x-python` answers `415`. A release build is not affected. To keep the tiers in debug
builds, copy the overrides into the root `Cargo.toml` of your workspace:

```toml
[profile.dev.package.cranelift-codegen]
opt-level = 3
debug = "line-tables-only"
[profile.dev.package.cranelift-frontend]
opt-level = 3
debug = "line-tables-only"
[profile.dev.package.cranelift-bforest]
opt-level = 3
debug = "line-tables-only"
[profile.dev.package.cranelift-entity]
opt-level = 3
debug = "line-tables-only"
[profile.dev.package.cranelift-bitset]
opt-level = 3
debug = "line-tables-only"
[profile.dev.package.cranelift-control]
opt-level = 3
debug = "line-tables-only"
[profile.dev.package.regalloc2]
opt-level = 3
debug = "line-tables-only"
[profile.dev.package.wasmtime-internal-cranelift]
opt-level = 3
debug = "line-tables-only"
[profile.dev.package.wasmtime-environ]
opt-level = 3
debug = "line-tables-only"
[profile.dev.package.wasmparser]
opt-level = 3
debug = "line-tables-only"
[profile.dev.package.gimli]
opt-level = 3
debug = "line-tables-only"
[profile.dev.package.object]
opt-level = 3
debug = "line-tables-only"
[profile.dev.package.wasmtime]
opt-level = 1
debug = "line-tables-only"
```

The list follows restactd's own `Cargo.toml`, so compare the two when you move to a newer restactd.

### Native verbs

A native verb is the trusted analogue of an uploaded one. It is resolved, composed,
accessor-dispatched, run-as-caller, policy-checked, and quota'd exactly like any verb. It's just
backed by a Rust function instead of a wasm component, and is protocol-invisible (a client cannot
tell). It consumes no fuel (it's TCB code), is exempt from the memory and compute limits, and is bounded by wall-time + the per-tenant quota. Its descriptor in discovery, `:verb/meta` and `/openapi.json` therefore carries `maxDurationSeconds` and no `maxComputeUnits` or `maxMemoryBytes`. A native verb's `limits.wall_clock_ms` (2 s by default) is its wall like a wasm verb's, and a native root's wall bounds the verbs it composes. The calls that reach the store, the bus, another verb or outside work (`set_at`/`set_value_at`/`set_subject_at`, `remove_at`, `delete_at`, `remove_bytes_at`, `publish`, `compose` and `block_on`) are refused with `timeout` after the wall and take no effect; the bound `set`/`set_value`/`set_subject`/`remove` still return `Ok` and are dropped with the buffer at the verdict. A handler that returns after the wall answers `504` and commits nothing it buffered, whether it returns a success or an error. Native code cannot be stopped, so the `504` is sent when the handler returns (or at the request timeout if it never does); keep slow work inside the wall.

A native verb's errors keep their code and status, with one exception: only the host's quota, deadline and idempotency checks raise `quota`, `timeout` and `request-in-flight`, so a native that returns one of them answers `422` `invalid-input` naming the code, with no `Retry-After`. A refusal the host itself raised in the same request, such as a composed call's `quota` or `timeout` or the commit's `quota`, keeps its status when the native passes it up. A native fronting a busy or slow upstream answers `unavailable` (`503`) instead.

```rust
use restactd::{NativeCtx, NativeVerbSpec, Policy, VerbKind};

// A native ACTION that reads + bumps a counter property on its bound object.
let mut spec = NativeVerbSpec::new(VerbKind::Action, Policy::default_for("anonymous"));
spec.granted_data = true;                       // grant the `object` capability
let handler = std::sync::Arc::new(|ctx: &mut NativeCtx| {
    let n: u64 = ctx.get("count").and_then(|s| s.parse().ok()).unwrap_or(0);
    ctx.set("count", &(n + 1).to_string())?;    // buffered; commits if the invocation succeeds
    Ok(serde_json::to_vec(&serde_json::json!({ "count": n + 1 })).unwrap_or_default())
});
builder = builder.register_native_verb("ctr/{id}:bump", spec, handler);
```

[`NativeVerbSpec`](../host/src/wasm_exec/native.rs) carries everything a deployed verb would:
`kind`, `policy`, `produces`, `data_properties`, `runs_as_owner`, `limits`, `imports`, `allowed_calls`,
the capability grants (`granted_data` / `granted_compose` / `granted_event` / `granted_llm`, plus
`invoker_grant` for `invoker()`), and `shadow` (`Shadow::Deny` by default; see below). The grants are deny-by-default: a verb that
doesn't set `granted_data` provably can't reach object data, same as an uploaded verb whose world
doesn't import `object`.

The handler receives a `NativeCtx`, the trusted mirror of the sandbox's host state, reusing the
identical capability cores so native and wasm behavior match:

| `NativeCtx` method | What it does |
|---|---|
| `input()` | the request payload bytes |
| `get` / `set` / `get_at` / `set_at` | object-data capability (ACL- & scope-aware, run-as-caller); a path, property name or value holding U+0000 is `invalid-input`, and so is a `set_at` path over 1024 bytes (`get_at` returns `Ok(None)` there; `get` and `set` take no path); `get` and `get_at` return `Ok(None)` for absent or unreadable and fail `unavailable` on a store fault |
| `get_value` / `set_value` / `get_value_at` / `set_value_at` | the same, with JSON values instead of strings |
| `remove(name)` / `remove_at(path, name)` | remove a property, under the same authority as `set` |
| `delete()` / `delete_at(path)` | delete an object (feature `object-delete`), under the authority of a data-plane `DELETE`; never removes a verb under strict binding |
| `remove_bytes()` / `remove_bytes_at(path)` | remove a binary value only, authorized as `set_bytes` |
| `get_bytes(path)` | read a binary object value `(content_type, bytes)` ([binary values](#binary--media-values)); `Ok(None)` for absent or unreadable, `unavailable` on a store fault, `internal` for a dangling or corrupt blob |
| `query(prefix, order_by, descending, predicate, limit, cursor)` | the [ordered collection query](#the-query-primitive-collections), ACL-filtered as the caller |
| `compose(verb, input)` | invoke another verb under the shared attenuated budget |
| `publish(topic, name, data)` | emit an event (gated by `granted_event`); name 1-128 bytes, no ASCII control chars, and not `onCreate`/`onChange`/`onDelete`/`gap` (`forbidden`); data empty or one JSON object with no top-level `$` member, else `invalid-input`; the host adds a `$publisher` member naming the verb's route; topic at most 1024 bytes (`invalid-input`); data over 64 KiB stamped, or over 4 MiB published in one invocation, is `413 payload-too-large` |
| `subject()` / `invoker()` / `claim(name)` / `actor()` / `subject_kind()` | the run-as-caller identity, as an uploaded verb of the same owner reads it: `subject()` is the caller's pairwise identifier over the native verb's own owner, and `invoker()` the frame's originator in the same form (none unless the spec sets `invoker_grant`). Both return `Result<Option<String>, InvocationError>`; a host with no identity key fails the invocation with `internal` even if the handler ignores the error, and once it has, the frame's later writes, publishes and composes are refused with the same error and `block_on` returns `None`. `claim` passes only operator-listed names, and `actor` reads `delegated` under a delegation. All of them read real values when the operator discloses real identities. Whatever a native verb returns reaches every verb that may compose it, so these are the values it can safely return |
| `is_anonymous` / `roles` / `scopes` / `groups` | the caller's credential, as an uploaded verb reads it |
| `real_subject()` / `real_invoker()` / `real_claim(name)` / `real_actor()` / `real_principal()` | the real identity, for server-side use only (audit, credential lookup, the embedder's own records). The value must never reach a verb an untrusted party wrote: not the native verb's output, a property such a verb may read, an event, or a composed input. `header()` is raw, so an identity-bearing header (`Authorization`, a trusted identity header) falls under the same rule |
| `set_subject(name)` / `set_subject_at(path, name)` | write the caller's real subject to a property, under the same checks as `set`/`set_at`; the way to name the caller for a `prop:` matcher without reading the subject. On a pairwise host it is refused `forbidden` unless the caller's credential carries the `identity:disclose` scope (never a delegated one) or the frame is on its verb owner's own chain |
| `accept` / `header` / `method` / `set_content_type` | the request context, for [representation negotiation](#representation-negotiation) |
| `block_on(future)` | drive an `async` future to completion (e.g. an outbound HTTP call) from the synchronous handler |
| `object_path()` | the bound object's path (for accessor verbs) |

Native verbs are defaults registered by the embedder, and an upload can never write one's own route: a
`POST /act/modules`, `PUT :verb/code`, `DELETE :verb/code`, `PUT :verb/policy`, `PUT :verb/props` or `POST :verb/rollback`
at the native's exact `(object, verb)` key is `403`, whatever the native's policy. Precedence compares the route patterns first, so
an upload at a more specific pattern (a deeper one, or one of the same depth with a literal where the native has
`{id}`) outranks the native on the paths it matches, and a native at a more specific pattern outranks an upload
at a less specific one. That more specific upload is refused `403` by default, so a built-in cannot be displaced
by whoever can deploy. To let each user replace a built-in such as `timeline:rank` on their own object, register
it with `.shadow(Shadow::Allow)`:

```rust
use restactd::Shadow;

let spec = NativeVerbSpec::new(VerbKind::Function, Policy::default_for("anonymous")).shadow(Shadow::Allow);
builder = builder.register_native_verb("timeline/{id}:rank", spec, handler);
```

With `Shadow::Allow` the more specific upload is admitted under every other deploy rule and wins where resolution
says, and removing it brings the native back. The opt-in is per native verb. At a native's own route the native is
always the definition: a record stored there before the native was registered is never resolved, listed or served,
and no verb-management write reaches it. The properties it declared keep their access rules. It answers again if the
host stops registering the native. An operator reset wipes it with the rest of the stored state and leaves the natives
registered. A definition stored at a more specific route that already wins over a `Shadow::Deny` native keeps
winning, and its owner can remove it but not replace it. List the verb names an application relies on before
registering a native verb under one of them with the default.

Who may upload a more specific route follows the usual deploy rules: under `strict` binding, the object's owner, who must also be allowed to write it.

### Custom routes

Native verbs live under `/act`. To serve URLs the protocol doesn't define (a WebFinger endpoint, an
ActivityPub actor document or inbox, an OAuth callback), register a plain HTTP route:

```rust
use restactd::{RouteContext, RouteError, RouteResponse};

builder = builder.register_route(
    "GET",
    "/.well-known/webfinger",
    std::sync::Arc::new(|rc: RouteContext| {
        let resource = rc.query.split('&')
            .find_map(|kv| kv.strip_prefix("resource="))
            .unwrap_or("");
        if resource.is_empty() {
            return Err(RouteError::new(400, "missing ?resource="));  // → RFC 9457 problem
        }
        // `rc.exec` is the narrowed RouteExecutor (read, query and invoke, run as a principal).
        let body = serde_json::json!({ "subject": resource });
        Ok(RouteResponse::ok("application/jrd+json", serde_json::to_vec(&body).unwrap_or_default()))
    }),
);
```

The handler is a synchronous `Fn(RouteContext) -> Result<RouteResponse, RouteError>` run on the
blocking pool (so it may `block_on` outbound I/O without starving the reactor); an `Err(RouteError)`
maps to an `application/problem+json` response with the status you chose and the code `route-error`, so `?` works for failures. A body over the host's size limit never reaches the handler: it is answered `413` `payload-too-large`.
[`RouteContext`](../host/src/custom_routes.rs) gives it the method, path, raw query, headers (lowercased;
`rc.header("user-agent")`), body bytes, the host-verified caller (`rc.caller()`), and a
`RouteExecutor` (`rc.exec`), a narrowed
read/query/invoke handle (`object_get`/`object_put`/`object_get_blob`/`object_put_blob`/`query_objects`/
`invoke`/`resolve_kind`, each taking an explicit `&Principal`). It deliberately does not expose the
control-plane methods (`reset`/`remove`/`set_policy`/…), so a custom route can't reach them by
construction. `object_get` and `object_get_blob` answer `Ok(None)` for an absent or unreadable object, and an
`InvocationError` `unavailable` (answer `503`) when the store cannot be read. `query_objects` takes the `GET /act` listing prefix grammar: any other prefix returns
`PageTokenError::PrefixRefused` before anything is read, with the listing's text and never the prefix, and the
route maps it to its own status. `invoke`, `object_put` and `object_put_blob` can run guest code (a verb, or a lifecycle
hook), so each takes the request's in-flight slot and a global permit first. A request over its
per-principal cap gets `quota` at once (answer `429` with `Retry-After: 1`); a saturated host gets
`unavailable` after waiting up to 5 s (answer `503` with `Retry-After: 1`). The slot is billed to
the request's own caller, not to the `&Principal` the call runs as. The quotas follow the
`&Principal` the call runs as, under the data plane's rules and with no exemption for a route acting
for the host. `invoke` and a JSON `object_put` count against its `RESTACT_QUOTA_CALLS`, and a JSON
put is refused once the principal is over its fuel cap. `object_put_blob`'s stored bytes are
held against the row owner's `RESTACT_QUOTA_STORAGE_BYTES` residency cap. To charge the request's caller, pass
`rc.caller()`, the principal the host verified. A write that fires a lifecycle hook charges the
hook to the hook's owner, as on the data plane. Only the in-flight-slot `quota` is retried after a
second. A lifetime calls or fuel cap (the default when `RESTACT_QUOTA_WINDOW_SECS` is unset) and a
storage cap do not expire, so send no `Retry-After` for them; a windowed cap resets in the number of
seconds its `quota` message names, so send that. `object_put_blob` refuses a content type that is not exactly one ASCII media type with
`invalid-input`; an empty one is stored as `application/octet-stream`. A `$policy` given to `object_put` is
the policy's JSON text and follows the data plane's rules: an unknown member, a bad shape or an unknown
subject matcher is `invalid-input` and nothing is stored, and a valid one is stored in canonical form. The host authenticates the request before your handler runs: a request that
presents a bearer or identity header which fails verification gets the same `401` as `/act` and never
reaches the handler, and a request with no credential runs as anonymous. The host owns
`Authorization: Bearer` on custom routes, including on a host with no auth configured (any bearer
gets `401`), so a route cannot accept its own bearer scheme; other schemes (`Signature`, `Basic`)
reach the handler. Federation routes then verify their own HTTP signatures and choose the principal;
a public WebFinger uses `Principal::anonymous`. A `register_route` path at or under `/act` would
shadow an object, so the host refuses to start and names the path. [`RouteResponse`](../host/src/custom_routes.rs)
has `ok(content_type, body)`, `json(body)`, `status(code, msg)`, and `.with_header(name, value)`.
Custom routes are mounted only in the parent's router; a `(path, method)` pair that collides with a
built-in route panics at startup (an operator error, surfaced loudly). `GET /` and the other paths outside the API are free custom-route territory.

## The enablers

Four capabilities make a data-shaped application (a feed, a profile, media) buildable.

### The query primitive (collections)

Object data is more than key/value lookups: the store has an ordered, prefix-scoped,
predicate-filtered, cursor-paginated query. A native verb reaches it via `ctx.query(...)`, and it is
the foundation of any collection: a timeline, an outbox, a search result, a leaderboard. Uploaded
verbs reach the same primitive through the `object` capability's `query` (feature
`verb-object-query`), which returns an ACL-filtered, cursor-paginated page under a host-clamped
per-call cap. The separate `object-query` token gates only the `GET /act?filter=/readMask=` listing
refinement.

```rust
// "newest 20 posts in this user's outbox", run as the caller, so ACLs apply.
let (rows, next) = ctx.query(
    "outbox/alice/",      // prefix: scope the scan to one collection
    Some("ts"),           // order_by: a property value (store ISO-8601 → lexicographic = chrono)
    true,                 // descending
    None,                 // optional (key, value) equality predicate
    20,                   // limit
    None,                 // cursor: the sealed token from a previous page's `next`
)?;
// rows: Vec<QueryObject{ path, readable (its readable props), order_value }>;
// next: Option<String>, an opaque sealed token, when more remain. A cursor this host did not
// issue for this query and caller is InvocationError { code: "invalid-input" }.
```

The prefix is empty or ends in `/`, as the `GET /act` listing prefix does. Any other prefix, or one no object path can begin with, fails the invocation with `invalid-input` before anything is read, from a native verb's `ctx.query` and from an uploaded verb's `object.query` alike. A verb without the `object` grant still gets an empty page.

ACL filtering happens above the store (`Executor::query_objects`, and `Executor::list_page` for `GET /act`): the listing is always ⊆ what
the caller could read, with keyset pagination: a row the caller may not read is left out, and the
cursor says whether to go on. On the PostgreSQL backend this is a real SQL query with a
`(order, path)` keyset, not a scan, except for an ordering by a property whose read access depends on the object, which every store places row by row. Uploaded verbs can call `object.query` directly, or compose a
native query verb you expose (e.g. `feed:candidates`) when the platform should control exactly what is
queryable. The same primitive backs `GET /act` object listing
(`order_by`-by-path, `filter=`, `pageToken`).

> [!TIP]
> Paginate via the cursor and don't infer "done" from a short page. To bound per-request
> work (a low-privilege query over a large store would otherwise scan everything), `query()` caps the
> candidates it examines per call, and ends a page whose returned values reach 64 MiB. At either it
> returns a short page, possibly an empty one, plus a continuation
> cursor. So a `next` of `Some(cursor)` means "call again from here," even when fewer than `limit`
> rows came back; only `next == None` means the collection is exhausted. The exception is an
> ordering by a property whose read access depends on the object (an `owner` or `prop:` ACL): placing
> the first row needs every row, so past 10,000 rows under the prefix the call fails `501`
> `unsupported-feature` instead. Narrow the prefix, for example `tasks/<owner>/`.
>
> `GET /act` and the `/mcp` `list_objects` tool stop at the request's deadline with `504` `timeout`.
> A native verb's `ctx.query` has no such deadline.

### Binary / media values

An object can hold a binary value beside its properties (an avatar, a header image, post media), stored as a
content-addressed blob with a tiny `$blob` reference in the attribute map, not base64 in JSON
(features `binary-values` + `object-binary`):

- Data plane: `PUT /act/users/alice/avatar` with `Content-Type: image/png` stores the bytes; a
  `GET` serves them back with that content type + an opaque `ETag` (not the content hash). The object's representation
  is the bytes. Internally the dedup'd blob store holds them and the object keeps a tiny
  `$blob` reference, so the per-object size cap bounds the reference, not the media.
- A binary write fires the same hooks and events as a JSON write: `onCreate` for a new object, `onChange` otherwise, with the payload unchanged. This holds for the data plane and for `object_put_blob`.
- Verbs: a native verb reads bytes with `ctx.get_bytes(path)`; an uploaded wasm verb with the
  additive `object.get-bytes` / `get-bytes-at` methods (SDK: `object::get_bytes()`).
- A store fault while reading a binary value answers `503`, and a `$blob` reference whose bytes are
  missing or don't match their hash answers `500`. A verb's read fails the same way instead of
  returning no value.

Because a verb's output is already binary, the canonical pattern is a read-time transform: an
`avatar:get` accessor that reads the stored image, transforms it by caller/time/locale, and returns
the new bytes, with no second stored copy and no write capability needed. (An uploaded wasm verb can also persist binary with `set-bytes` / `set-bytes-at`, see
[Acting on object data](authoring-verbs.md#acting-on-object-data); a native verb has no binary write,
and a custom route stores one with `rc.exec.object_put_blob`. Streaming is not available.)

### Representation negotiation

One object, many representations. A native verb (or accessor) inspects `Accept` and emits the right
content type per invocation:

```rust
let handler = std::sync::Arc::new(|ctx: &mut NativeCtx| {
    if ctx.accept().unwrap_or("").contains("application/activity+json") {
        ctx.set_content_type("application/activity+json");
        // ...return the ActivityStreams actor document...
    } else {
        ctx.set_content_type("text/html");
        // ...return an HTML profile page...
    }
    Ok(/* bytes */ Vec::new())
});
```

This is the general seam (`text/html`, `application/json`, `application/activity+json`, JSON:API's
`application/vnd.api+json`, …), not an ActivityPub one-off. The mechanism is in the host; each
representation's *document shape* is yours. A type the host cannot send as written (a non-ASCII
parameter, say) is served as `application/octet-stream` and as an attachment, since nothing vouches
for what the verb meant.

When a function reads `Accept`, its `200` and `304` carry `Vary: Authorization, Accept` and its `ETag`
covers the content type as well as the bytes, so a cache keeps the representations apart. Under
`RESTACT_ISOLATION=process` a native verb is not given `Accept`.

### Run as the caller

Every capability, native or uploaded (`query`, `get`, `set`, `compose`), is evaluated against the
caller's principal. A native
`feed:candidates` invoked by Alice reads only what Alice could read; the same verb invoked by Bob sees
Bob's view. This is *why* you can safely let users upload feed/search/view logic that composes your
primitives: their code inherits their authority and can never exceed it. (A platform verb that must
act with its owner's authority instead (for example a moderation hook) opts in with `runs_as_owner`,
setuid-style.)

## Worked example: a social platform users can reshape

Here is a motivating case: an ActivityPub server that interoperates with Mastodon, whose
differentiator is that users shape their own experience: custom feed ranking, custom search,
custom views of their own data.

The split: the federation engine (HTTP signatures, delivery, inbox processing, key management)
is trusted native code in your binary (it makes outbound calls and owns crypto, which untrusted
code can't be handed). The experience layer (how a timeline is ranked, what a search does, how a
profile renders) is untrusted, user-uploaded verbs that run as the user and compose your
primitives.

```rust
fn main() -> std::process::ExitCode {
    let b = HostBuilder::new()
        // ── platform primitives (native, composable, run-as-caller) ──────────────
        // Candidate posts for a timeline: an indexed query over the people the caller
        // follows. Privileged + expensive; users compose it but can't bypass it.
        .register_native_verb("feed:candidates", feed_spec(), Arc::new(feed_candidates))
        // A read-time avatar transform (binary in, binary out).
        .register_native_verb("users/{id}/avatar:get", avatar_spec(), Arc::new(avatar_get))
        // ── federation surfaces (custom routes, the engine owns crypto/egress) ────
        .register_route("GET",  "/.well-known/webfinger", Arc::new(webfinger))
        .register_route("GET",  "/users/{id}",            Arc::new(actor_document)) // Accept-negotiated
        .register_route("POST", "/users/{id}/inbox",      Arc::new(inbox));         // verifies HTTP sigs
    match restactd::run(b) {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(e) => e.into(),
    }
}
```

Now a user makes the platform theirs without you shipping anything. They upload a verb (JavaScript,
no toolchain) that re-ranks the native candidates:

```javascript
// timeline:rank, deployed by the user at users/alice/timeline:rank.
// It calls the native feed:candidates (run as the user, so it sees only their network),
// then orders by the user's own rule: boost posts with media, demote link-only posts.
function invoke(input) {
  const posts = JSON.parse(compose("feed:candidates", "") || "[]");
  return posts
    .map(p => ({ ...p, score: (p.hasMedia ? 2 : 1) - (p.linkOnly ? 0.5 : 0) }))
    .sort((a, b) => b.score - a.score)
    .slice(0, 40);
}
```

The same shape gives you user-defined search (`search:run` composing a native `posts:query`),
custom views (an accessor verb that reshapes the user's own object data), and reactions (an
action that writes a `shared`-scoped count). Every one of them is fuel-bounded and runs with the user's
authority, so every read is checked against what the user may read.

Where each enabler lands: `feed:candidates`/`posts:query` need the [query primitive](#the-query-primitive-collections);
avatars/media need [binary values](#binary--media-values); the actor document negotiates
`application/activity+json` vs HTML via [negotiation](#representation-negotiation); per-user scoping is
[run-as-caller](#run-as-the-caller); the federation engine reaches the network from
native handlers via `block_on`. An untrusted verb's one outbound path is the `llm` capability; the mediated outbound call
(see [Configuration → Mediated egress](configuration.md#mediated-egress)) is available only to embedder
routes, through `RouteContext::mediated_call`; a native verb makes its own outbound calls with its own
client through `block_on`. In this architecture the federation engine's egress stays trusted native
code.

## Operating an embedded host

An embedded host is configured and secured exactly like the stock one. It is the stock host plus
your registrations. So everything in [Configuration](configuration.md) applies unchanged: durable
storage (`RESTACT_DATA_DIR`) or the active-active PostgreSQL backend (`RESTACT_DATABASE_URL`),
authentication (`RESTACT_JWT_SECRET` / OIDC / trusted headers), per-request process isolation
(`RESTACT_ISOLATION=process`; remember the deterministic-builder rule above), quotas, CORS, and the
binary-blob cap (`RESTACT_MAX_BLOB_BYTES`). Run `RESTACT_DEMO_NATIVE=1` against the stock binary to
see a live native verb (`sys:objects`), a native query verb (`sys:query`), and a demo custom route
(`/.well-known/demo-webfinger`) before writing your own. These are the same registrations
[`scripts/native-test.sh`](../scripts/native-test.sh) exercises on both backends.

## See also

- [Authoring Verbs](authoring-verbs.md): the other side, writing the uploaded verbs your users deploy.
- [HTTP API](http-api.md): the wire surface your native verbs and routes sit beside.
- [Call a host from a browser app](guides/browser-apps.md): CORS, tokens and showing a verb's HTML in a sandboxed frame.
- [Architecture](architecture.md): where native verbs, the embedding seam, the query primitive, and blobs live in the code.
