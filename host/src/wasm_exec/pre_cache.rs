//! The loaded-component cache's policy as a plain data structure: a byte bound, fair-share
//! eviction with borrowing, pins, ghosts and a weak map of values a call still holds. It is
//! generic over the stored value and takes each entry's charge as a number, so it needs no
//! Wasmtime. See ADR-0168 for the rules each method implements.
//!
//! Complexity, with `n` entries and `k` keys: a hit is O(log n); an insert is O(log n) plus
//! O(log n) per victim, since each key keeps its entries in a stamp-ordered map, the cache keeps one
//! global stamp-ordered map, and the keys over their share sit in a set ordered by their oldest
//! stamp; so one pick never scans. Recording a weak value at its cap scans the (at most 1,024)
//! weak map without allocating, and only then; a hit hashes and copies no subject.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::{Arc, Weak};

/// At most this many `Weak`s are kept; the next one clears the dead ones, then the oldest live one.
pub(crate) const WEAK_CAP: usize = 1_024;
/// At most this many ghosts are kept; past it the cache saturates until `reset`.
pub(crate) const GHOST_CAP: usize = 65_536;

/// Whose account an entry is charged to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Key {
    /// An authenticated subject (`Principal::label()`).
    Principal(String),
    /// Every anonymous caller together.
    Anonymous,
    /// Host-initiated work (the bootstrap's verbs); not a subject.
    Host,
}

/// The name of `key`'s FIFO in the compile scheduler, the one a deploy by the same caller queues in.
pub(crate) fn ring_key(key: &Key) -> String {
    match key {
        Key::Principal(s) => s.clone(),
        Key::Anonymous => "anonymous".to_string(),
        // Not a subject, so no caller's FIFO is the host's.
        Key::Host => "\0host".to_string(),
    }
}

// Hand-written so a test can count how often a subject is hashed.
impl std::hash::Hash for Key {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        #[cfg(test)]
        HASHES.with(|c| c.set(c.get() + 1));
        std::mem::discriminant(self).hash(state);
        if let Key::Principal(s) = self {
            s.hash(state);
        }
    }
}

#[cfg(test)]
thread_local! {
    pub(crate) static HASHES: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// How the cache's loads were served, and what it holds now (the executor's stats accessor reads this).
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct CacheStats {
    pub retained_bytes: u64,
    pub pinned_bytes: u64,
    pub entries: usize,
    pub ghosts: usize,
    pub weaks: usize,
    pub saturated: bool,
    pub evictions: u64,
    pub first_loads: u64,
    pub priority_compiles: u64,
    pub revives: u64,
    pub reload_opens: u64,
    pub reload_compiles: u64,
    /// Retained bytes per key class.
    pub principal_bytes: u64,
    pub anonymous_bytes: u64,
    pub host_bytes: u64,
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
    /// True when the sha was already cached, so the caller's copy was dropped.
    pub hit: bool,
    /// False when the value was used but not kept (charge above the bound).
    pub kept: bool,
    /// Shas evicted to make room, in eviction order.
    pub evicted: Vec<String>,
    /// Every value the cache let go during the call.
    pub released: Vec<Arc<V>>,
}

struct Entry<V> {
    sha: Arc<str>,
    value: Arc<V>,
    charge: u64,
    /// Interned: a hit touches the key by `id`, never by hashing or copying a subject.
    key: Arc<Key>,
    id: u64,
    stamp: u64,
}

struct KeyState {
    key: Arc<Key>,
    bytes: u64,
    /// stamp -> sha, oldest first.
    lru: BTreeMap<u64, Arc<str>>,
    /// The stamp this key is filed under in `PreCache::over`, while it is over its share.
    over: Option<u64>,
}

struct Pinned<V> {
    value: Arc<V>,
    charge: u64,
    langs: HashSet<String>,
}

struct WeakRec<V> {
    weak: Weak<V>,
    charge: u64,
    seq: u64,
}

pub(crate) struct PreCache<V> {
    bound: u64,
    auth: bool,
    clock: u64,
    entries: HashMap<Arc<str>, Entry<V>>,
    key_ids: HashMap<Arc<Key>, u64>,
    next_key_id: u64,
    keys: HashMap<u64, KeyState>,
    /// stamp -> sha over every unpinned entry (step 3 of the order).
    global: BTreeMap<u64, Arc<str>>,
    /// oldest stamp -> key id, for each key holding more than its share (step 2).
    over: BTreeMap<u64, u64>,
    retained: u64,
    pinned: HashMap<String, Pinned<V>>,
    pinned_bytes: u64,
    ghosts: HashSet<String>,
    weak: HashMap<String, WeakRec<V>>,
    weak_order: BTreeMap<u64, String>,
    weak_seq: u64,
    saturated: bool,
    warnings: u32,
    counters: CacheStats,
}

/// The key's class for logs: never the subject.
fn key_class(key: &Key) -> &'static str {
    match key {
        Key::Principal(_) => "principal",
        Key::Anonymous => "anonymous",
        Key::Host => "host",
    }
}

