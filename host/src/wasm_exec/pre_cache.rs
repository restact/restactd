//! The loaded-component cache's policy as a plain data structure: a byte bound, fair-share
//! eviction with borrowing, pins, ghosts and a weak map of values a call still holds. It is
//! generic over the stored value and takes each entry's charge as a number, so it needs no
//! Wasmtime. See ADR-0168 for the rules each method implements.
//!
//! Complexity, with `n` entries and `k` keys: a hit is O(log n); an insert is O(log n) plus
//! O(log n) per victim, since each key keeps its entries in a stamp-ordered map, the cache keeps one
//! global stamp-ordered map, and the keys over their share sit in a set ordered by their oldest
//! stamp; so one pick never scans. Recording a weak value at its cap scans the (at most 1,024)
//! weak map, and only then.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::{Arc, Weak};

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

struct Entry<V> {
    value: Arc<V>,
    charge: u64,
    key: Key,
    stamp: u64,
}

#[derive(Default)]
struct KeyState {
    bytes: u64,
    /// stamp -> sha, oldest first.
    lru: BTreeMap<u64, String>,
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
    entries: HashMap<String, Entry<V>>,
    keys: HashMap<Key, KeyState>,
    /// stamp -> sha over every unpinned entry (step 3 of the order).
    global: BTreeMap<u64, String>,
    /// oldest stamp -> key, for each key holding more than its share (step 2).
    over: BTreeMap<u64, Key>,
    retained: u64,
    pinned: HashMap<String, Pinned<V>>,
    pinned_bytes: u64,
    ghosts: HashSet<String>,
    weak: HashMap<String, WeakRec<V>>,
    weak_order: BTreeMap<u64, String>,
    weak_seq: u64,
    saturated: bool,
    warnings: u32,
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
        }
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
        let (new, value, key) = (e.stamp, e.value.clone(), e.key.clone());
        self.global.remove(&old);
        self.global.insert(new, sha.to_string());
        if let Some(ks) = self.keys.get_mut(&key) {
            ks.lru.remove(&old);
            ks.lru.insert(new, sha.to_string());
        }
        self.refresh_over(&key);
        Some(value)
    }
    /// Insert an unpinned entry charged `charge` bytes to `key`, evicting by the fair-share order.
    /// A sha that is already pinned is left unchanged. A sha that is already an entry is a hit.
    pub fn insert(&mut self, sha: &str, value: Arc<V>, charge: u64, key: &Key) -> Inserted<V> {
        let mut out = Inserted { value, kept: true, evicted: Vec::new(), released: Vec::new() };
        if let Some(p) = self.pinned.get(sha) {
            out.value = p.value.clone();
            return out;
        }
        if let Some(v) = self.get(sha) {
            out.value = v;
            return out;
        }
        if let Some(rec) = self.weak.remove(sha) {
            self.weak_order.remove(&rec.seq);
        }
        if charge > self.bound {
            out.kept = false;
            return out;
        }
        while self.retained + charge > self.bound {
            let Some(victim) = self.pick(key) else { break };
            if let Some(e) = self.remove_entry(&victim) {
                self.let_go(&victim, e.value, e.charge, &mut out.released);
                out.evicted.push(victim);
            }
        }
        self.ghosts.remove(sha);
        self.add_entry(sha, out.value.clone(), charge, key);
        out
    }

    /// Pin `sha` for `lang`: never evicted, dropped or charged, keyless, survives `reset`.
    pub fn pin(&mut self, sha: &str, value: Arc<V>, charge: u64, lang: &str) {
        if let Some(p) = self.pinned.get_mut(sha) {
            p.langs.insert(lang.to_string());
            return;
        }
        // A host-only call on a sha that was loaded as an ordinary entry: it moves out of the bound.
        self.remove_entry(sha);
        self.ghosts.remove(sha);
        if let Some(rec) = self.weak.remove(sha) {
            self.weak_order.remove(&rec.seq);
        }
        self.pinned_bytes += charge;
        let langs = HashSet::from([lang.to_string()]);
        self.pinned.insert(sha.to_string(), Pinned { value, charge, langs });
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
        self.global.clear();
        self.over.clear();
        self.retained = 0;
        self.ghosts.clear();
        self.weak.clear();
        self.weak_order.clear();
        self.saturated = false;
        released
    }

    pub fn contains(&self, sha: &str) -> bool {
        self.entries.contains_key(sha) || self.pinned.contains_key(sha)
    }
    pub fn is_pinned(&self, sha: &str) -> bool {
        self.pinned.contains_key(sha)
    }
    pub fn key_of(&self, sha: &str) -> Option<Key> {
        self.entries.get(sha).map(|e| e.key.clone())
    }
    pub fn is_ghost(&self, sha: &str) -> bool {
        self.ghosts.contains(sha)
    }
    /// Bytes charged to unpinned entries.
    pub fn retained_bytes(&self) -> u64 {
        self.retained
    }
    pub fn pinned_bytes(&self) -> u64 {
        self.pinned_bytes
    }
    pub fn key_bytes(&self, key: &Key) -> u64 {
        self.keys.get(key).map_or(0, |k| k.bytes)
    }
    /// Unpinned entries.
    pub fn entry_count(&self) -> usize {
        self.entries.len()
    }
    pub fn ghost_count(&self) -> usize {
        self.ghosts.len()
    }
    /// Entries in the weak map, dead ones included until cleared.
    pub fn weak_count(&self) -> usize {
        self.weak.len()
    }
    pub fn is_saturated(&self) -> bool {
        self.saturated
    }
    /// How many times the saturation warning has been logged since the process started.
    pub fn saturation_warnings(&self) -> u32 {
        self.warnings
    }

    /// The next victim for an insert by `key`: its own oldest while it holds at least its share,
    /// else the oldest of a key over its share, else the oldest of all.
    fn pick(&self, key: &Key) -> Option<String> {
        if let Some(ks) = self.keys.get(key) {
            if ks.bytes >= self.share(key) {
                if let Some((_, sha)) = ks.lru.iter().next() {
                    return Some(sha.clone());
                }
            }
        }
        if let Some((_, k)) = self.over.iter().next() {
            if let Some((_, sha)) = self.keys.get(k).and_then(|ks| ks.lru.iter().next()) {
                return Some(sha.clone());
            }
        }
        self.global.iter().next().map(|(_, s)| s.clone())
    }

    fn add_entry(&mut self, sha: &str, value: Arc<V>, charge: u64, key: &Key) {
        self.clock += 1;
        let stamp = self.clock;
        let ks = self.keys.entry(key.clone()).or_default();
        ks.bytes += charge;
        ks.lru.insert(stamp, sha.to_string());
        self.global.insert(stamp, sha.to_string());
        self.retained += charge;
        self.entries.insert(sha.to_string(), Entry { value, charge, key: key.clone(), stamp });
        self.refresh_over(key);
    }

    fn remove_entry(&mut self, sha: &str) -> Option<Entry<V>> {
        let e = self.entries.remove(sha)?;
        self.global.remove(&e.stamp);
        self.retained -= e.charge;
        if let Some(ks) = self.keys.get_mut(&e.key) {
            ks.lru.remove(&e.stamp);
            ks.bytes -= e.charge;
        }
        self.refresh_over(&e.key);
        if self.keys.get(&e.key).is_some_and(|ks| ks.lru.is_empty()) {
            self.keys.remove(&e.key);
        }
        Some(e)
    }

    /// Re-file `key` in `over` under its oldest stamp when it holds more than its share.
    fn refresh_over(&mut self, key: &Key) {
        let share = share_of(self.bound, self.auth, key);
        let Some(ks) = self.keys.get_mut(key) else { return };
        if let Some(o) = ks.over.take() {
            self.over.remove(&o);
        }
        if ks.bytes > share {
            if let Some((&s, _)) = ks.lru.iter().next() {
                ks.over = Some(s);
                self.over.insert(s, key.clone());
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
                tracing::warn!("loaded-component cache saturated its ghost list; misses are treated as reloads until reset");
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
            let dead: Vec<String> =
                self.weak.iter().filter(|(_, r)| r.weak.strong_count() == 0).map(|(s, _)| s.clone()).collect();
            for s in dead {
                if let Some(r) = self.weak.remove(&s) {
                    self.weak_order.remove(&r.seq);
                }
            }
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
