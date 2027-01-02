# restact-sdk cheatsheet

Verified against `sdk/rust/src/lib.rs`, `sdk/rust/Cargo.toml`, `examples/word-count-sdk`,
`examples/summarize-sdk`. Crate version 0.1.0-rc.4, edition 2021, `rust-version = "1.88"`.

## Cargo features → worlds

```toml
restact-sdk = { path = "…/sdk/rust", features = ["compose"] }   # pick the minimum
```

| features | world | capabilities |
|---|---|---|
| *(none)* | `plugin` | `host` (`log`, `api_root`) |
| `compose` | `plugin-compose` | `host`, `compose` |
| `object` | `plugin-object` | `host`, `object`, `identity` |
| `compose,object` | `plugin-object-compose` | + `compose` |
| `event` | `plugin-object-event` | `host`, `object`, `identity`, `event` (`event` implies `object`) |
| `compose,event` | `plugin-object-compose-event` | all |
| `http` | `plugin-http-handler` | `host`, `request`, `response` |
| `http` with `object` | `plugin-object-http-handler` | + `object`, `identity` |
| `http` with `compose` or `event` | `plugin-object-compose-event-http-handler` | `host`, `compose`, `object`, `identity`, `event` + `request`, `response` (no `llm`) |

World selection is exact only when the verb crate is a **leaf** in its feature graph. Cargo
unifies features across a build, so a transitive dep that enables `compose` widens this
crate's world. That is not an escalation (the host re-derives capabilities from the binary's
real imports and grant-gates them), but keep verb crates lean.

## The contract

```rust
pub trait Verb { fn invoke(input: Payload) -> Result<Payload, Error>; }
export_verb!(MyVerb);   // exactly once, at the crate root
```

- `Payload = Vec<u8>` — opaque bytes in and out.
- `Error = InvocationError { code: String, message: String }`.

## Error constructors (`ErrorExt`)

```rust
use restact_sdk::ErrorExt;
Error::invalid_input(msg)   // code "invalid-input"  -> HTTP 422 (verb-returned)
Error::not_found(msg)       // code "not-found"      -> HTTP 404
Error::new(code, msg)       // lower-kebab-case, <= 64 bytes (else invalid-input); unrecognized code -> 422
```

There is **no** `Error::forbidden` / `Error::final_property` helper. For any other code use
`Error::new("forbidden", "…")`, `Error::new("property-final", "…")`, etc.

## Helpers by feature

Always available:
```rust
use restact_sdk::{api_root, log, LogLevel};
log(LogLevel::Debug, "msg");           // also Info / Warn / Error / Trace
let link = format!("{}/orders/17", api_root());   // the API root's path, `/act` on restactd, same in every frame (feature `host-api-root`)
```

`compose` feature:
```rust
use restact_sdk::compose;
let out: Vec<u8> = compose("docs:wordCount", input_bytes)?;   // &[u8] in, Payload out
// An undeployed target is Err(Error { code: "verb-not-deployed", .. }); only that code means
// absent, any other failure (not-found included) is a refusal.

// With limits for this call (feature composition-limits): at least one, none zero, else invalid-input.
// Set wall_ms as well as fuel for a verb you do not trust.
use restact_sdk::{compose_limited, CallLimits};
let out = compose_limited("docs:wordCount", input_bytes, CallLimits { fuel: Some(10_000_000), wall_ms: Some(50) })?;
// Err code "call-limit": only this verb sees it; passed on it becomes cpu-budget or timeout.
// What the callee committed stays.
```

`event` feature (a side effect → a `function` verb is refused with `forbidden-side-effect`):
```rust
use restact_sdk::publish;
publish("rooms/lobby", "posted", r#"{"id":1}"#)?;   // (topic, name, data) ; the topic is an object path: its `publish` list, else the owner and the owner's code, must admit this publish (`forbidden`), and with nothing stored and no anchor above it a path has no owner ; data is a UTF-8 string; name is 1-128 bytes, no ASCII control chars, not `onCreate`/`onChange`/`onDelete`/`gap` (`forbidden`); data is empty or a JSON object with no top-level `$` member (else `invalid-input`); the host adds `$publisher`; topic at most 1024 bytes (`invalid-input`); data over 64 KiB stamped, or over 4 MiB published in one invocation, is `413 payload-too-large`
// For the streams open now with `?ephemeral=1` only, never stored (host feature `ephemeral-events`): same arguments,
// grant, checks and errors, data at most 4096 bytes stamped. A component that calls it links only on a host that has it.
use restact_sdk::publish_ephemeral;
publish_ephemeral("rooms/lobby", "typing", "{}")?;
```

