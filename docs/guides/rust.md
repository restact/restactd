# Write verbs in Rust

Build a verb as a WebAssembly component with the `restact-sdk` crate, upload the `.wasm` file, and call it over HTTP. Compiled verbs run without an interpreter, accept and return binary payloads, and can read binary object values.

Start by turning text into a URL slug. Then build an action that counts hits
on an object and try calling one verb from another.

## Prerequisites

- A [restactd checkout](https://github.com/restact/restactd). The examples use its `sdk/rust` directory as a local Cargo dependency. Replace `/path/to/restactd` with your checkout’s path.
- Rust 1.88 or newer with the `wasm32-wasip2` target: `rustup target add wasm32-wasip2`. Run it outside the checkout, where your own crate will live: inside, rustup adds the target to the checkout's pinned toolchain only. The repository's [Install](../start/install.md) page covers the pinned toolchain.
- A running restactd (`localhost:8080` below) and curl. The examples assume a
  local server without authentication.

## A function: slugify text

1. In a new directory, create the Cargo.toml file below and a src directory.
   The verb is a `cdylib`, and the SDK is its only dependency.

   ```toml
   # Cargo.toml
   [package]
   name = "slug"
   version = "0.1.0"
   edition = "2021"

   [dependencies]
   restact-sdk = { path = "/path/to/restactd/sdk/rust" }

   [lib]
   crate-type = ["cdylib"]

   [workspace]
   ```

2. Implement the `Verb` trait and export it with one macro.

   <!-- verb-crate:  -->
   ```rust
   // src/lib.rs
   use restact_sdk::{export_verb, log, Error, ErrorExt, LogLevel, Payload, Verb};

   struct Slug;

   impl Verb for Slug {
       fn invoke(input: Payload) -> Result<Payload, Error> {
           let text = String::from_utf8(input)
               .map_err(|_| Error::invalid_input("input is not UTF-8"))?;
           if text.trim().is_empty() {
               return Err(Error::invalid_input("send some text to slugify"));
           }
           log(LogLevel::Debug, "slugifying");
           let slug = text
               .to_lowercase()
               .split(|c: char| !c.is_alphanumeric())
               .filter(|w| !w.is_empty())
               .collect::<Vec<_>>()
               .join("-");
           Ok(slug.into_bytes())
       }
   }

   export_verb!(Slug);
   ```

   `Payload` is a `Vec<u8>`. The input and output are raw bytes, so a verb can handle any media type; this one treats them as UTF-8 text.

3. From the directory containing the new manifest, build with Cargo.
   The `wasm32-wasip2` target produces a component directly, so you can
   skip `cargo-component`.

   ```sh
   cargo build --release --target wasm32-wasip2
   ```

   The component is `target/wasm32-wasip2/release/slug.wasm`.

4. Deploy it. A component upload uses `Content-Type: application/wasm`.

   ```sh
   curl -gX POST -H 'Content-Type: application/wasm' \
     --data-binary @target/wasm32-wasip2/release/slug.wasm \
     'localhost:8080/act/modules?verb=text:slug&kind=function'
   ```

   The `201` response lists the component's imports, which are the capabilities it can reach. This one imports only `rest-act:plugin/host` (logging) beside the WASI base.

5. Call it.

   ```sh
   curl -g -G --data-urlencode 'input=Hello, REST:ACT World!' localhost:8080/act/text:slug
   ```

   ```text
   hello-rest-act-world
   ```

   An empty input returns the error the verb built, with the HTTP status the host maps it to:

   ```sh
   curl -g 'localhost:8080/act/text:slug?input=%20'
   ```

   ```json
   {"detail":"send some text to slugify","restact_code":"invalid-input","restact_verb":":slug","status":422,"title":"Unprocessable Entity","type":"about:blank"}
   ```

The SDK exports your `Verb` through the `rest-act:plugin` component interface.
At upload, the host reads the component’s imports to determine which
capabilities it can use.

The host maps `Error::not_found(...)` to `404`. Reserved codes keep their
statuses (`forbidden` is `403`, `conflict` is `409`). Other codes passed to
`Error::new(code, message)` return `422`.

## Choose capabilities with Cargo features

The SDK's features decide which world, and so which host capabilities, the component imports. A verb that does not enable a feature cannot reach that capability at all.

| Features | Capabilities the verb can reach |
|---|---|
| none | `log`, `api_root` |
| `compose` | the above, plus `restact_sdk::compose` and `compose_limited` |
| `object` | `log`, `api_root`, object data (`restact_sdk::object`), caller identity (`restact_sdk::caller`) |
| `compose`, `object` | all of the above |
| `event` | everything in `object`, plus `restact_sdk::publish` and `publish_ephemeral`; implies `object` |

The `json` feature adds no capability. With `object` it gives `TryFrom` conversions between `PropertyValue` and `serde_json::Value`, so a verb can read and write typed values without handling the JSON text itself.

Keep the verb crate a leaf in its dependency graph. Cargo unifies features across a build, so a dependency that turned on `compose` would widen your verb's world.

## An action with object data

Create a second library crate using the manifest from step 1. Change the
package name to "hits" so the build produces hits.wasm. Replace the
dependencies section with the one below to enable the `object` feature.

```toml
[dependencies]
restact-sdk = { path = "/path/to/restactd/sdk/rust", features = ["object"] }
```

Save the following code as src/lib.rs in the new crate. Repeat the build
command from step 3 there before uploading the component.

<!-- verb-crate: object -->
```rust
use restact_sdk::object::PropertyValue;
use restact_sdk::{caller, export_verb, object, Error, ErrorExt, Payload, Verb};

struct Hits;

impl Verb for Hits {
    fn invoke(_input: Payload) -> Result<Payload, Error> {
        let who = caller::subject().unwrap_or_else(|| "anonymous".to_string());
        let hits: u64 = match object::get("hits") {
            Some(PropertyValue::Text(n) | PropertyValue::Json(n)) => n.parse().unwrap_or(0),
            _ => 0,
        } + 1;
        object::set("hits", PropertyValue::Json(hits.to_string()))?;
        object::set("last", PropertyValue::Text(who.clone()))?;
        let path = object::path()
            .ok_or_else(|| Error::not_found("verb is not bound to an object"))?;
        Ok(format!("{path}: {hits} hits, last by {who}").into_bytes())
    }
}

export_verb!(Hits);
```

```sh
curl -gX POST -H 'Content-Type: application/wasm' \
  --data-binary @target/wasm32-wasip2/release/hits.wasm \
  'localhost:8080/act/modules?verb=pages/%7Bid%7D:hit&kind=action'
curl -gX POST localhost:8080/act/pages/about:hit
curl -gX POST localhost:8080/act/pages/about:hit
curl localhost:8080/act/pages/about
```

```text
pages/about: 1 hits, last by anonymous
pages/about: 2 hits, last by anonymous
{"hits":2,"last":"anonymous"}
```

With authentication, `last` holds the subject the verb sees. By default this
is an opaque pairwise identifier. `caller::subject_kind()` returns
`caller::SubjectForm::Pairwise`, or `Real` on hosts that disclose identities.

To store the caller’s real subject, use `object::set_subject(name)` or
`object::set_subject_at(path, name)`. Anonymous callers can’t do this. On a
pairwise host, a caller outside the verb owner’s chain needs the
`identity:disclose` scope. Both methods require `object-set-subject`, and
`caller::subject_kind` requires `identity-subject-kind`.

The `object` module also supports these operations.

- Read and update other objects with `get_at`, `set_at` and `set_at_if`.
- Read several properties of one object in one call with `get_many_at` (host
  feature `object-get-many`). It returns pairs of name and value, ordered by name.
- Write only to an object that exists with `update_at` and `update_at_if`
  (host feature `object-update`).
- Remove a property only while another value is unchanged with `remove_at_if`
  (host feature `object-remove-if`).
- Remove properties with `remove` or `remove_at`, or delete objects with
  `delete` or `delete_at` (host feature `object-delete`).
- Inspect objects with `shape`, `shape_at`, `query` and `path`. `query_select`
  is `query` with a `&[&str]` of the property names each row carries (host
  feature `verb-object-query-select`).
- Read binary data with `get_bytes`. Write it with `set_bytes` or
  `set_bytes_at`, and remove it with `remove_bytes` or `remove_bytes_at`.
  Binary writes and removals require `object-binary-write`.

See [Store and query object data](object-data.md). In this example, the host
checks reads and writes against the caller’s permissions. `object::set` fails
with `forbidden` if the caller can’t write the property.

## Compose another verb

With the `compose` feature, `restact_sdk::compose(route, input)` runs another
verb, and `compose_limited` runs it
[within a limit you set for that call](composition.md#limit-one-call). The
repository includes `examples/word-count-sdk` (a function) and
`examples/summarize-sdk` (the action below, which calls it). Run the shell
commands from the root of the restactd checkout.

<!-- verb-crate: compose -->
```rust
use restact_sdk::{compose, export_verb, log, Error, ErrorExt, LogLevel, Payload, Verb};

const COUNT: &str = "wcsdk:count";

struct Summarize;

impl Verb for Summarize {
    fn invoke(input: Payload) -> Result<Payload, Error> {
        log(LogLevel::Info, "summarize-sdk composing wcsdk:count");
        let counted = compose(COUNT, &input)?;
        let n = String::from_utf8(counted)
            .map_err(|_| Error::new("compose-bad-output", "callee output not UTF-8"))?;
        Ok(format!("words={n}").into_bytes())
    }
}

export_verb!(Summarize);
```

```sh
cd examples/word-count-sdk && cargo build --release --target wasm32-wasip2 && cd ../..
cd examples/summarize-sdk  && cargo build --release --target wasm32-wasip2 && cd ../..

curl -gX POST -H 'Content-Type: application/wasm' \
  --data-binary @examples/word-count-sdk/target/wasm32-wasip2/release/word_count_sdk.wasm \
  'localhost:8080/act/modules?verb=wcsdk:count&kind=function&exec=public'
curl -gX POST -H 'Content-Type: application/wasm' \
  --data-binary @examples/summarize-sdk/target/wasm32-wasip2/release/summarize_sdk.wasm \
  'localhost:8080/act/modules?verb=wcsdk:summarize&kind=action&calls=wcsdk:count'

curl -gX POST --data-binary 'one two three four' localhost:8080/act/wcsdk:summarize
```

```text
words=4
```

The `calls=` list is the declared call graph; the host refuses any edge that is not on it, and records each edge's kind when the verb is deployed (redeploy a caller after a callee changes kind). See [Compose verbs](composition.md).

## Other ways to produce a component

- `cargo-component`: an alternative, with a generated `bindings` module instead of the SDK. [`examples/word-count`](../../examples/word-count/src/lib.rs) and [`examples/summarize`](../../examples/summarize/src/lib.rs) use it, and `scripts/build-examples.sh` builds all the examples.
- Any other language whose toolchain can emit a WebAssembly component for one of the `rest-act:plugin@0.1.0` worlds in [`wit/`](../../wit) can upload with `Content-Type: application/wasm`. The host checks the component's imports against the world, so it accepts any component that stays inside it. The repository ships and tests the Rust path; other toolchains are not covered here.
- No toolchain at all: [JavaScript](javascript.md) and [Python](python.md) verbs.

## Next steps

- [Store and query object data](object-data.md): everything the `object` module can do.
- [Compose verbs](composition.md): shared budgets and run-as-caller.
- [Capabilities and budgets](../concepts/capabilities-and-budgets.md): why a verb can only reach what it imports.
- [Authoring reference](../authoring-verbs.md): the worlds, in detail.
