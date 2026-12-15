//! Per-phase timing of one isolated invocation, for `scripts/bench-isolation.sh`.
//!
//! Off unless `RESTACT_WORKER_PHASE_TIMING` is `1` or `true`, and then each phase is one `INFO` event on the
//! `restact.phase` target whose message is
//! `restact-phase worker=<pid> side=<parent|worker> phase=<name> at_us=<unix us> dur_us=<us>[ k=v ...]`.
//! The text log format prints exactly that line; the JSON format carries it as `message`. The default
//! `RESTACT_LOG` admits it, and a narrower filter needs `restact.phase=info`. The parent and its worker share the
//! host's stderr, so the line is the only place the two halves meet; `worker=` is the worker's pid on both. Every
//! value in it is host-made: pids, static names, counts and durations. Both processes install their subscriber
//! before their first phase, and the subscriber writes each event, newline included, with one `write_all`, so two
//! processes' lines do not interleave. Stdout is never written here: a worker's stdout carries frames only
//! (`frames.rs`).
//!
//! Phases nest (a worker's `invoke` contains its `artifact_ask`), so a table of them is not a partition.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::OnceLock;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// What every line starts with.
pub(crate) const PREFIX: &str = "restact-phase";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Side {
    Parent,
    Worker,
}

impl Side {
    fn name(self) -> &'static str {
        match self {
            Side::Parent => "parent",
            Side::Worker => "worker",
        }
    }
}

fn switch_on(value: Option<&str>) -> bool {
    matches!(value, Some("1" | "true"))
}

/// The one switch, read by the parent and handed to every worker (`WORKER_INHERITED`).
fn enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| switch_on(std::env::var("RESTACT_WORKER_PHASE_TIMING").ok().as_deref()))
}

fn unix_us() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| u64::try_from(d.as_micros()).unwrap_or(u64::MAX))
}

/// One line, without its newline. `extra` is already `k=v` pairs, space separated, or empty.
pub(crate) fn format_line(side: Side, pid: u32, phase: &str, at_us: u64, dur: Duration, extra: &str) -> String {
    let sep = if extra.is_empty() { "" } else { " " };
    format!(
        "{PREFIX} worker={pid} side={} phase={phase} at_us={at_us} dur_us={}{sep}{extra}",
        side.name(),
        dur.as_micros()
    )
}

/// Log one line as an event on its own target, so it reaches stderr through the subscriber's writer.
fn write_line(line: String) {
    tracing::info!(target: crate::telemetry::facade::TARGET_PHASE, "{line}");
}

/// A phase's start, taken only when timing is on.
pub(crate) struct Stamp {
    at_us: u64,
    start: Instant,
}

/// The start of a phase, or `None` when timing is off, so a disabled host pays one atomic load.
pub(crate) fn stamp() -> Option<Stamp> {
    enabled().then(|| Stamp { at_us: unix_us(), start: Instant::now() })
}

/// A finished phase whose line is written later, once the worker's pid is known.
pub(crate) struct Stopped {
    at_us: u64,
    dur: Duration,
}

impl Stopped {
    pub(crate) fn emit(&self, side: Side, pid: u32, phase: &str, extra: &str) {
        write_line(format_line(side, pid, phase, self.at_us, self.dur, extra));
    }
}

impl Stamp {
    /// End the phase now without writing it.
    pub(crate) fn stop(&self) -> Stopped {
        Stopped { at_us: self.at_us, dur: self.start.elapsed() }
    }

    /// End the phase now and write its line.
    pub(crate) fn emit(&self, side: Side, pid: u32, phase: &str, extra: &str) {
        self.stop().emit(side, pid, phase, extra);
    }
}

/// A phase that writes its line when it goes out of scope, so an early return still reports it.
pub(crate) struct Phase {
    stamp: Option<Stamp>,
    side: Side,
    pid: u32,
    name: &'static str,
    extra: String,
}

/// A parent-side phase of the worker with pid `pid`.
pub(crate) fn parent(pid: u32, name: &'static str) -> Phase {
    Phase { stamp: stamp(), side: Side::Parent, pid, name, extra: String::new() }
}

/// A phase of this worker process. Inert outside a worker, so code shared with the server can name it freely.
pub(crate) fn worker(name: &'static str) -> Phase {
    let stamp = if crate::telemetry::is_worker() { stamp() } else { None };
    let pid = if stamp.is_some() { std::process::id() } else { 0 };
    Phase { stamp, side: Side::Worker, pid, name, extra: String::new() }
}

