//! The loaded-component cache policy, on a dummy value and test-supplied charges (no Wasmtime).
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use super::pre_cache::{Classified, Inserted, Key, PreCache, GHOST_CAP, WEAK_CAP};
use std::sync::{Arc, Mutex};

struct D(#[allow(dead_code)] u32);
type Cache = PreCache<D>;

fn v(n: u32) -> Arc<D> {
    Arc::new(D(n))
}
fn p(name: &str) -> Key {
    Key::Principal(name.to_string())
}
fn ins(c: &mut Cache, sha: &str, charge: u64, key: &Key) -> Inserted<D> {
    c.insert(sha, v(0), charge, key)
}
fn names(n: usize, prefix: &str) -> Vec<String> {
    (0..n).map(|i| format!("{prefix}{i}")).collect()
}
/// A bound of 1,000 with nothing in it, authentication configured: shares 250 / 500 (anonymous) / 250 (host).
fn auth_cache() -> Cache {
    Cache::new(1000, true)
}
/// A bound of 1,000 on an open host: every caller is the one anonymous key.
fn open_cache() -> Cache {
    Cache::new(1000, false)
}
/// Fill the cache with `count` entries of `charge`, named `{prefix}0..`, all under `key`.
fn fill(c: &mut Cache, prefix: &str, count: usize, charge: u64, key: &Key) {
    for s in names(count, prefix) {
        let r = ins(c, &s, charge, key);
        assert!(r.kept && r.evicted.is_empty(), "filling {s} evicted {:?}", r.evicted);
    }
}

// ---------- the bound ----------

fn u1_insert_past_the_bound_evicts_the_least_recently_used_until_it_fits() {
    let mut c = open_cache();
    fill(&mut c, "s", 10, 100, &Key::Anonymous);
    assert_eq!(c.retained_bytes(), 1000);
    let r = ins(&mut c, "s10", 100, &Key::Anonymous);
    assert_eq!(r.evicted, vec!["s0".to_string()]);
    assert!(!c.contains("s0") && c.contains("s10"));
    assert_eq!(c.retained_bytes(), 1000);
}

fn u1_a_large_insert_evicts_as_many_as_it_needs_in_recency_order() {
    let mut c = open_cache();
    fill(&mut c, "s", 10, 100, &Key::Anonymous);
    let r = ins(&mut c, "big", 350, &Key::Anonymous);
    assert_eq!(r.evicted, names(4, "s"));
    assert_eq!(c.retained_bytes(), 600 + 350);
}

fn u1_the_retained_total_never_exceeds_the_bound() {
    let mut c = open_cache();
    for i in 0..200u64 {
        ins(&mut c, &format!("s{i}"), 30 + (i * 37) % 300, &Key::Anonymous);
        assert!(c.retained_bytes() <= c.bound(), "after insert {i}: {}", c.retained_bytes());
    }
}

fn u1_a_hit_refreshes_recency() {
    let mut c = open_cache();
    fill(&mut c, "s", 10, 100, &Key::Anonymous);
    assert!(c.get("s0").is_some());
    let r = ins(&mut c, "s10", 100, &Key::Anonymous);
    assert_eq!(r.evicted, vec!["s1".to_string()]);
    assert!(c.contains("s0"));
}

fn u1_a_classified_hit_refreshes_recency_too() {
    let mut c = open_cache();
    fill(&mut c, "s", 10, 100, &Key::Anonymous);
    assert!(matches!(c.classify("s0", &Key::Anonymous), Classified::Hit(_)));
    let r = ins(&mut c, "s10", 100, &Key::Anonymous);
    assert_eq!(r.evicted, vec!["s1".to_string()]);
}

fn u1_evicted_values_are_handed_back_for_dropping_after_the_lock() {
    let mut c = open_cache();
    let first = v(7);
    c.insert("s0", first.clone(), 600, &Key::Anonymous);
    let r = c.insert("s1", v(8), 600, &Key::Anonymous);
    assert_eq!(r.evicted, vec!["s0".to_string()]);
    assert!(r.released.iter().any(|x| Arc::ptr_eq(x, &first)), "the evicted value must be released to the caller");
}

// ---------- pins ----------

#[test]
fn u1_bound_lru_and_release() {
    crate::tests::test_support::run_cases!(
        u1_insert_past_the_bound_evicts_the_least_recently_used_until_it_fits,
        u1_a_large_insert_evicts_as_many_as_it_needs_in_recency_order,
        u1_the_retained_total_never_exceeds_the_bound,
        u1_a_hit_refreshes_recency,
        u1_a_classified_hit_refreshes_recency_too,
        u1_evicted_values_are_handed_back_for_dropping_after_the_lock,
    );
}

fn u2_a_pinned_entry_is_never_evicted_and_is_outside_the_bound() {
    let mut c = auth_cache();
    c.pin("runner", v(1), 300, "text/javascript");
    assert!(c.is_pinned("runner") && c.contains("runner"));
    assert_eq!(c.pinned_bytes(), 300);
    assert_eq!(c.retained_bytes(), 0);
    assert_eq!(c.key_of("runner"), None);
    // A full bound of other entries still fits beside the pin, then churns without touching it.
    fill(&mut c, "s", 10, 100, &Key::Anonymous);
    assert_eq!(c.retained_bytes(), 1000);
    for i in 0..30 {
        let r = ins(&mut c, &format!("t{i}"), 100, &Key::Anonymous);
        assert!(!r.evicted.iter().any(|s| s == "runner"));
    }
    assert!(c.is_pinned("runner"));
    assert_eq!(c.pinned_bytes(), 300);
}

fn u2_a_pinned_entry_is_not_charged_to_any_share() {
    let mut c = auth_cache();
    c.pin("runner", v(1), 900, "text/x-python");
    // 900 pinned bytes would put any key over a 250 share if they counted.
    for k in [p("alice"), Key::Anonymous, Key::Host] {
        assert_eq!(c.key_bytes(&k), 0);
    }
    fill(&mut c, "a", 2, 100, &p("alice"));
    let r = ins(&mut c, "b0", 100, &p("bob"));
    assert!(r.evicted.is_empty());
}

fn u2_reset_keeps_pinned_entries_and_their_bytes() {
    let mut c = auth_cache();
    c.pin("runner", v(1), 300, "text/javascript");
    fill(&mut c, "s", 3, 100, &p("alice"));
    let released = c.reset();
    assert_eq!(released.len(), 3, "reset hands back the three unpinned values only");
    assert!(c.is_pinned("runner") && c.contains("runner"));
    assert_eq!(c.pinned_bytes(), 300);
    assert_eq!(c.retained_bytes(), 0);
}

fn u2_inserting_a_pinned_sha_under_any_key_changes_nothing() {
    let mut c = auth_cache();
    let runner = v(1);
    c.pin("runner", runner.clone(), 300, "text/javascript");
    let r = c.insert("runner", v(2), 300, &p("mallory"));
    assert!(Arc::ptr_eq(&r.value, &runner), "the pinned value is the one served");
    assert!(r.evicted.is_empty());
    assert!(c.is_pinned("runner"));
    assert_eq!(c.key_of("runner"), None);
    assert_eq!(c.retained_bytes(), 0);
    assert_eq!(c.key_bytes(&p("mallory")), 0);
    assert_eq!(c.pinned_bytes(), 300);
}

fn u2_a_sha_pinned_for_two_languages_stays_pinned_until_both_have_moved() {
    let mut c = auth_cache();
    c.pin("runner", v(1), 300, "text/javascript");
    c.pin("runner", v(1), 300, "text/x-python");
    assert_eq!(c.pinned_bytes(), 300, "one entry, counted once");
    c.unpin("runner", "text/javascript");
    assert!(c.is_pinned("runner"), "one language still names it");
    assert_eq!(c.pinned_bytes(), 300);
    c.unpin("runner", "text/x-python");
    assert!(!c.is_pinned("runner") && !c.contains("runner"));
    assert_eq!(c.pinned_bytes(), 0);
}

fn u2_unpinning_drops_the_entry_leaves_a_ghost_and_adds_no_retained_bytes() {
    let mut c = auth_cache();
    let runner = v(1);
    c.pin("runner", runner.clone(), 300, "text/javascript");
    let released = c.unpin("runner", "text/javascript");
    assert!(released.iter().any(|x| Arc::ptr_eq(x, &runner)));
    assert!(!c.contains("runner"));
    assert!(c.is_ghost("runner"));
    assert_eq!(c.retained_bytes(), 0);
    assert_eq!(c.pinned_bytes(), 0);
    assert!(matches!(c.classify("runner", &p("alice")), Classified::Reload | Classified::Revive(_)));
}

// ---------- shares with borrowing ----------

fn u3_one_key_alone_may_borrow_the_whole_bound() {
    let mut c = auth_cache();
    let a = p("alice");
    for s in names(10, "a") {
        let r = ins(&mut c, &s, 100, &a);
        assert!(r.evicted.is_empty());
    }
    assert_eq!(c.key_bytes(&a), 1000);
    assert!(c.key_bytes(&a) > c.share(&a));
}

/// V holds 200 (within its 250 share) and A holds 800 (over), A's `a0` the most recently used of all,
/// V's `v0` the least. A and V are both principals.
fn borrowed_state() -> (Cache, Key, Key) {
    let (a, vv) = (p("alice"), p("victim"));
    let mut c = auth_cache();
    fill(&mut c, "v", 2, 100, &vv);
    fill(&mut c, "a", 8, 100, &a);
    assert!(c.get("a0").is_some());
    (c, a, vv)
}

fn u3_a_key_within_its_share_takes_from_the_key_over_its_share_even_when_that_one_used_it_last() {
    let (mut c, _a, vv) = borrowed_state();
    let r = ins(&mut c, "v2", 100, &vv);
    assert_eq!(r.evicted, vec!["a1".to_string()], "A's least recently used, not the globally oldest v0");
    assert!(c.contains("a0") && c.contains("v0") && c.contains("v1") && c.contains("v2"));
}

fn u3_a_key_over_its_share_evicts_only_its_own_entries() {
    let (mut c, a, _vv) = borrowed_state();
    for i in 8..20 {
        let r = ins(&mut c, &format!("a{i}"), 100, &a);
        assert_eq!(r.evicted.len(), 1);
        assert!(r.evicted[0].starts_with('a'), "evicted {:?}", r.evicted);
    }
    assert!(c.contains("v0") && c.contains("v1"));
    assert_eq!(c.key_bytes(&p("victim")), 200);
}

fn u3_with_nobody_over_their_share_the_global_least_recently_used_goes() {
    let mut c = auth_cache();
    // Four principals at exactly their 250 share: nobody is over it.
    fill(&mut c, "b", 1, 50, &p("bob"));
    for k in ["alice", "carol", "dave"] {
        fill(&mut c, &format!("{k}-"), 5, 50, &p(k));
    }
    fill(&mut c, "bob-", 4, 50, &p("bob"));
    assert_eq!(c.retained_bytes(), 1000);
    let r = ins(&mut c, "erin0", 50, &p("erin"));
    assert_eq!(r.evicted, vec!["b0".to_string()], "step 3: the globally oldest, though bob holds only his share");
}

// Properties: the cache against a plain quadratic model of the order, and the safety rule on every eviction.

#[derive(Clone)]
struct ME {
    sha: String,
    key: Key,
    charge: u64,
    stamp: u64,
}
#[derive(Clone)]
struct Model {
    bound: u64,
    auth: bool,
    clock: u64,
    entries: Vec<ME>,
}
impl Model {
    fn new(bound: u64, auth: bool) -> Self {
        Self { bound, auth, clock: 0, entries: Vec::new() }
    }
    fn share(&self, k: &Key) -> u64 {
        match k {
            Key::Anonymous if !self.auth => self.bound,
            Key::Anonymous => self.bound / 2,
            _ => self.bound / 4,
        }
    }
    fn holds(&self, k: &Key) -> u64 {
        self.entries.iter().filter(|e| &e.key == k).map(|e| e.charge).sum()
    }
    fn total(&self) -> u64 {
        self.entries.iter().map(|e| e.charge).sum()
    }
    fn over(&self, k: &Key) -> bool {
        self.holds(k) > self.share(k)
    }
    fn oldest(&self, pred: impl Fn(&ME) -> bool) -> Option<&ME> {
        self.entries.iter().filter(|e| pred(e)).min_by_key(|e| e.stamp)
    }
    fn pick(&self, k: &Key) -> String {
        if self.holds(k) >= self.share(k) {
            if let Some(e) = self.oldest(|e| &e.key == k) {
                return e.sha.clone();
            }
        }
        if let Some(e) = self.oldest(|e| self.over(&e.key)) {
            return e.sha.clone();
        }
        self.oldest(|_| true).expect("an eviction needs an entry").sha.clone()
    }
    fn insert(&mut self, sha: &str, charge: u64, k: &Key) -> Vec<String> {
        let mut victims = Vec::new();
        if charge > self.bound {
            return victims;
        }
        while self.total() + charge > self.bound {
            let s = self.pick(k);
            self.entries.retain(|e| e.sha != s);
            victims.push(s);
        }
        self.clock += 1;
        self.entries.push(ME { sha: sha.to_string(), key: k.clone(), charge, stamp: self.clock });
        victims
    }
    fn touch(&mut self, sha: &str) {
        self.clock += 1;
        let c = self.clock;
        self.entries.iter_mut().find(|e| e.sha == sha).unwrap().stamp = c;
    }
    fn remove(&mut self, sha: &str) {
        self.entries.retain(|e| e.sha != sha);
    }
}

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
}

