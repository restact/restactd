#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic, dead_code)]

#[macro_use]
#[path = "../common/batch.rs"]
pub(crate) mod batch;
#[path = "../common/bloat_log.rs"]
pub(crate) mod bloat_log;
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

mod admin_lock_551;
mod audit_ancestry_392;
mod checkpoint_restore_522;
mod data_dir_lock_508;
mod object_count_391;
mod reown_offline_392;
#[cfg(all(feature = "postgres", feature = "openbao"))]
mod secrets_two_nodes_pg;
mod seed_dirs;
#[cfg(feature = "postgres")]
mod seed_dirs_pg;
mod subject_2699;
