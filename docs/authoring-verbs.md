# Authoring Verbs

A **verb** is a sandboxed unit of functionality you upload and invoke over HTTP. Physically it's a
`wasm32-wasip2` WebAssembly component (or a core wasm module via the byte ABI) that implements the
frozen [`rest-act:plugin@0.1.0`](../wit/world.wit) contract. This guide shows how to write one.

## Concepts you need first

- **Function vs. action.** A *function* is pure and side-effect-free → invoked with `GET`, safe
  and cacheable. An *action* has side effects → invoked with `POST`. You declare the kind at
  deploy time (`?kind=function`); the host enforces the HTTP method taxonomy.
- **The two worlds = your capability manifest.** Your verb targets exactly *one* WIT world, and
  that world *is* the exhaustive list of host capabilities it can reach. Deny-by-default.
- **Run-as-caller.** Your verb executes with the caller's authority, intersected with what it
  declared and what the target's policy allows. It can never do something the caller couldn't.

See [`spec/concepts.md`](../spec/concepts.md) for the full model.

## The two worlds

| World | Imports | Use it for |
|---|---|---|
| `plugin` | `host` (structured `log`) | The minimal, deny-by-default verb. Most business logic. |
| `plugin-compose` | `host` + gated `compose` | A verb that invokes *other* verbs (`plugin` ⊕ `compose`). |
| `plugin-object` | `host` + gated `object` | A verb that reads/writes its object's data (`plugin` ⊕ `object`; ADR-0023). |
| `plugin-object-compose` | `host` + `object` + `compose` | Data access **and** composition. |

There is intentionally **no** `wasi:filesystem` and **no** `wasi:sockets` in any world. A verb
that doesn't import a capability provably cannot reach it. Targeting `plugin-compose` is itself the
composition declaration — a host links `compose` only for verbs built against that world and
refuses to link it to a bare-`plugin` verb.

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

A verb that only transforms its input is a glorified function. The thing that makes REST/ACT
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
  chain, or any other path — gated by that object's read ACL. (Arbitrary-path *writes*, `set-at`,
  are deferred.)

Access is **ACL- and scope-aware** ([data properties](http-api.md), ADR-0020): a property may be
`instance`-scoped (per concrete object — the default) or `shared` (one value on the definition
ancestor), `final` (write-once), and gated by per-property read/write ACLs. Everything is evaluated
against the **runs-as-caller** principal — a verb can never read or write what the caller couldn't.
Capability access is gated and attenuated exactly like composition: a verb that doesn't import
`object` provably cannot reach any object data.

The [`render-html`](../examples/render-html) example is the reference consumer: it reads
`this.document` (Markdown) and returns HTML. See
[ADR-0023](../spec/decisions/0023-object-data-capability.md).

> **Where does the data come from?** A verb reads/writes data through the capability; it is stored
> via the [data plane](http-api.md#data-plane) (`PUT /v1/<obj>`) or by another verb's `set`. The
> markdown for the docs you're reading was seeded with `PUT /v1/docs/<name>`.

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

## In-browser AssemblyScript (no server toolchain)

The [playground](../site/playground.html) compiles AssemblyScript to a **core wasm module** in the
browser against a tiny `restact` byte ABI, then deploys it — no `cargo-component`, no server-side
build step. This is the core-module execution path: leaf verbs only (no composition), run under
the same fuel/epoch/memory limits as components.

The example sources live in [`site/examples/`](../site/) (`act.ts`, `hello.ts`, `counter.ts`) and
compile to `examples/as-build/` (gitignored) via:

```sh
./scripts/build-as-examples.sh        # needs Node/npx; same sources the playground uses
```

If `examples/as-build/` is present, the host bootstraps these examples on startup
(`RESTACT_AS_EXAMPLES_DIR`, default `examples/as-build`).

## Language-agnostic uploads

WASM is the substrate, but the upload `Content-Type` declares the *source language* and the host
decides how to store and run it:

- `application/wasm` → run directly.
- `text/javascript` → compile via Javy/QuickJS at upload (host-dependent).
- other source types → transpile if the host has a toolchain.

The host stores *both* the original source and the compiled WASM (content-addressed);
`GET …:verb/code` honors `Accept` to return either. Discovery advertises which source languages a
host accepts; an unsupported one returns `415`. See
[ADR-0010](../spec/decisions/0010-language-agnostic-via-mime.md) and the
[source-languages registry](../spec/registries/).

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

- **Tier 1 (Rust):** the pattern above is verified end-to-end by the examples and the smoke suite.
  A reusable `restact-sdk` wrapper crate (a `Verb` trait + `log`/`compose` helpers + an
  `export_verb!` macro) is planned.
- **Tier 2 (to document):** TinyGo, C/C++ (WASI-SDK), and a size-capped JS/Javy option — any
  source the host can compile to a `rest-act:plugin@0.1.0` component.

See [`sdk/README.md`](../sdk/) for the latest.
