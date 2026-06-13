//! Per-tenant quotas (Milestone C-3, draft §Security: denial-of-wallet).
//!
//! A fail-closed circuit breaker keyed by principal: cumulative compute
//! (Wasmtime fuel) and invocation count, each with an optional cap. Checked
//! BEFORE dispatch and debited after each request root. Caps come from
//! `RESTACT_QUOTA_FUEL` / `RESTACT_QUOTA_CALLS`; unset → unlimited (no
//! enforcement), preserving the open spike behavior. Accounting is in-memory
//! and cumulative for the process; a windowed/persistent variant is a later
//! refinement.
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
use std::sync::Mutex;

use crate::sync::LockExt;

#[derive(Default, Clone, Copy)]
struct Usage {
    fuel: u64,
    calls: u64,
}

pub struct Quotas {
    max_fuel: Option<u64>,
    max_calls: Option<u64>,
    usage: Mutex<HashMap<String, Usage>>,
}

impl Quotas {
    /// Build from the environment (`RESTACT_QUOTA_FUEL`, `RESTACT_QUOTA_CALLS`).
    pub fn from_env() -> Self {
        let parse = |k: &str| std::env::var(k).ok().and_then(|v| v.parse::<u64>().ok());
        Self {
            max_fuel: parse("RESTACT_QUOTA_FUEL"),
            max_calls: parse("RESTACT_QUOTA_CALLS"),
            usage: Mutex::new(HashMap::new()),
        }
    }

    fn enabled(&self) -> bool {
        self.max_fuel.is_some() || self.max_calls.is_some()
    }

    /// True if `principal` is at or over either cap (fail-closed).
    pub fn is_exceeded(&self, principal: &str) -> bool {
        if !self.enabled() {
            return false;
        }
        let u = self.usage.lock_safe();
        let cur = u.get(principal).copied().unwrap_or_default();
        self.max_fuel.is_some_and(|m| cur.fuel >= m)
            || self.max_calls.is_some_and(|m| cur.calls >= m)
    }

    /// Record one invocation's compute against `principal`.
    pub fn debit(&self, principal: &str, fuel: u64) {
        if !self.enabled() {
            return;
        }
        let mut u = self.usage.lock_safe();
        let e = u.entry(principal.to_string()).or_default();
        e.fuel = e.fuel.saturating_add(fuel);
        e.calls = e.calls.saturating_add(1);
    }

    /// Forget all accrued usage (the operator clean-reset, ADR-0047). The
    /// configured caps stay — only the tallies reset, exactly as on a restart.
    pub fn reset(&self) {
        self.usage.lock_safe().clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn quotas(max_fuel: Option<u64>, max_calls: Option<u64>) -> Quotas {
        Quotas { max_fuel, max_calls, usage: Mutex::new(HashMap::new()) }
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
