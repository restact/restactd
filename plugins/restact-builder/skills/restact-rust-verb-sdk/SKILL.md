---
name: restact-rust-verb-sdk
description: 'Author a REST:ACT verb in Rust with the restact-sdk crate. Use when writing a wasm component verb for a restact host — a cdylib depending on restact-sdk, implementing the Verb trait plus one export_verb! line, built with plain `cargo build --target wasm32-wasip2` (no cargo-component). Covers Cargo features mapping to WIT capability worlds (compose, object, event → plugin-compose / plugin-object / plugin-object-event), the log/compose/publish/object/caller helpers, function vs action, the artifact path (target/wasm32-wasip2/release/<crate>.wasm), and the deploy handoff (Content-Type: application/wasm → POST /act/modules or PUT :verb/code). Prefer this over the raw cargo-component bindings path.'
---

# Authoring a Rust verb with restact-sdk

> If the restactd repo is checked out, prefer its canonical docs (`docs/`) — the references bundled here are self-contained distillations for when it is not.

A **verb** is a `wasm32-wasip2` WebAssembly component implementing the
`rest-act:plugin@0.1.0` contract. The `restact-sdk` crate (ADR-0036) is the ergonomic path:
a verb becomes a `cdylib` depending on `restact-sdk`, a `Verb` impl, and one `export_verb!`
line — no hand-managed `bindings` module, and it builds with **plain cargo** (no
`cargo-component`). Prefer it for all new verbs.

## Core concepts

- **Function vs action.** A *function* is pure/side-effect-free → invoked with `GET`, safe
  and cacheable. An *action* has side effects → invoked with `POST`. You declare the kind at
  **deploy time** (`?kind=function`/`?kind=action`), not in code — the same `Verb` impl serves
  either. A function that mutates observable state (`object::set`, `publish`) is refused at
  runtime (`403 forbidden-side-effect`).
- **The world IS the capability manifest.** A verb targets exactly one WIT world = the
  exhaustive, deny-by-default list of host capabilities it can reach. No world offers
  `wasi:sockets`, and `wasi:filesystem` is linked with no directories. You pick the world with a **Cargo feature**.
- **Run-as-caller.** The verb executes with the caller's authority, intersected with what it
  declared and what the target's policy allows — it can never exceed the caller.

## Crate setup

This example uses the SDK from a local checkout. Adjust the path to
`sdk/rust` relative to the verb’s `Cargo.toml`, or pin a Git dependency to a commit.

```toml
[package]
name = "my-verb"
version = "0.1.0"
edition = "2021"

[dependencies]
restact-sdk = { path = "../../sdk/rust" }   # add features = ["compose"] / ["object"] / ["event"]

[lib]
crate-type = ["cdylib"]

[workspace]                                  # empty table: exclude from any parent workspace
```

**Feature → world → reachable capabilities** (pick the minimum; keep the crate a leaf so the
manifest stays exact):

| features | world | reachable host capabilities |
|---|---|---|
| *(none)* | `plugin` | `host` (`log`, `api_root`) |
| `compose` | `plugin-compose` | `host`, `compose` |
| `object` | `plugin-object` | `host`, `object`, `identity` (`caller`) |
| `compose,object` | `plugin-object-compose` | all of the above |
| `event` (implies `object`) | `plugin-object-event` | `host`, `object`, `identity`, `event` |
| `compose,event` | `plugin-object-compose-event` | + `compose` |

## The Verb trait + export_verb!

```rust
use restact_sdk::{export_verb, log, Error, ErrorExt, LogLevel, Payload, Verb};

struct WordCount;
impl Verb for WordCount {
    fn invoke(input: Payload) -> Result<Payload, Error> {   // Payload = Vec<u8>
        let text = String::from_utf8(input).map_err(|_| Error::invalid_input("not UTF-8"))?;
        log(LogLevel::Debug, "counting");
        Ok(text.split_whitespace().count().to_string().into_bytes())
    }
}
export_verb!(WordCount);   // call EXACTLY once, at the crate root
```

- `Payload` is `Vec<u8>` (opaque bytes; encoding is an HTTP-layer concern).
- `Error` is the SDK's `InvocationError { code, message }`. Construct with `ErrorExt`:
  `Error::invalid_input(msg)` (→ 422), `Error::not_found(msg)` (→ 404), or
  `Error::new(code, msg)` (unrecognized code → 422). **There is no `Error::forbidden`
  constructor** — use `Error::new("forbidden", msg)`.
