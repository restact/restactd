//! Consolidated MCP bridge integration tests for `restact mcp`.
#![cfg(feature = "mcp")]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

#[path = "../grant_support/mod.rs"]
mod grant_support;
#[path = "../../../host/tests/common/kill_on_drop.rs"]
mod kill_on_drop;

mod mcp_bearer_per_host;
mod mcp_debug_log_leak;
mod mcp_failure_member;
mod mcp_grant;
mod mcp_http_to_https_redirect;
mod mcp_list_cache_fields;
mod mcp_listen_guard;
mod mcp_openapi_no_ambient_proxy;
mod mcp_seal;
mod mcp_startup_discovery_log;
mod mcp_target_token;
mod mcp_unlisted_args;
mod mcp_verb_tools;
mod mcp_write_scope;
mod ports;
mod public_text_425;
