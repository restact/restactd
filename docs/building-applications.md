# Building Applications on REST:ACT

Most of these docs describe REST:ACT from the *outside* — how to upload a verb, invoke it, store
object data. This one is about building a **whole application** on top of the host: embedding it as a
library, exposing your own trusted functionality as composable verbs and routes, and letting
untrusted third parties safely extend the experience.

It is the platform-builder's counterpart to [Authoring Verbs](authoring-verbs.md) (which is written
for the people *uploading* verbs to your platform).

## The two-tier model

A REST:ACT application has two kinds of code, with a hard trust boundary between them:

| | **Trusted platform** | **Untrusted experience layer** |
|---|---|---|
| **Who writes it** | You (the operator) | Your users / third parties |
| **What it is** | Native Rust verbs + custom HTTP routes, **compiled into your binary** | Sandboxed verbs **uploaded over HTTP** (wasm / JavaScript / Python) |
| **Trust** | TCB — full authority of the process | Confined — only what its world imports + what the caller could do |
| **How it runs** | A host function ([ADR-0052](../spec/decisions/0052-native-verbs-and-embedding-api.md)) | Wasmtime sandbox, fuel/epoch/memory metered |
| **Examples** | `feed:candidates`, a WebFinger route, federation delivery | a user's custom feed ranking, a profile widget, a redaction filter |