- Helpers by feature: `log(level, msg)` always; `compose(verb, input: &[u8]) ->
  Result<Payload, Error>` and `compose_limited(verb, input, CallLimits { fuel, wall_ms })`
  (feature `compose`; at least one limit, none zero; set `wall_ms` as well as `fuel` for
  a verb you do not trust; `call-limit`; host feature `composition-limits`); `publish(topic, name, data) ->
  Result<(), Error>` and `publish_ephemeral` with the same arguments (feature `event`; host feature `ephemeral-events`); the `object::{path,get,set,get_at,set_at,set_at_if,update_at,update_at_if,remove,remove_at,remove_at_if,delete,delete_at,remove_bytes,remove_bytes_at,shape,
  shape_at,get_bytes,get_bytes_at,set_bytes,set_bytes_at,set_subject,set_subject_at,query,query_select}` and `caller::{subject,is_anonymous,roles,scopes,groups,claim,subject_kind}` (`subject` is pairwise by default, ADR-0173)
  modules (feature `object`).

See `references/sdk-cheatsheet.md` for the full helper list and the three
`references/verb-templates/*.rs` (function, object-action, composing-caller) — each a single
`lib.rs` with its Cargo.toml snippet in a leading comment.

## Build

```sh
cargo build --release --target wasm32-wasip2
# -> target/wasm32-wasip2/release/<crate>.wasm   (underscores: my-verb -> my_verb.wasm)
```

Plain cargo — the SDK carries the wit-bindgen export and the wasip2 target componentizes it.
(You need the `wasm32-wasip2` target: `rustup target add wasm32-wasip2`.) This lands under
`wasm32-wasip2/release/`, **not** the `wasm32-wasip1/` path the raw cargo-component examples use.

## Deploy handoff

Upload the component with `Content-Type: application/wasm`:

```sh
# As a new route (declares kind; add &calls=<callee> for a composing verb):
curl -X POST -H 'Content-Type: application/wasm' --data-binary @target/wasm32-wasip2/release/my_verb.wasm \
  'localhost:8080/act/modules?verb=docs:wordCount&kind=function&exec=public'  # -> 201

# Or replace an existing verb's code in place:
curl -X PUT -H 'Content-Type: application/wasm' \
  --data-binary @target/wasm32-wasip2/release/my_verb.wasm \
  'localhost:8080/act/docs:wordCount/code'                                # -> 204
```

A new verb is born owner-only (feature `verb-private-default`, ADR-0108); `&exec=public` lets
anyone invoke it, so add it for any verb other users must call.

A composing verb must declare every call edge at deploy (`&calls=docs:wordCount`); an
undeclared edge is `403` at invoke, and each edge's kind is recorded at deploy (redeploy a
caller after a callee changes kind). The `restact-publish-verbs` skill (restact-client
plugin, if installed) has a deploy helper; otherwise use raw curl as above.

## Failure modes

- **`403 disallowed-import`** at upload — the component imports a capability its declared
  world/grant doesn't cover. Trim features to the minimum; the host derives capabilities from
  the binary's *real* imports, so a transitive dep that enabled `compose` widens the manifest.
- **`400 invalid-call-graph`** at deploy — a `function` declared a call to a deployed action.
  Functions may only call functions.
- **`403 forbidden-side-effect`** at invoke — a `function` verb tried `object::set`/`publish`.
  Deploy it as an `action` (`?kind=action`, `POST`) instead.

## Raw cargo-component alternative

Without the SDK, a verb is a `cdylib` with `[package.metadata.component.target] world =
"plugin"`, a hand-written `mod bindings;`, an `impl Guest`, and `bindings::export!(...)`;
built with `cargo component build --release` (needs `cargo-component`), landing under
`target/wasm32-wasip2/release/`. The SDK is a thin wrapper over exactly this — reach for it
only when you need a world the feature table doesn't expose.

## Related skills

- **restact-build-application** (this plugin) — seeding verbs (incl. JS/Python source verbs) onto a host.
- **restact-embed-host** (this plugin) — native (in-binary) verbs, the trusted counterpart to an upload.
- **restact-publish-verbs** (restact-client plugin, if installed) — the HTTP deploy/invoke mechanics.
