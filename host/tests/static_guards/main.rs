#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic, dead_code)]

#[macro_use]
#[path = "../common/batch.rs"]
pub(crate) mod batch;
#[path = "../../build/buildinfo.rs"]
pub(crate) mod buildinfo;
#[path = "../common/kill_on_drop.rs"]
pub(crate) mod kill_on_drop;
#[path = "../support/mod_tree.rs"]
pub(crate) mod mod_tree;
#[path = "../common/private_tempdir.rs"]
pub(crate) mod private_tempdir;
#[path = "../support/rust_source.rs"]
pub(crate) mod rust_source;
#[path = "../common/shared_compile_cache.rs"]
pub(crate) mod shared_compile_cache;

mod adr0108_d7_readers_sites;
mod adr0119_compile_cache_static;
mod blocking_task_detail_1820;
mod build_info_478;
mod build_runner_pins_t3;
mod cli_505_dockerfile;
mod connection_defaults_static;
mod creation_rules_sites;
mod doc_hidden_surface_845;
mod engine_detail_names_no_principal;
mod event_route_fields_2812;
mod invisible_copy_688;
mod no_process_exit_in_lib_844;
mod pg_test_isolation_guards;
mod principal_sites;
mod public_text_425_scan;
mod reset_read_sites;
mod route_check_pin;
mod shared_compile_cache_selftest;
mod spawn_owner_2078;
mod src_layout_842;
mod supply_chain_static;
