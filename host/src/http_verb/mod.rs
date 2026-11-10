//! HTTP-shaped verbs and webhook verification (ADR-0161).

// The consumers (the verify steps) land after the pure scheme module, so it is unreferenced until then.
#[allow(dead_code)]
pub mod webhook;