/// Replays `evicted` against `before`, step by step: an entry of a key within its share goes only to its
/// own key's insert, or while no key is over its share.
fn check_safety(before: &Model, evicted: &[String], inserter: &Key) {
    let mut sim = before.clone();
    for s in evicted {
        let owner = sim.entries.iter().find(|e| &e.sha == s).expect("victim was an entry").key.clone();
        let anyone_over = sim.entries.iter().any(|e| sim.over(&e.key));
        assert!(
            &owner == inserter || sim.over(&owner) || !anyone_over,
            "{s} of {owner:?} (within its share) evicted by {inserter:?} while another key was over"
        );
        sim.remove(s);
    }
}

fn run_seed(seed: u64, auth: bool) {
    let keys = [p("a"), p("b"), p("c"), Key::Anonymous, Key::Host];
    let mut rng = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
    let mut c = Cache::new(1000, auth);
    let mut m = Model::new(1000, auth);
    let (mut n, mut pinned) = (0u32, 0u64);
    for step in 0..300 {
        match rng.below(10) {
            0..=5 => {
                let k = &keys[rng.below(5) as usize];
                let charge = if rng.below(40) == 0 { 1200 } else { 50 + 50 * rng.below(8) };
                let sha = format!("s{n}");
                n += 1;
                let before = m.clone();
                let want = m.insert(&sha, charge, k);
                let got = c.insert(&sha, v(n), charge, k);
                assert_eq!(got.evicted, want, "seed {seed} step {step}: victims for {sha} ({charge}) by {k:?}");
                assert_eq!(got.kept, charge <= 1000);
                check_safety(&before, &got.evicted, k);
            }
            6 | 7 => {
                if let Some(e) = m.entries.get(rng.below(m.entries.len().max(1) as u64) as usize) {
                    let sha = e.sha.clone();
                    assert!(c.get(&sha).is_some(), "seed {seed} step {step}: {sha} should be cached");
                    m.touch(&sha);
                }
            }
            8 => {
                if let Some(e) = m.entries.get(rng.below(m.entries.len().max(1) as u64) as usize) {
                    let sha = e.sha.clone();
                    c.drop_sha(&sha);
                    m.remove(&sha);
                }
            }
            _ => {
                let sha = format!("pin{n}");
                n += 1;
                let charge = 50 + 50 * rng.below(8);
                c.pin(&sha, v(n), charge, "text/javascript");
                pinned += charge;
            }
        }
        assert_eq!(c.retained_bytes(), m.total(), "seed {seed} step {step}");
        assert!(c.retained_bytes() <= 1000);
        assert_eq!(c.pinned_bytes(), pinned);
        for k in &keys {
            assert_eq!(c.key_bytes(k), m.holds(k), "seed {seed} step {step}: {k:?}");
        }
    }
}

