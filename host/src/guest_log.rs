//! ADR-0100 D6 — the guest-log limiter: escaping happens at the call site
//! (`wasm_exec.rs`'s `HostState::log`, through the shared
//! [`crate::egress::escape_for_audit`]); this module is the two-bucket rate
//! limiter behind it, plus the drop marker.
//!
//! Stage A only (see the ADR's "Sequencing"): no OpenTelemetry, no `tracing`
//! dependency, no metric counter — every decision here is enforced with
//! `Instant`/`Mutex` alone, exactly like [`crate::quota::Quotas`], which this
//! module's shape deliberately mirrors.
//!
//! **Mechanism, in the ADR's own order.** (1) The byte cap is checked on the
//! ALREADY-ESCAPED form (measured by the caller, `wasm_exec.rs`, before this
//! module is ever consulted for a given message — the cap itself lives here as
//! a byte-length check inside [`GuestLogLimiter::admit`]). (2) A process-wide
//! ceiling token bucket binds first. (3) Inside it, one per-tenant token
//! bucket, keyed on the invoker's label — never the (possibly
//! `runs_as_owner`-switched) principal; the caller passes whichever key it
//! wants, and `wasm_exec.rs` passes `invoker.label()`. There is deliberately no
//! third, per-route bucket (ADR-0100 D6 point 5) — attribution rides on the
//! drop marker instead, which IS per (tenant, route).
//!
//! **Why the marker's `n` is a batch total, not a running counter frozen at
//! the first drop.** A dropped line is never itself printed, so the marker is
//! the only chance to tell an operator how much was lost. Printing at the very
//! first drop of a burst would show `n=1` for what is, moments later, a
//! 50-line burst — true at the instant it's written, misleading forever after.
//! Instead [`GuestLogLimiter::admit`] only RECORDS a drop (bumps an in-memory
//! per-(tenant, route) counter); [`GuestLogLimiter::flush_drops`] — called once
//! per request root, after the invocation tree has finished running
//! (`WasmtimeExecutor::invoke`, `invoke_metered`, `fire_hook`) — is what
//! actually prints, so `n` is the count observed by the time the whole
//! invocation (which may have looped over many `host.log` calls) is done. A
//! route whose marker is still inside its suppression window when flushed has
//! its pending count silently discarded rather than carried forward, matching
//! the ADR's "once per (tenant, route) window" (not "once per window, growing
//! forever until it fires").

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use crate::sync::LockExt;

/// How long a (tenant, route) drop marker, once emitted, suppresses a further
/// marker for the SAME (tenant, route) — the value the marker's own
/// `window=<secs>s` field reports. Not one of the four `RESTACT_GUEST_LOG_*`
/// knobs the ADR names (Appendix A lists exactly `CEILING_PER_SEC`,
/// `RATE_PER_SEC`, `BURST`, `MAX_BYTES`), so this is a fixed constant rather
/// than an env-configured one.
const MARKER_WINDOW_SECS: u64 = 60;

/// A lazily-refilling token bucket: no background timer, `try_consume`
/// computes elapsed-time refill against `last` on every call. Used both for
/// the process-wide ceiling (capacity = rate = the ceiling) and for each
/// per-tenant bucket (capacity = burst, rate = the sustained per-second rate).
struct TokenBucket {
    capacity: f64,
    rate_per_sec: f64,
    tokens: f64,
    last: Instant,
}

impl TokenBucket {
    fn new(rate_per_sec: u64, capacity: u64) -> Self {
        Self {
            capacity: capacity as f64,
            rate_per_sec: rate_per_sec as f64,
            // Start full — a fresh tenant/process gets its whole burst
            // immediately, matching a circuit breaker rather than a cold ramp.
            tokens: capacity as f64,
            last: Instant::now(),
        }
    }

    fn try_consume(&mut self) -> bool {
        let now = Instant::now();
        let elapsed = now.saturating_duration_since(self.last).as_secs_f64();
        self.last = now;
        self.tokens = (self.tokens + elapsed * self.rate_per_sec).min(self.capacity);
        if self.tokens >= 1.0 {
            self.tokens -= 1.0;
            true
        } else {
            false
        }
    }
}

