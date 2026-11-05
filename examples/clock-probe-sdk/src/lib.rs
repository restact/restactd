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
//!
//! Sleep modes (restact#976: a WASI host call must end within the verb's wall
//! limit). `std::thread::sleep` on wasm32-wasip2 is `monotonic-clock.subscribe-duration`
//! followed by a blocking `poll`, so each mode parks the invocation inside a host import,
//! where neither fuel nor epoch interruption applies. The input selects the mode:
//!
//! - `sleep:max`   sleeps `Duration::MAX` (saturates to a `u64::MAX` ns pollable)
//! - `poll:never`  sleeps `Duration::from_nanos(u64::MAX)` (the same never-ready pollable)
//! - `sleep:<ms>`  sleeps that many milliseconds, then answers `slept:<ms>`
//!
//! Any other input (including the empty body) runs the clock probe above.
use restact_sdk::{export_verb, Error, Payload, Verb};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

struct ClockProbe;

impl Verb for ClockProbe {
    fn invoke(input: Payload) -> Result<Payload, Error> {
        match std::str::from_utf8(&input).map(str::trim) {
            Ok("sleep:max") => {
                std::thread::sleep(Duration::MAX);
                return Ok(b"woke".to_vec());
            }
            Ok("poll:never") => {
                std::thread::sleep(Duration::from_nanos(u64::MAX));
                return Ok(b"woke".to_vec());
            }
            Ok(m) if m.starts_with("sleep:") => {
                if let Ok(ms) = m["sleep:".len()..].parse::<u64>() {
                    std::thread::sleep(Duration::from_millis(ms));
                    return Ok(format!("slept:{ms}").into_bytes());
                }
            }
            _ => {}
        }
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