#[test]
fn u3_property_victims_match_reference_model_auth_and_open() {
    for auth in [true, false] {
        for seed in 1..=150 {
            run_seed(seed, auth);
        }
    }
}

fn u3_configuring_auth_after_entries_exist_re_files_the_keys_over_their_new_share() {
    // Open, the anonymous key's share is the whole bound; with auth it is half, so its 800 is over it.
    let (vv, mut c) = (p("victim"), open_cache());
    fill(&mut c, "v", 2, 100, &vv);
    fill(&mut c, "a", 8, 100, &Key::Anonymous);
    assert!(c.get("a0").is_some());
    c.set_auth(true);
    let r = ins(&mut c, "v2", 100, &vv);
    assert_eq!(
        r.evicted,
        vec!["a1".to_string()],
        "the anonymous key's least recently used, not the globally oldest v0"
    );
}

// ---------- share sizes ----------

#[test]
fn u4_share_sizes_and_scaling() {
    let c = auth_cache();
    assert_eq!(c.share(&p("alice")), 250);
    assert_eq!(c.share(&p("bob")), 250);
    assert_eq!(c.share(&Key::Anonymous), 500);
    assert_eq!(c.share(&Key::Host), 250);

    let mut c = open_cache();
    assert_eq!(c.share(&Key::Anonymous), 1000);
    fill(&mut c, "s", 10, 100, &Key::Anonymous);
    assert_eq!(c.key_bytes(&Key::Anonymous), 1000);

    let c = Cache::new(512 * 1024 * 1024, true);
    assert_eq!(c.share(&p("alice")), 128 * 1024 * 1024);
    assert_eq!(c.share(&Key::Anonymous), 256 * 1024 * 1024);
}