`http` feature (feature `verb-http-handler`; the verb must be deployed with `http=true`, which a host without the token refuses):
```rust
use restact_sdk::http;
http::request::method()                  -> String                   // the method of the request that started this frame
http::request::header("accept-language") -> Result<Option<String>, Error>   // only names declared in `request_headers`; undeclared = invalid-input
http::request::query("tag")           -> Result<Option<String>, Error>   // first value; only names declared in `request_query` (`verb-http-query`); undeclared = invalid-input
http::request::query_all("tag")       -> Result<Vec<String>, Error>      // every value in order
http::response::set_status(201)?;                                    // checked now and again at return; outside the verb's table = 500 invalid-verb-response
http::response::set_header("Location", "/act/notes/7")?;             // Content-Disposition, Cache-Control, Content-Language, Location only; a relative `notes/7` resolves against the request URL (feature `verb-relative-location`; a first segment with `:` needs `./`)
http::response::set_content_type("text/plain")?;                    // must be the verb's `produces` or one of its `http_produces`
// then return the body as usual: Ok(b"created".to_vec())
```
Deploy with `http=true&produces=text/plain` (plus `request_headers`, `http_produces`, `redirects` as needed;
`restact-publish-verbs/references/publish-options.md`). A component importing the setters is refused without
`http=true`. Working crate: `examples/http-sdk`. The status table and header rules are in
`restact-http-basics/references/http-cheatsheet.md`.

The `object` feature exposes the bound object (`this`) and other objects. The host
checks access as the caller by default. With `runs_as=owner`, the host checks
the caller's execute permission, then uses the verb owner's subject alone.

```rust
use restact_sdk::object;
object::get("title")               -> Option<PropertyValue>        // None if absent OR read-denied
object::set("views", PropertyValue::Json("42".into())) -> Result<(), Error>       // side effect; action-only; `forbidden`; for an object the caller can neither read nor write, a creation's refusal (`object-too-large`, then `quota`, then `ancestor-claim`), else `not-found`
object::get_at("docs/intro", "n")  -> Option<PropertyValue>        // another object, ACL-gated
object::get_many_at("docs/intro", &["n", "t"]) -> Vec<(String, PropertyValue)> // one pair per name get_at would answer, by name; one version of the object's own values; over 2048 names `invalid-input`; feature `object-get-many`
object::set_at("docs/intro", "n", PropertyValue::Text("1".into())) -> Result<(), Error>   // cross-object write, subject to the object policy and property ACL
// PropertyValue = Text(String) | Json(String): a JSON string vs any other JSON value as text (typed-values); feature `json` adds TryFrom<serde_json::Value> both ways
object::remove("views")            -> Result<(), Error>       // remove a property of this; authorized as `set`; unset = Ok; `property-final` if set final; `object-too-large` past 1,024 distinct names (1 MiB) held for one object
object::remove_at("docs/intro", "n") -> Result<(), Error>     // remove from another object, subject to the object policy and property ACL; `not-found` if no object at the path
// a write refused by a DECLARED property's `acl` (`forbidden`) or `final` (`property-final`) ends the call with that refusal even if you handle the Err: held writes are dropped, later writes/compose/publish are refused; a composing verb may handle the callee's error
// a value over a declared property's `maxBytes` is `object-too-large`; it does not end the call, so a verb may store a shorter one
// get/get_at/get_many_at/get_bytes* see this call's own writes; shape*/query/query_select read committed state only
object::shape()                    -> ObjectShape             // { properties, children, verbs }; examines at most the first 10,000 children in path order (readable or not), use query to see all; past the wall-clock limit the invocation ends with `timeout`
object::shape_at("docs/intro")     -> ObjectShape
object::path()                     -> Option<String>          // the CONCRETE path of this (never the route pattern); None if unbound or no object grant
object::set_at_if(p, n, v, Some("old")) -> Result<(), Error> // per-property compare-and-swap; expected None = iff absent; `precondition-failed` on mismatch (always, uncompared, for a caller who may write but not read the property: bound retries)
object::update_at(p, n, v)         -> Result<(), Error> // set_at that never creates: `not-found` for an absent object; a held write whose object is gone at the commit fails `conflict`; feature `object-update`
object::update_at_if(p, n, v, Some(e), None) -> Result<(), Error> // update_at plus a comparison of property `compare` (last argument, None = n; expected None = not set): `not-found` or `precondition-failed` (always, uncompared, for a property the caller may not read: bound retries); commits at the call; `unsupported-consistency` under `atomic-invocation` and in an HTTP verb; feature `object-update`
object::remove_at_if(p, n, Some(e), None) -> Result<(), Error>  // remove_at plus the comparison of update_at_if: `not-found` or `precondition-failed`; with the comparison met, unset n = Ok, nothing changes; commits at the call; `unsupported-consistency` under `atomic-invocation` and in an HTTP verb; feature `object-remove-if`
object::query(prefix, Some("ord"), false, None, 200, cursor) -> QueryPage // ACL-filtered, ordered page of objects under a prefix (empty, or ending in `/` and able to begin an object path, else `invalid-input`): (prefix, order_by, descending, predicate Option<(name, value)>, limit, cursor Option<&QueryCursor>); the host clamps `limit`; thread page.cursor back in unchanged until it is None (a short page is not the end); past the wall-clock limit the invocation ends with `timeout`
object::query_select(prefix, Some("ord"), false, None, 200, cursor, &["title"]) -> QueryPage // query whose rows carry only the named properties (&[] = none; over 1024 names `invalid-input`); feature `verb-object-query-select`
object::get_bytes()                -> Option<(String, Vec<u8>)>   // (content_type, bytes) of this' $blob
object::get_bytes_at("users/a/avatar") -> Option<(String, Vec<u8>)>
object::set_bytes("image/png", &data)  -> Result<(), Error>  // write this' binary value (compiled verbs only; script tiers read and remove, never write); needs host feature `object-binary-write`; capped by the blob limit, the per-object caps and quota
object::remove_bytes() / object::remove_bytes_at(path) -> Result<(), Error>  // remove the binary value only; ok when none; needs `object-binary-write`
object::delete() / object::delete_at(path) -> Result<(), Error>  // delete an object as a data-plane DELETE by the runs-as principal; needs host feature `object-delete`; `not-found`, `forbidden`, `object-binding` (strict binding, a verb is anchored there), `conflict` on a later write to the path (`not-found` from `update_at`/`update_at_if`)
object::set_bytes_at("users/a/avatar", "image/png", &data) -> Result<(), Error>
```

