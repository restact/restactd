//! ADR-0100 D6 — the guest-log limiter: escaping happens at the call site
//! (`wasm_exec.rs`'s `HostState::log`, through [`crate::egress::escape_for_audit`]
//! for the message — the line's own last, free-form field — and, fix round
//! 2 R8, the stricter [`crate::egress::escape_field`] for the route, so a
//! deployed pattern's route field is exactly one token too, not merely
//! newline-safe); this module is the two-bucket rate limiter behind it,
//! plus the drop marker, whose own route field [`emit_marker`] escapes the
//! same way.
//!
//! Rate/window ACCOUNTING stays Stage A shape (see the ADR's "Sequencing"):
//! no OpenTelemetry, no metric counter — every admit/drop/window decision
//! here is still enforced with `Instant`/`Mutex` alone, exactly like
//! [`crate::quota::Quotas`], which this module's shape deliberately
//! mirrors. ADR-0100 B.6 cluster 5 gives the two lines this module prints
//! (the drop marker and the env-parse warning below) a `tracing` event each
//! — this module now depends on `tracing` for THAT, but the limiter's own
//! decision logic remains untouched by it.
//!
//! **Mechanism, in the ADR's own order.** (1) The byte cap is checked on the
//! WHOLE escaped stderr line — `[guest <pattern> log <level>] <message>`,
//! prefix included, not just the message (the docs row says "per-line cap"
//! and this makes it mean that) — measured by the caller
//! (`wasm_exec.rs`, which builds the full line before this module is ever
//! consulted for it). (2) A process-wide ceiling token bucket binds first.
//! (3) Inside it, one per-tenant token bucket, keyed on the tree's billing account
//! (the invoker's label, or the owner's webhook account for a delivery, ADR-0161
//! D20) — never the (possibly `runs_as_owner`-switched) principal; the caller
//! passes whichever key it wants, and `wasm_exec.rs` passes the account's key. There
//! is deliberately no third, per-route bucket (ADR-0100 D6 point 5) —
//! attribution rides on the drop marker instead.
//!
//! **The marker's key is `(tenant, route, reason)`:**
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
//! next flush **of ANY tenant** (fix round 2, R9/I1': `flush_drops` walks
//! every key in the pending map, not only the flushing tenant's own — a
//! tenant that goes quiet still has its remainder surfaced by whichever
//! tenant's request root happens to flush next; a tenant with no further
//! traffic from ANYONE, ever, never gets a closing marker printed at all,
//! which is the same "silent to the operator" residual the ADR already
//! accepts for a killed worker child), and the entry is retired so a later
//! drop opens a fresh window. Symmetrically (fix round 2, R10/I2'): a drop
//! recorded AFTER a window has already expired — even if no flush ever ran
//! inside that window to report it — rolls the stale window's count into a
//! carried remainder right there, at record time, and starts a genuinely
//! fresh window for the new drop, so a burst straddling the boundary is
//! never merged into one misattributed report; the next flush then emits
//! BOTH the rolled-over window's closing marker and the fresh window's own
//! opening marker. A window therefore yields AT MOST TWO markers, both of
//! them accurate TOTALS (fix round 3, Minor B7: "accurate counts" alone
//! overstated it — a SECOND rollover before either marker is ever flushed
//! merges the two closed windows' counts into one closing marker, whose
//! `window=60s` field then implies a single window when it actually spans
//! two; the total drop count is still exactly preserved, never
//! under-reported, only the one-marker-per-window shape isn't) —
//! up to four lines total per `(tenant, route)`
//! (two reasons × two markers each). `flush_drops` also evicts every entry
//! whose window has closed with nothing left to report — post-R9, THIS
//! HAPPENS ON ANY TENANT'S FLUSH, not only the entry's own tenant's (fix
//! round 3, Minor B5: the live set is therefore bounded by (tenants with a
//! drop inside a window not yet closed-and-flushed) × (deployed route
//! patterns) × (2 reasons), not "tenants that have ever dropped" — an
//! entry from a tenant that goes quiet is evicted the next time ANY
//! tenant's request root flushes past its expiry, matching
//! [`crate::quota::Quotas`]'s own never-evicted-by-idleness `usage` map in
//! spirit but not in this detail — never by the count of concrete object
//! ids a caller can invent (fix round, R2/B3). Each flush clones every
//! live key (`pending.keys()`) to iterate it, so the per-invocation
//! allocation is O(live set) — bounded and cheap, but real.
//!
//! The clock is injectable ([`GuestLogLimiter::clock`]) so the carry-forward
//! behaviour is unit-testable without sleeping 60 real seconds.
//!
//! **Residual, documented not fixed (ADR-0100 D6 residual (d)):** a worker
//! child killed on its wall-clock deadline (`RESTACT_ISOLATION=process`)
//! flushes nothing — the parent's `504` is the only signal for that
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
    /// The line may reach stderr (the caller, `wasm_exec.rs`'s `HostState::log`,
    /// still owns the actual `tracing::info!` call and its live `RESTACT_LOG`
    /// filter — this module never emits a guest line itself, and admission
    /// here is no guarantee the filter keeps it).
    Admitted,
    /// The line must not reach stderr at all. The drop has already been
    /// recorded for the next [`GuestLogLimiter::flush_drops`].
    Dropped,
}

