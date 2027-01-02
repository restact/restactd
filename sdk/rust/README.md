# restact-sdk

Use this crate to write a Rust function or action that clients can call over HTTP
on a [REST:ACT](https://github.com/restact/restactd) server. Implement the `Verb` trait
and export it with the SDK macro. Cargo builds a `wasm32-wasip2` component that the
server runs in a sandbox with resource limits and capability checks.

**Count words in a request.** Start with a Rust library crate named word-count.
Add these settings to Cargo.toml, keeping the package section.

```toml
[dependencies]
restact-sdk = "0.1.0-rc.6"

[lib]
crate-type = ["cdylib"]
```

In src/lib.rs, decode the request as UTF-8 and return the word count as bytes.

```rust
use restact_sdk::{export_verb, log, Error, ErrorExt, LogLevel, Payload, Verb};

struct WordCount;

impl Verb for WordCount {
    fn invoke(input: Payload) -> Result<Payload, Error> {
        let text = String::from_utf8(input).map_err(|_| Error::invalid_input("input is not UTF-8"))?;
        log(LogLevel::Debug, "counting words");
        Ok(text.split_whitespace().count().to_string().into_bytes())
    }
}

export_verb!(WordCount);
```

Build for `wasm32-wasip2`, deploy the function and call it. These commands assume
a local test server on port 8080 that allows anonymous deployment. If your server
uses strict object binding, create the docs object before deploying.

```sh
rustup target add wasm32-wasip2
cargo build --release --target wasm32-wasip2
curl -X POST -H 'Content-Type: application/wasm' --data-binary @target/wasm32-wasip2/release/word_count.wasm \
  'http://127.0.0.1:8080/act/modules?verb=docs:wordCount&kind=function'
curl 'http://127.0.0.1:8080/act/docs:wordCount?input=alpha%20beta%20gamma'
```

The last request sends three words. The function returns **3**.

## Choosing the capabilities

Cargo features select a *world*, the set of interfaces available to your verb.
Word count needs only logging, so it uses the default world. With `http`, the
smallest matching world can include extra interfaces. For example, combining HTTP
with composition also includes object access, identity and events. The host checks
the component's actual imports against its grants.

| features | reachable host capabilities |
|---|---|
| none | `host`: `log`, and `api_root`, the path of the API root for the links a verb writes |
| `compose` | `host`, `compose` (call other verbs under the shared budget, with limits for one call through `compose_limited`) |
| `object` | `host`, `object` (the bound object's data), `identity` (the caller) |
| `compose,object` | all of the above |
| `event` (implies `object`) | `host`, `object`, `identity`, `event` (publish to a topic, stored or ephemeral) |
| `compose,event` | all the capabilities above |
| `http` (with any of the above) | adds `request` and `response`, the verb's HTTP request and response; the world is the smallest HTTP world that includes the rest |

With `http`, `restact_sdk::http` wraps `request::{method, header, query, query_all}` and `response::{set_status, set_header, set_content_type}`. The verb must be deployed with `http=true` on a host that advertises `verb-http-handler`; the host validates every setter.

With `object`, `restact_sdk::object` wraps the `object` capability (`path`, `get`, `set`, `get_at`, `get_many_at`,
`set_at`, `set_at_if`, `update_at`, `update_at_if`, `remove`, `remove_at`, `remove_at_if`, `delete`, `delete_at`, `shape`, `shape_at`, `get_bytes`, `get_bytes_at`, `set_bytes`, `set_bytes_at`, `remove_bytes`, `remove_bytes_at`, `set_subject`, `set_subject_at`, the paginated `query` and `query_select`), and
`restact_sdk::caller` reads the caller's identity (`subject`, `is_anonymous`, `roles`, `scopes`,
`groups`, `claim`, `subject_kind`). By default `subject` is an opaque pairwise identifier and `claim` returns none except operator-listed names ([ADR-0173](../../spec/decisions/0173-pairwise-caller-identity.md)); `set_subject` stores the real subject. `invoker` and `actor` are reachable raw under
`restact_sdk::bindings::rest_act::plugin::identity`.

The server has to advertise `composition-limits` for `compose_limited`, `object-get-many` for `object::get_many_at`, `object-update` for
`object::update_at` and `object::update_at_if`, `object-remove-if` for `object::remove_at_if`, and `verb-object-query-select` for `object::query_select`. A
component imports these functions only if it calls them.

`get`, `set`, `get_at`, `get_many_at`, `set_at`, `set_at_if`, `update_at`, `update_at_if`, `remove_at_if`, `query` and `query_select` rows carry an `object::PropertyValue` (`Text(String)` for a
JSON string, `Json(String)` for any other JSON value as text; ADR-0136). The optional `json` feature (adds `serde_json`) implements `TryFrom<serde_json::Value> for PropertyValue` (a string is `Text`,
anything else `Json` in RFC 8785 canonical form, top-level null is `invalid-input`) and the reverse
`TryFrom<PropertyValue> for serde_json::Value`. `json` takes effect with `object`; the SDK does not validate a `Json` payload (range ±(2^53−1), depth 64, well-formedness); the host refuses a bad one with `invalid-input`.

Cargo combines features across dependencies. If the component imports more than
you expected, check whether another dependency enabled `compose`, `object` or `event`.

## More

- Examples: [`word-count-sdk`](https://github.com/restact/restactd/tree/main/examples/word-count-sdk), [`summarize-sdk`](https://github.com/restact/restactd/tree/main/examples/summarize-sdk) and [`obj-probe-sdk`](https://github.com/restact/restactd/tree/main/examples/obj-probe-sdk) (with [`obj-probe-wscope-sdk`](https://github.com/restact/restactd/tree/main/examples/obj-probe-wscope-sdk), its `object`-only subset), and [`http-sdk`](https://github.com/restact/restactd/tree/main/examples/http-sdk) for the `http` feature.
- Authoring guide: [authoring verbs](https://github.com/restact/restactd/blob/main/docs/authoring-verbs.md) and [Write verbs in Rust](https://github.com/restact/restactd/blob/main/docs/guides/rust.md).
- The WIT contract the bindings are generated from ships inside this crate (`wit/`), so it builds without a repository checkout.

## License

Licensed under the [Apache License, Version 2.0](https://github.com/restact/restactd/blob/main/LICENSE).
