//! HTTP-shaped verbs (ADR-0161).

// Consumers: the engine, the edge and the isolation parent (ADR-0161 D11).
#[allow(dead_code)]
pub(crate) mod response;

#[cfg(test)]
mod response_tests;
