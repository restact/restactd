//! Consolidated integration test binary for `wasm-runner-harness`.
//! Shares one `Pair::get()` / `Direct::get()` across all submodules (19 binaries merged into 1).
#![allow(clippy::type_complexity)]

mod bounds;
mod bulk_fixtures;
mod codes;
mod compile_max;
mod config;
mod determinism;
mod envelope_functions;
mod forward;
mod frame;
mod harness_selftest;
mod http_frame;
mod integrity;
mod limits;
mod parity;
mod precheck;
mod restactd_parity;
mod tree_fuel;
mod wasi;
mod wasi_parity;
