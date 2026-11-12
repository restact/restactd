//! The webhook key cache (ADR-0161 D17): the one place a webhook verify key is resolved from the
//! secrets mount. A key serves for 30 s; a failed or empty resolve is remembered for 5 s; a mismatch
//! may force one refresh per reference per 5 s. Resolves run on the blocking pool, detached from the
//! caller's future, under a four-permit bound and at most one in flight per owner, so a flood of
//! unauthenticated deliveries cannot drive unbounded backend calls.
#![allow(dead_code)] // the webhook verifier is the consumer; the boot wiring and cells exercise it.

use crate::quota::{InstantClock, QuotaClock};
use crate::secrets::{InvalidatingBackend, SecretValue, SecretsBackend};
use crate::sync::LockExt;
use std::collections::{HashMap, HashSet};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::{watch, OwnedSemaphorePermit, Semaphore};

/// How long a resolved key serves before the next lookup resolves again.
const KEY_TTL: Duration = Duration::from_secs(30);
/// How long a failed or empty resolve is remembered, and the least age of a key a mismatch may refresh.
const NEGATIVE_TTL: Duration = Duration::from_secs(5);
/// Backend resolves allowed at once across every owner.
const RESOLVE_PERMITS: usize = 4;

/// An opaque owner identity (ADR-0161 D21); the cache only compares it.
pub(crate) type OwnerTag = [u8; 16];

/// A key and the instant it was resolved. `SecretValue`'s `Debug` prints no bytes.
#[derive(Clone, Debug)]
pub(crate) struct ResolvedKey {
    pub(crate) key: Arc<SecretValue>,
    pub(crate) resolved_at: Instant,
}

/// Why a lookup gave no key; the verifier answers `503` with the audit reason.
#[derive(Debug, PartialEq)]
pub(crate) enum KeyRefusal {
    RateLimited,
    SecretUnavailable,
}

impl KeyRefusal {
    pub(crate) fn audit_reason(&self) -> &'static str {
        match self {
            KeyRefusal::RateLimited => "rate-limited",
            KeyRefusal::SecretUnavailable => "secret-unavailable",
        }
    }
}

/// The answer to a refresh after a signature mismatch.
#[derive(Debug)]
pub(crate) enum RefreshOutcome {
    Refreshed(ResolvedKey),
    Mismatch,
    RateLimited,
}

impl RefreshOutcome {
    pub(crate) fn audit_reason(&self) -> Option<&'static str> {
        match self {
            RefreshOutcome::Refreshed(_) => None,
            RefreshOutcome::Mismatch => Some("mismatch"),
            RefreshOutcome::RateLimited => Some("rate-limited"),
        }
    }
}

enum Entry {
    Key(ResolvedKey),
    Negative { at: Instant },
}

/// `None` while the resolve runs; `Some(None)` when it failed or came back empty.
type FlightRx = watch::Receiver<Option<Option<ResolvedKey>>>;

struct Flight {
    rx: FlightRx,
    /// A write to the reference landed while the resolve ran: the result is served to its waiters
    /// but not cached.
    poisoned: bool,
}

#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Lookup,
    Refresh,
}

#[derive(Default)]
struct State {
    entries: HashMap<String, Entry>,
    flights: HashMap<String, Flight>,
    owners: HashSet<OwnerTag>,
    /// When a refresh's resolve last failed, per reference. The attempt spends the 5 s window, so a
    /// down backend plus forged deliveries still costs one backend call per reference per window.
    refresh_failed: HashMap<String, Instant>,
}

struct Inner {
    backend: Arc<dyn SecretsBackend>,
    clock: Arc<dyn QuotaClock>,
    permits: Arc<Semaphore>,
    st: std::sync::Mutex<State>,
}

pub(crate) struct KeyCache {
    inner: Arc<Inner>,
}

impl std::fmt::Debug for KeyCache {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("KeyCache").field("entries", &self.entry_count()).finish()
    }
}

fn age(now: Instant, then: Instant) -> Duration {
    now.saturating_duration_since(then)
}

impl Inner {
    /// Records a finished resolve and wakes its waiters. Runs on the blocking thread before the permit
    /// is released, so the permit count and the owner slot free together.
    fn finish(&self, reference: &str, owner: OwnerTag, kind: Kind, key: Option<Arc<SecretValue>>, tx: &watch::Sender<Option<Option<ResolvedKey>>>) {
        let resolved = {
            let mut st = self.st.lock_safe();
            let now = self.clock.now();
            let poisoned = st.flights.remove(reference).is_some_and(|f| f.poisoned);
            st.owners.remove(&owner);
            let resolved = key.map(|key| ResolvedKey { key, resolved_at: now });
            if !poisoned {
                match (&resolved, kind) {
                    (Some(r), _) => {
                        st.refresh_failed.remove(reference);
                        st.entries.insert(reference.to_string(), Entry::Key(r.clone()));
                    }
                    (None, Kind::Lookup) => {
                        st.entries.insert(reference.to_string(), Entry::Negative { at: now });
                    }
                    (None, Kind::Refresh) => {
                        st.refresh_failed.insert(reference.to_string(), now);
                    }
                }
            }
            resolved
        };
        let _ = tx.send(Some(resolved));
    }
}