fn share_of(bound: u64, auth: bool, key: &Key) -> u64 {
    match key {
        Key::Anonymous if !auth => bound,
        Key::Anonymous => bound / 2,
        _ => bound / 4,
    }
}

impl<V> PreCache<V> {
    /// `auth` is whether any authentication is configured: it decides the anonymous key's share.
    pub fn new(bound: u64, auth: bool) -> Self {
        Self {
            bound,
            auth,
            clock: 0,
            entries: HashMap::new(),
            key_ids: HashMap::new(),
            next_key_id: 0,
            keys: HashMap::new(),
            global: BTreeMap::new(),
            over: BTreeMap::new(),
            retained: 0,
            pinned: HashMap::new(),
            pinned_bytes: 0,
            ghosts: HashSet::new(),
            weak: HashMap::new(),
            weak_order: BTreeMap::new(),
            weak_seq: 0,
            saturated: false,
            warnings: 0,
            counters: CacheStats::default(),
        }
    }

    /// Whether any authentication is configured; it decides the anonymous key's share.
    pub fn set_auth(&mut self, auth: bool) {
        self.auth = auth;
        let ids: Vec<u64> = self.keys.keys().copied().collect();
        for id in ids {
            self.refresh_over(id);
        }
    }

    /// The counters a load bumps once it is served.
    pub fn count(&mut self, f: impl FnOnce(&mut CacheStats)) {
        f(&mut self.counters);
    }

    pub fn stats(&self) -> CacheStats {
        let mut s = self.counters.clone();
        s.retained_bytes = self.retained;
        s.pinned_bytes = self.pinned_bytes;
        s.entries = self.entries.len();
        s.ghosts = self.ghosts.len();
        s.weaks = self.weak.len();
        s.saturated = self.saturated;
        for ks in self.keys.values() {
            match &*ks.key {
                Key::Principal(_) => s.principal_bytes += ks.bytes,
                Key::Anonymous => s.anonymous_bytes += ks.bytes,
                Key::Host => s.host_bytes += ks.bytes,
            }
        }
        s
    }

    pub fn bound(&self) -> u64 {
        self.bound
    }
    /// The bytes `key` may hold before it counts as over its share.
    pub fn share(&self, key: &Key) -> u64 {
        share_of(self.bound, self.auth, key)
    }

