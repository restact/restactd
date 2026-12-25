//! Consolidated pure-unit and static-scan integration tests for `restact`.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

#[path = "../grant_support/mod.rs"]
mod grant_support;

mod config_owner;
mod config_write_owner;
mod context_recheck;
mod grant_keychain;
mod grant_store;
mod http_provenance;
mod http_request_query;
mod no_install_default_in_library;
mod pool_idle_static;
mod prefixed_base;
mod redirect_policy;
mod refusal_messages;
mod request_target;
mod sanitize_line;
mod sanitize_text;
mod single_reqwest;
mod skeleton_units;
mod src_layout;
mod t7_cmdargs;
mod t7_round1;
mod t8_units;