The platform exposes **primitives**; users **compose** them. A native `feed:candidates` verb does the
privileged, expensive work (an indexed query over everyone's posts, run as the caller); an *uploaded*
`timeline:rank` verb a user wrote calls it and re-orders the result however they like. The user's
code never touches the database directly, never sees another user's private data, and is bounded by
fuel — but the *behavior* is theirs.

This is what makes REST:ACT a substrate for **user-programmable products** rather than just a
function runner: the trusted core and the untrusted extensions meet through the same attenuated,
run-as-caller capability machinery, so "let users shape their own experience" stops being a security
liability.

> **When do I need to embed at all?** If everything your platform does can be expressed as uploaded
> verbs over object data, you don't — run the stock `restactd` binary and deploy verbs to it.
> Embed when the platform itself needs to *do* something untrusted code can't be given directly:
> talk to another server (federation, outbound HTTP), serve a non-`/v1` URL (WebFinger, an
> ActivityPub actor document), or expose a privileged primitive (a cross-user indexed query) as a
> verb users may compose but not bypass.

## The embedding API

The host is a Rust **library**, `restactd`, as well as the stock `restactd`
binary ([ADR-0052](../spec/decisions/0052-native-verbs-and-embedding-api.md) Phase 3). Your
application is its own crate that depends on it.

```toml
# Cargo.toml of your platform crate
[dependencies]
restactd = { path = "../restactd/host" }   # or a git dep; the crate is not on crates.io
anyhow = "1"
```

```rust
// src/main.rs of your platform crate — a thin entry, exactly like the stock binary.
use std::sync::Arc;
use restactd::{HostBuilder, NativeCtx, NativeVerbSpec, Policy, VerbKind};

fn main() -> anyhow::Result<()> {
    let builder = HostBuilder::new()
        .register_native_verb(
            "feed:candidates",
            NativeVerbSpec::new(VerbKind::Function, Policy::default_for("anonymous")),
            Arc::new(|ctx: &mut NativeCtx| {
                // ...privileged work, run as the caller (see below)...
                Ok(b"[]".to_vec())
            }),
        );
    restactd::run(builder)
}
```

`restactd::run(builder)` is the embedding entry point: it opens the configured backends (the same
`RESTACT_DATA_DIR` / `RESTACT_DATABASE_URL` / isolation / auth env vars as the stock host), applies
your `HostBuilder`, bootstraps, and serves. The stock binary is literally
`fn main() { restactd::run_default() }` — `run_default()` is `run(configure_host())` with the
default extension set. **Your binary keeps every operational knob in [Configuration](configuration.md)**;
embedding only *adds* native verbs and routes — and, opt-in, the reference host's own built-in
static site (`HostBuilder::with_builtin_site()`, [ADR-0106](../spec/decisions/0106-builtin-site-off-by-default.md)).
A default `HostBuilder` never mounts it, so `GET /` and the other site paths are free for your own
routes.

### `HostBuilder`

A builder collected before serving. Three chainable methods:

```rust
HostBuilder::new()
    .register_native_verb(route, spec, handler)   // a host-implemented verb
    .register_route(method, path, handler)        // a custom non-/v1 HTTP route
    .with_builtin_site()                          // opt in to the reference host's own site
```

`with_builtin_site()` ([ADR-0106](../spec/decisions/0106-builtin-site-off-by-default.md)) mounts
the reference host's demo static site (10 pages, `/uses/{name}`, 3 assets, 6 example sources) AND
its `repo_doc` fallback, which serves six top-level directories of the process's **working
directory** read-only — a disclosure surface, not something to turn on casually off-box. It's
idempotent, takes no argument, and there's no disabling counterpart: **off is the default**, so a
plain `HostBuilder::new()` never mounts it and `GET /`/`GET /index.html`/etc. are ordinary
custom-route territory for your own `register_route` calls.

`HostBuilder` is `Clone` and cheap to clone (handlers are `Arc`s). That matters for **process
isolation**: under `RESTACT_ISOLATION=process` the per-request worker re-execs your binary, so it
re-runs `main` and rebuilds the same builder — your native verbs resolve identically in the parent
and the worker. The only rule: **build the `HostBuilder` deterministically** (the worker must produce
the same registrations the parent did). Reading env vars to decide what to register is fine (the
worker inherits them); registering based on a random seed or wall-clock is not.

### Native verbs — `register_native_verb`

A native verb is the trusted analogue of an uploaded one. It is resolved, composed,
accessor-dispatched, run-as-caller, policy-checked, and quota'd **exactly like any verb** — it's just
backed by a Rust function instead of a wasm component, and is protocol-invisible (a client cannot
tell). It consumes no fuel (it's TCB code) and is bounded by wall-time + the per-tenant quota.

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

[`NativeVerbSpec`](../host/src/wasm_exec/native.rs) carries everything a deployed verb would —
`kind`, `policy`, `produces`, `data_properties`, `runs_as_owner`, and the capability grants
(`granted_data` / `granted_compose` / `granted_event`). The grants are deny-by-default: a verb that
doesn't set `granted_data` provably can't reach object data, same as an uploaded verb whose world
doesn't import `object`.

The handler receives a **`NativeCtx`** — the trusted mirror of the sandbox's host state, reusing the
identical capability cores so native and wasm behavior match:

| `NativeCtx` method | What it does |
|---|---|
| `input()` | the request payload bytes |
| `get` / `set` / `get_at` / `set_at` | object-data capability (ACL- & scope-aware, run-as-caller) |
| `get_bytes(path)` | read a binary object value `(content_type, bytes)` ([binary values](#binary--media-values)) |
| `query(prefix, order_by, descending, predicate, limit, cursor)` | the [ordered collection query](#the-query-primitive-collections), ACL-filtered as the caller |
| `compose(verb, input)` | invoke another verb under the shared attenuated budget |
| `publish(topic, name, data)` | emit an event (gated by `granted_event`); name 1-128 bytes, no ASCII control chars, else `invalid-input` |
| `subject` / `is_anonymous` / `roles` / `scopes` / `groups` / `claim` | the run-as-caller identity ([ADR-0027](../spec/decisions/0027-caller-identity-capability.md)) |
| `accept` / `header` / `method` / `set_content_type` | the request context, for [representation negotiation](#representation-negotiation) |
| `block_on(future)` | drive an `async` future to completion (e.g. an outbound HTTP call) from the synchronous handler |
| `object_path()` | the bound object's path (for accessor verbs) |

**Default-vs-override.** A native verb is a *default* that an uploaded verb at the same
`(object, verb)` key **shadows**: deploy an upload and it wins; remove it and the native re-appears. A
*more specific* upload also outranks a native at a less specific pattern. This is how a platform ships
a sensible built-in (`timeline:rank` that just sorts by time) that any user may replace with their own
upload — and get the default back by un-deploying.

### Custom routes — `register_route`

Native verbs live under `/v1`. To serve URLs the protocol doesn't define — a WebFinger endpoint, an
ActivityPub actor document or inbox, an OAuth callback — register a plain HTTP route:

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
        // `rc.exec` is the narrowed RouteExecutor — read/query/invoke, run-as a principal.
        let body = serde_json::json!({ "subject": resource });
        Ok(RouteResponse::ok("application/jrd+json", serde_json::to_vec(&body).unwrap_or_default()))
    }),
);
```

The handler is a synchronous `Fn(RouteContext) -> Result<RouteResponse, RouteError>` run on the
blocking pool (so it may `block_on` outbound I/O without starving the reactor); an `Err(RouteError)`
maps to an `application/problem+json` response, so `?` works for failures.
[`RouteContext`](../host/src/lib.rs) gives it the method, path, raw query, headers (lowercased;
`rc.header("user-agent")`), body bytes, and a **`RouteExecutor`** (`rc.exec`) — a *narrowed*
read/query/invoke handle (`object_get`/`object_put`/`object_get_blob`/`object_put_blob`/`query_objects`/
`invoke`/`resolve_kind`, each taking an explicit `&Principal`). It deliberately does **not** expose the
control-plane methods (`reset`/`remove`/`set_policy`/…), so a custom route can't reach them by
construction. **Auth is the handler's concern**: federation routes verify their own HTTP signatures
and choose the principal; a public WebFinger uses `Principal::anonymous`. [`RouteResponse`](../host/src/lib.rs)
has `ok(content_type, body)`, `json(body)`, `status(code, msg)`, and `.with_header(name, value)`.
Custom routes are mounted only in the parent's router; a `(path, method)` pair that collides with a
built-in route panics at startup (an operator error, surfaced loudly). The 20 built-in site paths
([ADR-0106](../spec/decisions/0106-builtin-site-off-by-default.md)) are free custom-route territory
unless `with_builtin_site()` is on, in which case they collide like any other built-in.

## The enablers

Four capabilities (mostly [ADR-0053](../spec/decisions/0053-data-plane-enablers-query-negotiation-binary.md))
are what make a real, data-shaped application — a feed, a profile, media — buildable.

### The query primitive (collections)

Object data is more than key/value lookups: the store has an **ordered, prefix-scoped,
predicate-filtered, cursor-paginated** query. A native verb reaches it via `ctx.query(...)`, and it is
the foundation of any *collection* — a timeline, an outbox, a search result, a leaderboard. This
ordered primitive has **no wire feature token** — it is native-only by design (the platform controls
what is queryable); the separate `object-query` token gates only the `GET /v1?filter=/read_mask=`
listing refinement.

```rust
// "newest 20 posts in this user's outbox" — run AS the caller, so ACLs apply.
let (rows, next) = ctx.query(
    "outbox/alice/",      // prefix: scope the scan to one collection
    Some("ts"),           // order_by: a property value (store ISO-8601 → lexicographic = chrono)
    true,                 // descending
    None,                 // optional (key, value) equality predicate
    20,                   // limit
    None,                 // keyset cursor from a previous page's `next`
);
// rows: Vec<QueryObject{ path, readable (its readable props), order_value }>;
// next: Option<Cursor> when more remain.
```

ACL filtering happens **above** the store (`Executor::query_objects`): the listing is always ⊆ what
the caller could read, with honest keyset pagination (it over-fetches so a page is never silently
truncated by ACL drops). On the PostgreSQL backend this is a real indexed SQL query with a
`(order, path)` keyset, not a scan. Uploaded verbs reach ordered queries by **composing a native
query verb** you expose (e.g. `feed:candidates`) — the platform controls exactly what is queryable,
so the WIT capability surface stays unchanged. The same primitive backs `GET /v1` object listing
(`order_by`-by-path, `filter=`, `pageToken`).

> **Always paginate via the cursor — don't infer "done" from a short page.** To bound per-request
> work (a low-privilege query over a large store would otherwise scan everything), `query()` caps the
> candidates it examines per call; if it hits the cap it returns a **short page plus a continuation
> cursor**. So a `next` of `Some(cursor)` means "call again from here," even when fewer than `limit`
> rows came back; only `next == None` means the collection is exhausted.

### Binary / media values

A property's value can be **binary** — an avatar, a header image, post media — stored as a
content-addressed blob with a tiny `$blob` reference in the attribute map, not base64 in JSON
(features `binary-values` + `object-binary`):

- **Data plane:** `PUT /v1/users/alice/avatar` with `Content-Type: image/png` stores the bytes; a
  `GET` serves them back with that content type + a content-hash `ETag`. The object's representation
  *is* the bytes — internally the dedup'd blob store holds them and the object keeps a tiny
  `$blob` reference, so the per-object size cap bounds the reference, not the media.
- **Verbs:** a native verb reads bytes with `ctx.get_bytes(path)`; an uploaded wasm verb with the
  additive `object.get-bytes` / `get-bytes-at` methods (SDK: `object::get_bytes()`).

Because a verb's output is already binary, the canonical pattern is a **read-time transform** — an
`avatar:get` accessor that reads the stored image, transforms it by caller/time/locale, and returns
the new bytes — with no second stored copy and no write capability needed. (Verb-*persisted* binary,
`set-bytes`, and streaming are deferred.)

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
`application/vnd.api+json`, …), not an ActivityPub one-off — the *mechanism* is in the host; each
representation's *document shape* is yours.

### Run-as-caller — the per-user property

Every capability — native or uploaded, `query`/`get`/`set`/`compose` — is evaluated against the
**caller's** principal ([ADR-0027](../spec/decisions/0027-caller-identity-capability.md)). A native
`feed:candidates` invoked by Alice reads only what Alice could read; the same verb invoked by Bob sees
Bob's view. This is *why* you can safely let users upload feed/search/view logic that composes your
primitives: their code inherits their authority and can never exceed it. (A platform verb that must
act with its *owner's* authority instead — e.g. a moderation hook — opts in with `runs_as_owner`,
setuid-style, [ADR-0044](../spec/decisions/0044-runs-as-owner.md).)

## Worked example: a social platform users can reshape

Put it together as the motivating case — an ActivityPub server that interoperates with Mastodon, whose
differentiator is that **users shape their own experience**: custom feed ranking, custom search,
custom views of their own data.

**The split.** The federation *engine* — HTTP signatures, delivery, inbox processing, key management —
is trusted **native** code in your binary (it makes outbound calls and owns crypto, which untrusted
code can't be handed). The *experience layer* — how a timeline is ranked, what a search does, how a
profile renders — is **untrusted, user-uploaded verbs** that run as the user and compose your
primitives.

```rust
fn main() -> anyhow::Result<()> {
    let b = HostBuilder::new()
        // ── platform primitives (native, composable, run-as-caller) ──────────────
        // Candidate posts for a timeline: an indexed query over the people the caller
        // follows. Privileged + expensive; users compose it but can't bypass it.
        .register_native_verb("feed:candidates", feed_spec(), Arc::new(feed_candidates))
        // A read-time avatar transform (binary in, binary out).
        .register_native_verb("users/{id}/avatar:get", avatar_spec(), Arc::new(avatar_get))
        // The platform's default timeline ranking — any user may shadow it with an upload.
        .register_native_verb("users/{id}/timeline:rank", rank_spec(), Arc::new(default_rank))
        // ── federation surfaces (custom routes, the engine owns crypto/egress) ────
        .register_route("GET",  "/.well-known/webfinger", Arc::new(webfinger))
        .register_route("GET",  "/users/{id}",            Arc::new(actor_document)) // Accept-negotiated
        .register_route("POST", "/users/{id}/inbox",      Arc::new(inbox));         // verifies HTTP sigs
    restactd::run(b)
}
```

Now a user makes the platform *theirs* without you shipping anything — they upload a verb (JavaScript,
no toolchain) that re-ranks the native candidates:

```javascript
// timeline:rank — deployed by the user at users/alice/timeline:rank, shadowing the default.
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

The same shape gives you user-defined **search** (`search:run` composing a native `posts:query`),
**custom views** (an accessor verb that reshapes the user's own object data), and **reactions** (an
action that writes a `shared`-scoped count). Every one of them is fuel-bounded, runs as the user, and
can't read anyone else's private data — because it flows through the same capability machinery as the
trusted core.

**Where each enabler lands:** `feed:candidates`/`posts:query` need the [query primitive](#the-query-primitive-collections);
avatars/media need [binary values](#binary--media-values); the actor document negotiates
`application/activity+json` vs HTML via [negotiation](#representation-negotiation); per-user scoping is
[run-as-caller](#run-as-caller--the-per-user-property); the federation engine reaches the network from
native handlers via `block_on`. The federation egress capability *broker* for letting **untrusted**
verbs make outbound calls is a separate, deferred design
([ADR-0051](../spec/decisions/0051-host-capability-tier-broker.md) / [PLUGIN.md](../PLUGIN.md)) — in
this architecture egress stays trusted native code, so it isn't needed.

## Operating an embedded host

An embedded host is configured and secured exactly like the stock one — it *is* the stock host plus
your registrations. So everything in [Configuration](configuration.md) applies unchanged: durable
storage (`RESTACT_DATA_DIR`) or the active-active PostgreSQL backend (`RESTACT_DATABASE_URL`),
authentication (`RESTACT_JWT_SECRET` / OIDC / trusted headers), per-request process isolation
(`RESTACT_ISOLATION=process` — remember the deterministic-builder rule above), quotas, CORS, and the
binary-blob cap (`RESTACT_MAX_BLOB_BYTES`). Run `RESTACT_DEMO_NATIVE=1` against the *stock* binary to
see a live native verb (`sys:objects`), a native query verb (`sys:query`), and a demo custom route
(`/.well-known/demo-webfinger`) before writing your own — the same registrations
[`scripts/native-test.sh`](../scripts/native-test.sh) exercises on both backends.

## See also

- [Authoring Verbs](authoring-verbs.md) — the other side: writing the *uploaded* verbs your users deploy.
- [HTTP API](http-api.md) — the wire surface your native verbs and routes sit beside.
- [Architecture](architecture.md) — where native verbs, the embedding seam, the query primitive, and blobs live in the code.
- [ADR-0052](../spec/decisions/0052-native-verbs-and-embedding-api.md) — native verbs + the embedding API.
- [ADR-0053](../spec/decisions/0053-data-plane-enablers-query-negotiation-binary.md) — the query primitive, representation negotiation, and binary object values.
- [ADR-0051](../spec/decisions/0051-host-capability-tier-broker.md) / [PLUGIN.md](../PLUGIN.md) — the (deferred) outbound-capability broker for untrusted egress.
