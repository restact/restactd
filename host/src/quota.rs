//! Per-tenant quotas (Milestone C-3, draft §Security: denial-of-wallet).
//!
//! A fail-closed circuit breaker keyed by principal: cumulative compute
//! (Wasmtime fuel) and invocation count, each with an optional cap. Checked
//! BEFORE dispatch and debited after each request root. Caps come from
//! `RESTACT_QUOTA_FUEL` / `RESTACT_QUOTA_CALLS`; unset → unlimited (no
//! enforcement), preserving the open spike behavior. Accounting is in-memory
//! and cumulative for the process, OR — with `RESTACT_QUOTA_WINDOW_SECS` set —
//! windowed (ADR-0057): a tenant's fuel/calls tally expires that many seconds
//! after its window opened, so the breaker becomes a per-window budget instead
//! of a lifetime one. Expiry is lazy (an expired tally reads as zero; the next
//! debit restarts the window) — no timer or sweep. Storage is NOT windowed:
//! stored bytes are a level, not a rate, and don't expire with time.
//!
//! **Soft cap, bounded overshoot (MOD-C1).** The cap is a cumulative-usage circuit
//! breaker, not a hard rate limit: admission is check-then-debit (the check reads the
//! current total; the debit lands after the request's compute is known), so several
//! requests in flight for the same tenant can each pass the check before any debits.
//! The overshoot is therefore bounded by the tenant's concurrent in-flight requests
//! (≤ `RESTACT_MAX_INFLIGHT`); once the debits land the breaker fail-closes and stays
//! closed. This is acceptable for a *lifetime cumulative* quota — a tenant cannot run
//! away, only briefly exceed the line — and avoids a hot-path reservation on every
//! invocation. A deployment needing an EXACT cap sets a stricter limit, or pairs the
//! quota with the global in-flight cap to bound the window.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::sync::LockExt;

/// Pluggable cross-node quota ledger (ADR-0050). The default is in-process (the
/// `Mutex<HashMap>` below); the PostgreSQL backend implements this so a tenant's
/// cumulative usage aggregates across NODES — otherwise N nodes each track their own
/// tally and the effective cap is N× the configured one. The caps themselves stay
/// env-configured per node either way. Best-effort on a backend error (logged +
/// treated as no usage / no-op): a transient DB blip degrades the circuit breaker to
/// open rather than failing every request.
pub trait QuotaStore: Send + Sync {
    /// Current cumulative `(fuel, calls)` for `tenant` (`(0, 0)` if none / on error).
    fn usage(&self, tenant: &str) -> (u64, u64);
    /// Record one invocation's `fuel` + a call against `tenant`.
    fn debit(&self, tenant: &str, fuel: u64);
    /// Forget all accrued usage (the operator clean-reset).
    fn reset(&self);
}

#[derive(Default, Clone, Copy)]
struct Usage {
    fuel: u64,
    calls: u64,
    /// Start of the current accounting window (ADR-0057). `None` until fuel/calls are
    /// first debited; restamped when a debit lands after the window elapsed. Only
    /// meaningful when a window is configured.
    window_start: Option<Instant>,
    /// Cumulative stored binary-blob bytes (ADR-0053). Tracked in-process per node — so
    /// on a PostgreSQL cluster the storage cap is per-node (N× the configured value),
    /// like the documented best-effort fuel/calls degradation; cross-node-exact storage
    /// accounting (a `QuotaStore` column) is a follow-up. Storage is a cost dimension
    /// distinct from compute, so it is NOT folded into `fuel`.
    storage: u64,
}

pub struct Quotas {
    max_fuel: Option<u64>,
    max_calls: Option<u64>,
    /// Per-tenant cumulative blob-byte cap (`RESTACT_QUOTA_STORAGE_BYTES`), ADR-0053.
    max_storage: Option<u64>,
    /// Accounting window for fuel/calls (`RESTACT_QUOTA_WINDOW_SECS`), ADR-0057.
    /// `None` (unset/`0`) → lifetime cumulative, the original behavior. Applies only
    /// to the in-process tally; a cross-node `backend` judges expiry itself (by the
    /// DB clock, so all nodes agree on the rollover).
    window: Option<Duration>,
    /// In-process tally (the default backend for fuel/calls; ALWAYS the backend for
    /// `storage`). Unused for fuel/calls when `backend` is `Some`.
    usage: Mutex<HashMap<String, Usage>>,
    /// Cross-node ledger (ADR-0050): `Some` on the PostgreSQL backend, else `None`.
    backend: Option<Arc<dyn QuotaStore>>,
}

