//! HTTP-shaped verbs (ADR-0161).

// The consumers (the engine, the edge, the isolation parent) arrive in later tasks.
#[allow(dead_code)]
pub(crate) mod response;

#[cfg(test)]
mod response_tests;
