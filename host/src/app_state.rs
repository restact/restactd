//! Shared application state and the bounded caches behind it.
//!
//! `AppState` is the axum shared state: the execution backend (behind the
//! `Executor` seam), the optional JWT secret, and the size-bounded idempotency
//! cache + async-operations table. `BoundedMap` is the FIFO-evicting map that
//! keeps those two attacker-influenced tables from growing without bound
//! (SEC-M1). Fields/methods are `pub(crate)` so the sibling HTTP handler modules
//! (`discovery`, `management`, `invoke`, `data_plane`) and the dispatcher can
//! reach them.

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::AtomicU64;
use std::sync::{Arc, Mutex};

use crate::executors::Executor;

/// Caps on the in-memory idempotency cache and operations table. Both hold
/// attacker-influenced entries (distinct Idempotency-Keys / async POSTs), so
/// without a bound they are an unbounded-memory DoS (SEC-M1). FIFO eviction past
/// the cap keeps them best-effort and ephemeral.
pub(crate) const MAX_IDEMPOTENCY_ENTRIES: usize = 1024;
pub(crate) const MAX_OPERATIONS: usize = 1024;

/// A size-bounded map with FIFO eviction: inserting a new key past `cap` evicts
/// the oldest. Keeps the idempotency cache and operations table from growing
/// without limit. Updating an existing key does not change its eviction order.
pub(crate) struct BoundedMap<V> {
    cap: usize,
    map: HashMap<String, V>,
    order: VecDeque<String>,
}

impl<V> BoundedMap<V> {
    pub(crate) fn new(cap: usize) -> Self {
        Self { cap, map: HashMap::new(), order: VecDeque::new() }
    }
    pub(crate) fn get(&self, k: &str) -> Option<&V> {
        self.map.get(k)
    }
    pub(crate) fn get_mut(&mut self, k: &str) -> Option<&mut V> {
        self.map.get_mut(k)
    }
    pub(crate) fn insert(&mut self, k: String, v: V) {
        if !self.map.contains_key(&k) {
            self.order.push_back(k.clone());
            while self.order.len() > self.cap {
                if let Some(old) = self.order.pop_front() {
                    self.map.remove(&old);
                }
            }
        }
        self.map.insert(k, v);
    }
    /// Like `insert`, but when over `cap` evicts the oldest entry for which
    /// `can_evict` is true rather than the oldest outright (MOD-C5: never evict a
    /// still-RUNNING async operation, whose result would then be lost when the
    /// worker later finds its entry gone). If nothing is evictable the map briefly
    /// exceeds `cap` — acceptable because the only non-evictable entries here are
    /// in-flight operations, already bounded by the wasm in-flight limiter.
    pub(crate) fn insert_evicting(&mut self, k: String, v: V, can_evict: impl Fn(&V) -> bool) {
        if !self.map.contains_key(&k) {
            self.order.push_back(k.clone());
            while self.order.len() > self.cap {
                let victim =
                    self.order.iter().position(|kk| self.map.get(kk).map(&can_evict).unwrap_or(true));
                match victim {
                    Some(pos) => {
                        if let Some(old) = self.order.remove(pos) {
                            self.map.remove(&old);
                        }
                    }
                    None => break, // all in-flight — keep over cap rather than drop a running op
                }
            }
        }
        self.map.insert(k, v);
    }
    /// Remove a key (M4: release an idempotency `Pending` claim when the action
    /// failed, so a retry can execute).
    pub(crate) fn remove(&mut self, k: &str) {
        if self.map.remove(k).is_some() {
            self.order.retain(|x| x != k);
        }
    }
}

/// An idempotency-cache entry (M4 single-flight): a key is claimed `Pending` under
/// the lock before the side effect runs, then replaced with `Done` (the cached
/// result) on success — so two concurrent requests with the same key can't both
/// execute, and a repeat replays. A `Pending` claim is released if the action fails.
pub(crate) enum IdemEntry {
    Pending,
    Done(Vec<u8>),
}