/// Pending, not-yet-fully-reported drop accounting for one
/// `(tenant, route, reason)` key.
struct PendingDrop {
    /// Drops accrued since the last marker emission (or since the window
    /// opened, if none has been emitted yet) — always against the
    /// CURRENTLY OPEN window (see `window_start`).
    count: u64,
    /// When the currently open window opened — either the first drop that
    /// created this entry, or (fix round 2, R10/I2') the moment a later
    /// drop rolled a previous, already-expired window over into
    /// `remainder` and started this one fresh. This field's meaning is
    /// always "the currently open window", never a retired one.
    window_start: Instant,
    /// Whether the OPENING marker (the one printed at the end of the
    /// invocation that first dropped) has already been emitted for the
    /// CURRENTLY OPEN window. `false` until the first flush after
    /// creation, or after a rollover starts a fresh window; `true`
    /// afterward, until the entry is retired or rolls over again.
    opened: bool,
    /// Fix round 2, R10/I2': a previous window's count, rolled over by
    /// [`GuestLogLimiter::record_drop`] because a new drop landed after
    /// that window had already expired with no flush having run inside it
    /// to report it. `Some(n)` until the next [`GuestLogLimiter::flush_drops`]
    /// emits its closing marker (unconditionally, before it looks at the
    /// fresh window's own `opened`/`count` state) and clears it back to
    /// `None`. Accumulates rather than overwrites if more than one rollover
    /// happens before the next flush, so a remainder is never discarded.
    remainder: Option<u64>,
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

    /// Admit or drop ONE already-escaped guest-log LINE (the whole
    /// `[guest <pattern> log <level>] <message>` line, not just the message —
    /// the caller, `wasm_exec.rs`, builds it before calling this).
    /// `tenant` is the key the caller chooses (`wasm_exec.rs` passes the tree's
    /// billing account key — see ADR-0100 D6 on why it must never be
    /// `principal`); `route` is the current frame's HOST-MINTED DEPLOYED
    /// ROUTE PATTERN (never the caller's concrete route),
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

    /// Test seam: the keys that hold a per-tenant bucket.
    #[cfg(test)]
    pub(crate) fn bucket_keys(&self) -> Vec<String> {
        self.tenant_buckets.lock_safe().keys().cloned().collect()
    }

