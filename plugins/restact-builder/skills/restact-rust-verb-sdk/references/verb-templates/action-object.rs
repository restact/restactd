// action-object.rs — a side-effecting ACTION that reads + writes its BOUND object's data
// (the `object` feature = `plugin-object` world) and reads its caller (the ambient
// `identity` capability, also in that world). Bumps a `views` counter and records the last
// viewer. Because it mutates state it MUST be deployed ?kind=action → POST; deploying it as
// a function would make the object.set fail at invoke with `forbidden-side-effect`.
//
// Cargo.toml:
//
//   [package]
//   name = "view"
//   version = "0.1.0"
//   edition = "2021"
//
//   [dependencies]
//   restact-sdk = { path = "../../sdk/rust", features = ["object"] }   # plugin-object world
//
//   [lib]
//   crate-type = ["cdylib"]
//
//   [workspace]
//
// Deploy on an entity pattern so one deployment serves every doc via the ancestor walk:
//   cargo build --release --target wasm32-wasip2
//   curl -X POST -H 'Content-Type: application/wasm' --data-binary @target/wasm32-wasip2/release/view.wasm \
//     'localhost:8080/act/modules?verb=docs/%7Bid%7D:view&kind=action&exec=public'   # {id} url-encoded; exec=public: born owner-only otherwise (ADR-0108)
//
// The verb writes `views` + `lastViewer`; declare those properties' write ACLs on the verb
// (PUT /act/docs/{id}:view/props) or the writes are gated by the object's default policy.
// Access is ALWAYS run-as-caller: object::get/set can never read or write what the caller
// couldn't via the data plane.

use restact_sdk::object::PropertyValue;
use restact_sdk::{caller, export_verb, log, object, Error, ErrorExt, LogLevel, Payload, Verb};

struct View;

impl Verb for View {
    fn invoke(_input: Payload) -> Result<Payload, Error> {
        // Read `this.views` (None if absent OR read-denied — the two are indistinguishable).
        // Values are typed (ADR-0136): a JSON string is `Text`, any other JSON value is `Json`
        // carrying its text. A counter may be stored either way (the JS and Python examples
        // store strings), so accept both.
        let n: u64 = match object::get("views") {
            Some(PropertyValue::Text(v) | PropertyValue::Json(v)) => v.parse().unwrap_or(0),
            _ => 0,
        };
        let next = n + 1;

        // Write it back. set() is a side effect -> refused in a function verb. On a write-ACL
        // denial it returns `forbidden`; on a write-once (`final`) prop it returns
        // `property-final`. Map the SDK Error straight through.
        object::set("views", PropertyValue::Json(next.to_string()))?;

        // The run-as-caller identity is ambient (no grant, no attenuation): recording it
        // reveals no authority the verb doesn't already hold.
        let who = caller::subject().unwrap_or_else(|| "anonymous".to_string());
        // Best-effort audit write; ignore an ACL denial on lastViewer so a view still counts.
        let _ = object::set("lastViewer", PropertyValue::Text(who.clone()));

        log(LogLevel::Info, "view counted");
        Ok(serde_json::to_vec(&serde_json::json!({ "views": next, "by": who }))
            .map_err(|_| Error::new("encode-failed", "could not serialize response"))?)
    }
}

export_verb!(View);

// This template pulls in serde_json for the JSON response; add it to Cargo.toml:
//   serde_json = "1"
// (A verb may depend on ordinary crates — only the WIT world bounds its host capabilities.)