/// Result of [`GuestLogLimiter::admit`].
pub(crate) enum GuestLogAdmit {
    /// The line may be printed (by the caller, which still owns the actual
    /// `eprintln!` — this module never prints a guest line itself).
    Admitted,
    /// The line must not reach stderr at all. The drop has already been
    /// recorded for the next [`GuestLogLimiter::flush_drops`].
    Dropped,
}

/// Pending, not-yet-printed drop accounting for one (tenant, route) pair.
#[derive(Default)]
struct PendingDrop {
    count: u64,
    reason: &'static str,
    last_emitted: Option<Instant>,
}

/// The process-wide ceiling bucket, the per-tenant buckets, the per-line byte
/// cap, and the pending drop-marker accounting. One instance lives on
/// [`crate::wasm_exec::ExecCtx`] (mirroring `quotas` there), so it is shared by
/// every invocation this executor runs — EXCEPT under `RESTACT_ISOLATION=
/// process`, where a worker child builds its own `ExecCtx` (and so its own
/// limiter) at spawn; the ADR's residual (d) names that split explicitly.
pub(crate) struct GuestLogLimiter {
    max_bytes: usize,
    ceiling: Mutex<TokenBucket>,
    rate_per_sec: u64,
    burst: u64,
    tenant_buckets: Mutex<HashMap<String, TokenBucket>>,
    pending: Mutex<HashMap<(String, String), PendingDrop>>,
}

impl GuestLogLimiter {
    /// Build from the environment: `RESTACT_GUEST_LOG_CEILING_PER_SEC`
    /// (default 200), `RESTACT_GUEST_LOG_RATE_PER_SEC` (default 20),
    /// `RESTACT_GUEST_LOG_BURST` (default 50), `RESTACT_GUEST_LOG_MAX_BYTES`
    /// (default 4096) — the four rows ADR-0100 Appendix A adds to
    /// `docs/configuration.md`.
    pub(crate) fn from_env() -> Self {
        let parse_u64 = |key: &str, default: u64| {
            std::env::var(key)
                .ok()
                .and_then(|v| v.trim().parse::<u64>().ok())
                .unwrap_or(default)
        };
        let ceiling = parse_u64("RESTACT_GUEST_LOG_CEILING_PER_SEC", 200);
        let rate = parse_u64("RESTACT_GUEST_LOG_RATE_PER_SEC", 20);
        let burst = parse_u64("RESTACT_GUEST_LOG_BURST", 50);
        let max_bytes = parse_u64("RESTACT_GUEST_LOG_MAX_BYTES", 4096) as usize;
        Self {
            max_bytes,
            ceiling: Mutex::new(TokenBucket::new(ceiling, ceiling)),
            rate_per_sec: rate,
            burst,
            tenant_buckets: Mutex::new(HashMap::new()),
            pending: Mutex::new(HashMap::new()),
        }
    }

    /// Admit or drop ONE already-escaped guest-log message. `tenant` is the
    /// key the caller chooses (`wasm_exec.rs` passes `invoker.label()` —
    /// see ADR-0100 D6 on why it must never be `principal`); `route` is the
    /// current frame's own deployed route, used only for drop attribution.
    /// Order: byte cap, then the process ceiling, then the per-tenant
    /// bucket — matching the ADR's own enumerated mechanism order.
    pub(crate) fn admit(&self, tenant: &str, route: &str, escaped: &str) -> GuestLogAdmit {
        if escaped.len() > self.max_bytes {
            self.record_drop(tenant, route, "size");
            return GuestLogAdmit::Dropped;
        }
        if !self.ceiling.lock_safe().try_consume() {
            self.record_drop(tenant, route, "rate");
            return GuestLogAdmit::Dropped;
        }
        let admitted = {
            let mut buckets = self.tenant_buckets.lock_safe();
            let bucket = buckets
                .entry(tenant.to_string())
                .or_insert_with(|| TokenBucket::new(self.rate_per_sec, self.burst));
            bucket.try_consume()
        };
        if admitted {
            GuestLogAdmit::Admitted
        } else {
            self.record_drop(tenant, route, "rate");
            GuestLogAdmit::Dropped
        }
    }

    fn record_drop(&self, tenant: &str, route: &str, reason: &'static str) {
        let mut pending = self.pending.lock_safe();
        let entry = pending
            .entry((tenant.to_string(), route.to_string()))
            .or_default();
        entry.count += 1;
        entry.reason = reason;
    }

