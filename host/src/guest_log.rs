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
//! WHOLE escaped stderr line — `[guest <pattern> log <level>] <message>`,
//! prefix included, not just the message (fix round, R6: the docs row says
//! "per-line cap" and this makes it mean that) — measured by the caller
//! (`wasm_exec.rs`, which builds the full line before this module is ever
//! consulted for it). (2) A process-wide ceiling token bucket binds first.
//! (3) Inside it, one per-tenant token bucket, keyed on the invoker's label —
//! never the (possibly `runs_as_owner`-switched) principal; the caller passes
//! whichever key it wants, and `wasm_exec.rs` passes `invoker.label()`. There
//! is deliberately no third, per-route bucket (ADR-0100 D6 point 5) —
//! attribution rides on the drop marker instead.
//!
//! **The marker's key is `(tenant, route, reason)`** (fix round, R1/Minor 1):
//! `route` is the HOST-MINTED DEPLOYED ROUTE PATTERN (`wasm_exec.rs` resolves
//! it via `Registry::resolve_def`), never the caller's concrete route — a
//! caller cannot buy a fresh, unmetered marker by inventing a new object id.
//! `reason` is part of the key (not just the last-written field on a shared
//! counter) so a size-drop and a rate-drop under the same route are reported
//! as two distinct, correctly-attributed markers rather than one conflated
//! one.
//!
//! **Marker semantics — carry-forward, at most two markers per window**
//! (fix round, R3/I1/I2): a marker is emitted at the end of the invocation
//! that FIRST dropped for a given `(tenant, route, reason)` in a window,
//! with `n=` the drops accrued so far (this is what keeps `n=50` for a
//! 50-line burst instead of `n=1`, the review's I1 finding). Further drops
//! inside that OPEN window are carried forward, never discarded: they
//! accrue against the same pending entry. Once the window has expired, the
//! carried remainder — if any — is emitted as ONE closing marker on the
//! next flush (from any invocation for this tenant), and the entry is
//! retired so a later drop opens a fresh window. A window therefore yields
//! AT MOST TWO markers, both of them accurate counts. `flush_drops` also
//! evicts every entry whose window has closed with nothing left to report,
//! bounding the map's live size to (tenants active in one window) ×
//! (deployed route patterns) × (2 reasons) — never by the count of
//! concrete object ids a caller can invent (fix round, R2/B3).
//!
//! The clock is injectable ([`GuestLogLimiter::clock`]) so the carry-forward
//! behaviour is unit-testable without sleeping 60 real seconds.
//!
//! **Residual, documented not fixed (ADR-0100 D6 residual (d)):** a worker
//! child killed on its wall-clock deadline (`RESTACT_ISOLATION=process`)
//! flushes nothing — the parent's `408` is the only signal for that
//! invocation.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::sync::LockExt;

/// How long a (tenant, route, reason) drop marker's window stays open before
/// a carried remainder is closed out — the value the marker's own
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

/// Pending, not-yet-fully-reported drop accounting for one
/// `(tenant, route, reason)` key.
struct PendingDrop {
    /// Drops accrued since the last marker emission (or since the window
    /// opened, if none has been emitted yet).
    count: u64,
    /// When this window opened — the first drop that created this entry.
    window_start: Instant,
    /// Whether the OPENING marker (the one printed at the end of the
    /// invocation that first dropped) has already been emitted for the
    /// current window. `false` until the first flush after creation;
    /// `true` afterward, until the entry is retired.
    opened: bool,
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
    /// Keyed on `(tenant, route pattern, reason)` — fix round R1/Minor 1.
    pending: Mutex<HashMap<(String, String, &'static str), PendingDrop>>,
    /// Injectable so [`flush_drops`](Self::flush_drops)'s carry-forward /
    /// window-expiry logic is unit-testable without a real 60 s sleep.
    /// Defaults to [`Instant::now`].
    clock: Arc<dyn Fn() -> Instant + Send + Sync>,
}

impl GuestLogLimiter {
    /// Build from the environment: `RESTACT_GUEST_LOG_CEILING_PER_SEC`
    /// (default 200), `RESTACT_GUEST_LOG_RATE_PER_SEC` (default 20),
    /// `RESTACT_GUEST_LOG_BURST` (default 50), `RESTACT_GUEST_LOG_MAX_BYTES`
    /// (default 4096) — the four rows ADR-0100 Appendix A adds to
    /// `docs/configuration.md`.
    ///
    /// Fix round, R5/Minor 2: an unparseable value, or an explicit `0`
    /// (invalid for every one of these four knobs), WARNS on stderr naming
    /// the variable and falls back to the default — matching `quota.rs`'s
    /// `parse_window` convention — rather than silently reverting (or,
    /// worse for `0`, silently being accepted as a real value that disables
    /// the knob).
    pub(crate) fn from_env() -> Self {
        let ceiling = parse_u64_warn("RESTACT_GUEST_LOG_CEILING_PER_SEC", 200);
        let rate = parse_u64_warn("RESTACT_GUEST_LOG_RATE_PER_SEC", 20);
        let burst = parse_u64_warn("RESTACT_GUEST_LOG_BURST", 50);
        let max_bytes = parse_u64_warn("RESTACT_GUEST_LOG_MAX_BYTES", 4096) as usize;
        Self {
            max_bytes,
            ceiling: Mutex::new(TokenBucket::new(ceiling, ceiling)),
            rate_per_sec: rate,
            burst,
            tenant_buckets: Mutex::new(HashMap::new()),
            pending: Mutex::new(HashMap::new()),
            clock: Arc::new(Instant::now),
        }
    }