    /// Fix round 2, R10/I2': if this key's CURRENTLY OPEN window has
    /// already expired — whether or not it was ever flushed — that window's
    /// count is rolled into `remainder` (accumulated, not overwritten) and
    /// a genuinely fresh window starts (`window_start = now`, `opened =
    /// false`, `count` reset to 0) BEFORE this drop is counted, so a burst
    /// that straddles a window boundary is never silently merged into one
    /// misattributed report. The next [`Self::flush_drops`] then reports
    /// both halves: the rolled-over remainder as a closing marker, and the
    /// fresh window's own count as an opening marker.
    fn record_drop(&self, tenant: &str, route: &str, reason: &'static str) {
        let now = (self.clock)();
        let window = Duration::from_secs(MARKER_WINDOW_SECS);
        let mut pending = self.pending.lock_safe();
        let entry = pending
            .entry((tenant.to_string(), route.to_string(), reason))
            .or_insert_with(|| PendingDrop {
                count: 0,
                window_start: now,
                opened: false,
                remainder: None,
            });
        if now.saturating_duration_since(entry.window_start) >= window {
            if entry.count > 0 {
                entry.remainder = Some(entry.remainder.unwrap_or(0) + entry.count);
            }
            entry.window_start = now;
            entry.opened = false;
            entry.count = 0;
        }
        entry.count += 1;
    }

