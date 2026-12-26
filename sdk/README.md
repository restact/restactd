# Guest SDKs

Guidance and libraries for *writing* ACT verbs. A verb is a `wasm32-wasip2`
component for the [`rest-act:plugin@0.1.0`](../wit/) contract, in the world that names exactly
the capabilities it imports (from `plugin`, only `host`, to `plugin-object-compose-event-llm`). The table in the
`restact-sdk` section below lists the six worlds the SDK offers.

## Authoring a verb in Rust

Build with [`cargo-component`](https://github.com/bytecodealliance/cargo-component), which generates
the `wit-bindgen` bindings for you. The two annotated examples are the canonical reference:

- [`examples/word-count`](../examples/word-count) — a pure **function** on the minimal `plugin`
  world. `GET /…:wordCount`; cacheable; its only capability is `host.log`.
- [`examples/summarize`](../examples/summarize) — a side-effecting **action** on `plugin-compose`
  that **composes** `word-count` via `compose.invoke` (the composition pair). `POST /…:summarize`.

A verb crate is a `cdylib` that picks its world in `Cargo.toml`:

```toml
[dependencies]
wit-bindgen-rt = { version = "0.44", features = ["bitflags"] }
[lib]
crate-type = ["cdylib"]
[package.metadata.component.target]
path = "../../wit"
world = "plugin"          # or "plugin-compose" to compose other verbs
```

and implements the generated `Guest` trait:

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

Build: `cargo component build --release`, then upload via the management plane
(`PUT /act/<obj>:<verb>/code`, `Content-Type: application/wasm`).

## The `restact-sdk` crate ([`rust/`](rust), ADR-0036)

The reusable wrapper. A verb crate depends on `restact-sdk` (not `wit-bindgen`/`cargo-component`),
implements a `Verb` trait, and calls one macro — no hand-managed `bindings` module:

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

Build with **plain cargo** (the SDK carries the wit-bindgen export; the wasip2 target componentizes
it — no `cargo-component`):

```sh
cargo build --release --target wasm32-wasip2
# -> target/wasm32-wasip2/release/<crate>.wasm ; upload via PUT /act/<obj>:<verb>/code
```

**World selection is by Cargo feature**, so a verb imports exactly the capabilities it declares
(deny-by-default, ADR-0009):

| features | world | reachable host capabilities |
|---|---|---|
| *(none)* | `plugin` | `host` (`log`, `api_root`) |
| `compose` | `plugin-compose` | `host`, `compose` (`restact_sdk::compose`) |
| `object` | `plugin-object` | `host`, `object` (`restact_sdk::object`), `identity` (`restact_sdk::caller`) |
| `compose,object` | `plugin-object-compose` | all of the above |
| `event` (implies `object`) | `plugin-object-event` | the `object` set plus `event` (`restact_sdk::publish`) |
| `compose,event` | `plugin-object-compose-event` | everything |

With the `object` feature, `restact_sdk::object` wraps the `object` capability: `path`, `get`, `set`,
`get_at`, `set_at`, `set_at_if` (compare-and-swap), `remove`, `remove_at`, `delete`, `delete_at`, `shape`, `shape_at`, `get_bytes`, `get_bytes_at`, `set_bytes`, `set_bytes_at`, `remove_bytes`, `remove_bytes_at`, `set_subject`, `set_subject_at` and
the paginated `query`. `restact_sdk::caller` reads the runs-as-caller identity: `subject`,
`is_anonymous`, `roles`, `scopes`, `groups`, `claim` and `subject_kind`. `subject` is an opaque pairwise identifier by default; `object::set_subject` stores the real one, and on a pairwise host it is refused `403` unless the caller's own token carries `identity:disclose` or the verb's owner started the work. `invoker` and `actor` are reachable raw under
`restact_sdk::bindings::rest_act::plugin::identity`, as is anything else the wrappers don't cover.

World selection is exact when the verb crate is a **leaf** in its feature graph (the usual case).
Cargo features unify across a build, so a transitive dependency that enabled `compose` would widen
the world — this is reported accurately and still grant-gated by the host (which derives capabilities
from the binary's real imports, not any guest claim), so it is never a silent escalation, but keep
verb crates lean to keep the manifest minimal.

The crate is **self-contained**: it vendors the WIT under `sdk/rust/wit/` (kept in sync with
the canonical `wit/` by `make check-sdk-wit`), so it builds independent of the repo layout. Until the
crate is on crates.io, depend on it by path from a checkout, as shown above.

Worked examples: [`examples/word-count-sdk`](../examples/word-count-sdk) (function, `plugin`) and
[`examples/summarize-sdk`](../examples/summarize-sdk) (composing action, `compose` feature), plus
[`examples/obj-probe-sdk`](../examples/obj-probe-sdk) (the `object` and `event` features) and
[`examples/obj-probe-wscope-sdk`](../examples/obj-probe-wscope-sdk) (the `object` feature alone).

## Editor types for JavaScript and Python verbs

The script tiers have no import line, so an editor reports `obj`, `caller`, `log`, `apiRoot` (Python `api_root`), `compose`,
`publish` and `llm` as undefined. The type files declare them. They list exactly what the two runners install, and
`make check-verb-types` fails when a runner, the WIT or a type file drifts from
[`bindings.json`](bindings.json).

A release carries the same four files, so a verb author without a checkout has them: under `share/restactd/types/` (`js/restact.d.ts`, `js/restact-web.d.ts`, `python/restact.pyi`, `python/__builtins__.pyi`) in the `restactd` and `restactd-full` archives and at `/usr/local/share/restactd/types/` in the images, and under `share/restact/types/` in the `restact` client archive.

**JavaScript.** [`js/restact.d.ts`](js/restact.d.ts) is a global script file. Copy it next to your
verb and reference it from the verb file:

```js
/// <reference path="restact.d.ts" />
```

or list it in `jsconfig.json` or `tsconfig.json`. The runner is QuickJS with no DOM, so leave the
browser and Node typings out; the `Console` declaration merges with them if you keep them.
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

with the files at `typings/restact.pyi` and `typings/__builtins__.pyi`. mypy has no builtins hook, so a verb file that uses the names bare is reported as undefined. Put
the stub where mypy can find it (`mypy_path = typings` in `mypy.ini`, or `MYPYPATH=typings`) and
import the names under a guard, because the runner has no module called `restact`. The comment silences
Pyright, which otherwise warns that the stub has no source module:

```python
from typing import TYPE_CHECKING
if TYPE_CHECKING:
    from restact import obj, caller, log, api_root, compose, publish, llm  # pyright: ignore[reportMissingModuleSource]
```

The Python runner provides `obj.path()`, `obj.set_at_if(path, name, value, expected=None)`,
`obj.query(prefix=None, order_by=None, descending=False, predicate=None, limit=None, cursor=None)`,
`caller.actor()` and `caller.invoker()`, and the stubs declare them. Every call except `log` takes
its arguments by keyword as well as by position (`llm.complete`'s keyword is `req`, which the stub
leaves undeclared).

Property values are typed: a string, number, boolean, array or object (`RestactValue` in the JavaScript
stub, `PropertyValue` in the Python one). A string reads back as the same string, so narrow what
`obj.get` returns before you do arithmetic on it, for example `Number(obj.get("n") ?? 0)` in JavaScript or
`n = v if isinstance(v, int) else 0` after `v = obj.get("n")` in Python.

## Status

- **Tier 1 (Rust):** both the raw `cargo-component` pattern above **and** the `restact-sdk` wrapper
  (ADR-0036) are verified end-to-end by the examples and the host integration tests. Ergonomic
  wrappers cover `compose`, `event` (`publish`), `object` (`restact_sdk::object`) and `identity`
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