// ---------- drop and reset ----------

fn u5_dropping_a_sha_removes_its_entry_and_charge_and_leaves_a_ghost() {
    let mut c = auth_cache();
    let val = v(1);
    c.insert("x", val.clone(), 100, &p("alice"));
    ins(&mut c, "y", 100, &p("alice"));
    let released = c.drop_sha("x");
    assert!(released.iter().any(|r| Arc::ptr_eq(r, &val)));
    assert!(!c.contains("x") && c.is_ghost("x"));
    assert_eq!(c.retained_bytes(), 100);
    assert_eq!(c.key_bytes(&p("alice")), 100);
    assert_eq!(c.ghost_count(), 1);
    drop(val);
}

fn u5_dropping_a_sha_that_was_never_loaded_leaves_nothing_behind() {
    let mut c = auth_cache();
    let released = c.drop_sha("never");
    assert!(released.is_empty());
    assert!(!c.is_ghost("never") && !c.contains("never"));
    assert_eq!(c.ghost_count(), 0);
    assert!(matches!(c.classify("never", &p("alice")), Classified::FirstUse));
}

fn u5_dropping_a_pinned_sha_does_nothing() {
    let mut c = auth_cache();
    c.pin("runner", v(1), 300, "text/javascript");
    let released = c.drop_sha("runner");
    assert!(released.is_empty());
    assert!(c.is_pinned("runner") && c.contains("runner"));
    assert!(!c.is_ghost("runner"));
    assert_eq!(c.pinned_bytes(), 300);
}