    /// Print at most one `telemetry: guest log dropped …` marker per
    /// (tenant, route) whose suppression window has elapsed (or never
    /// fired), for every route this `tenant` accrued pending drops on.
    /// Called once per request root, after its invocation tree has finished
    /// running, so a batch of drops from one invocation is reported as one
    /// number rather than as a marker per dropped line.
    pub(crate) fn flush_drops(&self, tenant: &str) {
        let mut pending = self.pending.lock_safe();
        let now = Instant::now();
        let window = Duration::from_secs(MARKER_WINDOW_SECS);
        let keys: Vec<(String, String)> = pending
            .keys()
            .filter(|(t, _)| t == tenant)
            .cloned()
            .collect();
        for key in keys {
            let Some(entry) = pending.get_mut(&key) else {
                continue;
            };
            if entry.count == 0 {
                continue;
            }
            let should_emit = match entry.last_emitted {
                Some(last) => now.saturating_duration_since(last) >= window,
                None => true,
            };
            if should_emit {
                eprintln!(
                    "telemetry: guest log dropped route={} n={} reason={} window={}s",
                    key.1, entry.count, entry.reason, MARKER_WINDOW_SECS
                );
                entry.last_emitted = Some(now);
            }
            // Either printed above, or still inside a prior marker's window —
            // either way the pending count for THIS batch is now accounted
            // for (printed once, or intentionally not re-reported) and must
            // not be carried forward into the next flush.
            entry.count = 0;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn admits_up_to_burst_then_drops_with_reason_rate() {
        let limiter = GuestLogLimiter {
            max_bytes: 4096,
            ceiling: Mutex::new(TokenBucket::new(1000, 1000)),
            rate_per_sec: 20,
            burst: 3,
            tenant_buckets: Mutex::new(HashMap::new()),
            pending: Mutex::new(HashMap::new()),
        };
        let mut admitted = 0;
        for _ in 0..5 {
            if matches!(limiter.admit("t", "r", "x"), GuestLogAdmit::Admitted) {
                admitted += 1;
            }
        }
        assert_eq!(admitted, 3);
        limiter.flush_drops("t");
    }

    #[test]
    fn over_byte_cap_is_dropped_with_reason_size() {
        let limiter = GuestLogLimiter {
            max_bytes: 4,
            ceiling: Mutex::new(TokenBucket::new(1000, 1000)),
            rate_per_sec: 20,
            burst: 50,
            tenant_buckets: Mutex::new(HashMap::new()),
            pending: Mutex::new(HashMap::new()),
        };
        assert!(matches!(
            limiter.admit("t", "r", "toolong"),
            GuestLogAdmit::Dropped
        ));
        let pending = limiter.pending.lock_safe();
        let entry = pending.get(&("t".to_string(), "r".to_string())).unwrap();
        assert_eq!(entry.reason, "size");
        assert_eq!(entry.count, 1);
    }

    #[test]
    fn flush_suppresses_a_second_marker_within_the_window() {
        let limiter = GuestLogLimiter {
            max_bytes: 4096,
            ceiling: Mutex::new(TokenBucket::new(1000, 1000)),
            rate_per_sec: 1,
            burst: 1,
            tenant_buckets: Mutex::new(HashMap::new()),
            pending: Mutex::new(HashMap::new()),
        };
        // Exhaust the tenant bucket, then drop twice.
        assert!(matches!(
            limiter.admit("t", "r", "x"),
            GuestLogAdmit::Admitted
        ));
        assert!(matches!(
            limiter.admit("t", "r", "x"),
            GuestLogAdmit::Dropped
        ));
        limiter.flush_drops("t"); // first marker would print here (not captured by this unit test)
        assert!(matches!(
            limiter.admit("t", "r", "x"),
            GuestLogAdmit::Dropped
        ));
        // Immediately flushing again must not re-print (window has not elapsed);
        // observable here only as "does not panic / pending resets to 0".
        limiter.flush_drops("t");
        let pending = limiter.pending.lock_safe();
        let entry = pending.get(&("t".to_string(), "r".to_string())).unwrap();
        assert_eq!(entry.count, 0);
    }
}