impl Quotas {
    /// Build from the environment (`RESTACT_QUOTA_FUEL`, `RESTACT_QUOTA_CALLS`,
    /// `RESTACT_QUOTA_STORAGE_BYTES`), in-process tally.
    pub fn from_env() -> Self {
        let parse = |k: &str| std::env::var(k).ok().and_then(|v| v.parse::<u64>().ok());
        Self {
            max_fuel: parse("RESTACT_QUOTA_FUEL"),
            max_calls: parse("RESTACT_QUOTA_CALLS"),
            max_storage: parse("RESTACT_QUOTA_STORAGE_BYTES"),
            window: parse("RESTACT_QUOTA_WINDOW_SECS").filter(|s| *s > 0).map(Duration::from_secs),
            usage: Mutex::new(HashMap::new()),
            backend: None,
        }
    }

    /// Has `u`'s accounting window elapsed? Always `false` without a configured window.
    fn expired(&self, u: &Usage) -> bool {
        matches!((self.window, u.window_start), (Some(w), Some(s)) if s.elapsed() >= w)
    }

    /// Env-configured caps, but a cross-node ledger (ADR-0050) — the PostgreSQL
    /// backend, so the cumulative tally aggregates across nodes. Only the `postgres`
    /// feature constructs a `QuotaStore` to pass here.
    #[cfg(feature = "postgres")]
    pub fn with_backend(backend: Arc<dyn QuotaStore>) -> Self {
        Self { backend: Some(backend), ..Self::from_env() }
    }

    fn enabled(&self) -> bool {
        self.max_fuel.is_some() || self.max_calls.is_some()
    }

    /// True if `principal` is at or over either cap (fail-closed).
    pub fn is_exceeded(&self, principal: &str) -> bool {
        if !self.enabled() {
            return false;
        }
        let (fuel, calls) = match &self.backend {
            Some(b) => b.usage(principal),
            None => {
                let cur = self.usage.lock_safe().get(principal).copied().unwrap_or_default();
                // An expired window reads as zero without mutating (a tripped tenant
                // recovers on the read path — no debit ever reaches them otherwise);
                // the next debit does the actual reset + restamp.
                if self.expired(&cur) {
                    (0, 0)
                } else {
                    (cur.fuel, cur.calls)
                }
            }
        };
        self.max_fuel.is_some_and(|m| fuel >= m) || self.max_calls.is_some_and(|m| calls >= m)
    }

    /// Record one invocation's compute against `principal`.
    pub fn debit(&self, principal: &str, fuel: u64) {
        if !self.enabled() {
            return;
        }
        if let Some(b) = &self.backend {
            b.debit(principal, fuel);
            return;
        }
        let mut u = self.usage.lock_safe();
        let e = u.entry(principal.to_string()).or_default();
        if self.expired(e) {
            // Lazy window rollover (ADR-0057): the tally restarts, storage stays.
            e.fuel = 0;
            e.calls = 0;
            e.window_start = None;
        }
        if e.window_start.is_none() {
            e.window_start = Some(Instant::now());
        }
        e.fuel = e.fuel.saturating_add(fuel);
        e.calls = e.calls.saturating_add(1);
    }

    /// Would storing `additional` blob bytes push `principal` over the storage cap
    /// (`RESTACT_QUOTA_STORAGE_BYTES`)? Checked BEFORE a blob `PUT` writes, so the write
    /// is refused rather than rolled back. `false` when no storage cap is set. The
    /// tally is in-process (per node) regardless of the fuel/calls backend.
    pub fn is_storage_exceeded(&self, principal: &str, additional: u64) -> bool {
        let Some(max) = self.max_storage else {
            return false;
        };
        let cur = self.usage.lock_safe().get(principal).map(|u| u.storage).unwrap_or(0);
        cur.saturating_add(additional) > max
    }

    /// Record `bytes` of stored blob against `principal` (ADR-0053). No-op when no
    /// storage cap is configured (don't tally what isn't capped).
    pub fn debit_storage(&self, principal: &str, bytes: u64) {
        if self.max_storage.is_none() {
            return;
        }
        let mut u = self.usage.lock_safe();
        let e = u.entry(principal.to_string()).or_default();
        e.storage = e.storage.saturating_add(bytes);
    }

