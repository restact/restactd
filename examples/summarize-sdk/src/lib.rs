//! `summarize-sdk` — a composing ACTION authored with `restact-sdk`. It invokes
//! another verb (`wcsdk:count`, declared in its call graph at deploy) over the
//! same input via `restact_sdk::compose`, then formats the result. Demonstrates
//! the `compose` feature (the `plugin-compose` world). `POST`.
use restact_sdk::{compose, export_verb, log, Error, ErrorExt, LogLevel, Payload, Verb};

/// The callee verb route, declared in this verb's `calls=` graph at deploy time.
/// A named const keeps the code's dependency in sync with the deploy declaration.
const COUNT: &str = "wcsdk:count";

struct Summarize;

impl Verb for Summarize {
    fn invoke(input: Payload) -> Result<Payload, Error> {
        log(LogLevel::Info, "summarize-sdk composing wcsdk:count");
        // The callee must be declared in this verb's allowed call graph at deploy;
        // the host enforces that, the shared budget, and capability attenuation.
        let counted = compose(COUNT, &input)?;
        let n = String::from_utf8(counted)
            .map_err(|_| Error::new("compose-bad-output", "callee output not UTF-8"))?;
        Ok(format!("words={n}").into_bytes())
    }
}

export_verb!(Summarize);
