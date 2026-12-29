#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic, dead_code)]

#[macro_use]
#[path = "../common/batch.rs"]
pub(crate) mod batch;
#[path = "../support/bound_port.rs"]
pub(crate) mod bound_port;
#[path = "../common/kill_on_drop.rs"]
pub(crate) mod kill_on_drop;
#[path = "../common/private_tempdir.rs"]
pub(crate) mod private_tempdir;
#[path = "../common/shared_compile_cache.rs"]
pub(crate) mod shared_compile_cache;

mod adr0109_actor_native;
mod adr0109_delegation_frames_worker;
mod adr0109_delegation_nosign;
mod native_identity_real_accessors;
