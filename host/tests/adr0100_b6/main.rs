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
#[path = "../common/secret.rs"]
pub(crate) mod secret;
#[path = "../common/shared_compile_cache.rs"]
pub(crate) mod shared_compile_cache;
#[path = "../common/site_pin.rs"]
pub(crate) mod site_pin;

mod adr0100_b6_c1_registrations_events;
mod adr0100_b6_c2_store_pg;
mod adr0100_b6_c34_mgmt_invoke_egress_llm;
mod adr0100_b6_c5_wasm_guest;
mod adr0100_b6_c6_lib_boot;
mod adr0100_b6_c7a_secrets_bootstrap;
mod adr0100_b6_c7b_final_sites;
mod adr0100_b6_sec_log_hygiene;
mod adr0100_rmcp_trace;
mod adr0100_span_stderr_unchanged;
mod adr0100_telemetry_boot;
mod build_info_event;
mod seed_log;
