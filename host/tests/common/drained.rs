//! Waiting for a spawned host's pipe reader to finish, so a test reads the whole of a stream.
//!
//! A host writes a boot warning to stderr before it prints its boot line to stdout, but the two
//! pipes are read by separate threads, so a test that has seen the boot line (or the exit) can
//! still be ahead of the stderr reader. The reader thread owns the only other clone of the log;
//! when it hits EOF it drops that clone, so a strong count of one means every byte the host wrote
//! is in the log.
#![allow(dead_code)]

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// True once the reader behind `log` has seen EOF, false if it has not within `within`. A worker
/// that still holds the pipe keeps it open, so the bound lets the caller read what is there.
pub fn drained(log: &Arc<Mutex<Vec<u8>>>, within: Duration) -> bool {
    let end = Instant::now() + within;
    while Arc::strong_count(log) > 1 {
        if Instant::now() >= end {
            return false;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    true
}

/// How long the callers wait for a reader to finish: far past any scheduling stall on a loaded runner.
pub const DRAIN_WITHIN: Duration = Duration::from_secs(30);