    /// Classify a load of `sha` under `key` (see `Classified`).
    pub fn classify(&mut self, sha: &str, key: &Key) -> Classified<V> {
        if let Some(v) = self.get(sha) {
            return Classified::Hit(v);
        }
        if let Some(rec) = self.weak.remove(sha) {
            self.weak_order.remove(&rec.seq);
            if let Some(v) = rec.weak.upgrade() {
                self.counters.revives += 1;
                return Classified::Revive(self.insert(sha, v, rec.charge, key));
            }
        }
        if self.saturated || self.ghosts.contains(sha) {
            Classified::Reload
        } else {
            Classified::FirstUse
        }
    }
    /// A hit: refreshes recency without changing the entry's key.
    pub fn get(&mut self, sha: &str) -> Option<Arc<V>> {
        if let Some(p) = self.pinned.get(sha) {
            return Some(p.value.clone());
        }
        let e = self.entries.get_mut(sha)?;
        let old = e.stamp;
        self.clock += 1;
        e.stamp = self.clock;
        let (new, value, id, name) = (e.stamp, e.value.clone(), e.id, e.sha.clone());
        self.global.remove(&old);
        self.global.insert(new, name.clone());
        if let Some(ks) = self.keys.get_mut(&id) {
            ks.lru.remove(&old);
            ks.lru.insert(new, name);
        }
        self.refresh_over(id);
        Some(value)
    }
    /// Insert an unpinned entry charged `charge` bytes to `key`, evicting by the fair-share order.
    /// A sha that is already pinned is left unchanged. A sha that is already an entry is a hit.
    pub fn insert(&mut self, sha: &str, value: Arc<V>, charge: u64, key: &Key) -> Inserted<V> {
        let mut out = Inserted { value, hit: false, kept: true, evicted: Vec::new(), released: Vec::new() };
        // The caller's copy is handed back, not dropped here: its drop can be a module teardown.
        if let Some(p) = self.pinned.get(sha) {
            out.released.push(std::mem::replace(&mut out.value, p.value.clone()));
            out.hit = true;
            return out;
        }
        if let Some(v) = self.get(sha) {
            out.released.push(std::mem::replace(&mut out.value, v));
            out.hit = true;
            return out;
        }
        if let Some(rec) = self.weak.remove(sha) {
            self.weak_order.remove(&rec.seq);
        }
        if charge > self.bound {
            out.kept = false;
            return out;
        }
        // Resolved once: a subject has no length cap, so no per-victim hashing. Ids are never reused.
        let id = self.key_ids.get(key).copied();
        let share = self.share(key);
        while self.retained + charge > self.bound {
            let Some(victim) = self.pick(id, share) else { break };
            if let Some(e) = self.remove_entry(&victim) {
                tracing::debug!(sha = %victim, charge = e.charge, key = key_class(&e.key), "loaded-component cache eviction");
                self.let_go(&victim, e.value, e.charge, &mut out.released);
                self.counters.evictions += 1;
                out.evicted.push(victim.to_string());
            }
        }
        self.ghosts.remove(sha);
        self.add_entry(sha, out.value.clone(), charge, key, id);
        out
    }

    /// Pin `sha` for `lang`: never evicted, dropped or charged, keyless, survives `reset`.
    /// What it lets go (a repeat pin's value, an unpinned entry it replaces) comes back to be dropped
    /// after the caller's lock.
    pub fn pin(&mut self, sha: &str, value: Arc<V>, charge: u64, lang: &str) -> Vec<Arc<V>> {
        let mut released = Vec::new();
        if let Some(p) = self.pinned.get_mut(sha) {
            p.langs.insert(lang.to_string());
            released.push(value);
            return released;
        }
        // A host-only call on a sha that was loaded as an ordinary entry: it moves out of the bound.
        if let Some(e) = self.remove_entry(sha) {
            released.push(e.value);
        }
        self.ghosts.remove(sha);
        if let Some(rec) = self.weak.remove(sha) {
            self.weak_order.remove(&rec.seq);
        }
        self.pinned_bytes += charge;
        let langs = HashSet::from([lang.to_string()]);
        self.pinned.insert(sha.to_string(), Pinned { value, charge, langs });
        released
    }
    /// Remove `lang` from `sha`'s pin. When no language is left the entry is dropped and left as a ghost.
    pub fn unpin(&mut self, sha: &str, lang: &str) -> Vec<Arc<V>> {
        let mut released = Vec::new();
        let Some(p) = self.pinned.get_mut(sha) else { return released };
        p.langs.remove(lang);
        if p.langs.is_empty() {
            if let Some(p) = self.pinned.remove(sha) {
                self.pinned_bytes -= p.charge;
                self.let_go(sha, p.value, p.charge, &mut released);
            }
        }
        released
    }

