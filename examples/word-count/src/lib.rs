//! `word-count` — the simplest end-to-end REST:ACT verb.
//!
//! A pure FUNCTION: it counts the whitespace-delimited words in the (UTF-8)
//! input payload and returns the count. No side effects, no composition — it
//! targets the minimal `plugin` world, so its only host capability is logging.
//! Invoked with `GET /…:wordCount`; the result is cacheable.
#[rustfmt::skip]
#[allow(warnings)]
mod bindings;

use bindings::rest_act::plugin::host::{log, LogLevel};
use bindings::{Guest, InvocationError, Payload};

struct Component;

impl Guest for Component {
    fn invoke(input: Payload) -> Result<Payload, InvocationError> {
        let text = String::from_utf8(input).map_err(|_| InvocationError {
            code: "invalid-input".to_string(),
            message: "input must be UTF-8 text".to_string(),
        })?;
        let count = text.split_whitespace().count();
        log(LogLevel::Debug, &format!("counted {count} words"));
        Ok(count.to_string().into_bytes())
    }
}

bindings::export!(Component with_types_in bindings);
