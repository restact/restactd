//! Coarse WASI clocks for verb guests (restact#306, ADR-0018).
//!
//! A verb that reads a nanosecond monotonic or wall clock has a timer good enough for a
//! Spectre-style microarchitectural side channel against co-resident tenants, so every verb
//! `WasiCtx` is built through [`verb_wasi_ctx`], which installs clocks floored to
//! [`GRANULARITY_NANOS`] (1 ms) with no jitter and a `resolution()` that reports the same.
//! Trusted native verbs keep the default clocks; the deploy-time probe uses this helper too.
use std::time::Duration;
use wasmtime_wasi::{HostMonotonicClock, HostWallClock, WasiCtx, WasiCtxBuilder};

/// Clock granularity a verb can observe: 1 ms.
pub(crate) const GRANULARITY_NANOS: u64 = 1_000_000;

/// The default wall clock, floored to [`GRANULARITY_NANOS`].
pub(crate) struct CoarseWallClock(wasmtime_wasi::clocks::WallClock);

/// The default monotonic clock, floored to [`GRANULARITY_NANOS`].
pub(crate) struct CoarseMonotonicClock(wasmtime_wasi::clocks::MonotonicClock);

impl HostWallClock for CoarseWallClock {
    fn resolution(&self) -> Duration {
        Duration::from_nanos(GRANULARITY_NANOS)
    }
    fn now(&self) -> Duration {
        let n = self.0.now();
        let floored = n.as_nanos() / GRANULARITY_NANOS as u128 * GRANULARITY_NANOS as u128;
        Duration::from_nanos(floored.min(u64::MAX as u128) as u64)
    }
}

impl HostMonotonicClock for CoarseMonotonicClock {
    fn resolution(&self) -> u64 {
        GRANULARITY_NANOS
    }
    fn now(&self) -> u64 {
        self.0.now() / GRANULARITY_NANOS * GRANULARITY_NANOS
    }
}

/// The most bytes one `wasi:random` call (`get-random-bytes` or `get-insecure-random-bytes`) returns.
/// The host builds the whole list before it reaches guest memory, so the per-store memory limiter never
/// sees it; a larger request traps before anything is allocated.
pub(crate) const MAX_RANDOM_BYTES_PER_CALL: u64 = 64 * 1024;

/// The most live component handles (WASI resources and the like) one verb store may hold. A guest can
/// create handles without dropping them; past this the creating call traps.
pub(crate) const MAX_LIVE_HANDLES_PER_STORE: usize = 10_000;

/// The `WasiCtx` every untrusted verb runs with: empty authority, coarse clocks, bounded random reads.
pub(crate) fn verb_wasi_ctx() -> WasiCtx {
    WasiCtxBuilder::new()
        .max_random_size(MAX_RANDOM_BYTES_PER_CALL)
        .wall_clock(CoarseWallClock(wasmtime_wasi::clocks::WallClock::new()))
        .monotonic_clock(CoarseMonotonicClock(wasmtime_wasi::clocks::MonotonicClock::new()))
        .build()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolution_is_at_least_one_millisecond() {
        let w = CoarseWallClock(wasmtime_wasi::clocks::WallClock::new());
        let m = CoarseMonotonicClock(wasmtime_wasi::clocks::MonotonicClock::new());
        assert!(w.resolution() >= Duration::from_millis(1));
        assert!(m.resolution() >= 1_000_000);
    }

    #[test]
    fn readings_are_whole_milliseconds() {
        let w = CoarseWallClock(wasmtime_wasi::clocks::WallClock::new());
        let m = CoarseMonotonicClock(wasmtime_wasi::clocks::MonotonicClock::new());
        for _ in 0..1000 {
            assert_eq!(w.now().as_nanos() % GRANULARITY_NANOS as u128, 0);
            assert_eq!(m.now() % GRANULARITY_NANOS, 0);
        }
    }
}