pub(crate) struct AppState {
    /// The execution backend, behind the `Executor` seam (G-1).
    pub(crate) exec: Arc<dyn Executor>,
    /// HS256 secret for bearer-JWT validation; None → anonymous-only (ADR-0017).
    pub(crate) jwt_secret: Option<Vec<u8>>,
    /// Names of the trusted forwarded-identity headers a perimeter proxy sets;
    /// consulted ahead of the bearer path. Off unless `subject_header` is set
    /// (ADR-0026 Phase 1).
    pub(crate) trusted_headers: crate::auth::TrustedHeaders,
    /// Generic OIDC / JWKS verifier (ADR-0026 Phase 2): cryptographically
    /// verifies a forwarded RS256/ES256 bearer JWT against the issuer's JWKS.
    /// Consulted between the trusted header and the HS256 path. `None` unless
    /// `RESTACT_OIDC_ISSUER`/`_JWKS_URL`/`_AUDIENCE` are all set.
    pub(crate) oidc: Option<std::sync::Arc<crate::oidc::OidcVerifier>>,
    /// Idempotency-Key cache: "principal\0route\0key" → cached successful result
    /// (F-3). Size-bounded, and scoped to the route so a key reused on a
    /// different route re-executes rather than replaying an unrelated result
    /// (SEC-M1).
    pub(crate) idempotency: Mutex<BoundedMap<IdemEntry>>,
    /// Asynchronous operation resources, by id (F-4, AIP-151).
    pub(crate) operations: Mutex<BoundedMap<Operation>>,
    pub(crate) op_counter: AtomicU64,
    /// The event bus (ADR-0039): the same one the executor's verbs publish to and
    /// the host auto-publishes lifecycle events to; the SSE endpoint tails it.
    pub(crate) event_bus: Arc<crate::events::EventBus>,
    /// Global cap on concurrently-executing wasm invocations (M2). The permit is
    /// held by the blocking task itself, so it is released only when the wasm
    /// actually finishes — even if the awaiting HTTP future was dropped by the
    /// request timeout. This bounds in-flight wasm work INDEPENDENTLY of the HTTP
    /// request, so a burst of slow invocations can't pin the blocking pool. Set by
    /// `RESTACT_MAX_WASM_INFLIGHT`.
    pub(crate) wasm_limiter: Arc<tokio::sync::Semaphore>,
    /// Cap on concurrent SSE subscriptions (M5). A subscription holds a permit for
    /// the stream's lifetime; past the cap a new subscribe is refused (`503`) rather
    /// than letting unbounded long-lived streams accumulate. Set by
    /// `RESTACT_MAX_SSE_STREAMS`.
    pub(crate) sse_limiter: Arc<tokio::sync::Semaphore>,
    /// Server-wide object-binding policy (ADR-0030): whether deploying a verb on a
    /// not-yet-existing object is a no-op (`Implicit`), creates the object
    /// (`AutoCreate`), or is refused (`Strict`). Set by `RESTACT_OBJECT_BINDING`;
    /// advertised in discovery. Drives the deploy-time gate (`management`) and the
    /// object-DELETE cascade (`data_plane`).
    pub(crate) object_binding: crate::policy::ObjectBinding,
    /// Whether a bare-object CRUD request dispatches to a defined accessor verb
    /// (`:get`/`:update`/`:create`/`:delete`; ADR-0031). On by default (the
    /// "verbs are the CRUD path" model); a deployment can disable it with
    /// `RESTACT_ACCESSOR_DISPATCH=off` to always serve stored data. When on but no
    /// accessor resolves, CRUD still serves stored data unchanged — dispatch only
    /// activates once an accessor is deployed.
    pub(crate) accessor_dispatch: bool,
    /// Whether a successful bare-object data-plane mutation fires the object's
    /// reserved lifecycle-hook verb (`onCreate`/`onChange`/`onDelete`; ADR-0035).
    /// On by default — inert until a hook verb is deployed; a deployment may
    /// disable server-initiated invocation entirely with `RESTACT_LIFECYCLE_HOOKS=off`
    /// (a denial-of-wallet / amplification surface). Advertised in discovery.
    pub(crate) lifecycle_hooks: bool,
}

