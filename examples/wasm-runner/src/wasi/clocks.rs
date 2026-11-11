//! Clocks floored to 1 ms with a 1 ms resolution, as `host/src/wasm_exec/clocks.rs` installs for a
//! verb; a coarse clock is not a timer good enough for a microarchitectural side channel.
use wasmtime::component::Resource;

use super::bindings::wasi::clocks::{monotonic_clock, wall_clock};
use super::{outer, InertWasi, Pollable};

const GRANULARITY_NANOS: u64 = 1_000_000;

fn now() -> wasmtime::Result<u64> {
    Ok(outer::mono_now()? / GRANULARITY_NANOS * GRANULARITY_NANOS)
}

impl monotonic_clock::Host for InertWasi {
    fn now(&mut self) -> wasmtime::Result<u64> {
        now()
    }
    fn resolution(&mut self) -> wasmtime::Result<u64> {
        Ok(GRANULARITY_NANOS)
    }
    fn subscribe_instant(&mut self, when: u64) -> wasmtime::Result<Resource<Pollable>> {
        // Measured against the floored clock and handed on as one duration, as restactd's linker does.
        self.subscribe_duration(when.saturating_sub(now()?))
    }
    fn subscribe_duration(&mut self, ns: u64) -> wasmtime::Result<Resource<Pollable>> {
        Ok(self.table.push(Pollable::Clock(outer::subscribe_duration(ns)?))?)
    }
}

impl wall_clock::Host for InertWasi {
    fn now(&mut self) -> wasmtime::Result<wall_clock::Datetime> {
        let (secs, nanos) = outer::wall_now()?;
        let total = u128::from(secs) * 1_000_000_000 + u128::from(nanos);
        let floored = (total / u128::from(GRANULARITY_NANOS) * u128::from(GRANULARITY_NANOS)).min(u128::from(u64::MAX));
        let floored = u64::try_from(floored).unwrap_or(u64::MAX);
        Ok(wall_clock::Datetime { seconds: floored / 1_000_000_000, nanoseconds: u32::try_from(floored % 1_000_000_000).unwrap_or(0) })
    }
    fn resolution(&mut self) -> wasmtime::Result<wall_clock::Datetime> {
        Ok(wall_clock::Datetime { seconds: 0, nanoseconds: 1_000_000 })
    }
}
