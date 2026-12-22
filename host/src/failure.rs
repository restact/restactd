//! What a failed verb's runtime said (ADR-0214).
// Shapes only: the parsers read nothing yet.
#![allow(dead_code)]

/// One stack frame; lines and columns count from 1.
#[derive(Debug, Default)]
pub(crate) struct Frame {
    pub(crate) name: Option<String>,
    pub(crate) line: u32,
    pub(crate) column: Option<u32>,
}

/// What the host reads out of a runner's error text.
#[derive(Debug, Default)]
pub(crate) struct Parsed {
    pub(crate) message: String,
    pub(crate) position: Option<(u32, Option<u32>)>,
    /// Innermost first.
    pub(crate) frames: Vec<Frame>,
}

pub(crate) fn parse_javascript(_text: &str) -> Parsed {
    Parsed::default()
}

/// `user_lines` is the length of the verb's own source: frames past it are the runner's.
pub(crate) fn parse_python(_text: &str, _user_lines: u32) -> Parsed {
    Parsed::default()
}

/// The error a failed frame ends in, for tests that only look at how it prints.
#[cfg(test)]
pub(crate) fn runtime_failure(trapped: bool, message: &str) -> crate::wasm_exec::InvokeError {
    use crate::wasm_exec::InvokeError;
    if trapped {
        InvokeError::Trap(message.to_string())
    } else {
        InvokeError::Guest { code: "script-error".into(), message: message.to_string() }
    }
}
