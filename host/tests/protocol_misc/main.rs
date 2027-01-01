#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic, dead_code)]

#[macro_use]
#[path = "../common/batch.rs"]
pub(crate) mod batch;
#[path = "../support/bound_port.rs"]
pub(crate) mod bound_port;
#[path = "../support/c7a_host.rs"]
pub(crate) mod c7a_host;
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

mod adr0111_reown_log_lines;
mod adr0113_object_binding_default;
mod adr0120_event_name_validation;
mod adr0120_publish_integrity;
mod adr0121_reserved_subjects;
mod bootstrap_optin_677;
mod cors_registry_2236;
mod docs_allowlist_423;
mod event_data_bytes;
mod instance_pool_share_2891;
mod native_late_success_1407;
mod no_builtin_site;
mod old_api_root_2251;
mod oss2_discovery_fixes;
mod oss2_discovery_truthfulness;
mod public_text_425;
mod script_produces_default_2201;
