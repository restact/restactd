//! `clock-probe-sdk` — a test-fixture FUNCTION that reports what the WASI clocks
//! hand a verb (restact#306). It spins on `Instant::now()` until at least 2 ms of
//! monotonic time has elapsed, collecting each DISTINCT reading as nanoseconds
//! since the first one, and reads `SystemTime::now()` (the wall clock) the same
//! way. Output (text):
//!
//! ```text
//! mono:<ns>,<ns>,...
//! wall:<ns>,<ns>,...
//! ```
//!
//! Both lists are sub-sets of the raw clock values: monotonic entries are
//! relative to the first reading, wall entries are nanoseconds since the Unix
//! epoch. A host that installs coarse clocks (1 ms granularity, no jitter) makes
//! every `mono` entry and every `wall` entry a multiple of 1_000_000.
use restact_sdk::{export_verb, Error, Payload, Verb};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

struct ClockProbe;

impl Verb for ClockProbe {
    fn invoke(_input: Payload) -> Result<Payload, Error> {
        let t0 = Instant::now();
        let mut mono: Vec<u128> = vec![0];
        let mut wall: Vec<u128> = Vec::new();
        let mut spins: u32 = 0;
        while spins < 20_000_000 {
            spins += 1;
            let m = t0.elapsed().as_nanos();
            if mono.last() != Some(&m) {
                mono.push(m);
            }
            let w = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            if wall.last() != Some(&w) {
                wall.push(w);
            }
            if m >= 2_000_000 && wall.len() >= 2 {
                break;
            }
        }
        let join = |v: &[u128]| v.iter().map(|n| n.to_string()).collect::<Vec<_>>().join(",");
        Ok(format!("mono:{}\nwall:{}\n", join(&mono), join(&wall)).into_bytes())
    }
}

export_verb!(ClockProbe);
