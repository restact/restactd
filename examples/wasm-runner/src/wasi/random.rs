//! Randomness from the host's own interfaces, with restactd's per-call cap: the whole list is built
//! before it reaches guest memory, so the store's memory limit never sees it.
use super::bindings::wasi::random::{insecure, insecure_seed, random};
use super::{outer, InertWasi, MAX_RANDOM_BYTES};

fn capped(len: u64) -> wasmtime::Result<u64> {
    if len > MAX_RANDOM_BYTES {
        return super::refused(format!("requested len {len:?} exceeds limit {MAX_RANDOM_BYTES}"));
    }
    Ok(len)
}

impl random::Host for InertWasi {
    fn get_random_bytes(&mut self, len: u64) -> wasmtime::Result<Vec<u8>> {
        outer::random_bytes(capped(len)?)
    }
    fn get_random_u64(&mut self) -> wasmtime::Result<u64> {
        outer::random_u64()
    }
}

impl insecure::Host for InertWasi {
    fn get_insecure_random_bytes(&mut self, len: u64) -> wasmtime::Result<Vec<u8>> {
        outer::insecure_bytes(capped(len)?)
    }
    fn get_insecure_random_u64(&mut self) -> wasmtime::Result<u64> {
        outer::insecure_u64()
    }
}

impl insecure_seed::Host for InertWasi {
    fn insecure_seed(&mut self) -> wasmtime::Result<(u64, u64)> {
        outer::insecure_seed()
    }
}