The `object` feature also exposes the identity the verb runs as.

```rust
use restact_sdk::caller;
caller::subject()      -> Option<String>   // None when anonymous
caller::is_anonymous() -> bool
caller::roles()        -> Vec<String>
caller::scopes()       -> Vec<String>
caller::groups()       -> Vec<String>
caller::claim("dept")  -> Option<String>   // None unless the operator lists the name
caller::subject_kind() -> caller::SubjectForm  // Real | Pairwise (subject() is pairwise by default, ADR-0173)
object::set_subject(name) / set_subject_at(path, name)  // store the real subject (feature object-set-subject)
```

On a pairwise host, storing the real subject requires `identity:disclose` on a
non-delegated credential unless the verb is on its owner's own call chain.
Anonymous callers have no subject to store.

`caller::invoker()` / `caller::actor()` are not wrapped; call them raw as
`restact_sdk::bindings::rest_act::plugin::identity::{invoker, actor}`.

The gated `object` + ambient `identity` bindings are also reachable raw under the `object`
feature via `restact_sdk::bindings::rest_act::plugin::{object, identity}` — the `object` /
`caller` modules above are the ergonomic wrappers.

## Build + artifact

```sh
rustup target add wasm32-wasip2                    # once
cargo build --release --target wasm32-wasip2
# -> target/wasm32-wasip2/release/<crate>.wasm     (crate name '-' becomes '_')
```

Plain cargo — no `cargo-component`. The SDK generates its `bindings` module in `build.rs`
(wit-bindgen 0.64) and carries the `export_verb!`-driven export macro, so the wasip2 target
componentizes the cdylib directly.

A deploy refused `400 invalid-component` names the rejected wasm feature in `detail` (for example
`exceptions proposal not enabled`). The host refuses exception handling, GC (including `externref`, which
wasm-bindgen emits), wide arithmetic, threads, component-model async and component-model maps; build without them (no
`-C target-feature=+exception-handling`, `+wide-arithmetic` or `+atomics`). It also refuses a component
that compiles more than `RESTACT_MAX_COMPONENT_FUNCTIONS` functions (default 50,000) or flattens to more than
2048 component instances, or declares a component-typed import; the detail names which limit fired and both
numbers, or the construct. A component whose compiled form needs over 128 MiB to keep loaded is refused too (`the
compiled component needs more memory to keep loaded than this host allows`); split it or drop unused exports and types.

## Gotchas

- **`default-features = false` on wit-bindgen.** The SDK's Cargo.toml sets this deliberately
  (it drops wit-bindgen's `macros`, `async`, `std`, `bitflags` and `macro-string`
  features, which the generated bindings don't use). Don't change it in your verb crate;
  you only depend on the SDK.
- **`[workspace]` in the verb Cargo.toml** — an empty `[workspace]` table detaches the crate
  from any parent workspace (verbs build for a different target with a different profile).
- A `function` may compose only functions; declaring a call to an action fails deploy with
  `400 invalid-call-graph`.
