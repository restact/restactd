//! The webhook key cache (ADR-0161 D17): the one place a webhook verify key is resolved from the
//! secrets backend. A key serves for 30 s; a failed or empty resolve is remembered for 5 s. Resolves run on the blocking pool, detached from the
//! caller's future, under a four-permit bound and at most one in flight per owner, so a flood of
//! unauthenticated deliveries cannot drive unbounded backend calls.

use super::verify::AuditReason;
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
/// How long a failed or empty resolve is remembered.
const NEGATIVE_TTL: Duration = Duration::from_secs(5);
/// Backend resolves allowed at once across every owner.
const RESOLVE_PERMITS: usize = 4;

/// An opaque owner identity (ADR-0161 D21); the cache only compares it.
pub(crate) type OwnerTag = [u8; 16];

/// Which value: the secret and the `version` its record named at this use. No version is given twice, so a kept value serves
/// neither a rotated secret nor the next secret of the same name, whichever node wrote it.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct KeyId {
    pub(crate) reference: String,
    pub(crate) version: String,
}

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
    pub(crate) fn audit_reason(&self) -> AuditReason {
        match self {
            KeyRefusal::RateLimited => AuditReason::RateLimited,
            KeyRefusal::SecretUnavailable => AuditReason::SecretUnavailable,
        }
    }
}

enum Entry {
    Key(ResolvedKey),
    Negative { at: Instant },
}

/// How a flight ended, as its waiters see it.
#[derive(Clone)]
enum Verdict {
    Key(ResolvedKey),
    /// The resolve failed or came back empty.
    Failed,
    /// A write to the reference landed while it ran: the value predates the write, so every waiter
    /// goes round again.
    Retry,
}

/// `None` while the resolve runs.
type FlightRx = watch::Receiver<Option<Verdict>>;

struct Flight {
    rx: FlightRx,
    /// A write to the reference landed while the resolve ran: nothing it read is cached or served.
    poisoned: bool,
}

#[derive(Default)]
struct State {
    entries: HashMap<KeyId, Entry>,
    flights: HashMap<KeyId, Flight>,
    owners: HashSet<OwnerTag>,
}

#[cfg(test)]
type VerdictProbe = Arc<dyn Fn(usize, bool) + Send + Sync>;

struct Inner {
    backend: Arc<dyn SecretsBackend>,
    clock: Arc<dyn QuotaClock>,
    permits: Arc<Semaphore>,
    st: std::sync::Mutex<State>,
    /// Test seam: called just before a verdict is sent, with the free permit count and whether the
    /// owner's slot is still held, so a cell can see what a woken waiter would see.
    #[cfg(test)]
    verdict_probe: std::sync::Mutex<Option<VerdictProbe>>,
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
    /// Records a finished resolve, frees its owner slot and the permit it is handed (None when the
    /// closure already dropped it, or none was taken), then wakes the waiters.
    fn finish(
        &self,
        id: &KeyId,
        owner: OwnerTag,
        key: Option<Arc<SecretValue>>,
        permit: Option<OwnedSemaphorePermit>,
        tx: &watch::Sender<Option<Verdict>>,
    ) {
        // First, so whoever can see the outcome also sees the permit back.
        drop(permit);
        let verdict = {
            let mut st = self.st.lock_safe();
            let now = self.clock.now();
            let poisoned = st.flights.remove(id).is_some_and(|f| f.poisoned);
            st.owners.remove(&owner);
            let resolved = key.map(|key| ResolvedKey { key, resolved_at: now });
            if poisoned {
                Verdict::Retry
            } else {
                let entry = resolved.as_ref().map_or(Entry::Negative { at: now }, |r| Entry::Key(r.clone()));
                st.entries.insert(id.clone(), entry);
                resolved.map_or(Verdict::Failed, Verdict::Key)
            }
        };
        #[cfg(test)]
        if let Some(probe) = self.verdict_probe.lock_safe().clone() {
            probe(self.permits.available_permits(), self.st.lock_safe().owners.contains(&owner));
        }
        let _ = tx.send(Some(verdict));
    }
}

