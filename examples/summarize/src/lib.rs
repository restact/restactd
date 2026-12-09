//! `summarize` — a side-effecting ACTION that composes `word-count`.
//!
//! Demonstrates the composition pair: `summarize` invokes the `wordCount`
//! function via `compose.invoke` (so it targets `plugin-compose` and must
//! declare `wordCount` in its call graph), then returns a short summary — the
//! word count plus the first few words. Invoked with `POST /…:summarize`.
#[rustfmt::skip]
#[allow(warnings)]
mod bindings;

use bindings::rest_act::plugin::compose;
use bindings::rest_act::plugin::host::{log, LogLevel};
use bindings::{Guest, InvocationError, Payload};

/// The route of the word-count function this verb composes.
const WORD_COUNT: &str = "docs:wordCount";

struct Component;

impl Guest for Component {
    fn invoke(input: Payload) -> Result<Payload, InvocationError> {
        let text = String::from_utf8(input.clone()).map_err(|_| InvocationError {
            code: "invalid-input".to_string(),
            message: "input must be UTF-8 text".to_string(),
        })?;
        // Compose the word-count function (errors — not-declared, budget,
        // attenuation — propagate as-is to the caller).
        let count = compose::invoke(WORD_COUNT, &input)?;
        let count = String::from_utf8(count).unwrap_or_default();
        let head: Vec<&str> = text.split_whitespace().take(8).collect();
        log(LogLevel::Info, "summarized document");
        Ok(format!("summary ({count} words): {}…", head.join(" ")).into_bytes())
    }
}

bindings::export!(Component with_types_in bindings);