fn u5_reset_removes_unpinned_entries_and_every_ghost_and_keeps_the_pins() {
    let mut c = open_cache();
    c.pin("runner", v(1), 300, "text/javascript");
    fill(&mut c, "s", 10, 100, &Key::Anonymous);
    for i in 0..5 {
        ins(&mut c, &format!("t{i}"), 100, &Key::Anonymous); // evicts s0..s4 into ghosts
    }
    c.drop_sha("t0");
    assert!(c.ghost_count() >= 6);
    c.reset();
    assert_eq!(c.entry_count(), 0);
    assert_eq!(c.retained_bytes(), 0);
    assert_eq!(c.key_bytes(&Key::Anonymous), 0);
    assert_eq!(c.ghost_count(), 0);
    assert!(!c.is_saturated());
    assert!(c.is_pinned("runner") && c.contains("runner"));
    assert_eq!(c.pinned_bytes(), 300);
    assert!(matches!(c.classify("s0", &Key::Anonymous), Classified::FirstUse), "a ghost is gone after reset");
}

// ---------- ghosts and the weak map ----------

#[test]
fn u5_drop_and_reset() {
    crate::tests::test_support::run_cases!(
        u5_dropping_a_sha_removes_its_entry_and_charge_and_leaves_a_ghost,
        u5_dropping_a_sha_that_was_never_loaded_leaves_nothing_behind,
        u5_dropping_a_pinned_sha_does_nothing,
        u5_reset_removes_unpinned_entries_and_every_ghost_and_keeps_the_pins,
    );
}

fn u6_an_entry_is_a_hit_an_evicted_or_dropped_sha_a_reload_and_an_unknown_sha_a_first_use() {
    let mut c = open_cache();
    let k = Key::Anonymous;
    fill(&mut c, "s", 10, 100, &k);
    assert!(matches!(c.classify("s9", &k), Classified::Hit(_)));
    ins(&mut c, "s10", 100, &k); // evicts s0
    assert!(matches!(c.classify("s0", &k), Classified::Reload));
    c.drop_sha("s5");
    assert!(matches!(c.classify("s5", &k), Classified::Reload));
    assert!(matches!(c.classify("unknown", &k), Classified::FirstUse));
}

fn u6_a_ghost_carries_no_charge_and_no_key() {
    let mut c = open_cache();
    let k = Key::Anonymous;
    fill(&mut c, "s", 10, 100, &k);
    ins(&mut c, "s10", 100, &k);
    assert!(c.is_ghost("s0") && !c.contains("s0"));
    assert_eq!(c.key_of("s0"), None);
    assert_eq!(c.retained_bytes(), 1000);
    assert_eq!(c.key_bytes(&k), 1000);
}

fn u6_a_value_nobody_holds_when_it_is_let_go_is_not_recorded_in_the_weak_map() {
    let mut c = open_cache();
    let _ = ins(&mut c, "x", 600, &Key::Anonymous); // the result, and so its clone, is dropped here
    let _ = ins(&mut c, "y", 600, &Key::Anonymous); // evicts x with no holder
    assert!(c.is_ghost("x"));
    assert_eq!(c.weak_count(), 0);
    assert!(matches!(c.classify("x", &Key::Anonymous), Classified::Reload));
}

fn u6_a_value_a_call_still_holds_is_recorded_and_revives_as_the_same_arc_recharged() {
    let mut c = auth_cache();
    let alice = p("alice");
    let held = v(9);
    c.insert("x", held.clone(), 600, &alice);
    let _ = ins(&mut c, "y", 600, &alice); // evicts x while `held` is alive
    assert_eq!(c.weak_count(), 1);
    assert!(!c.contains("x"));
    let Classified::Revive(r) = c.classify("x", &p("bob")) else { panic!("a held value must classify as a revive") };
    assert!(Arc::ptr_eq(&r.value, &held), "the same copy, not a second one");
    assert!(c.contains("x"));
    assert_eq!(c.key_of("x"), Some(p("bob")), "re-charged to the invoking key");
    assert_eq!(c.key_bytes(&p("bob")), 600);
    assert!(c.retained_bytes() <= c.bound());
}