    /// Remove `lang` from every pin except `keep`'s; a sha left with no language is dropped with a ghost.
    pub fn unpin_lang(&mut self, lang: &str, keep: Option<&str>) -> Vec<Arc<V>> {
        let shas: Vec<String> = self
            .pinned
            .iter()
            .filter(|(s, p)| p.langs.contains(lang) && Some(s.as_str()) != keep)
            .map(|(s, _)| s.clone())
            .collect();
        let mut released = Vec::new();
        for sha in shas {
            released.extend(self.unpin(&sha, lang));
        }
        released
    }

    /// Drop an entry no route references: its charge goes and it leaves a ghost. A pinned sha is
    /// untouched, and a sha with neither entry nor ghost leaves nothing behind.
    pub fn drop_sha(&mut self, sha: &str) -> Vec<Arc<V>> {
        let mut released = Vec::new();
        if let Some(e) = self.remove_entry(sha) {
            self.let_go(sha, e.value, e.charge, &mut released);
        }
        released
    }
    /// Drop every unpinned entry, every ghost and the saturated flag; keep the pinned entries.
    pub fn reset(&mut self) -> Vec<Arc<V>> {
        let released = self.entries.drain().map(|(_, e)| e.value).collect();
        self.keys.clear();
        self.key_ids.clear();
        self.global.clear();
        self.over.clear();
        self.retained = 0;
        self.ghosts.clear();
        self.weak.clear();
        self.weak_order.clear();
        self.saturated = false;
        released
    }

    #[cfg(test)]
    pub fn contains(&self, sha: &str) -> bool {
        self.entries.contains_key(sha) || self.pinned.contains_key(sha)
    }
    pub fn is_pinned(&self, sha: &str) -> bool {
        self.pinned.contains_key(sha)
    }
    #[cfg(test)]
    pub fn key_of(&self, sha: &str) -> Option<Key> {
        self.entries.get(sha).map(|e| (*e.key).clone())
    }
    #[cfg(test)]
    pub fn is_ghost(&self, sha: &str) -> bool {
        self.ghosts.contains(sha)
    }
    /// Bytes charged to unpinned entries.
    #[cfg(test)]
    pub fn retained_bytes(&self) -> u64 {
        self.retained
    }
    #[cfg(test)]
    pub fn pinned_bytes(&self) -> u64 {
        self.pinned_bytes
    }
    #[cfg(test)]
    pub fn key_bytes(&self, key: &Key) -> u64 {
        self.key_ids.get(key).and_then(|id| self.keys.get(id)).map_or(0, |k| k.bytes)
    }
    /// Unpinned entries.
    #[cfg(test)]
    pub fn entry_count(&self) -> usize {
        self.entries.len()
    }
    #[cfg(test)]
    pub fn ghost_count(&self) -> usize {
        self.ghosts.len()
    }
    /// Entries in the weak map, dead ones included until cleared.
    #[cfg(test)]
    pub fn weak_count(&self) -> usize {
        self.weak.len()
    }
    #[cfg(test)]
    pub fn is_saturated(&self) -> bool {
        self.saturated
    }
    /// How many times the saturation warning has been logged since the process started.
    #[cfg(test)]
    pub fn saturation_warnings(&self) -> u32 {
        self.warnings
    }

    /// The next victim for an insert by `key`: its own oldest while it holds at least its share,
    /// else the oldest of a key over its share, else the oldest of all.
    fn pick(&self, id: Option<u64>, share: u64) -> Option<Arc<str>> {
        let own = id.and_then(|id| self.keys.get(&id));
        if let Some(ks) = own {
            if ks.bytes >= share {
                if let Some((_, sha)) = ks.lru.iter().next() {
                    return Some(sha.clone());
                }
            }
        }
        if let Some((_, id)) = self.over.iter().next() {
            if let Some((_, sha)) = self.keys.get(id).and_then(|ks| ks.lru.iter().next()) {
                return Some(sha.clone());
            }
        }
        self.global.iter().next().map(|(_, s)| s.clone())
    }

