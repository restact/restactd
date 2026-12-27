// function-plain.rs — a pure FUNCTION verb on the minimal `plugin` world (no features).
// Its only capability is host.log. Pure + side-effect-free, so deploy it with
// ?kind=function → GET, cacheable. Mirrors examples/word-count-sdk.
//
// Cargo.toml:
//
//   [package]
//   name = "shout"
//   version = "0.1.0"
//   edition = "2021"
//
//   [dependencies]
//   restact-sdk = { path = "../../sdk/rust" }   # no features -> `plugin` world (`log`, `api_root`)
//
//   [lib]
//   crate-type = ["cdylib"]
//
//   [workspace]
//
// Build + deploy:
//   cargo build --release --target wasm32-wasip2
//   curl -X POST -H 'Content-Type: application/wasm' --data-binary @target/wasm32-wasip2/release/shout.wasm \
//     'localhost:8080/act/modules?verb=text:shout&kind=function&exec=public'  # -> 201 (exec=public: born owner-only otherwise, ADR-0108)

use restact_sdk::{export_verb, log, Error, ErrorExt, LogLevel, Payload, Verb};

struct Shout;

impl Verb for Shout {
    fn invoke(input: Payload) -> Result<Payload, Error> {
        // Payload is Vec<u8>; decode the request body as UTF-8 or fail with a 422.
        let text = String::from_utf8(input).map_err(|_| Error::invalid_input("input is not UTF-8"))?;
        if text.trim().is_empty() {
            // Any (code, message); an unrecognized code surfaces as HTTP 422.
            return Err(Error::new("empty-input", "nothing to shout"));
        }
        log(LogLevel::Debug, "shouting");
        Ok(text.to_uppercase().into_bytes())
    }
}

export_verb!(Shout);
