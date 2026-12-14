//! Consolidated integration test binary for `restact-conformance`.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::type_complexity, clippy::if_same_then_else)]

#[path = "../support/stub.rs"]
pub(crate) mod stub;

mod binding_default;
mod dot_segments;
mod prefix_checks;
mod runner_contract;
mod setup_fixtures;
mod src_layout;
mod wscope_fixtures;
