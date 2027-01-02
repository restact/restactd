# Guest SDKs

A REST:ACT verb is a function or action that clients call over HTTP. This directory
contains the Rust SDK for writing verbs and the editor types for JavaScript and Python.
For a first Rust verb, start with the `restact-sdk` crate below. If you want to generate
the bindings yourself, the next section shows how.

A compiled verb is a `wasm32-wasip2` component. The [`rest-act:plugin@0.1.0`](../wit/)
contract groups the interfaces a component can import into sets called *worlds*.
For example, `plugin` imports only `host`. The contract also defines broader worlds
such as `plugin-object-compose-event-llm`, which the Rust SDK doesn't expose.

## Authoring a verb in Rust

To work directly with the contract, use [`cargo-component`](https://github.com/bytecodealliance/cargo-component)
to generate the `wit-bindgen` bindings. These examples work together.

- [`examples/word-count`](../examples/word-count) counts words. Clients call this cacheable
  function with `GET /…:wordCount`. It uses the minimal `plugin` world and only calls `host.log`.
- [`examples/summarize`](../examples/summarize) calls `word-count` through `compose.invoke`.
  This action uses `plugin-compose`. Clients call it with `POST /…:summarize`.

Set the crate type to `cdylib` and choose the world in `Cargo.toml`.

```toml
[dependencies]
wit-bindgen-rt = { version = "0.44", features = ["bitflags"] }
[lib]
crate-type = ["cdylib"]
[package.metadata.component.target]
path = "../../wit"
world = "plugin"          # or "plugin-compose" to compose other verbs
```

Implement the generated `Guest` trait in the library.

```rust
mod bindings;
use bindings::rest_act::plugin::host::{log, LogLevel};
use bindings::{Guest, InvocationError, Payload};

struct Component;
impl Guest for Component {
    fn invoke(input: Payload) -> Result<Payload, InvocationError> {
        let text = String::from_utf8(input)
            .map_err(|_| InvocationError { code: "invalid-input".into(), message: "not UTF-8".into() })?;
        log(LogLevel::Debug, "counting");
        Ok(text.split_whitespace().count().to_string().into_bytes())
    }
}
bindings::export!(Component with_types_in bindings);
```

Run `cargo component build --release`. To replace an existing verb, upload the component
with `PUT /act/<obj>:<verb>/code` and `Content-Type: application/wasm`. For a first
deployment, see the word count example in the Rust SDK README.

## The `restact-sdk` crate ([`rust/`](rust), ADR-0036)

The SDK generates the `bindings` module for you. Add `restact-sdk` to your crate,
implement the `Verb` trait and export it with one macro. You can leave `wit-bindgen`
and `cargo-component` out of your project.

```toml
[dependencies]
restact-sdk = { path = "…/sdk/rust" }       # add features = ["compose"] to compose other verbs
[lib]
crate-type = ["cdylib"]
```

```rust
use restact_sdk::{export_verb, log, Error, ErrorExt, LogLevel, Payload, Verb};

struct WordCount;
impl Verb for WordCount {
    fn invoke(input: Payload) -> Result<Payload, Error> {
        let text = String::from_utf8(input).map_err(|_| Error::invalid_input("not UTF-8"))?;
        log(LogLevel::Debug, "counting");
        Ok(text.split_whitespace().count().to_string().into_bytes())
    }
}
export_verb!(WordCount);
```

Build with Cargo. The SDK supplies the export and the target produces the component,
so you can skip installing `cargo-component`.

```sh
cargo build --release --target wasm32-wasip2
# -> target/wasm32-wasip2/release/<crate>.wasm ; upload via PUT /act/<obj>:<verb>/code
```

Choose Cargo features for the capabilities your verb needs (ADR-0009). The table
lists the six worlds for verbs without HTTP request and response access. For HTTP
handlers, the SDK selects the smallest of three additional worlds that covers your
features. See the Rust SDK README for those combinations.

| features | world | reachable host capabilities |
|---|---|---|
| *(none)* | `plugin` | `host` (`log`, `api_root`) |
| `compose` | `plugin-compose` | `host`, `compose` (`restact_sdk::compose`, `compose_limited`) |
| `object` | `plugin-object` | `host`, `object` (`restact_sdk::object`), `identity` (`restact_sdk::caller`) |
| `compose,object` | `plugin-object-compose` | all of the above |
| `event` (implies `object`) | `plugin-object-event` | the `object` set plus `event` (`restact_sdk::publish`, `publish_ephemeral`) |
| `compose,event` | `plugin-object-compose-event` | all the capabilities above |

With the `object` feature, `restact_sdk::object` wraps the `object` capability: `path`, `get`, `set`,
`get_at`, `get_many_at`, `set_at`, `set_at_if` (compare-and-swap), `update_at`, `update_at_if`, `remove`, `remove_at`, `remove_at_if`, `delete`, `delete_at`, `shape`, `shape_at`, `get_bytes`, `get_bytes_at`, `set_bytes`, `set_bytes_at`, `remove_bytes`, `remove_bytes_at`, `set_subject`, `set_subject_at` and
the paginated `query` and `query_select`.

Use `restact_sdk::caller` to read the identity the verb runs as. It exposes `subject`,
`is_anonymous`, `roles`, `scopes`, `groups`, `claim` and `subject_kind`. By default,
`subject` is an opaque identifier specific to the user and the verb owner.
Use `object::set_subject` to store the real identifier. On a pairwise host, a call
outside the owner's own call chain needs `identity:disclose` on a non-delegated
credential or the host returns `403`. For `invoker` and `actor`, use the generated
bindings under `restact_sdk::bindings::rest_act::plugin::identity`.

Cargo combines features across dependencies. For example, a dependency that enables
`compose` can select a broader world for your verb. Check the dependency graph if
you see an unexpected import. The host checks the actual imports against its grants.

The crate includes a copy of the contract under `sdk/rust/wit/`. Run `make check-sdk-wit`
to compare it with `wit/`. The path dependency above uses the SDK from a local checkout.

Worked examples: [`examples/word-count-sdk`](../examples/word-count-sdk) (function, `plugin`) and
[`examples/summarize-sdk`](../examples/summarize-sdk) (composing action, `compose` feature), plus
[`examples/obj-probe-sdk`](../examples/obj-probe-sdk) (the `object` and `event` features) and
[`examples/obj-probe-wscope-sdk`](../examples/obj-probe-wscope-sdk) (the `object` feature alone).

## Editor types for JavaScript and Python verbs

The runners make `obj`, `caller`, `log`, `apiRoot` (Python `api_root`), `compose`,
`composeLimited` (Python `compose_limited`), `publish`, `publishEphemeral` (Python `publish_ephemeral`) and `llm` available without an import. If your editor flags them as undefined,
add the type files below. Run `make check-verb-types` to check the runners, WIT and type
files against [`bindings.json`](bindings.json).

Releases include `js/restact.d.ts`, `js/restact-web.d.ts`, `python/restact.pyi` and
`python/__builtins__.pyi`. Where to find them depends on how you installed REST:ACT.

- In the `restactd` and `restactd-full` archives, look under `share/restactd/types/`.
- In the container images, look under `/usr/local/share/restactd/types/`.
- In the `restact` client archive, look under `share/restact/types/`.

**JavaScript.** [`js/restact.d.ts`](js/restact.d.ts) is a global script file. Copy it next to your
verb and reference it from the verb file:

```js
/// <reference path="restact.d.ts" />
```

You can also list it in `jsconfig.json` or `tsconfig.json`. QuickJS runs without a DOM.
Leave out browser and Node typings, which would merge with the `Console` declaration.
[`js/restact-web.d.ts`](js/restact-web.d.ts) declares the web-platform globals the runner provides
(`TextEncoder`, `TextDecoder`, `URL`, `URLSearchParams`, `structuredClone`, `crypto`, `navigator`, `reportError`,
`self`, `atob`, `btoa`, `performance`, `queueMicrotask` and `DOMException`); list it beside `restact.d.ts`.
It is the only source of those names under `"types": []`, and `lib.dom.d.ts` would add names the runner lacks:

```json
{ "compilerOptions": { "checkJs": true, "lib": ["ES2023"], "types": [] },
  "files": ["restact.d.ts", "restact-web.d.ts", "my-verb.js"] }
```

**Python.** [`python/restact.pyi`](python/restact.pyi) holds the types and
[`python/__builtins__.pyi`](python/__builtins__.pyi) makes the names visible without an import.
For Pyright and Pylance, put both files in a stub directory and name it in `pyrightconfig.json`:

```json
{ "stubPath": "typings" }
```

This configuration looks for `typings/restact.pyi` and `typings/__builtins__.pyi`.

mypy has no builtins hook, so it reports the names as undefined. Put
the stub where mypy can find it (`mypy_path = typings` in `mypy.ini`, or `MYPYPATH=typings`) and
import the names under a guard, because the runner has no module called `restact`. The comment silences
Pyright, which otherwise warns that the stub has no source module:

```python
from typing import TYPE_CHECKING
if TYPE_CHECKING:
    from restact import obj, caller, log, api_root, compose, compose_limited, publish, publish_ephemeral, llm  # pyright: ignore[reportMissingModuleSource]
```

The Python runner provides `obj.path()`, `obj.get_many_at(path, names, *, max_bytes=...)`, `obj.set_at_if(path, name, value, expected=None)`,
`obj.update_at(path, name, value)`, `obj.update_at_if(path, name, value, expected=None, compare=None)`,
`obj.remove_at_if(path, name, expected=None, compare=None)`,
`obj.query(prefix=None, order_by=None, descending=False, predicate=None, limit=None, cursor=None, *, max_bytes=...)`,
`obj.query_select(prefix, properties, order_by=None, ...)`,
`compose_limited(verb, input="", fuel=None, wall_ms=None)`,
`caller.actor()` and `caller.invoker()`, and the stubs declare them. Every call except `log` takes
its arguments by keyword as well as by position, `max_bytes` by keyword only (`llm.complete`'s keyword is `req`, which the stub
leaves undeclared).

Property values are typed: a string, number, boolean, array or object (`RestactValue` in the JavaScript
stub, `PropertyValue` in the Python one). A string reads back as the same string, so narrow what
`obj.get` returns before you do arithmetic on it, for example `Number(obj.get("n") ?? 0)` in JavaScript or
`n = v if isinstance(v, int) else 0` after `v = obj.get("n")` in Python.

## Status

- **Tier 1 (Rust):** both the raw `cargo-component` pattern above **and** the `restact-sdk` wrapper
  (ADR-0036) are verified end-to-end by the examples and the host integration tests. Ergonomic
  wrappers cover `compose`, `event` (`publish`, `publish_ephemeral`), `object` (`restact_sdk::object`) and `identity`
  (`restact_sdk::caller`). `invoker` and `actor` have no `caller` wrapper; call them raw under
  `restact_sdk::bindings::rest_act::plugin::identity`. The SDK has no world with the `llm` import.
- **JavaScript (first-class, host-interpreted):** upload a `function invoke(input){…}` file as
  `text/javascript` and the reference host *interprets* it through a shared embedded-QuickJS runner
  component — no toolchain, no per-upload compilation, same sandbox/limits/capabilities as a wasm
  verb ([ADR-0024](../spec/decisions/0024-js-scripting-embed-interpret.md); see
  [docs/authoring-verbs.md](../docs/authoring-verbs.md#javascript-server-side-no-toolchain)).
- **Python (first-class, host-interpreted):** upload a `def invoke(input): …` file as `text/x-python`
  and the reference host *interprets* it through a shared embedded monty runner component — no
  toolchain, no per-upload compilation, same sandbox/limits/capabilities as a wasm verb
  ([ADR-0025](../spec/decisions/0025-python-scripting-tier-monty.md); see
  [docs/authoring-verbs.md](../docs/authoring-verbs.md#python-server-side-no-toolchain)).
- **Tier 2 (to document):** TinyGo, C/C++ (WASI-SDK), and Rust-as-source — any source the host can
  compile to a `rest-act:plugin@0.1.0` component via a sandboxed build step (deferred;
  [source-languages registry](https://github.com/restact/restact/blob/main/registries/source-languages.md)).
