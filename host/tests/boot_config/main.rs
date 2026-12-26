#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic, dead_code)]

#[macro_use]
#[path = "../common/batch.rs"]
pub(crate) mod batch;
#[path = "../support/bound_port.rs"]
pub(crate) mod bound_port;
#[path = "../common/drained.rs"]
pub(crate) mod drained;
#[path = "../common/kill_on_drop.rs"]
pub(crate) mod kill_on_drop;
#[path = "../common/private_tempdir.rs"]
pub(crate) mod private_tempdir;
#[path = "../../src/tests/require_artifact.rs"]
pub(crate) mod require_artifact;
#[path = "../common/shared_compile_cache.rs"]
pub(crate) mod shared_compile_cache;

mod adr0109_delegation_switch_boot;
mod adr0119_compile_cache_boot;
mod boot_refusals_568_555;
mod component_function_cap_boot_1354;
mod config_fail_closed_boot;
#[cfg(not(feature = "postgres"))]
mod database_url_without_postgres_boot;
mod hs256_secret_floor_boot;
mod install_layout_boot;
mod jwt_max_ttl_boot;
mod loaded_components_boot_1393;
mod policy_unknown_member_boot;
mod public_origin_1863;
mod publish_list_boot;
mod root_deploy_operator_only_boot;
mod seed_inherit_form_boot;
mod storage_quota_183;
mod sub_token_switch_boot;
mod unauth_bind_998;
mod wasi_limits_boot_1235;
mod webhook_account_boot_line;
mod webhook_durable_store_boot;
