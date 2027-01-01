//! Consolidated integration test binary for `restact-conformance`.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

#[path = "../support/stub.rs"]
pub(crate) mod stub;

mod binding_default;
mod coupled_grantee;
mod dot_segments;
mod draft_rule_checks;
mod hidden_characters;
mod listing_checks;
mod prefix_checks;
mod read_tier;
mod registration_checks;
mod reserved_segments;
mod rollback_checks;
mod rule_gap_checks;
mod runner_contract;
mod secrets_checks;
mod setup_fixtures;
mod src_layout;
mod stub_contract;
mod success_statuses;
mod wscope_fixtures;
