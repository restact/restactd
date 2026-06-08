//! `word-count-sdk` — the `examples/word-count` function re-authored with
//! `restact-sdk`. A `Verb` impl + one `export_verb!` line, no hand-managed
//! `bindings` module. Counts whitespace-separated words in the input; `GET`,
//! cacheable; its only capability is `host.log`.
use restact_sdk::{export_verb, log, Error, ErrorExt, LogLevel, Payload, Verb};

struct WordCount;

impl Verb for WordCount {
    fn invoke(input: Payload) -> Result<Payload, Error> {
        let text =
            String::from_utf8(input).map_err(|_| Error::invalid_input("input is not UTF-8"))?;
        log(LogLevel::Debug, "counting words (via restact-sdk)");
        Ok(text.split_whitespace().count().to_string().into_bytes())
    }
}

export_verb!(WordCount);
