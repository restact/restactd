//! Reading the whole of a spawned host's pipe, so a test never asserts on a partial log.
//!
//! A host writes its boot warnings to stderr before it prints the boot line to stdout, but each
//! pipe has its own reader thread, so a test that has seen the boot line (or the exit) can still
//! be ahead of the stderr reader. `finish` waits for the reader thread to reach EOF and fails the
//! test, with the log so far, if it does not: an open pipe after the host is gone is a leaked
//! child, and a negative check on that log would pass on a partial read.
#![allow(dead_code)]

use std::io::Read;
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

pub type Log = Arc<Mutex<Vec<u8>>>;

/// How long `finish` waits for a reader: far past any scheduling stall on a loaded runner.
pub const DRAIN_WITHIN: Duration = Duration::from_secs(30);

/// Drain `stream` into a shared log on its own thread, so the child never blocks on a full pipe.
pub fn spawn_reader(mut stream: impl Read + Send + 'static) -> (Log, Option<JoinHandle<()>>) {
    let log: Log = Arc::new(Mutex::new(Vec::new()));
    let log2 = log.clone();
    let handle = std::thread::spawn(move || {
        let mut buf = [0u8; 8192];
        loop {
            match stream.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => log2.lock().unwrap().extend_from_slice(&buf[..n]),
            }
        }
    });
    (log, Some(handle))
}

/// Wait for the reader to see EOF, then join it. Panics with `what` and the log text if the pipe is
/// still open after `DRAIN_WITHIN`. A reader already finished is a no-op.
pub fn finish(reader: &mut Option<JoinHandle<()>>, log: &Log, what: &str) {
    let Some(handle) = reader.as_ref() else { return };
    let end = Instant::now() + DRAIN_WITHIN;
    while !handle.is_finished() {
        assert!(
            Instant::now() < end,
            "{what} pipe still open {DRAIN_WITHIN:?} after the host stopped; log so far:\n{}",
            String::from_utf8_lossy(&log.lock().unwrap())
        );
        std::thread::sleep(Duration::from_millis(5));
    }
    if let Some(h) = reader.take() {
        h.join().unwrap_or_else(|_| {
            panic!(
                "{what} reader panicked; log so far:\n{}",
                String::from_utf8_lossy(&log.lock().unwrap_or_else(|e| e.into_inner()))
            )
        });
    }
}
