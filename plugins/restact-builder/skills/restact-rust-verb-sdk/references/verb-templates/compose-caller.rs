// compose-caller.rs — a side-effecting ACTION that COMPOSES another verb (the `compose`
// feature = `plugin-compose` world). It invokes a callee over the same input via
// restact_sdk::compose, then formats the result. Mirrors examples/summarize-sdk.
//
// The callee edge MUST be declared in this verb's call graph at deploy time (&calls=...);
// the host enforces the declared graph (an undeclared edge -> 403 at invoke), a shared
// per-request fuel budget, depth/fan-out limits, cycle detection (508), and capability
// attenuation. A `function` may only compose functions; an `action` may compose either.
//
// Cargo.toml:
//
//   [package]
//   name = "summarize"
//   version = "0.1.0"
//   edition = "2021"
//
//   [dependencies]
//   restact-sdk = { path = "../../sdk/rust", features = ["compose"] }   # plugin-compose world
//
//   [lib]
//   crate-type = ["cdylib"]
//
//   [workspace]
//
// Build + deploy WITH the call-graph declaration:
//   cargo build --release --target wasm32-wasip2
//   curl -X POST -H 'Content-Type: application/wasm' --data-binary @target/wasm32-wasip2/release/summarize.wasm \
//     'localhost:8080/act/modules?verb=docs:summarize&kind=action&calls=docs:wordCount&exec=public'  # -> 201 (exec=public: born owner-only otherwise, ADR-0108)

use restact_sdk::{compose, export_verb, log, Error, ErrorExt, LogLevel, Payload, Verb};

/// The callee route. A named const keeps the code's dependency in sync with the `calls=`
/// declaration passed at deploy — change one, change the other.
const COUNT: &str = "docs:wordCount";

struct Summarize;

impl Verb for Summarize {
    fn invoke(input: Payload) -> Result<Payload, Error> {
        log(LogLevel::Info, "summarize composing docs:wordCount");
        // compose(verb, &[u8]) -> Result<Payload, Error>. Runs under the shared budget with
        // the caller's attenuated authority; a compose error propagates as this verb's error.
        let counted = compose(COUNT, &input)?;
        let n = String::from_utf8(counted)
            .map_err(|_| Error::new("compose-bad-output", "callee output not UTF-8"))?;
        Ok(format!("words={n}").into_bytes())
    }
}

export_verb!(Summarize);
