//! The loaded-component cache's policy as a plain data structure: a byte bound, fair-share
//! eviction with borrowing, pins, ghosts and a weak map of values a call still holds. It is
//! generic over the stored value and takes each entry's charge as a number, so it needs no
//! Wasmtime. See the design for the rules each method implements.

use std::marker::PhantomData;
use std::sync::Arc;

/// At most this many `Weak`s are kept; the next one clears the dead ones, then the oldest live one.
pub(crate) const WEAK_CAP: usize = 1_024;
/// At most this many ghosts are kept; past it the cache saturates until `reset`.
pub(crate) const GHOST_CAP: usize = 65_536;

/// Whose account an entry is charged to.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) enum Key {
    /// An authenticated subject (`Principal::label()`).
    Principal(String),
    /// Every anonymous caller together.
    Anonymous,
    /// Host-initiated work (the bootstrap's verbs); not a subject.
    Host,
}

/// What a load of one sha is, before it is served.
pub(crate) enum Classified<V> {
    /// An entry: its recency is refreshed and its key is unchanged.
    Hit(Arc<V>),
    /// A value a call still held when the cache let it go: inserted again under the invoking key.
    Revive(Inserted<V>),
    /// A ghost, or any miss while saturated.
    Reload,
    /// Neither an entry nor a ghost.
    FirstUse,
}

/// The result of an insert; `released` must be dropped by the caller after the cache's lock is.
pub(crate) struct Inserted<V> {
    /// The value to use for this call.
    pub value: Arc<V>,
    /// False when the value was used but not kept (charge above the bound).
    pub kept: bool,
    /// Shas evicted to make room, in eviction order.
    pub evicted: Vec<String>,
    /// Every value the cache let go during the call.
    pub released: Vec<Arc<V>>,
}

pub(crate) struct PreCache<V> {
    _v: PhantomData<fn() -> V>,
}

impl<V> PreCache<V> {
    /// `auth` is whether any authentication is configured: it decides the anonymous key's share.
    pub fn new(_bound: u64, _auth: bool) -> Self {
        todo!()
    }

    pub fn bound(&self) -> u64 {
        todo!()
    }
    /// The bytes `key` may hold before it counts as over its share.
    pub fn share(&self, _key: &Key) -> u64 {
        todo!()
    }

    /// Classify a load of `sha` under `key` (see `Classified`).
    pub fn classify(&mut self, _sha: &str, _key: &Key) -> Classified<V> {
        todo!()
    }
    /// A hit: refreshes recency without changing the entry's key.
    pub fn get(&mut self, _sha: &str) -> Option<Arc<V>> {
        todo!()
    }
    /// Insert an unpinned entry charged `charge` bytes to `key`, evicting by the fair-share order.
    /// A sha that is already pinned is left unchanged. A sha that is already an entry is a hit.
    pub fn insert(&mut self, _sha: &str, _value: Arc<V>, _charge: u64, _key: &Key) -> Inserted<V> {
        todo!()
    }

    /// Pin `sha` for `lang`: never evicted, dropped or charged, keyless, survives `reset`.
    pub fn pin(&mut self, _sha: &str, _value: Arc<V>, _charge: u64, _lang: &str) {
        todo!()
    }
    /// Remove `lang` from `sha`'s pin. When no language is left the entry is dropped and left as a ghost.
    pub fn unpin(&mut self, _sha: &str, _lang: &str) -> Vec<Arc<V>> {
        todo!()
    }

    /// Drop an entry no route references: its charge goes and it leaves a ghost. A pinned sha is
    /// untouched, and a sha with neither entry nor ghost leaves nothing behind.
    pub fn drop_sha(&mut self, _sha: &str) -> Vec<Arc<V>> {
        todo!()
    }
    /// Drop every unpinned entry, every ghost and the saturated flag; keep the pinned entries.
    pub fn reset(&mut self) -> Vec<Arc<V>> {
        todo!()
    }

    pub fn contains(&self, _sha: &str) -> bool {
        todo!()
    }
    pub fn is_pinned(&self, _sha: &str) -> bool {
        todo!()
    }
    pub fn key_of(&self, _sha: &str) -> Option<Key> {
        todo!()
    }
    pub fn is_ghost(&self, _sha: &str) -> bool {
        todo!()
    }
    /// Bytes charged to unpinned entries.
    pub fn retained_bytes(&self) -> u64 {
        todo!()
    }
    pub fn pinned_bytes(&self) -> u64 {
        todo!()
    }
    pub fn key_bytes(&self, _key: &Key) -> u64 {
        todo!()
    }
    /// Unpinned entries.
    pub fn entry_count(&self) -> usize {
        todo!()
    }
    pub fn ghost_count(&self) -> usize {
        todo!()
    }
    /// Entries in the weak map, dead ones included until cleared.
    pub fn weak_count(&self) -> usize {
        todo!()
    }
    pub fn is_saturated(&self) -> bool {
        todo!()
    }
    /// How many times the saturation warning has been logged since the process started.
    pub fn saturation_warnings(&self) -> u32 {
        todo!()
    }
}