/// Registers a flight for `reference` and starts its resolve, detached from any caller.
fn start_flight(inner: &Arc<Inner>, st: &mut State, owner: OwnerTag, reference: &str, kind: Kind, permit: Option<OwnedSemaphorePermit>) -> FlightRx {
    let (tx, rx) = watch::channel(None);
    st.flights.insert(reference.to_string(), Flight { rx: rx.clone(), poisoned: false });
    st.owners.insert(owner);
    let inner = inner.clone();
    let reference = reference.to_string();
    tokio::spawn(async move {
        let permit = match permit {
            Some(p) => p,
            None => match inner.permits.clone().acquire_owned().await {
                Ok(p) => p,
                Err(_) => {
                    inner.finish(&reference, owner, kind, None, &tx);
                    return;
                }
            },
        };
        let worker = inner.clone();
        let (r, t) = (reference.clone(), tx.clone());
        let joined = tokio::task::spawn_blocking(move || {
            let resolved = catch_unwind(AssertUnwindSafe(|| worker.backend.resolve(&r)));
            let key = match resolved {
                Ok(Ok(Some(v))) if !v.is_empty() => Some(Arc::new(SecretValue::new(v))),
                _ => None,
            };
            worker.finish(&r, owner, kind, key, &t);
            drop(permit);
        })
        .await;
        if joined.is_err() {
            inner.finish(&reference, owner, kind, None, &tx);
        }
    });
    rx
}

async fn wait(mut rx: FlightRx) -> Option<ResolvedKey> {
    match rx.wait_for(|v| v.is_some()).await {
        Ok(v) => v.clone().flatten(),
        Err(_) => None,
    }
}

impl KeyCache {
    pub(crate) fn new(backend: Arc<dyn SecretsBackend>, clock: Arc<dyn QuotaClock>) -> Arc<KeyCache> {
        Arc::new(KeyCache { inner: Arc::new(Inner { backend, clock, permits: Arc::new(Semaphore::new(RESOLVE_PERMITS)), st: Default::default() }) })
    }

    /// The key for `reference`, from the cache or one single-flight resolve. A miss from an owner that
    /// already has a different resolve in flight is refused at once; a miss otherwise waits for a permit.
    pub(crate) async fn lookup(&self, owner: OwnerTag, reference: &str) -> Result<ResolvedKey, KeyRefusal> {
        let rx = {
            let mut st = self.inner.st.lock_safe();
            let now = self.inner.clock.now();
            match st.entries.get(reference) {
                Some(Entry::Key(k)) if age(now, k.resolved_at) < KEY_TTL => return Ok(k.clone()),
                Some(Entry::Negative { at }) if age(now, *at) < NEGATIVE_TTL => return Err(KeyRefusal::SecretUnavailable),
                _ => {}
            }
            if let Some(f) = st.flights.get(reference) {
                f.rx.clone()
            } else if st.owners.contains(&owner) {
                return Err(KeyRefusal::RateLimited);
            } else {
                start_flight(&self.inner, &mut st, owner, reference, Kind::Lookup, None)
            }
        };
        wait(rx).await.ok_or(KeyRefusal::SecretUnavailable)
    }

    /// One forced re-resolve after a signature mismatch on the key resolved at `stale_resolved_at`.
    /// A key under 5 s old is final (no call); a refresh takes a permit without waiting.
    pub(crate) async fn refresh(&self, owner: OwnerTag, reference: &str, stale_resolved_at: Instant) -> RefreshOutcome {
        let rx = {
            let mut st = self.inner.st.lock_safe();
            let now = self.inner.clock.now();
            if let Some(Entry::Key(k)) = st.entries.get(reference) {
                if k.resolved_at > stale_resolved_at && age(now, k.resolved_at) < KEY_TTL {
                    return RefreshOutcome::Refreshed(k.clone());
                }
            }
            if age(now, stale_resolved_at) <= NEGATIVE_TTL {
                return RefreshOutcome::Mismatch;
            }
            if st.refresh_failed.get(reference).is_some_and(|at| age(now, *at) <= NEGATIVE_TTL) {
                return RefreshOutcome::Mismatch;
            }
            if let Some(f) = st.flights.get(reference) {
                f.rx.clone()
            } else if st.owners.contains(&owner) {
                return RefreshOutcome::RateLimited;
            } else {
                let Ok(permit) = self.inner.permits.clone().try_acquire_owned() else {
                    return RefreshOutcome::RateLimited;
                };
                start_flight(&self.inner, &mut st, owner, reference, Kind::Refresh, Some(permit))
            }
        };
        match wait(rx).await {
            Some(k) => RefreshOutcome::Refreshed(k),
            None => RefreshOutcome::Mismatch,
        }
    }

    /// Drops every entry past its lifetime.
    pub(crate) fn sweep(&self, now: Instant) {
        let mut st = self.inner.st.lock_safe();
        st.entries.retain(|_, e| match e {
            Entry::Key(k) => age(now, k.resolved_at) < KEY_TTL,
            Entry::Negative { at } => age(now, *at) < NEGATIVE_TTL,
        });
        st.refresh_failed.retain(|_, at| age(now, *at) <= NEGATIVE_TTL);
    }

    /// Forgets `reference` (a key or a remembered failure) after a write to the mount.
    pub(crate) fn invalidate(&self, reference: &str) {
        let mut st = self.inner.st.lock_safe();
        st.entries.remove(reference);
        st.refresh_failed.remove(reference);
        if let Some(f) = st.flights.get_mut(reference) {
            f.poisoned = true;
        }
    }

    pub(crate) fn free_permits(&self) -> usize {
        self.inner.permits.available_permits()
    }

    pub(crate) fn entry_count(&self) -> usize {
        self.inner.st.lock_safe().entries.len()
    }
}

/// Builds the cache over `backend` and returns the backend every writer and reader must use: its
/// puts and deletes invalidate the cache, so a rotated or deleted key stops serving at once on this node.
pub(crate) fn wrap_for_boot(backend: Arc<dyn SecretsBackend>) -> (Arc<dyn SecretsBackend>, Arc<KeyCache>) {
    let cache = KeyCache::new(backend.clone(), Arc::new(InstantClock));
    (Arc::new(InvalidatingBackend::new(backend, cache.clone())), cache)
}
