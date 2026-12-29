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

mod ancestry_worker_env;
mod compile_child_exe_1386;
#[cfg(target_os = "linux")]
mod parent_dumpable_1517;
mod store_subdir_1512;
#[cfg(target_os = "linux")]
mod worker_confinement_1512;
#[cfg(target_os = "linux")]
mod worker_confinement_b2b_1512;
#[cfg(target_os = "linux")]
mod worker_exe_replaced_524;
#[cfg(target_os = "linux")]
mod worker_phase_timing_1798;
