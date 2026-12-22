//! The runner's own imports of the host's clocks, randomness and polling. The runtime build forwards
//! to them; the compiler build never runs inner code, so its stand-ins only keep the types shared.
#[cfg(all(not(feature = "compiler"), not(test)))]
mod real {
    // The runner's own imports at the version Rust's std already uses, so the component imports each
    // interface once.
    #[allow(clippy::all, dead_code, unused_imports)]
    mod bindings {
        wit_bindgen::generate!({
            path: "wit-wasi",
            world: "restact:inert-wasi/outer",
            generate_all,
        });
    }
    use bindings::wasi::clocks::{monotonic_clock, wall_clock};
    use bindings::wasi::io::poll;
    use bindings::wasi::random::{insecure, insecure_seed, random};

    pub use bindings::wasi::io::poll::Pollable;

    pub fn mono_now() -> wasmtime::Result<u64> {
        Ok(monotonic_clock::now())
    }
    pub fn wall_now() -> wasmtime::Result<(u64, u32)> {
        let d = wall_clock::now();
        Ok((d.seconds, d.nanoseconds))
    }
    pub fn subscribe_duration(ns: u64) -> wasmtime::Result<Pollable> {
        Ok(monotonic_clock::subscribe_duration(ns))
    }
    pub fn random_bytes(len: u64) -> wasmtime::Result<Vec<u8>> {
        Ok(random::get_random_bytes(len))
    }
    pub fn random_u64() -> wasmtime::Result<u64> {
        Ok(random::get_random_u64())
    }
    pub fn insecure_bytes(len: u64) -> wasmtime::Result<Vec<u8>> {
        Ok(insecure::get_insecure_random_bytes(len))
    }
    pub fn insecure_u64() -> wasmtime::Result<u64> {
        Ok(insecure::get_insecure_random_u64())
    }
    pub fn insecure_seed() -> wasmtime::Result<(u64, u64)> {
        Ok(insecure_seed::insecure_seed())
    }
    pub fn ready(p: &Pollable) -> wasmtime::Result<bool> {
        Ok(p.ready())
    }
    pub fn block(p: &Pollable) -> wasmtime::Result<()> {
        p.block();
        Ok(())
    }
    pub fn poll(ps: &[&Pollable]) -> wasmtime::Result<Vec<u32>> {
        Ok(poll::poll(ps))
    }
}
#[cfg(all(not(feature = "compiler"), not(test)))]
pub use real::*;

// The unit tests run natively, where the runner's imports do not exist: an outer host that answers
// everything at once, so a test sees what the runner itself decides.
#[cfg(all(not(feature = "compiler"), test))]
mod fake {
    pub struct Pollable;
    pub fn mono_now() -> wasmtime::Result<u64> {
        Ok(0)
    }
    pub fn wall_now() -> wasmtime::Result<(u64, u32)> {
        Ok((0, 0))
    }
    pub fn subscribe_duration(_: u64) -> wasmtime::Result<Pollable> {
        Ok(Pollable)
    }
    pub fn random_bytes(len: u64) -> wasmtime::Result<Vec<u8>> {
        Ok(vec![0; len as usize])
    }
    pub fn random_u64() -> wasmtime::Result<u64> {
        Ok(0)
    }
    pub fn insecure_bytes(len: u64) -> wasmtime::Result<Vec<u8>> {
        Ok(vec![0; len as usize])
    }
    pub fn insecure_u64() -> wasmtime::Result<u64> {
        Ok(0)
    }
    pub fn insecure_seed() -> wasmtime::Result<(u64, u64)> {
        Ok((0, 0))
    }
    pub fn ready(_: &Pollable) -> wasmtime::Result<bool> {
        Ok(true)
    }
    pub fn block(_: &Pollable) -> wasmtime::Result<()> {
        Ok(())
    }
    pub fn poll(ps: &[&Pollable]) -> wasmtime::Result<Vec<u32>> {
        Ok((0..u32::try_from(ps.len())?).collect())
    }
}
#[cfg(all(not(feature = "compiler"), test))]
pub use fake::*;

#[cfg(feature = "compiler")]
mod stand_in {
    pub struct Pollable;
    fn never<T>() -> wasmtime::Result<T> {
        crate::wasi::refused("the compiler build runs no verb")
    }
    pub fn mono_now() -> wasmtime::Result<u64> {
        never()
    }
    pub fn wall_now() -> wasmtime::Result<(u64, u32)> {
        never()
    }
    pub fn subscribe_duration(_: u64) -> wasmtime::Result<Pollable> {
        never()
    }
    pub fn random_bytes(_: u64) -> wasmtime::Result<Vec<u8>> {
        never()
    }
    pub fn random_u64() -> wasmtime::Result<u64> {
        never()
    }
    pub fn insecure_bytes(_: u64) -> wasmtime::Result<Vec<u8>> {
        never()
    }
    pub fn insecure_u64() -> wasmtime::Result<u64> {
        never()
    }
    pub fn insecure_seed() -> wasmtime::Result<(u64, u64)> {
        never()
    }
    pub fn ready(_: &Pollable) -> wasmtime::Result<bool> {
        never()
    }
    pub fn block(_: &Pollable) -> wasmtime::Result<()> {
        never()
    }
    pub fn poll(_: &[&Pollable]) -> wasmtime::Result<Vec<u32>> {
        never()
    }
}
#[cfg(feature = "compiler")]
pub use stand_in::*;