/// Registers a flight for `id` and starts its resolve, detached from any caller.
fn start_flight(inner: &Arc<Inner>, st: &mut State, owner: OwnerTag, id: &KeyId) -> FlightRx {
    let (tx, rx) = watch::channel(None);
    st.flights.insert(id.clone(), Flight { rx: rx.clone(), poisoned: false });
    st.owners.insert(owner);
    let inner = inner.clone();
    let id = id.clone();
    tokio::spawn(async move {
        let Ok(permit) = inner.permits.clone().acquire_owned().await else {
            inner.finish(&id, owner, None, None, &tx);
            return;
        };
        let worker = inner.clone();
        let (r, t) = (id.clone(), tx.clone());
        let joined = tokio::task::spawn_blocking(move || {
            let resolved = catch_unwind(AssertUnwindSafe(|| worker.backend.resolve(&r.reference, &r.version)));
            let key = match resolved {
                Ok(Ok(Some(v))) if !v.is_empty() => Some(Arc::new(SecretValue::new(v))),
                _ => None,
            };
            worker.finish(&r, owner, key, Some(permit), &t);
        })
        .await;
        if joined.is_err() {
            // A panicked or cancelled closure has already dropped the permit.
            inner.finish(&id, owner, None, None, &tx);
        }
    });
    rx
}

async fn wait(mut rx: FlightRx) -> Verdict {
    match rx.wait_for(|v| v.is_some()).await {
        Ok(v) => v.clone().unwrap_or(Verdict::Failed),
        Err(_) => Verdict::Failed,
    }
}

impl KeyCache {
    pub(crate) fn new(backend: Arc<dyn SecretsBackend>, clock: Arc<dyn QuotaClock>) -> Arc<KeyCache> {
        Arc::new(KeyCache {
            inner: Arc::new(Inner {
                backend,
                clock,
                permits: Arc::new(Semaphore::new(RESOLVE_PERMITS)),
                st: Default::default(),
                #[cfg(test)]
                verdict_probe: Default::default(),
            }),
        })
    }

    /// The key for `id`, from the cache or one single-flight resolve. A miss from an owner that
    /// already has a different resolve in flight is refused at once; a miss otherwise waits for a permit.
    pub(crate) async fn lookup(&self, owner: OwnerTag, id: &KeyId) -> Result<ResolvedKey, KeyRefusal> {
        loop {
            let rx = {
                let mut st = self.inner.st.lock_safe();
                let now = self.inner.clock.now();
                match st.entries.get(id) {
                    Some(Entry::Key(k)) if age(now, k.resolved_at) < KEY_TTL => return Ok(k.clone()),
                    Some(Entry::Negative { at }) if age(now, *at) < NEGATIVE_TTL => {
                        return Err(KeyRefusal::SecretUnavailable)
                    }
                    Some(_) => {
                        st.entries.remove(id);
                    }
                    None => {}
                }
                if let Some(f) = st.flights.get(id) {
                    f.rx.clone()
                } else if st.owners.contains(&owner) {
                    return Err(KeyRefusal::RateLimited);
                } else {
                    start_flight(&self.inner, &mut st, owner, id)
                }
            };
            match wait(rx).await {
                Verdict::Key(k) => return Ok(k),
                Verdict::Failed => return Err(KeyRefusal::SecretUnavailable),
                Verdict::Retry => {}
            }
        }
    }

    /// Drops every entry past its lifetime.
    pub(crate) fn sweep(&self, now: Instant) {
        let mut st = self.inner.st.lock_safe();
        st.entries.retain(|_, e| match e {
            Entry::Key(k) => age(now, k.resolved_at) < KEY_TTL,
            Entry::Negative { at } => age(now, *at) < NEGATIVE_TTL,
        });
    }

    /// Forgets every version of `reference` (keys and remembered failures) after a write to it.
    pub(crate) fn invalidate(&self, reference: &str) {
        let mut st = self.inner.st.lock_safe();
        st.entries.retain(|id, _| id.reference != reference);
        for (_, f) in st.flights.iter_mut().filter(|(id, _)| id.reference == reference) {
            f.poisoned = true;
        }
    }

    #[cfg(test)]
    pub(crate) fn probe_verdicts(&self, probe: VerdictProbe) {
        *self.inner.verdict_probe.lock_safe() = Some(probe);
    }

    #[cfg(test)]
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