    /// Admit or drop ONE already-escaped guest-log LINE (fix round, R6: the
    /// whole `[guest <pattern> log <level>] <message>` line, not just the
    /// message — the caller, `wasm_exec.rs`, builds it before calling this).
    /// `tenant` is the key the caller chooses (`wasm_exec.rs` passes
    /// `invoker.label()` — see ADR-0100 D6 on why it must never be
    /// `principal`); `route` is the current frame's HOST-MINTED DEPLOYED
    /// ROUTE PATTERN (fix round R1/B2 — never the caller's concrete route),
    /// used only for drop attribution. Order: byte cap, then the process
    /// ceiling, then the per-tenant bucket — matching the ADR's own
    /// enumerated mechanism order.
    pub(crate) fn admit(&self, tenant: &str, route: &str, line: &str) -> GuestLogAdmit {
        if line.len() > self.max_bytes {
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
        let now = (self.clock)();
        let mut pending = self.pending.lock_safe();
        pending
            .entry((tenant.to_string(), route.to_string(), reason))
            .or_insert_with(|| PendingDrop { count: 0, window_start: now, opened: false })
            .count += 1;
    }

    /// For every `(tenant, route, reason)` key this `tenant` accrued pending
    /// drops on: emit the OPENING marker if none has been emitted yet for
    /// the current window (count-so-far, never discarded); otherwise, once
    /// the window has expired, emit a CLOSING marker carrying the carried
    /// remainder (if any is nonzero) and retire the entry so the next drop
    /// starts a fresh window. An entry still inside an already-opened,
    /// not-yet-expired window is left untouched — its count carries forward
    /// silently (fix round R3/I1/I2). Called once per request root, after
    /// its invocation tree has finished running.
    pub(crate) fn flush_drops(&self, tenant: &str) {
        let now = (self.clock)();
        let window = Duration::from_secs(MARKER_WINDOW_SECS);
        let mut pending = self.pending.lock_safe();
        let keys: Vec<(String, String, &'static str)> =
            pending.keys().filter(|(t, _, _)| t == tenant).cloned().collect();
        for key in keys {
            let mut retire = false;
            if let Some(entry) = pending.get_mut(&key) {
                if !entry.opened {
                    if entry.count > 0 {
                        emit_marker(&key.1, entry.count, key.2);
                        entry.opened = true;
                        entry.count = 0;
                    }
                } else if now.saturating_duration_since(entry.window_start) >= window {
                    if entry.count > 0 {
                        emit_marker(&key.1, entry.count, key.2);
                    }
                    retire = true;
                }
                // else: window still open and already announced once — carry
                // forward silently, exactly the ADR's "carried, never discarded".
            }
            if retire {
                pending.remove(&key);
            }
        }
    }
}

/// Print one `telemetry: guest log dropped …` marker. `route` is escaped
/// (fix round, R1: defence in depth — it is host-minted from the resolved
/// verb's deployed pattern, never caller-controlled, but cheap to escape
/// anyway at the one place every marker line is built).
fn emit_marker(route: &str, count: u64, reason: &str) {
    eprintln!(
        "telemetry: guest log dropped route={} n={count} reason={reason} window={MARKER_WINDOW_SECS}s",
        crate::egress::escape_for_audit(route),
    );
}

/// Parse a `RESTACT_GUEST_LOG_*` env var as a positive `u64`. `None` (unset)
/// silently takes the default — only a SET-but-unusable value (unparseable,
/// or the explicit invalid value `0`) warns.
fn parse_u64_warn(key: &str, default: u64) -> u64 {
    let Some(raw) = std::env::var(key).ok() else { return default };
    match raw.trim().parse::<u64>() {
        Ok(n) if n > 0 => n,
        _ => {
            eprintln!(
                "warning: {key}='{raw}' must be a positive whole number; using default {default}"
            );
            default
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Build a limiter with tight, test-friendly buckets and a caller-owned
    /// fake clock so window-expiry tests never sleep.
    fn limiter_with_clock(clock: Arc<dyn Fn() -> Instant + Send + Sync>) -> GuestLogLimiter {
        GuestLogLimiter {
            max_bytes: 4096,
            ceiling: Mutex::new(TokenBucket::new(1000, 1000)),
            rate_per_sec: 20,
            burst: 50,
            tenant_buckets: Mutex::new(HashMap::new()),
            pending: Mutex::new(HashMap::new()),
            clock,
        }
    }

    #[test]
    fn admits_up_to_burst_then_drops_with_reason_rate() {
        let limiter = GuestLogLimiter {
            max_bytes: 4096,
            ceiling: Mutex::new(TokenBucket::new(1000, 1000)),
            rate_per_sec: 20,
            burst: 3,
            tenant_buckets: Mutex::new(HashMap::new()),
            pending: Mutex::new(HashMap::new()),
            clock: Arc::new(Instant::now),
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
            clock: Arc::new(Instant::now),
        };
        assert!(matches!(
            limiter.admit("t", "r", "toolong"),
            GuestLogAdmit::Dropped
        ));
        let pending = limiter.pending.lock_safe();
        let entry = pending.get(&("t".to_string(), "r".to_string(), "size")).unwrap();
        assert_eq!(entry.count, 1);
    }

    /// Fix round R3/R7 (Minor 5): replaces the vacuous
    /// `flush_suppresses_a_second_marker_within_the_window`, which asserted
    /// only `entry.count == 0` — true whether a marker printed once, twice
    /// or never. This test pins the actual carry-forward COUNT across an
    /// opening marker, a still-open-window flush (nothing new), and a
    /// closing marker once the fake clock reports the window has expired —
    /// using a manually-advanceable clock instead of a real 60 s sleep.
    #[test]
    fn carry_forward_reports_the_window_s_total_across_two_markers() {
        let now = Arc::new(Mutex::new(Instant::now()));
        let now_for_clock = now.clone();
        let limiter = limiter_with_clock(Arc::new(move || *now_for_clock.lock().unwrap()));

        // Exhaust the tenant bucket's rate allowance for this key with a
        // maximally small bucket so every subsequent record is a drop.
        {
            let mut buckets = limiter.tenant_buckets.lock_safe();
            buckets.insert("t".to_string(), TokenBucket::new(0, 0));
        }

        // First invocation: 5 drops, then flush -> opening marker, n=5.
        for _ in 0..5 {
            assert!(matches!(limiter.admit("t", "r", "x"), GuestLogAdmit::Dropped));
        }
        limiter.flush_drops("t");
        {
            let pending = limiter.pending.lock_safe();
            let entry = pending.get(&("t".to_string(), "r".to_string(), "rate")).unwrap();
            assert!(entry.opened, "the opening marker must have been recorded as emitted");
            assert_eq!(entry.count, 0, "count resets to 0 right after the opening marker prints");
        }

        // Second invocation, same (short) window: 3 more drops, carried —
        // no marker yet, since the window has not expired.
        for _ in 0..3 {
            assert!(matches!(limiter.admit("t", "r", "x"), GuestLogAdmit::Dropped));
        }
        limiter.flush_drops("t");
        {
            let pending = limiter.pending.lock_safe();
            let entry = pending.get(&("t".to_string(), "r".to_string(), "rate")).unwrap();
            assert_eq!(entry.count, 3, "the 3 further drops must be CARRIED, never discarded");
        }

        // Advance the fake clock past the window and flush again: the
        // carried remainder (3) is reported as the closing marker, and the
        // entry is retired.
        *now.lock().unwrap() += Duration::from_secs(MARKER_WINDOW_SECS + 1);
        limiter.flush_drops("t");
        {
            let pending = limiter.pending.lock_safe();
            assert!(
                pending.get(&("t".to_string(), "r".to_string(), "rate")).is_none(),
                "a fully-closed window (opened, expired, remainder reported) must be evicted"
            );
        }

        // A brand-new drop after retirement opens a FRESH window
        // immediately (not suppressed by the now-gone prior window).
        assert!(matches!(limiter.admit("t", "r", "x"), GuestLogAdmit::Dropped));
        limiter.flush_drops("t");
        {
            let pending = limiter.pending.lock_safe();
            let entry = pending.get(&("t".to_string(), "r".to_string(), "rate")).unwrap();
            assert!(entry.opened, "the fresh window's own opening marker must have printed");
            assert_eq!(entry.count, 0);
        }
    }

    /// Fix round R1/Minor 1: a size-drop and a rate-drop recorded under the
    /// SAME (tenant, route) but DIFFERENT reasons are two independent
    /// pending entries, each with its own count — never one shared counter
    /// whose `reason` is whichever kind wrote last.
    #[test]
    fn size_and_rate_drops_under_one_route_are_independent_pending_entries() {
        let limiter = GuestLogLimiter {
            max_bytes: 4,
            ceiling: Mutex::new(TokenBucket::new(1000, 1000)),
            rate_per_sec: 0,
            burst: 0,
            tenant_buckets: Mutex::new(HashMap::new()),
            pending: Mutex::new(HashMap::new()),
            clock: Arc::new(Instant::now),
        };
        // Over the byte cap -> reason=size.
        assert!(matches!(limiter.admit("t", "r", "toolong"), GuestLogAdmit::Dropped));
        // Under the byte cap but the (zero-capacity) bucket refuses -> reason=rate.
        assert!(matches!(limiter.admit("t", "r", "hi"), GuestLogAdmit::Dropped));
        let pending = limiter.pending.lock_safe();
        assert_eq!(
            pending.get(&("t".to_string(), "r".to_string(), "size")).unwrap().count,
            1
        );
        assert_eq!(
            pending.get(&("t".to_string(), "r".to_string(), "rate")).unwrap().count,
            1
        );
    }

    /// Fix round 2, R9 (I1') — a carried remainder is announced on the NEXT
    /// FLUSH OF ANY TENANT once its window has expired, not only a later
    /// flush by the SAME tenant that dropped. Live at d26982d (see report):
    /// `flush_drops` filters `pending.keys()` to `t == tenant`
    /// (`:237-238`), so an unrelated tenant's flush walks straight past
    /// another tenant's expired, already-opened entry — the remainder is
    /// never surfaced unless that ORIGINAL tenant happens to make another
    /// request after its own window expires. Review I1' measured this
    /// losing 100 of 150 drops (67%) for a tenant that goes quiet after one
    /// burst; this pin isolates the mechanism with the injectable clock
    /// instead of two real HTTP round trips.
    #[test]
    fn a_carried_remainder_is_flushed_by_any_later_tenant_not_only_the_original_r9() {
        let now = Arc::new(Mutex::new(Instant::now()));
        let now_for_clock = now.clone();
        let limiter = limiter_with_clock(Arc::new(move || *now_for_clock.lock().unwrap()));
        {
            let mut buckets = limiter.tenant_buckets.lock_safe();
            buckets.insert("A".to_string(), TokenBucket::new(0, 0));
        }

        // A's own request root: 2 drops, then A's own flush opens the
        // window (matches the doc comment: "Called once per request root").
        for _ in 0..2 {
            assert!(matches!(limiter.admit("A", "r", "x"), GuestLogAdmit::Dropped));
        }
        limiter.flush_drops("A");
        {
            let pending = limiter.pending.lock_safe();
            let entry = pending.get(&("A".to_string(), "r".to_string(), "rate")).unwrap();
            assert!(entry.opened, "A's own flush must have opened the window");
            assert_eq!(entry.count, 0, "count resets to 0 right after the opening marker");
        }

        // 7 more drops accrue against the SAME open window — the remainder.
        for _ in 0..7 {
            assert!(matches!(limiter.admit("A", "r", "x"), GuestLogAdmit::Dropped));
        }
        {
            let pending = limiter.pending.lock_safe();
            let entry = pending.get(&("A".to_string(), "r".to_string(), "rate")).unwrap();
            assert_eq!(entry.count, 7, "sanity: the 7 post-opening drops are carried, not lost");
        }

        // A goes quiet: no further request from A, ever. The window expires.
        *now.lock().unwrap() += Duration::from_secs(MARKER_WINDOW_SECS + 1);

        // A completely unrelated tenant, B, makes its own request; its own
        // request root calls flush_drops("B") — B has no pending drops of
        // its own at all.
        limiter.flush_drops("B");

        let pending = limiter.pending.lock_safe();
        assert!(
            pending.get(&("A".to_string(), "r".to_string(), "rate")).is_none(),
            "R9: tenant B's flush must close out tenant A's expired, already-opened window \
             and retire it — the closing marker (n=7) is A's remainder, surfaced by ANY \
             tenant's next flush, not only a later flush by A itself; the buggy `t == tenant` \
             filter leaves A's entry (and its n=7 remainder) stuck in `pending` forever once \
             A stops making requests"
        );
    }

    /// Fix round 2, R10 (I2') — a burst that straddles a window boundary
    /// must not have its pre-expiry and post-expiry drops merged into one
    /// reported window: at record time, once the key's window has already
    /// expired, the accrued count becomes a closing remainder and a FRESH
    /// window starts (the ADR's own words), rather than silently folding
    /// the post-expiry drops into whatever marker fires next. Live at
    /// d26982d (see report): `record_drop` never checks expiry — it just
    /// does `.count += 1` on whatever entry is already keyed there
    /// (`:215-222`), however stale its `window_start`, so a burst straddling
    /// the boundary is reported entirely under the closed (stale) window,
    /// and a flush strictly inside the real new window is wrongly treated
    /// as past expiry (since `window_start` was never refreshed) and
    /// retires the entry with no further marker.
    #[test]
    fn drops_after_window_expiry_open_a_fresh_window_rather_than_merging_r10() {
        let now = Arc::new(Mutex::new(Instant::now()));
        let now_for_clock = now.clone();
        let limiter = limiter_with_clock(Arc::new(move || *now_for_clock.lock().unwrap()));
        {
            let mut buckets = limiter.tenant_buckets.lock_safe();
            buckets.insert("t".to_string(), TokenBucket::new(0, 0));
        }

        // 3 drops open the window at t0 (never flushed yet).
        for _ in 0..3 {
            assert!(matches!(limiter.admit("t", "r", "x"), GuestLogAdmit::Dropped));
        }
        let t0 = *now.lock().unwrap();

        // Advance the clock past the window's expiry BEFORE any flush has
        // run — so the entry sitting in `pending` is a stale, unopened,
        // already-expired window when the next drops land.
        *now.lock().unwrap() = t0 + Duration::from_secs(MARKER_WINDOW_SECS + 1);
        let t1 = *now.lock().unwrap();

        // 2 more drops for the SAME key, recorded strictly after expiry.
        for _ in 0..2 {
            assert!(matches!(limiter.admit("t", "r", "x"), GuestLogAdmit::Dropped));
        }

        limiter.flush_drops("t");

        // Primary pin: a flush strictly INSIDE the fresh window (5s later,
        // window is 60s) must emit nothing and must not retire the entry —
        // "carried, never discarded" applied to the NEW window. Under the
        // bug, `window_start` is still t0, so `now - window_start` is
        // already >= window and this flush wrongly retires the entry.
        *now.lock().unwrap() += Duration::from_secs(5);
        limiter.flush_drops("t");
        {
            let pending = limiter.pending.lock_safe();
            let entry = pending.get(&("t".to_string(), "r".to_string(), "rate"));
            assert!(
                entry.is_some(),
                "R10: a flush strictly inside the fresh window must emit nothing and must \
                 not retire the entry; the buggy code (stale `window_start` from before the \
                 rollover) wrongly treats this flush as past expiry and retires it, silently \
                 losing the 2 post-expiry drops with no marker ever naming them"
            );
        }

        // Secondary pin, same mechanism from the other side: the fresh
        // window's own `window_start` must have advanced to (at least) the
        // post-expiry drop time, never staying pinned at the stale t0 —
        // "a fresh window starts", literally.
        {
            let pending = limiter.pending.lock_safe();
            let entry = pending
                .get(&("t".to_string(), "r".to_string(), "rate"))
                .expect("R10: the fresh window's entry must still be pending");
            assert!(
                entry.window_start >= t1,
                "R10: a window that has already expired at record time must start a FRESH \
                 window (window_start advances to the post-expiry drop time, {t1:?}) rather \
                 than keep reporting against the stale pre-expiry window_start ({t0:?}); got \
                 {:?}",
                entry.window_start
            );
        }
    }
}
