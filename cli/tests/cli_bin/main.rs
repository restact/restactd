//! Consolidated CLI binary-spawning and mock-HTTP integration tests for `restact`.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

#[path = "../grant_support/mod.rs"]
mod grant_support;
#[path = "../../../host/tests/common/kill_on_drop.rs"]
mod kill_on_drop;

mod accessor_warning;
mod bare_status_lines;
mod call_function_input;
mod call_kind_conflict;
mod call_unlisted_probe;
mod client_core;
mod config_lock;
mod config_symlink;
mod deploy_calls_encoding;
mod deploy_if_match;
mod deploy_kind_required;
mod deploy_lib;
mod deploy_redeploy_warning;
mod deploy_requires;
mod deploy_schemas;
mod deploy_target_limit;
mod deploy_update_created;
mod env_token_fallback;
mod failure_member;
mod grant_cmd;
mod grant_exchange;
mod json_usage_error;
mod long_url;
mod no_redirect_follow;
mod operation_follow;
mod operator_accessor;
mod redirect_downgrade;
mod redirect_location;
mod request_query;
mod rm_blocking_verbs;
mod rollback_lost_code;
mod tls_provider;
mod tls_untrusted_ca;
mod write_scope;
