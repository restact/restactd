# Authoring Verbs

A **verb** is a sandboxed unit of functionality you upload and invoke over HTTP. Physically it's a
`wasm32-wasip2` WebAssembly component implementing the frozen
[`rest-act:plugin@0.1.0`](../wit/world.wit) contract — written directly (Rust), or as a JavaScript
file the host *interprets* through a shared runner component (no toolchain;
[below](#javascript-server-side-no-toolchain)). This guide shows how to write one.

## Concepts you need first

- **Function vs. action.** A *function* is pure and side-effect-free → invoked with `GET`, safe
  and cacheable. An *action* has side effects → invoked with `POST`. You declare the kind at
  deploy time (`?kind=function`); the host enforces the HTTP method taxonomy.
- **The two worlds = your capability manifest.** Your verb targets exactly *one* WIT world, and
  that world *is* the exhaustive list of host capabilities it can reach. Deny-by-default.
- **Run-as-caller.** Your verb executes with the caller's authority, intersected with what it
  declared and what the target's policy allows. It can never do something the caller couldn't.

See [`concepts.md`](https://github.com/stackumi/restact-specs/blob/main/concepts.md) for the full model.

## The worlds

| World | Imports | Use it for |
|---|---|---|
| `plugin` | `host` (structured `log`) | The minimal, deny-by-default verb. Most business logic. |
| `plugin-compose` | `host` + gated `compose` | A verb that invokes *other* verbs (`plugin` ⊕ `compose`). |
| `plugin-identity` | `host` + ambient `identity` | A verb that reads its caller (`plugin` ⊕ `identity`; ADR-0027). |
| `plugin-object` | `host` + gated `object` (+ ambient `identity`) | A verb that reads/writes its object's data (`plugin` ⊕ `object`; ADR-0023). |
| `plugin-object-compose` | `host` + `object` + `compose` (+ ambient `identity`) | Data access **and** composition. |

There is intentionally **no** `wasi:filesystem` and **no** `wasi:sockets` in any world. A verb
that doesn't import a capability provably cannot reach it. Targeting `plugin-compose` is itself the
composition declaration — a host links `compose` only for verbs built against that world and
refuses to link it to a bare-`plugin` verb. The `identity` capability (ADR-0027) is the exception:
it is **ambient** like `log` — a verb imports it to read its caller, but the host links it with no
grant or attenuation, because it conveys no authority the caller doesn't already hold.

Inspect/validate the contract with:

```sh
wasm-tools component wit wit/
```

## Authoring in Rust (the reference path)

Verbs are built with [`cargo-component`](https://github.com/bytecodealliance/cargo-component),
which generates the `wit-bindgen` bindings. The two annotated examples are the canonical
reference:

- [`examples/word-count`](../examples/word-count) — a pure **function** on the minimal `plugin`
  world (`GET /…:wordCount`, cacheable, only `host.log`).
- [`examples/summarize`](../examples/summarize) — a side-effecting **action** on `plugin-compose`
  that **composes** `word-count` (`POST /…:summarize`).

> **Prefer the SDK for new verbs.** The [`restact-sdk`](../sdk/rust) crate (ADR-0036) wraps all of the
> below: a verb becomes a `cdylib` depending on `restact-sdk`, a `Verb` impl, and one `export_verb!`
> line — no hand-managed `bindings` module, and it builds with plain `cargo build --target
> wasm32-wasip2` (no `cargo-component`). The world is chosen by Cargo feature (`compose`/`object`), so
> the capability manifest stays exact. See [`sdk/README.md`](../sdk/README.md) and
> [`examples/word-count-sdk`](../examples/word-count-sdk) / [`examples/summarize-sdk`](../examples/summarize-sdk).
> The sections below show the underlying raw `bindings` path, which the SDK is a thin wrapper over.

### 1. Crate setup

A verb crate is a `cdylib` that picks its world in `Cargo.toml`:

```toml
[dependencies]
wit-bindgen-rt = { version = "0.44", features = ["bitflags"] }

[lib]
crate-type = ["cdylib"]

[package.metadata.component.target]
path  = "../../wit"
world = "plugin"          # or "plugin-compose" to compose other verbs
```

> The `examples/` and `sdk/` crates are **excluded from the root Cargo workspace** — they build
> for a different target with a different tool. The workspace is just `host` + `conformance`.

### 2. Implement the `Guest` trait

```rust
mod bindings;
use bindings::rest_act::plugin::host::{log, LogLevel};
use bindings::{Guest, InvocationError, Payload};

struct Component;

impl Guest for Component {
    fn invoke(input: Payload) -> Result<Payload, InvocationError> {
        let text = String::from_utf8(input).map_err(|_| InvocationError {
            code: "invalid-input".into(),
            message: "not UTF-8".into(),
        })?;
        log(LogLevel::Debug, "counting");
        Ok(text.split_whitespace().count().to_string().into_bytes())
    }
}

bindings::export!(Component with_types_in bindings);
```

The contract is simple: `invoke(payload) -> result<payload, invocation-error>`. The payload is
opaque bytes (`list<u8>`); encoding is an HTTP-layer concern. An `invocation-error` carries a
stable machine `code` and a human-readable `message`, which the host maps onto an HTTP status +
RFC 9457 Problem Details response.

### 3. Build and deploy

```sh
cargo component build --release
# component lands in target/wasm32-wasip2/release/<crate>.wasm

curl -X POST --data-binary @target/wasm32-wasip2/release/word_count.wasm \
  'localhost:8080/v1/modules?verb=docs:wordCount&kind=function'        # -> 201
```

Or upload as a verb property after the route exists:

```sh
curl -X PUT -H 'Content-Type: application/wasm' \
  --data-binary @path/to/verb.wasm  localhost:8080/v1/docs:wordCount/code   # -> 204
```

See [HTTP API → Management plane](http-api.md#management-plane) for the full deploy surface
(`code`/`policy`/`meta`, replace, delete).

## Acting on object data

A verb that only transforms its input is a glorified function. The thing that makes REST:ACT
powerful is a verb that **acts on server-side data** — the object it is bound to (`this`). Target
the `plugin-object` world and import the gated `object` interface:

```rust
use bindings::rest_act::plugin::object;

// inside invoke():
let doc = object::get("document");                 // Option<String> — read this.document
object::set("views", &format!("{}", n + 1))        // Result<_, error> — write this.views
    .map_err(|e| InvocationError { code: e.code, message: e.message })?;
```

- **`get(name)`** returns the property's value, or `None` if absent **or** the caller is not
  permitted to read it (a read-denied property is indistinguishable from absent).
- **`set(name, value)`** writes it, or returns an error on a write-ACL denial (`forbidden`) or a
  write-once (`final`) property that is already set (`property-final`).
- **`get-at(path, name)`** reads a property of *another* object — an ancestor on the inheritance
  chain, or any other path — gated by that object's read ACL.
- **`set-at(path, name, value)`** *writes* a property on another object (ADR-0033), gated exactly as a
  data-plane `PUT /v1/<path>` by the **runs-as-caller** principal — the cross-object write-policy
  intersection, so a verb can never write what its caller couldn't. Commits synchronously (unlike the
  buffered `set` on `this`).
- **`shape()` / `shape-at(path)`** return an object's shape (ADR-0033): `{ properties, children,
  verbs }` — the readable property names, readable direct child object paths, and invokable verb
  names. `shape()` reflects committed state (a `set` earlier in the same invocation isn't visible
  until commit).
- **`get-bytes()` / `get-bytes-at(path)`** read an object's **binary** value (ADR-0053) — the
  `(content-type, bytes)` of its content-addressed `$blob`, or `None` (same object-level read gate as
  `get`). Additive methods on the frozen `object` interface, advertised as the `object-binary`
  feature; the SDK exposes `object::get_bytes()`. Because a verb's output is already binary, this is
  the **read-time media transform** pattern — an `avatar:get` accessor reads the stored image,
  transforms it, and returns the new bytes (no `set-bytes`, no second copy). *Binary read is available
  to wasm verbs; the JavaScript/Python tiers don't bridge it yet.*

Access is **ACL- and scope-aware** ([data properties](http-api.md), ADR-0020): a property may be
`instance`-scoped (per concrete object — the default) or `shared` (one value on the definition
ancestor), `final` (write-once), and gated by per-property read/write ACLs. Everything is evaluated
against the **runs-as-caller** principal — a verb can never read or write what the caller couldn't.
Capability access is gated and attenuated exactly like composition: a verb that doesn't import
`object` provably cannot reach any object data.

The [`render-html`](../examples/render-html) example is the reference consumer: it reads
`this.document` (Markdown) and returns HTML. See
ADR-0023.

> **Where does the data come from?** A verb reads/writes data through the capability; it is stored
> via the [data plane](http-api.md#data-plane-the-noun) (`PUT /v1/<obj>`) or by another verb's `set`. The
> markdown for the docs you're reading was seeded with `PUT /v1/docs/<name>`.

## Reading the caller (identity)

Any verb can read **who invoked it** through the `identity` interface (ADR-0027) — the same
runs-as-caller principal the host uses for authorization, exposed read-only. Target the
`plugin-identity` world (the object worlds import it too) and use:

```rust
use bindings::rest_act::plugin::identity;

// inside invoke():
let who   = identity::subject().unwrap_or_else(|| "anonymous".into());  // Option<String>
let signed_in = !identity::is_anonymous();
let roles = identity::roles();                                          // Vec<String>
let dept  = identity::claim("dept");                                    // Option<String>
```

Unlike `object`/`compose`, `identity` is **ambient**: no deploy-time grant, no attenuation, no ACL —
it conveys no authority the verb doesn't already hold (it runs *as* this caller) and the egress-free
sandbox can't leak it. Use it to audit, personalize, or key per-user data (e.g.
`obj.set("lastEditor", &who)`). Anonymous callers have no subject and empty roles/scopes/claims. See
ADR-0027.

## Composition

To call another verb, target `plugin-compose` (or `plugin-object-compose`) and declare every edge at
deploy time:

```rust
use bindings::rest_act::plugin::compose::invoke as call_verb;

// inside your invoke():
let counted = call_verb("docs:wordCount", text.as_bytes())
    .map_err(|e| InvocationError { code: e.code, message: e.message })?;
```

```sh
# declare the call graph with ?calls=
curl -X POST --data-binary @summarize.wasm \
  'localhost:8080/v1/modules?verb=docs:summarize&calls=docs:wordCount'
```

The host enforces the declared graph (undeclared edge → `403`), a shared per-request budget,
depth/fan-out limits, cycle detection (`508`), and capability attenuation. Functions may chain
freely; actions chain only when declared. See [Architecture → Composition](architecture.md#composition).

The verb you call may be **native** — a privileged primitive the platform exposes (an indexed
cross-user query, a media transform) that your uploaded verb composes but cannot bypass. This is how
an uploaded feed-ranking or search verb reaches ordered queries: it calls a platform verb like
`feed:candidates` (run as you, so it sees only what you could). It is indistinguishable from calling
any other verb. If you are building the *platform* — registering those primitives, embedding the host
— see [Building Applications](building-applications.md).

## JavaScript (server-side, no toolchain)

You can author a verb in plain JavaScript and upload it as **source** — no `cargo-component`, no
build step. The host does **not** compile it; it stores the script and **interprets** it at invoke
time through one trusted, shared QuickJS **runner** component it ships
(ADR-0024). The script runs inside the
same wasmtime sandbox under the same fuel/epoch/memory limits as any verb, and reaches the same host
capabilities — so a JS verb has the same behaviors (path inheritance, object data, composition,
ACLs, runs-as-caller) as a wasm one, gated identically.

Write a single file defining `function invoke(input)`:

```js
function invoke(input) {
  const n = Number(obj.get("views") ?? "0") + 1;   // read this.views
  obj.set("views", String(n));                       // write it back
  log(`viewed ${n} times`);                          // host.log
  return `views: ${n}`;                              // string body; an object/array is JSON-stringified
}
```

The host capabilities are available as **globals** (each bridges to the matching WIT import; per-verb
authority is still gated by `allowed_calls` + the property ACLs + grants + policy):

| Global | Maps to | Notes |
|---|---|---|
| `log(msg)`, `console.log(msg)` | `host.log` | structured logging |
| `compose(verb, input?)` | `compose.invoke` | returns the callee's output string; throws on a compose error |
| `obj.get(name)` | `object.get` | reads `this`'s property (or `undefined` if absent / read-denied) |
| `obj.set(name, value)` | `object.set` | writes it; throws on a write-ACL denial or a `final` property |
| `obj.getAt(path, name)` | `object.get-at` | reads another object's property (ACL-gated) |
| `obj.setAt(path, name, value)` | `object.set-at` | writes another object's property (gated as the caller; ADR-0033) |
| `obj.shape()` / `obj.shapeAt(path)` | `object.shape`/`shape-at` | `{properties, children, verbs}` of `this` / another object (ADR-0033) |
| `caller.subject()` | `identity.subject` | the caller's id, or `null` when anonymous (ADR-0027) |
| `caller.isAnonymous()` | `identity.is-anonymous` | `true` when unauthenticated |
| `caller.roles()`, `caller.scopes()`, `caller.groups()` | `identity.roles`/`scopes`/`groups` | string arrays (may be empty) |
| `caller.claim(name)` | `identity.claim` | a single scalar token claim, or `null` |
| `caller.invoker()` | `identity.invoker` | the principal on whose behalf the whole invocation tree runs; not ambient: `null` unless the verb was deployed with `?invoker=1` (ADR-0084) |
| `publish(topic, name, data?)` | `event.publish` | publishes an event; gated by the event grant, throws when denied (ADR-0030) |
| `obj.query(options)` | `object.query` | a page of objects under a path prefix, ACL-filtered (feature `verb-object-query`, ADR-0071); the Python tier does not bridge it |
| `obj.path()` | `object.path` | the concrete path of the object the verb is bound to, or `null` when unbound (ADR-0080) |
| `caller.actor()` | `identity.actor` | feature `identity-actor`, ambient: the delegation actor's id (ADR-0109) when a delegation bounds this frame, else `null` |

Deploy the source the same way as a component. On `POST /v1/modules` the `lang` query parameter
declares the language (the host reads it only from `?lang=`, not from `Content-Type`). On `PUT …/code`
the `Content-Type` selects it:

```sh
# As a new route (POST /v1/modules), declaring the source language:
curl -gX POST -H 'Content-Type: text/javascript' --data-binary @view.js \
  'localhost:8080/v1/modules?verb=profiles/{id}:view&kind=action&lang=text/javascript'   # -> 201

# Or as a verb's code property after the route exists:
curl -gX PUT -H 'Content-Type: text/javascript' --data-binary @view.js \
  'localhost:8080/v1/profiles/{id}:view/code'                                            # -> 204
```

`GET …:verb/code` with `Accept: text/javascript` returns the stored source (the source representation
of the verb; there is no compiled twin — the executable is the shared runner). The JavaScript tier is
**optional**: it is present only when the host was started with the runner
(`scripts/build-js-runner.sh`; `RESTACT_JS_RUNNER_WASM`). When it's absent, discovery omits
`text/javascript` and an upload with `?lang=text/javascript` returns `415`. Check
`acceptedSourceLanguages` in the [discovery document](http-api.md) (`/.well-known/restact`).

A source upload is syntax-checked at deploy by a compile-only parse; a script that does not parse is
rejected up front with `422` (`restact_code: invalid-source`), carrying the engine's message, rather
than a `201` that only fails at first invoke. Runtime errors (reference errors, thrown values) still
surface at invoke as `script-error`.

### Distinguishing host errors (applies to BOTH scripting tiers)

A host-capability error — a write-ACL denial, a `final` property, a failed compare-and-swap — is
thrown as an ordinary catchable exception (`Error` in JS, `RuntimeError` in Python). **There is no
`.code` property on it.** The structured code travels *inside the message*, delimited by SOH
(`U+0001`), written `\u0001` below:

```text
\u0001restact-host-error\u0001<code>\u0001<message>
```

So the obvious-looking test is silently wrong, and wrong in the dangerous direction:

```js
catch (e) { if (e.code !== "precondition-failed") throw e; }   // WRONG — e.code is always undefined,
                                                               // so this ALWAYS rethrows, and a retry
                                                               // loop never retries even once.
```

Parse the message instead:

```js
function hostCode(e) {                       // -> "precondition-failed" | "forbidden" | … | null
  const m = String((e && e.message) || "");
  return m.startsWith("\u0001restact-host-error\u0001") ? m.split("\u0001")[2] : null;
}
```

```python
def host_code(e):                            # -> str | None
    m = str(e)
    return m.split("\u0001")[2] if m.startswith("\u0001restact-host-error\u0001") else None
```

Two rules follow from how the runners work ([js-runner](../examples/js-runner/src/lib.rs),
[py-runner](../examples/py-runner/src/lib.rs) — they mirror each other exactly):

- **Rethrow the original exception, never a replacement.** Only the *final propagating* exception is
  inspected, so wrapping a host error in a new one downgrades its structured code (`forbidden` → 403)
  to a generic `script-error`. That is deliberate — it stops a swallowed host error leaking its detail
  to a caller — but it also means `throw new Error(e.message)` quietly loses the mapping.
- **Do not construct that tag yourself.** A script-thrown message that merely *looks* tagged is still
  reported as `script-error`; the sentinel is honored only on errors the host itself raised.

**This is a scripting-tier quirk only — Rust verbs are unaffected.** In Rust the error crossing the
WIT boundary is a structured `invocation-error` record, so `e.code` is a real field and the
[object-data examples above](#acting-on-object-data) (`InvocationError { code: e.code, … }`) are
correct as written. The scripting tiers have no way to carry a second field across a thrown
exception, which is why the code is folded into the message there.

Why this warrants a section rather than discovery: the failure is invisible until real contention. A
CAS retry loop written against `e.code` looks correct, passes every sequential test, and reveals
itself only as lost updates under concurrent load.

### Caveats and operational notes

The JavaScript tier is interpreted (ADR-0024);
a few properties follow from that design:

- **Text in, text out.** A script's `invoke(input)` receives the request input decoded as UTF-8
  (invalid bytes are replaced lossily — binary input is **not** preserved), and its return value is
  coerced to a text body: a string passes through, an object/array is JSON-stringified, and
  `null`/`undefined` is an empty body. Compose results are likewise decoded as UTF-8. For binary
  payloads, author the verb in Rust.
- **A thrown error's message reaches the caller.** An uncaught exception surfaces as a `script-error`
  whose **message text** (including any QuickJS source location) is returned in the RFC 9457
  `detail`. Don't put secrets in error messages, and treat a script's diagnostics as
  caller-visible.
- **The source is parsed on every invoke.** There is no persistent bytecode cache; each invocation
  re-evaluates the stored script. Keep hot scripts small.
- **The runner is trusted (TCB).** Every JS verb shares the one runner component, so a script's
  capability surface is enforced by the host's runtime gates (`allowed_calls`, property ACLs, grants,
  policy), not by a per-verb WIT world. The runner is built from a network-fetched WASI SDK; its
  content hash is reproducible only when the build is pinned (the runner's `Cargo.lock` is committed
  and `rquickjs` is pinned to `=0.13.0`).

## Python (server-side, no toolchain)

You can author a verb in plain Python and upload it as **source** — no `cargo-component`, no build
step. The host does **not** compile it; it stores the script and **interprets** it at invoke time
through one trusted, shared **monty** runner component it ships
(ADR-0025). The script runs inside the same
wasmtime sandbox under the same fuel/epoch/memory limits as any verb, and reaches the same host
capabilities — so a Python verb has the same behaviors (path inheritance, object data, composition,
ACLs, runs-as-caller) as a wasm one, gated identically.

Write a single file defining `def invoke(input)`:

```python
def invoke(input):
    n = int(obj.get("count") or 0) + 1   # read this.count
    obj.set("count", str(n))             # write it back
    return {"count": n}                  # dict body; JSON-serialized
```

The host capabilities are available (each bridges to the matching WIT import; per-verb authority is
still gated by `allowed_calls` + the property ACLs + grants + policy):

| Capability | Maps to | Notes |
|---|---|---|
| `log(msg)` | `host.log` | structured logging |
| `compose(verb, input)` | `compose.invoke` | returns the callee's output string; raises on a compose error |
| `obj.get(name)` | `object.get` | reads `this`'s property (or `None` if absent / read-denied) |
| `obj.set(name, value)` | `object.set` | writes it; raises on a write-ACL denial or a `final` property |
| `obj.get_at(path, name)` | `object.get-at` | reads another object's property (ACL-gated); note the snake_case name (vs JS `getAt`) |
| `obj.set_at(path, name, value)` | `object.set-at` | writes another object's property (gated as the caller; ADR-0033) |
| `obj.shape()` / `obj.shape_at(path)` | `object.shape`/`shape-at` | a dataclass with `.properties`/`.children`/`.verbs` (ADR-0033) |
| `caller.subject()` | `identity.subject` | the caller's id, or `None` when anonymous (ADR-0027) |
| `caller.is_anonymous()` | `identity.is-anonymous` | `True` when unauthenticated |
| `caller.roles()`, `caller.scopes()`, `caller.groups()` | `identity.roles`/`scopes`/`groups` | lists of strings (may be empty) |
| `publish(topic, name, data)` | `event.publish` | publishes an event; gated by the event grant, raises when denied (ADR-0030) |
| `caller.claim(name)` | `identity.claim` | a single scalar token claim, or `None` |

Deploy the source the same way as a component. On `POST /v1/modules` the `lang` query parameter
declares the language (the host reads it only from `?lang=`, not from `Content-Type`). On `PUT …/code`
the `Content-Type` selects it:

```sh
# As a new route (POST /v1/modules), declaring the source language:
curl -gX POST -H 'Content-Type: text/x-python' --data-binary @view.py \
  'localhost:8080/v1/modules?verb=profiles/{id}:view&kind=action&lang=text/x-python'   # -> 201

# Or replace an existing verb's code in place (here the `Content-Type` selects the language):
curl -gX PUT -H 'Content-Type: text/x-python' --data-binary @view.py \
  'localhost:8080/v1/profiles/{id}:view/code'                                          # -> 204
```

`GET …:verb/code` with `Accept: text/x-python` returns the stored source (the source representation
of the verb; there is no compiled twin — the executable is the shared runner). The Python tier is
**optional**: it is present only when the host was started with the runner
(`scripts/build-py-runner.sh`; `RESTACT_PY_RUNNER_WASM`). When it's absent, discovery omits
`text/x-python` and an upload with `?lang=text/x-python` returns `415`. Check `acceptedSourceLanguages` in the
[discovery document](http-api.md) (`/.well-known/restact`).

A source upload is syntax-checked at deploy by a parse-only validation (like the JS tier — **not**
type-checking); a script that does not parse is rejected up front with `422`
(`restact_code: invalid-source`), carrying the engine's message, rather than a `201` that only fails
at first invoke. Runtime errors still surface at invoke as `script-error`.

### Caveats and operational notes

The Python tier is interpreted (ADR-0025);
the same properties as the JS tier follow from that design:

- **Text in, text out.** A script's `invoke(input)` receives the request input as a string, and its
  return value is coerced to a text body: a `str` passes through, a `dict`/`list`/number is
  JSON-serialized, and `None` is an empty body. For binary payloads, author the verb in Rust.
- **A raised error's message reaches the caller.** An uncaught exception surfaces as a `script-error`
  whose **message text** is returned in the RFC 9457 `detail`. Don't put secrets in error messages,
  and treat a script's diagnostics as caller-visible.
- **The source is parsed on every invoke.** There is no persistent cache; each
  invocation re-evaluates the stored script. Keep hot scripts small.
- **The runner is trusted (TCB).** Every Python verb shares the one monty runner component, so a
  script's capability surface is enforced by the host's runtime gates (`allowed_calls`, property
  ACLs, grants, policy), not by a per-verb WIT world.

## Language-agnostic uploads

WASM is the substrate, but the upload declares the *source language* (`?lang=` on `POST /v1/modules`, `Content-Type` on a `PUT …/code`) and the host
decides how to store and run it — either compiling the source to a component, or storing it and
**interpreting** it through a host-provided runtime component:

- `application/wasm` → run directly.
- `text/javascript` → stored as source and **interpreted** by the embedded QuickJS runner
  ([above](#javascript-server-side-no-toolchain)); no per-upload compilation.
- `text/x-python` → stored as source and **interpreted** by the embedded monty runner
  (ADR-0025,
  [above](#python-server-side-no-toolchain)); no per-upload compilation.
- other source types (e.g. `text/x-rust`) → compiled/transpiled to a component *if* the host has a
  sandboxed toolchain. The reference host has none, so these return `415`.

The host stores the original source (and, for the compile path, the compiled WASM —
content-addressed); `GET …:verb/code` honors `Accept` to return the source. Discovery advertises
which source languages a host accepts; an unsupported one returns `415`. See
ADR-0010 and the
[source-languages registry](https://github.com/stackumi/restact-specs/blob/main/registries/source-languages.md).

## Deployment gotchas

- With authentication on, object binding is `strict`: the parent object must exist before you deploy a
  `{id}` verb under it, or the deploy answers `409`.
- A new verb is owner-only. Deploy with `exec=public` (or share it with `PUT …/policy`) for anyone
  else to invoke it.
- Verbs named `list`, `get`, `set`, `create`, `update` and `delete` are accessors: they take over the
  matching data-plane requests on their object instead of being ordinary verbs.
- Delete a `{id}` verb with `DELETE /v1/<pattern-with-{id}>:verb/code`, using `curl -g` so the braces
  survive.

## Describing a verb (OpenAPI)

To document a verb in an OpenAPI 3.1 spec, use the [`x-restact`](../openapi/) extension: declare
`kind`, `binding`, `capabilities`, `callGraph`, `consistency`, and async support, aligned
field-for-field with the WIT contract. The schema is strict and enforces spec rules as cross-field
constraints (a function can't invoke an action, composition requires `plugin-compose`, accessor
names are the reserved data-method names, etc.). Validate with:

```sh
python3 openapi/scripts/validate.py
```

## SDK status

- Rust: the [`restact-sdk`](../sdk/rust/) crate gives you a `Verb` trait, `log`/`compose` helpers and an
  `export_verb!` macro, so a verb builds with plain `cargo build --target wasm32-wasip2`. The
  examples and the smoke suite exercise it end to end.
- JavaScript and Python: host-interpreted tiers that need no toolchain, run by the shared QuickJS
  and monty runners (ADR-0024, ADR-0025); see the sections above.
- Other languages (TinyGo, C/C++ with the WASI SDK): any toolchain that produces a
  `rest-act:plugin@0.1.0` component can upload `application/wasm`.

See [`sdk/README.md`](../sdk/) for the latest.