fn u6_a_revive_makes_room_by_the_same_order_as_any_insert() {
    let mut c = auth_cache();
    let (a, vv) = (p("alice"), p("victim"));
    let held = v(9);
    c.insert("x", held.clone(), 300, &vv);
    fill(&mut c, "a", 7, 100, &a);
    let _ = ins(&mut c, "y", 100, &vv); // V holds 300, at its share: it evicts its own x
    assert!(!c.contains("x"));
    // V now holds 100, within its share; A holds 700, over: the revive takes A's least recently used.
    let Classified::Revive(r) = c.classify("x", &vv) else { panic!("a held value must revive") };
    // 800 of 1000 is in use and x needs 300, so one victim frees the 100 missing: eviction stops once it fits.
    assert_eq!(r.evicted, names(1, "a"));
    assert_eq!(c.key_bytes(&a), 600);
    assert_eq!(c.key_bytes(&vv), 400);
}

fn u6_a_value_dropped_by_every_holder_is_found_dead_removed_and_classifies_as_a_reload() {
    let mut c = open_cache();
    let held = v(9);
    c.insert("x", held.clone(), 600, &Key::Anonymous);
    let released = ins(&mut c, "y", 600, &Key::Anonymous);
    assert_eq!(c.weak_count(), 1);
    drop(held);
    drop(released);
    assert!(matches!(c.classify("x", &Key::Anonymous), Classified::Reload));
    assert_eq!(c.weak_count(), 0, "a dead Weak found on a lookup is removed");
}

fn u6_two_keys_reviving_one_sha_at_once_leave_one_entry_and_one_charge() {
    for _ in 0..50 {
        let mut c = auth_cache();
        let held = v(9);
        c.insert("x", held.clone(), 300, &p("alice"));
        let _ = ins(&mut c, "y", 800, &p("alice")); // evicts x; the test holds it
        let c = Arc::new(Mutex::new(c));
        let barrier = Arc::new(std::sync::Barrier::new(2));
        let handles: Vec<_> = ["bob", "carol"]
            .into_iter()
            .map(|who| {
                let (c, b) = (c.clone(), barrier.clone());
                std::thread::spawn(move || {
                    b.wait();
                    let r = c.lock().unwrap().classify("x", &p(who));
                    match r {
                        Classified::Revive(i) => i.value,
                        Classified::Hit(a) => a,
                        _ => panic!("a held value must come back as a revive or a hit"),
                    }
                })
            })
            .collect();
        for h in handles {
            assert!(Arc::ptr_eq(&h.join().unwrap(), &held));
        }
        let c = c.lock().unwrap();
        assert!(c.contains("x"));
        let owners = [p("bob"), p("carol")].iter().map(|k| c.key_bytes(k)).sum::<u64>();
        assert_eq!(owners, 300, "exactly one charge for x");
    }
}

/// Insert `count` shas of the whole bound each, holding every value, so each insert evicts the previous
/// one while a call (the test) still holds it.
fn hold_and_evict(c: &mut Cache, count: usize) -> Vec<Arc<D>> {
    let mut held = Vec::new();
    for i in 0..count {
        let r = ins(c, &format!("x{i}"), 100, &Key::Anonymous);
        held.push(r.value.clone());
    }
    held
}

fn u6_a_new_weak_past_the_cap_clears_the_oldest_live_one_when_none_is_dead() {
    let mut c = Cache::new(100, false);
    let held = hold_and_evict(&mut c, WEAK_CAP + 2); // x0..x1024 evicted (1025 recorded), x1025 resident
    assert_eq!(c.weak_count(), WEAK_CAP);
    assert!(matches!(c.classify("x0", &Key::Anonymous), Classified::Reload), "x0 was the oldest live one");
    assert!(matches!(c.classify("x1", &Key::Anonymous), Classified::Revive(_)), "x1 is still reusable");
    drop(held);
}

fn u6_a_new_weak_past_the_cap_clears_the_dead_ones_first() {
    let mut c = Cache::new(100, false);
    let mut held = hold_and_evict(&mut c, WEAK_CAP + 1); // x0..x1023 recorded, x1024 resident
    assert_eq!(c.weak_count(), WEAK_CAP);
    held.drain(0..10); // x0..x9 now dead
    let r = ins(&mut c, "extra", 100, &Key::Anonymous); // evicts x1024, held by `held`: needs a 1025th
    held.push(r.value.clone());
    assert_eq!(c.weak_count(), WEAK_CAP - 10 + 1, "the ten dead ones went, no live one did");
    assert!(matches!(c.classify("x0", &Key::Anonymous), Classified::Reload), "a cleared Weak is a reload");
    assert!(matches!(c.classify("x10", &Key::Anonymous), Classified::Revive(_)), "x10 is live and kept");
    drop(held);
}