impl AppState {
    /// Is some authentication mechanism configured (HS256 secret or OIDC)? When it
    /// is, the deployment is multi-tenant and an unauthenticated (anonymous) caller
    /// must not be able to MUTATE — otherwise it would match the `owner` matcher of
    /// anonymously-owned/bootstrapped resources and seize them (M3). With no auth
    /// configured the deployment is intentionally open and anonymous may write.
    pub(crate) fn auth_configured(&self) -> bool {
        self.jwt_secret.is_some() || self.oidc.is_some()
    }
}

/// An asynchronous operation resource (AIP-151).
#[derive(Default)]
pub(crate) struct Operation {
    pub(crate) done: bool,
    pub(crate) result: Option<Vec<u8>>,
    pub(crate) error: Option<serde_json::Value>,
    pub(crate) cancelled: bool,
    /// The principal that started the operation (its `label()`). Poll/cancel are
    /// owner-scoped: only this caller may observe or cancel it, so sequential
    /// `op-N` ids are not a cross-tenant handle (ADR-0031 hardening).
    pub(crate) owner: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bounded_map_evicts_oldest_at_cap() {
        // SEC-M1/PERF-H1: the cache is bounded; past `cap` the oldest entry is
        // evicted so an attacker can't grow it without limit.
        let mut m: BoundedMap<i32> = BoundedMap::new(2);
        m.insert("a".into(), 1);
        m.insert("b".into(), 2);
        m.insert("c".into(), 3); // evicts "a" (first inserted)
        assert!(m.get("a").is_none());
        assert_eq!(m.get("b"), Some(&2));
        assert_eq!(m.get("c"), Some(&3));
    }

    #[test]
    fn bounded_map_updates_in_place_without_growing() {
        let mut m: BoundedMap<i32> = BoundedMap::new(2);
        m.insert("a".into(), 1);
        m.insert("b".into(), 2);
        m.insert("a".into(), 10); // update existing key: no new slot consumed
        assert_eq!(m.get("a"), Some(&10));
        assert_eq!(m.get("b"), Some(&2));
        // get_mut mutates in place (the operations table path)
        *m.get_mut("b").unwrap() = 20;
        assert_eq!(m.get("b"), Some(&20));
    }

    #[test]
    fn insert_evicting_never_drops_a_non_evictable_entry() {
        // MOD-C5: at cap, evict the oldest EVICTABLE entry (here `true` = a settled
        // op), never a still-running one — even when the running one is older.
        let mut m: BoundedMap<bool> = BoundedMap::new(2);
        m.insert_evicting("running".into(), false, |&done| done); // oldest, NOT evictable
        m.insert_evicting("done1".into(), true, |&done| done);
        m.insert_evicting("done2".into(), true, |&done| done); // over cap → evict done1, not running
        assert_eq!(m.get("running"), Some(&false), "a running entry is never evicted");
        assert!(m.get("done1").is_none(), "the oldest settled entry was evicted");
        assert_eq!(m.get("done2"), Some(&true));
    }

    #[test]
    fn bounded_map_eviction_is_by_first_insertion_order() {
        let mut m: BoundedMap<i32> = BoundedMap::new(2);
        m.insert("a".into(), 1);
        m.insert("b".into(), 2);
        m.insert("a".into(), 10); // update does not refresh insertion order
        m.insert("c".into(), 3); // evicts "a" (oldest by first insertion)
        assert!(m.get("a").is_none());
        assert_eq!(m.get("c"), Some(&3));
    }
}
