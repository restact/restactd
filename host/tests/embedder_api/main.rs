#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic, dead_code)]

#[macro_use]
#[path = "../common/batch.rs"]
pub(crate) mod batch;
#[path = "../support/bound_port.rs"]
pub(crate) mod bound_port;
#[path = "../common/drained.rs"]
pub(crate) mod drained;
#[path = "../common/fresh_process.rs"]
pub(crate) mod fresh_process;
#[path = "../common/kill_on_drop.rs"]
pub(crate) mod kill_on_drop;
#[path = "../common/private_tempdir.rs"]
pub(crate) mod private_tempdir;
#[path = "../common/shared_compile_cache.rs"]
pub(crate) mod shared_compile_cache;

mod adr0108_born_private_policy;
mod adr0121_builder_seam;
mod api_root_route_2251;
mod boot_error_returned_844;
mod boot_error_type_844;
mod boot_logging_844;
mod boot_refusal_binary_844;
mod custom_route_embedding;
mod embedder_data_dir_lock_508;
mod require_script_tier_2181;
mod route_executor_invocation_error_845;
mod secrets_seal_name_2330;