fn u6_at_the_ghost_cap_the_cache_saturates_once_and_unknown_shas_become_reloads() {
    let mut c = Cache::new(100, false);
    let k = Key::Anonymous;
    for i in 0..=GHOST_CAP + 1 {
        let _ = ins(&mut c, &format!("{i:064x}"), 100, &k);
    }
    assert!(c.is_saturated());
    assert_eq!(c.ghost_count(), GHOST_CAP);
    assert_eq!(c.saturation_warnings(), 1);
    assert!(matches!(c.classify("never-seen", &k), Classified::Reload));
    let _ = ins(&mut c, "another", 100, &k);
    assert_eq!(c.saturation_warnings(), 1, "one warning, not one per eviction");
    c.reset();
    assert!(!c.is_saturated());
    assert_eq!(c.ghost_count(), 0);
    assert!(matches!(c.classify("never-seen", &k), Classified::FirstUse));
}

fn u6_while_saturated_a_held_value_is_still_recorded_and_revives() {
    let mut c = Cache::new(100, false);
    let k = Key::Anonymous;
    for i in 0..=GHOST_CAP + 1 {
        let _ = ins(&mut c, &format!("{i:064x}"), 100, &k);
    }
    assert!(c.is_saturated());
    let held = v(5);
    c.insert("held", held.clone(), 100, &k);
    let _ = ins(&mut c, "next", 100, &k); // evicts `held` while saturated
    assert_eq!(c.weak_count(), 1);
    let Classified::Revive(r) = c.classify("held", &k) else { panic!("saturation must not end reuse") };
    assert!(Arc::ptr_eq(&r.value, &held));
}

// ---------- an oversized entry ----------

#[test]
fn u9_oversized_and_exact_bound_entries() {
    let mut c = open_cache();
    fill(&mut c, "s", 3, 100, &Key::Anonymous);
    let big = v(4);
    let r = c.insert("big", big.clone(), 1500, &Key::Anonymous);
    assert!(Arc::ptr_eq(&r.value, &big), "the caller still gets its value");
    assert!(!r.kept);
    assert!(r.evicted.is_empty(), "nothing is evicted for an entry that cannot fit");
    assert!(!c.contains("big"));
    assert_eq!(c.retained_bytes(), 300);
    for s in names(3, "s") {
        assert!(c.contains(&s));
    }

    let mut c = open_cache();
    fill(&mut c, "s", 3, 100, &Key::Anonymous);
    let r = ins(&mut c, "full", 1000, &Key::Anonymous);
    assert!(r.kept);
    assert_eq!(r.evicted, names(3, "s"));
    assert_eq!(c.retained_bytes(), 1000);
}

// ---------- values handed back, keys shared ----------

fn an_insert_over_a_cached_or_pinned_sha_hands_the_callers_value_back_unreleased_inside() {
    let mut c = auth_cache();
    let cached = v(1);
    c.insert("x", cached.clone(), 100, &p("alice"));
    let mine = v(2);
    let r = c.insert("x", mine.clone(), 100, &p("bob"));
    assert!(Arc::ptr_eq(&r.value, &cached));
    assert!(r.released.iter().any(|a| Arc::ptr_eq(a, &mine)), "a hit hands the caller's copy back");
    c.pin("runner", v(3), 300, "text/javascript");
    let mine = v(4);
    let r = c.insert("runner", mine.clone(), 300, &p("bob"));
    assert!(r.released.iter().any(|a| Arc::ptr_eq(a, &mine)), "a pinned sha hands it back too");
}

fn a_pin_over_an_existing_sha_hands_back_what_it_lets_go() {
    let mut c = auth_cache();
    let first = v(1);
    c.pin("runner", first.clone(), 300, "text/javascript");
    let again = v(2);
    let released = c.pin("runner", again.clone(), 300, "text/x-python");
    assert!(released.iter().any(|a| Arc::ptr_eq(a, &again)));
    let entry = v(3);
    c.insert("e", entry.clone(), 100, &p("alice"));
    let released = c.pin("e", v(4), 100, "text/javascript");
    assert!(released.iter().any(|a| Arc::ptr_eq(a, &entry)), "the replaced entry comes back");
    assert_eq!(c.retained_bytes(), 0);
}

fn entries_of_one_key_share_one_interned_key_across_hits() {
    let mut c = auth_cache();
    let long = p(&"s".repeat(300 * 1024));
    ins(&mut c, "a", 100, &long);
    ins(&mut c, "b", 100, &long);
    // Two entries, the key state and the key index: one allocation, four owners.
    assert_eq!(c.key_refs("a"), Some(4));
    assert_eq!(c.key_refs("b"), Some(4));
    for _ in 0..10 {
        assert!(c.get("a").is_some());
        assert!(matches!(c.classify("b", &p("other")), Classified::Hit(_)));
    }
    assert_eq!(c.key_refs("a"), Some(4));
}

