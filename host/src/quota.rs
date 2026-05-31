//! Per-tenant quotas (Milestone C-3, draft §Security: denial-of-wallet).
//!
//! A fail-closed circuit breaker keyed by principal: cumulative compute
//! (Wasmtime fuel) and invocation count, each with an optional cap. Checked
//! BEFORE dispatch and debited after each request root. Caps come from
//! `RESTACT_QUOTA_FUEL` / `RESTACT_QUOTA_CALLS`; unset → unlimited (no
//! enforcement), preserving the open spike behavior. Accounting is in-memory
//! and cumulative for the process; a windowed/persistent variant is a later
//! refinement.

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
}