    fn add_entry(&mut self, sha: &str, value: Arc<V>, charge: u64, key: &Key, known: Option<u64>) {
        self.clock += 1;
        let stamp = self.clock;
        // `known` is stale when the evictions freed this key's last entry.
        let id = match known.filter(|i| self.keys.contains_key(i)) {
            Some(id) => id,
            None => {
                self.next_key_id += 1;
                let (id, k) = (self.next_key_id, Arc::new(key.clone()));
                self.key_ids.insert(k.clone(), id);
                self.keys.insert(id, KeyState { key: k, bytes: 0, lru: BTreeMap::new(), over: None });
                id
            }
        };
        let name: Arc<str> = Arc::from(sha);
        let Some(ks) = self.keys.get_mut(&id) else { return };
        ks.bytes += charge;
        ks.lru.insert(stamp, name.clone());
        let k = ks.key.clone();
        self.global.insert(stamp, name.clone());
        self.retained += charge;
        self.entries.insert(name.clone(), Entry { sha: name, value, charge, key: k, id, stamp });
        self.refresh_over(id);
    }

    fn remove_entry(&mut self, sha: &str) -> Option<Entry<V>> {
        let e = self.entries.remove(sha)?;
        self.global.remove(&e.stamp);
        self.retained -= e.charge;
        if let Some(ks) = self.keys.get_mut(&e.id) {
            ks.lru.remove(&e.stamp);
            ks.bytes -= e.charge;
        }
        self.refresh_over(e.id);
        if self.keys.get(&e.id).is_some_and(|ks| ks.lru.is_empty()) {
            self.keys.remove(&e.id);
            self.key_ids.remove(&*e.key);
        }
        Some(e)
    }

    /// Re-file a key in `over` under its oldest stamp when it holds more than its share.
    fn refresh_over(&mut self, id: u64) {
        let Some(ks) = self.keys.get_mut(&id) else { return };
        let share = share_of(self.bound, self.auth, &ks.key);
        if let Some(o) = ks.over.take() {
            self.over.remove(&o);
        }
        if ks.bytes > share {
            if let Some((&s, _)) = ks.lru.iter().next() {
                ks.over = Some(s);
                self.over.insert(s, id);
            }
        }
    }

    /// An entry leaves the cache: it becomes a ghost, a value a call still holds goes in the weak
    /// map, and the value is handed back to be dropped after the caller's lock.
    fn let_go(&mut self, sha: &str, value: Arc<V>, charge: u64, released: &mut Vec<Arc<V>>) {
        if Arc::strong_count(&value) > 1 {
            self.record_weak(sha, Arc::downgrade(&value), charge);
        }
        if !self.saturated {
            if self.ghosts.len() >= GHOST_CAP {
                self.saturated = true;
                self.warnings += 1;
                tracing::warn!(
                    "loaded-component cache saturated its ghost list; misses are treated as reloads until reset"
                );
            } else {
                self.ghosts.insert(sha.to_string());
            }
        }
        released.push(value);
    }

    fn record_weak(&mut self, sha: &str, weak: Weak<V>, charge: u64) {
        if let Some(old) = self.weak.remove(sha) {
            self.weak_order.remove(&old.seq);
        }
        if self.weak.len() >= WEAK_CAP {
            let order = &mut self.weak_order;
            self.weak.retain(|_, r| {
                let live = r.weak.strong_count() > 0;
                if !live {
                    order.remove(&r.seq);
                }
                live
            });
            if self.weak.len() >= WEAK_CAP {
                if let Some((_, oldest)) = self.weak_order.pop_first() {
                    self.weak.remove(&oldest);
                }
            }
        }
        self.weak_seq += 1;
        self.weak_order.insert(self.weak_seq, sha.to_string());
        self.weak.insert(sha.to_string(), WeakRec { weak, charge, seq: self.weak_seq });
    }
}

#[cfg(test)]
impl<V> PreCache<V> {
    /// How many owners the entry's interned key has (its entries, its state and the index).
    pub fn key_refs(&self, sha: &str) -> Option<usize> {
        self.entries.get(sha).map(|e| Arc::strong_count(&e.key))
    }
}