    /// For every `(tenant, route, reason)` key in the pending map — fix
    /// round 2, R9/I1': every key, never scoped to the flushing request
    /// root's own tenant (fix round 3, Minor B9: the `tenant` parameter
    /// this used to take was dropped entirely rather than kept-but-inert —
    /// it selected nothing once R9 landed, and inert-parameter-that-looks-
    /// load-bearing is the exact shape that produced the I1' bug in the
    /// first place; every call site still knows and logs its own tenant
    /// independently, so nothing is lost) — do, in order: (1) if a
    /// previous window's count was ROLLED OVER (fix round 2, R10/I2',
    /// `record_drop`) into `remainder`, emit its closing marker
    /// unconditionally and clear it, independent of the current window's
    /// own state; (2) emit the OPENING marker for the current window if
    /// none has been emitted yet for it (count-so-far, never discarded);
    /// otherwise, once the current window has expired, emit a CLOSING
    /// marker carrying the carried remainder (if any is nonzero) and
    /// retire the entry so the next drop starts a fresh window. An entry
    /// still inside an already-opened, not-yet-expired window is left
    /// untouched — its count carries forward silently (fix round R3/I1/
    /// I2). A single flush can therefore print up to two lines for one key
    /// (the rolled-over closing marker plus the fresh window's opening
    /// marker). Called once per request root, after its invocation tree
    /// has finished running.
    pub(crate) fn flush_drops(&self) {
        let now = (self.clock)();
        let window = Duration::from_secs(MARKER_WINDOW_SECS);
        let mut pending = self.pending.lock_safe();
        let keys: Vec<(String, String, &'static str)> = pending.keys().cloned().collect();
        for key in keys {
            let mut retire = false;
            if let Some(entry) = pending.get_mut(&key) {
                if let Some(remainder) = entry.remainder.take() {
                    if remainder > 0 {
                        emit_marker(&key.1, remainder, key.2);
                    }
                }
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
/// with [`crate::egress::escape_field`] (fix round, R1: defence in depth —
/// it is host-minted from the resolved verb's deployed pattern, never
/// caller-controlled; fix round 2, R8: `escape_field`, not
/// `escape_for_audit` — a deployed pattern needs no control byte to carry
/// fake `n=`/`reason=` text ahead of this marker's real fields, so the
/// route must be exactly one token, and `route=` is not this line's last
/// field).
fn emit_marker(route: &str, count: u64, reason: &str) {
    tracing::warn!(
        target: crate::telemetry::facade::TARGET_TELEMETRY,
        "telemetry: guest log dropped route={} n={count} reason={reason} window={MARKER_WINDOW_SECS}s",
        crate::egress::escape_field(route),
    );
    // `restact.guest.log.dropped` (D5, §6-5): `reason` only — no route, no
    // identifier (D5's no-identifier rule; `crate::telemetry::facade`'s own
    // `record_guest_log_dropped` folds anything outside {rate, size} away).
    crate::telemetry::facade::record_guest_log_dropped(reason, count);
}

/// Parse a `RESTACT_GUEST_LOG_*` env var as a positive `u64`. `None` (unset)
/// silently takes the default — only a SET-but-unusable value (unparseable,
/// or the explicit invalid value `0`) warns. Fix round 2, R8/R12(4): the raw
/// value is operator-controlled, not caller-controlled, but this line is
/// still built from an external string, so it goes through
/// [`crate::egress::escape_field`] too — an env value containing a newline
/// (or a space, ahead of this fixed-format line's own words) can no longer
/// split or reshape the `warning:` line.
fn parse_u64_warn(key: &str, default: u64) -> u64 {
    let Some(raw) = std::env::var(key).ok() else {
        return default;
    };
    match raw.trim().parse::<u64>() {
        Ok(n) if n > 0 => n,
        _ => {
            let raw = crate::egress::escape_field(&raw);
            tracing::warn!(
                target: crate::telemetry::facade::TARGET_WASM,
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
        limiter.flush_drops();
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
        let entry = pending
            .get(&("t".to_string(), "r".to_string(), "size"))
            .unwrap();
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
            assert!(matches!(
                limiter.admit("t", "r", "x"),
                GuestLogAdmit::Dropped
            ));
        }
        limiter.flush_drops();
        {
            let pending = limiter.pending.lock_safe();
            let entry = pending
                .get(&("t".to_string(), "r".to_string(), "rate"))
                .unwrap();
            assert!(
                entry.opened,
                "the opening marker must have been recorded as emitted"
            );
            assert_eq!(
                entry.count, 0,
                "count resets to 0 right after the opening marker prints"
            );
        }

        // Second invocation, same (short) window: 3 more drops, carried —
        // no marker yet, since the window has not expired.
        for _ in 0..3 {
            assert!(matches!(
                limiter.admit("t", "r", "x"),
                GuestLogAdmit::Dropped
            ));
        }
        limiter.flush_drops();
        {
            let pending = limiter.pending.lock_safe();
            let entry = pending
                .get(&("t".to_string(), "r".to_string(), "rate"))
                .unwrap();
            assert_eq!(
                entry.count, 3,
                "the 3 further drops must be CARRIED, never discarded"
            );
        }

        // Advance the fake clock past the window and flush again: the
        // carried remainder (3) is reported as the closing marker, and the
        // entry is retired.
        *now.lock().unwrap() += Duration::from_secs(MARKER_WINDOW_SECS + 1);
        limiter.flush_drops();
        {
            let pending = limiter.pending.lock_safe();
            assert!(
                pending
                    .get(&("t".to_string(), "r".to_string(), "rate"))
                    .is_none(),
                "a fully-closed window (opened, expired, remainder reported) must be evicted"
            );
        }

        // A brand-new drop after retirement opens a FRESH window
        // immediately (not suppressed by the now-gone prior window).
        assert!(matches!(
            limiter.admit("t", "r", "x"),
            GuestLogAdmit::Dropped
        ));
        limiter.flush_drops();
        {
            let pending = limiter.pending.lock_safe();
            let entry = pending
                .get(&("t".to_string(), "r".to_string(), "rate"))
                .unwrap();
            assert!(
                entry.opened,
                "the fresh window's own opening marker must have printed"
            );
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
        assert!(matches!(
            limiter.admit("t", "r", "toolong"),
            GuestLogAdmit::Dropped
        ));
        // Under the byte cap but the (zero-capacity) bucket refuses -> reason=rate.
        assert!(matches!(
            limiter.admit("t", "r", "hi"),
            GuestLogAdmit::Dropped
        ));
        let pending = limiter.pending.lock_safe();
        assert_eq!(
            pending
                .get(&("t".to_string(), "r".to_string(), "size"))
                .unwrap()
                .count,
            1
        );
        assert_eq!(
            pending
                .get(&("t".to_string(), "r".to_string(), "rate"))
                .unwrap()
                .count,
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
            assert!(matches!(
                limiter.admit("A", "r", "x"),
                GuestLogAdmit::Dropped
            ));
        }
        limiter.flush_drops();
        {
            let pending = limiter.pending.lock_safe();
            let entry = pending
                .get(&("A".to_string(), "r".to_string(), "rate"))
                .unwrap();
            assert!(entry.opened, "A's own flush must have opened the window");
            assert_eq!(
                entry.count, 0,
                "count resets to 0 right after the opening marker"
            );
        }

        // 7 more drops accrue against the SAME open window — the remainder.
        for _ in 0..7 {
            assert!(matches!(
                limiter.admit("A", "r", "x"),
                GuestLogAdmit::Dropped
            ));
        }
        {
            let pending = limiter.pending.lock_safe();
            let entry = pending
                .get(&("A".to_string(), "r".to_string(), "rate"))
                .unwrap();
            assert_eq!(
                entry.count, 7,
                "sanity: the 7 post-opening drops are carried, not lost"
            );
        }

        // A goes quiet: no further request from A, ever. The window expires.
        *now.lock().unwrap() += Duration::from_secs(MARKER_WINDOW_SECS + 1);

        // A completely unrelated tenant, B, makes its own request; its own
        // request root calls flush_drops() — B has no pending drops of
        // its own at all.
        limiter.flush_drops();

        let pending = limiter.pending.lock_safe();
        assert!(
            pending
                .get(&("A".to_string(), "r".to_string(), "rate"))
                .is_none(),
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
            assert!(matches!(
                limiter.admit("t", "r", "x"),
                GuestLogAdmit::Dropped
            ));
        }
        let t0 = *now.lock().unwrap();

        // Advance the clock past the window's expiry BEFORE any flush has
        // run — so the entry sitting in `pending` is a stale, unopened,
        // already-expired window when the next drops land.
        *now.lock().unwrap() = t0 + Duration::from_secs(MARKER_WINDOW_SECS + 1);
        let t1 = *now.lock().unwrap();

        // 2 more drops for the SAME key, recorded strictly after expiry.
        for _ in 0..2 {
            assert!(matches!(
                limiter.admit("t", "r", "x"),
                GuestLogAdmit::Dropped
            ));
        }

        // Important 1 (review-A2A3-r3): before this drops' rollover is ever
        // flushed, pin the rollover itself — the pre-expiry count (3) must
        // have been ACCUMULATED into `remainder`, not discarded, and the
        // fresh window's own count (the 2 post-expiry drops) must be
        // exactly 2. MUT-F (deleting the `entry.remainder = ...` accumulate
        // at `record_drop`, leaving the window reset) left every prior
        // assertion in this test green while silently losing this window's
        // 3 drops — this is the assertion that goes red under that mutant.
        {
            let pending = limiter.pending.lock_safe();
            let entry = pending
                .get(&("t".to_string(), "r".to_string(), "rate"))
                .expect("R10: the rolled-over entry must still be pending before the flush");
            assert_eq!(
                entry.remainder,
                Some(3),
                "R10: the pre-expiry window's 3 drops must be rolled into `remainder`, not \
                 discarded, when a later drop lands after the window has already expired"
            );
            assert_eq!(
                entry.count, 2,
                "sanity: the fresh window's own count is exactly the 2 post-expiry drops"
            );
        }

        limiter.flush_drops();

        // Important 1, second half: the flush must actually EMIT both
        // halves — the rolled-over closing marker and the fresh window's
        // opening marker — not merely leave the map looking plausible. The
        // unit-test pattern here reads map state, not stderr, so this
        // asserts the ONLY state an emission produces: `remainder` is
        // cleared (the closing marker's `n=` came from it and it is taken,
        // never merely inspected) AND the fresh window is reported (marked
        // `opened` with its `count` reset to 0, exactly as
        // `flush_drops`'s opening-marker arm does after calling
        // `emit_marker`). Neither field moves on its own without going
        // through the marker-emitting code paths, so this is equivalent to
        // observing the two `tracing::warn!` marker events fired.
        {
            let pending = limiter.pending.lock_safe();
            let entry = pending
                .get(&("t".to_string(), "r".to_string(), "rate"))
                .expect(
                    "R10: the entry must survive its own flush (still inside the fresh window)",
                );
            assert_eq!(
                entry.remainder, None,
                "R10: the flush must emit the rolled-over closing marker and clear `remainder`"
            );
            assert!(
                entry.opened,
                "R10: the flush must emit the fresh window's opening marker (marking it opened)"
            );
            assert_eq!(
                entry.count, 0,
                "R10: the fresh window's count must be reset to 0 once its opening marker, \
                 carrying that count, has been emitted"
            );
        }

        // Primary pin: a flush strictly INSIDE the fresh window (5s later,
        // window is 60s) must emit nothing and must not retire the entry —
        // "carried, never discarded" applied to the NEW window. Under the
        // bug, `window_start` is still t0, so `now - window_start` is
        // already >= window and this flush wrongly retires the entry.
        *now.lock().unwrap() += Duration::from_secs(5);
        limiter.flush_drops();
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

    /// B-1(a) — pin `from_env`'s defaults directly and
    /// deterministically, independent of the process-level test's own
    /// timing-tolerant bound. `parse_u64_warn` reads `std::env::var` with no
    /// injectable lookup, so this test proves the claim the ONLY way
    /// possible without adding a production seam: it asserts the ambient
    /// process environment carries none of the four knobs (failing loudly,
    /// not silently passing under a different value, if that assumption
    /// ever breaks — this test does not itself set or restore any env var,
    /// matching every other `RESTACT_GUEST_LOG_*` test in this tree, which
    /// isolates env manipulation to a spawned `HostProc` subprocess rather
    /// than this shared test binary's own process), then calls
    /// `GuestLogLimiter::from_env()` and reads its PRIVATE fields directly
    /// (this `mod tests` is a descendant module of `guest_log`, so it may).
    #[test]
    fn from_env_defaults_are_200_20_50_4096() {
        for key in [
            "RESTACT_GUEST_LOG_CEILING_PER_SEC",
            "RESTACT_GUEST_LOG_RATE_PER_SEC",
            "RESTACT_GUEST_LOG_BURST",
            "RESTACT_GUEST_LOG_MAX_BYTES",
        ] {
            assert!(
                std::env::var(key).is_err(),
                "{key} is set in this test process's own environment — this test needs it \
                 unset to prove `from_env`'s DEFAULT, not its env-override behaviour (which \
                 `adr0100_guestlog_accesslog.rs`'s HostProc-subprocess tests already cover)"
            );
        }
        let limiter = GuestLogLimiter::from_env();
        assert_eq!(limiter.max_bytes, 4096, "default RESTACT_GUEST_LOG_MAX_BYTES");
        assert_eq!(limiter.rate_per_sec, 20, "default RESTACT_GUEST_LOG_RATE_PER_SEC");
        assert_eq!(limiter.burst, 50, "default RESTACT_GUEST_LOG_BURST");
        let ceiling = limiter.ceiling.lock_safe();
        assert_eq!(
            ceiling.capacity, 200.0,
            "default RESTACT_GUEST_LOG_CEILING_PER_SEC (bucket capacity)"
        );
        assert_eq!(
            ceiling.rate_per_sec, 200.0,
            "default RESTACT_GUEST_LOG_CEILING_PER_SEC (bucket refill rate)"
        );
    }
}