impl Phase {
    /// Whether this phase will write a line, so work only a line needs can be skipped.
    pub(crate) fn is_on(&self) -> bool {
        self.stamp.is_some()
    }

    /// Add a `k=v` pair to the line; skipped when timing is off.
    pub(crate) fn note(&mut self, pair: std::fmt::Arguments<'_>) {
        if self.stamp.is_some() {
            if !self.extra.is_empty() {
                self.extra.push(' ');
            }
            self.extra.push_str(&pair.to_string());
        }
    }
}

impl Drop for Phase {
    fn drop(&mut self) {
        if let Some(s) = &self.stamp {
            s.emit(self.side, self.pid, self.name, &self.extra);
        }
    }
}

/// This process's peak resident set in KiB (Linux `VmHWM`), for the line that closes a worker.
pub(crate) fn peak_rss_kb() -> Option<u64> {
    let status = std::fs::read_to_string("/proc/self/status").ok()?;
    status.lines().find_map(|l| l.strip_prefix("VmHWM:"))?.split_whitespace().next()?.parse().ok()
}

/// A phase that happens many times (one blob read per distinct digest) reported as one line.
pub(crate) struct Accum {
    n: AtomicU64,
    us: AtomicU64,
    bytes: AtomicU64,
}

impl Accum {
    pub(crate) const fn new() -> Self {
        Self { n: AtomicU64::new(0), us: AtomicU64::new(0), bytes: AtomicU64::new(0) }
    }

    /// Record one occurrence, from a stamp taken before it.
    pub(crate) fn add(&self, started: Option<Stamp>, bytes: u64) {
        // Only a worker emits the total, so the server process does not accumulate it.
        let Some(s) = started.filter(|_| crate::telemetry::is_worker()) else { return };
        self.n.fetch_add(1, Ordering::Relaxed);
        self.us.fetch_add(u64::try_from(s.start.elapsed().as_micros()).unwrap_or(u64::MAX), Ordering::Relaxed);
        self.bytes.fetch_add(bytes, Ordering::Relaxed);
    }

    /// Write the total as one worker line, at the moment of the call, and start over.
    pub(crate) fn emit_worker(&self, phase: &'static str) {
        if !enabled() || !crate::telemetry::is_worker() {
            return;
        }
        let n = self.n.swap(0, Ordering::Relaxed);
        let us = self.us.swap(0, Ordering::Relaxed);
        let bytes = self.bytes.swap(0, Ordering::Relaxed);
        let extra = format!("n={n} bytes={bytes}");
        write_line(format_line(Side::Worker, std::process::id(), phase, unix_us(), Duration::from_micros(us), &extra));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_one_and_true_switch_it_on() {
        for on in ["1", "true"] {
            assert!(switch_on(Some(on)), "{on}");
        }
        for off in ["", "0", "false", "TRUE", "yes", "on"] {
            assert!(!switch_on(Some(off)), "{off:?}");
        }
        assert!(!switch_on(None));
    }

    #[test]
    fn a_line_is_one_prefixed_line_of_key_value_pairs() {
        let l = format_line(Side::Worker, 4242, "store_open", 1_700_000_000_123_456, Duration::from_micros(987), "");
        assert_eq!(l, "restact-phase worker=4242 side=worker phase=store_open at_us=1700000000123456 dur_us=987");
        let l = format_line(Side::Parent, 7, "artifact_answer", 5, Duration::from_millis(2), "cache=hit bytes=10");
        assert_eq!(
            l,
            "restact-phase worker=7 side=parent phase=artifact_answer at_us=5 dur_us=2000 cache=hit bytes=10"
        );
        assert!(!l.contains('\n'));
        assert!(l.split(' ').skip(1).all(|kv| kv.split_once('=').is_some_and(|(k, v)| !k.is_empty() && !v.is_empty())));
    }

    #[test]
    fn a_phase_without_a_stamp_is_off_and_takes_no_note() {
        let mut p = Phase { stamp: None, side: Side::Worker, pid: 0, name: "x", extra: String::new() };
        assert!(!p.is_on());
        p.note(format_args!("k={}", 1));
        assert!(p.extra.is_empty());
        let mut p = Phase {
            stamp: Some(Stamp { at_us: 1, start: Instant::now() }),
            side: Side::Worker,
            pid: 1,
            name: "x",
            extra: String::new(),
        };
        assert!(p.is_on());
        p.note(format_args!("k={}", 1));
        p.note(format_args!("j={}", 2));
        assert_eq!(p.extra, "k=1 j=2");
        std::mem::forget(p); // its drop would write a line
    }
}