fn an_insert_that_evicts_many_hashes_the_inserting_key_a_fixed_number_of_times() {
    let mut c = open_cache();
    let long = p(&"s".repeat(300 * 1024));
    fill(&mut c, "s", 10, 100, &Key::Anonymous);
    let before = super::pre_cache::HASHES.with(|h| h.get());
    let r = ins(&mut c, "big", 1000, &long);
    let used = super::pre_cache::HASHES.with(|h| h.get()) - before;
    assert_eq!(r.evicted.len(), 10);
    assert!(used <= 3, "eviction hashed a key {used} times for 10 victims");
}

fn a_pinned_sha_classifies_as_a_hit() {
    let mut c = auth_cache();
    c.pin("runner", v(1), 300, "text/javascript");
    assert!(matches!(c.classify("runner", &p("alice")), Classified::Hit(_)));
}

fn step_one_is_rechecked_before_each_victim() {
    let mut c = auth_cache();
    let (a, b) = (p("alice"), p("bob"));
    fill(&mut c, "b", 7, 100, &b);
    fill(&mut c, "a", 3, 100, &a);
    // Alice holds 300 (over her 250): her first victim is her own; at 200 she is within it, so the
    // rest come from bob, who holds 700.
    let r = ins(&mut c, "big", 300, &a);
    assert_eq!(r.evicted, vec!["a0".to_string(), "b0".to_string(), "b1".to_string()]);
}

#[test]
fn u2_pins_outside_bound_and_unpin() {
    crate::tests::test_support::run_cases!(
        u2_a_pinned_entry_is_never_evicted_and_is_outside_the_bound,
        u2_a_pinned_entry_is_not_charged_to_any_share,
        u2_reset_keeps_pinned_entries_and_their_bytes,
        u2_inserting_a_pinned_sha_under_any_key_changes_nothing,
        u2_a_sha_pinned_for_two_languages_stays_pinned_until_both_have_moved,
        u2_unpinning_drops_the_entry_leaves_a_ghost_and_adds_no_retained_bytes,
        a_pinned_sha_classifies_as_a_hit,
    );
}

#[test]
fn u3_shares_borrowing_and_eviction_order() {
    crate::tests::test_support::run_cases!(
        u3_one_key_alone_may_borrow_the_whole_bound,
        u3_a_key_within_its_share_takes_from_the_key_over_its_share_even_when_that_one_used_it_last,
        u3_a_key_over_its_share_evicts_only_its_own_entries,
        u3_with_nobody_over_their_share_the_global_least_recently_used_goes,
        u3_configuring_auth_after_entries_exist_re_files_the_keys_over_their_new_share,
        step_one_is_rechecked_before_each_victim,
    );
}

#[test]
fn u6_ghosts_and_weak_revive_basics() {
    crate::tests::test_support::run_cases!(
        u6_an_entry_is_a_hit_an_evicted_or_dropped_sha_a_reload_and_an_unknown_sha_a_first_use,
        u6_a_ghost_carries_no_charge_and_no_key,
        u6_a_value_nobody_holds_when_it_is_let_go_is_not_recorded_in_the_weak_map,
        u6_a_value_a_call_still_holds_is_recorded_and_revives_as_the_same_arc_recharged,
        u6_a_revive_makes_room_by_the_same_order_as_any_insert,
        u6_a_value_dropped_by_every_holder_is_found_dead_removed_and_classifies_as_a_reload,
    );
}

#[test]
fn u6_weak_concurrency_caps_and_ghost_saturation() {
    crate::tests::test_support::run_cases!(
        u6_two_keys_reviving_one_sha_at_once_leave_one_entry_and_one_charge,
        u6_a_new_weak_past_the_cap_clears_the_oldest_live_one_when_none_is_dead,
        u6_a_new_weak_past_the_cap_clears_the_dead_ones_first,
        u6_at_the_ghost_cap_the_cache_saturates_once_and_unknown_shas_become_reloads,
        u6_while_saturated_a_held_value_is_still_recorded_and_revives,
    );
}

#[test]
fn release_handoff_and_interned_key_hashing() {
    crate::tests::test_support::run_cases!(
        an_insert_over_a_cached_or_pinned_sha_hands_the_callers_value_back_unreleased_inside,
        a_pin_over_an_existing_sha_hands_back_what_it_lets_go,
        entries_of_one_key_share_one_interned_key_across_hits,
        an_insert_that_evicts_many_hashes_the_inserting_key_a_fixed_number_of_times,
    );
}