    /// Forget all accrued usage (the operator clean-reset, ADR-0047). The
    /// configured caps stay — only the tallies reset, exactly as on a restart.
    pub fn reset(&self) {
        if let Some(b) = &self.backend {
            b.reset();
        }
        // Always clear the in-process tally too — it holds the per-node `storage`
        // counter even when a cross-node backend owns fuel/calls.
        self.usage.lock_safe().clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn quotas(max_fuel: Option<u64>, max_calls: Option<u64>) -> Quotas {
        Quotas {
            max_fuel,
            max_calls,
            max_storage: None,
            window: None,
            usage: Mutex::new(HashMap::new()),
            backend: None,
        }
    }

    fn quotas_storage(max_storage: Option<u64>) -> Quotas {
        Quotas {
            max_fuel: None,
            max_calls: None,
            max_storage,
            window: None,
            usage: Mutex::new(HashMap::new()),
            backend: None,
        }
    }

    #[test]
    fn storage_quota_blocks_before_writing_over_the_cap() {
        let q = quotas_storage(Some(100));
        // Under the cap: 60 bytes is fine, then debit it.
        assert!(!q.is_storage_exceeded("alice", 60));
        q.debit_storage("alice", 60);
        // 60 already stored: another 60 (→120) would exceed; 40 (→100) exactly fits.
        assert!(q.is_storage_exceeded("alice", 60));
        assert!(!q.is_storage_exceeded("alice", 40));
        // A different tenant is independent.
        assert!(!q.is_storage_exceeded("bob", 100));
        // Storage is independent of fuel/calls (no fuel cap → never fuel-exceeded).
        assert!(!q.is_exceeded("alice"));
        // Reset clears the storage tally.
        q.reset();
        assert!(!q.is_storage_exceeded("alice", 100));
    }

    #[test]
    fn no_storage_cap_never_enforces_or_tallies() {
        let q = quotas_storage(None);
        assert!(!q.is_storage_exceeded("alice", u64::MAX));
        q.debit_storage("alice", 1_000_000); // no-op (nothing capped)
        assert!(!q.is_storage_exceeded("alice", u64::MAX));
    }

    #[test]
    fn disabled_quotas_never_enforce() {
        let q = quotas(None, None);
        assert!(!q.enabled());
        assert!(!q.is_exceeded("alice"));
        // Debiting a disabled quota is a no-op (no entry is created).
        q.debit("alice", 1_000_000);
        assert!(!q.is_exceeded("alice"));
        assert!(q.usage.lock_safe().is_empty());
    }

    #[test]
    fn fuel_cap_trips_at_or_over_limit() {
        let q = quotas(Some(100), None);
        assert!(q.enabled());
        assert!(!q.is_exceeded("alice"));
        q.debit("alice", 60);
        assert!(!q.is_exceeded("alice")); // 60 < 100
        q.debit("alice", 40);
        assert!(q.is_exceeded("alice")); // 100 >= 100 → fail-closed
                                         // A different principal has independent accounting.
        assert!(!q.is_exceeded("bob"));
    }

    #[test]
    fn call_cap_trips_independently_and_saturates() {
        let q = quotas(None, Some(2));
        q.debit("p", 0);
        assert!(!q.is_exceeded("p")); // 1 call
        q.debit("p", u64::MAX);
        q.debit("p", u64::MAX); // saturating_add must not panic/overflow
        assert!(q.is_exceeded("p")); // >= 2 calls
    }

    #[test]
    fn windowed_quota_recovers_after_the_window() {
        let q = Quotas { window: Some(Duration::from_millis(50)), ..quotas(Some(100), None) };
        q.debit("alice", 100);
        assert!(q.is_exceeded("alice"), "tripped within the window");
        std::thread::sleep(Duration::from_millis(60));
        assert!(!q.is_exceeded("alice"), "expired window reads as zero (no debit needed)");
        q.debit("alice", 30);
        assert!(!q.is_exceeded("alice"), "debit after rollover restarts the tally");
        q.debit("alice", 70);
        assert!(q.is_exceeded("alice"), "the cap still enforces within the new window");
    }

    #[test]
    fn from_env_unset_is_disabled() {
        // With neither RESTACT_QUOTA_* set (the default in the test process), the
        // circuit breaker is open. We do not mutate the env here to avoid racing
        // other tests that construct executors.
        let q = Quotas::from_env();
        assert!(!q.is_exceeded("anyone"));
    }

    #[test]
    fn reset_forgets_tallies_but_keeps_caps() {
        // ADR-0047: the clean-reset clears accrued usage exactly like a restart;
        // the configured caps keep enforcing for new work.
        let q = quotas(Some(100), None);
        q.debit("alice", 100);
        assert!(q.is_exceeded("alice"));
        q.reset();
        assert!(!q.is_exceeded("alice"), "tally forgotten");
        q.debit("alice", 100);
        assert!(q.is_exceeded("alice"), "caps still enforce after reset");
    }
}
