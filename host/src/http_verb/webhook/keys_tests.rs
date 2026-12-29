//! The webhook key cache (ADR-0161 D17): single-flight resolves on the blocking pool, the 30 s key
//! and 5 s negative lifetimes, the one-resolve-per-owner and four-permit bounds, the refresh after a
//! mismatch, and invalidation by every write path of the secrets mount.
//!
//! The cache answers with typed outcomes (`KeyRefusal`, `RefreshOutcome`); the verifier maps them to the
//! step-5 `503` and the audit reasons. Time is a `ManualClock` the cells advance. A cell holds a
//! resolve open on a latch and never sleeps to order events; each constant is pinned a millisecond
//! either side of its edge.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use super::keys::{wrap_for_boot, KeyCache, KeyId, KeyRefusal, OwnerTag, RefreshOutcome, ResolvedKey};
use crate::quota::{ManualClock, QuotaClock};
use crate::secrets::{InvalidatingBackend, SecretMeta, SecretsBackend};
use crate::tests::test_support::seal;
use std::collections::{HashMap, HashSet};
use std::io;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;
use zeroize::Zeroizing;

const A: OwnerTag = [0xa1; 16];
const B: OwnerTag = [0xb2; 16];
const SENTINEL_STR: &str = "WEBHOOK-KEY-SENTINEL-0123456789abcdef";
const SENTINEL: &[u8] = SENTINEL_STR.as_bytes();
const MS: Duration = Duration::from_millis(1);

// ---- a counting backend a cell can hold, fail or empty ----------------------------------------------

/// Parks a resolve until the cell releases it; stays open after.
#[derive(Default)]
struct Latch {
    st: Mutex<(bool, bool)>, // (entered, released)
    cv: Condvar,
}

impl Latch {
    fn park(&self) -> io::Result<()> {
        let mut g = self.st.lock().unwrap();
        g.0 = true;
        self.cv.notify_all();
        let deadline = std::time::Instant::now() + Duration::from_secs(30);
        while !g.1 {
            let left = deadline.saturating_duration_since(std::time::Instant::now());
            if left.is_zero() {
                return Err(io::Error::other("latch never released"));
            }
            g = self.cv.wait_timeout(g, left).unwrap().0;
        }
        Ok(())
    }

    fn release(&self) {
        self.st.lock().unwrap().1 = true;
        self.cv.notify_all();
    }

    /// Returns once a resolve is parked here.
    async fn entered(self: &Arc<Self>) {
        let l = self.clone();
        tokio::task::spawn_blocking(move || {
            let mut g = l.st.lock().unwrap();
            let deadline = std::time::Instant::now() + Duration::from_secs(10);
            while !g.0 {
                let left = deadline.saturating_duration_since(std::time::Instant::now());
                assert!(!left.is_zero(), "no resolve reached the held reference");
                g = l.cv.wait_timeout(g, left).unwrap().0;
            }
        })
        .await
        .unwrap();
    }
}

#[derive(Default)]
struct TestBackend {
    vals: Mutex<HashMap<String, Vec<u8>>>,
    /// The version of a key's value where it is not "1".
    versions: Mutex<HashMap<String, String>>,
    failing: Mutex<HashSet<String>>,
    holds: Mutex<HashMap<String, Arc<Latch>>>,
    /// Keys whose resolve reads the value first and parks after, so a write can land between.
    read_then_hold: Mutex<HashSet<String>>,
    panics: Mutex<HashSet<String>>,
    per_key: Mutex<HashMap<String, usize>>,
    total: AtomicUsize,
    puts: AtomicUsize,
    deletes: AtomicUsize,
}

impl TestBackend {
    fn with(pairs: &[(&str, &str)]) -> Arc<Self> {
        let b = Arc::new(Self::default());
        for (k, v) in pairs {
            b.vals.lock().unwrap().insert((*k).to_string(), v.as_bytes().to_vec());
        }
        b
    }
    fn set(&self, key: &str, v: &[u8]) {
        self.vals.lock().unwrap().insert(key.to_string(), v.to_vec());
    }
    fn set_version(&self, key: &str, version: &str, v: &[u8]) {
        self.set(key, v);
        self.versions.lock().unwrap().insert(key.to_string(), version.to_string());
    }
    fn fail(&self, key: &str) {
        self.failing.lock().unwrap().insert(key.to_string());
    }
    fn heal(&self, key: &str) {
        self.failing.lock().unwrap().remove(key);
    }
    fn remove(&self, key: &str) {
        self.vals.lock().unwrap().remove(key);
    }
    /// Park every resolve of `key` until the returned latch is released.
    fn hold(&self, key: &str) -> Arc<Latch> {
        let l = Arc::new(Latch::default());
        self.holds.lock().unwrap().insert(key.to_string(), l.clone());
        l
    }
    /// Like `hold`, but the resolve has already read the value when it parks.
    fn hold_after_read(&self, key: &str) -> Arc<Latch> {
        self.read_then_hold.lock().unwrap().insert(key.to_string());
        self.hold(key)
    }
    fn panic_on(&self, key: &str) {
        self.panics.lock().unwrap().insert(key.to_string());
    }
    fn calm(&self, key: &str) {
        self.panics.lock().unwrap().remove(key);
    }
    fn resolves(&self) -> usize {
        self.total.load(Ordering::SeqCst)
    }
    fn resolves_of(&self, key: &str) -> usize {
        self.per_key.lock().unwrap().get(key).copied().unwrap_or(0)
    }
}

/// `reference` at the version its record names in every cell that does not rotate it.
fn id(reference: &str) -> KeyId {
    at(reference, "1")
}

fn at(reference: &str, version: &str) -> KeyId {
    KeyId { reference: reference.to_string(), version: version.to_string() }
}

impl SecretsBackend for TestBackend {
    fn put(&self, key: &str, value: &[u8]) -> io::Result<SecretMeta> {
        self.puts.fetch_add(1, Ordering::SeqCst);
        self.set(key, value);
        Ok(SecretMeta { version: 1, created_at_unix: 0, updated_at_unix: 0 })
    }
    fn meta(&self, _key: &str) -> io::Result<Option<SecretMeta>> {
        Ok(None)
    }
    fn delete(&self, key: &str) -> io::Result<()> {
        self.deletes.fetch_add(1, Ordering::SeqCst);
        self.remove(key);
        Ok(())
    }
    fn resolve(&self, key: &str, version: &str) -> io::Result<Option<Zeroizing<Vec<u8>>>> {
        self.total.fetch_add(1, Ordering::SeqCst);
        *self.per_key.lock().unwrap().entry(key.to_string()).or_default() += 1;
        if self.versions.lock().unwrap().get(key).map_or("1", String::as_str) != version {
            return Ok(None);
        }
        if self.panics.lock().unwrap().contains(key) {
            panic!("backend panicked");
        }
        let latch = self.holds.lock().unwrap().get(key).cloned();
        if self.read_then_hold.lock().unwrap().contains(key) {
            let read = self.vals.lock().unwrap().get(key).map(|v| Zeroizing::new(v.clone()));
            if let Some(l) = latch {
                l.park()?;
            }
            return Ok(read);
        }
        if let Some(l) = latch {
            l.park()?;
        }
        if self.failing.lock().unwrap().contains(key) {
            return Err(io::Error::other("backend down"));
        }
        Ok(self.vals.lock().unwrap().get(key).map(|v| Zeroizing::new(v.clone())))
    }
    fn ping(&self) -> io::Result<()> {
        Ok(())
    }
    fn label(&self) -> &'static str {
        "key cache test backend"
    }
}

fn fixture(pairs: &[(&str, &str)]) -> (Arc<TestBackend>, Arc<ManualClock>, Arc<KeyCache>) {
    let backend = TestBackend::with(pairs);
    let clock = ManualClock::new();
    let inner: Arc<dyn SecretsBackend> = backend.clone();
    let clk: Arc<dyn QuotaClock> = clock.clone();
    (backend, clock, KeyCache::new(inner, clk))
}

fn bytes(k: &ResolvedKey) -> Vec<u8> {
    k.key.expose_bytes().to_vec()
}

fn ms(n: u64) -> Duration {
    Duration::from_millis(n)
}

fn secs(n: u64) -> Duration {
    Duration::from_secs(n)
}

/// Polls `cond` (no sleep orders anything here; it only waits for a blocking thread to finish).
async fn eventually(what: &str, cond: impl Fn() -> bool) {
    for _ in 0..5000 {
        if cond() {
            return;
        }
        tokio::time::sleep(MS).await;
    }
    panic!("timed out waiting for {what}");
}

async fn done<T>(h: tokio::task::JoinHandle<T>) -> T {
    tokio::time::timeout(secs(10), h).await.expect("task finished").expect("task joined")
}

fn spawn_lookup(
    c: &Arc<KeyCache>,
    o: OwnerTag,
    r: &'static str,
) -> tokio::task::JoinHandle<Result<ResolvedKey, KeyRefusal>> {
    let c = c.clone();
    tokio::spawn(async move { c.lookup(o, &id(r)).await })
}

// ---- single flight -------------------------------------------------------------------------------------

async fn fifty_concurrent_misses_for_one_reference_make_one_backend_call() {
    let (be, _clk, cache) = fixture(&[("ws/1/secrets/k", SENTINEL_STR)]);
    let latch = be.hold("ws/1/secrets/k");
    let tasks: Vec<_> = (0..50).map(|_| spawn_lookup(&cache, A, "ws/1/secrets/k")).collect();
    latch.entered().await;
    for _ in 0..50 {
        tokio::task::yield_now().await;
    }
    latch.release();
    for t in tasks {
        let k = done(t).await.expect("every caller gets the key");
        assert_eq!(bytes(&k), SENTINEL);
    }
    assert_eq!(be.resolves(), 1, "one resolve served all fifty");
}

// ---- the 30 s lifetime ---------------------------------------------------------------------------------

async fn a_key_serves_for_thirty_seconds_then_resolves_again() {
    let (be, clk, cache) = fixture(&[("r", "key-one-0123456789")]);
    let first = cache.lookup(A, &id("r")).await.expect("resolved");
    assert_eq!(be.resolves(), 1);
    clk.advance(ms(29_999));
    let again = cache.lookup(A, &id("r")).await.expect("cached");
    assert_eq!(be.resolves(), 1, "inside 30 s makes no call");
    assert_eq!(again.resolved_at, first.resolved_at, "a hit keeps the original resolve time");
    be.set("r", b"key-two-0123456789");
    clk.advance(2 * MS);
    let after = cache.lookup(A, &id("r")).await.expect("resolved again");
    assert_eq!(be.resolves(), 2, "just past 30 s makes one call");
    assert_eq!(bytes(&after), b"key-two-0123456789");
    assert!(after.resolved_at > first.resolved_at);
}

async fn sweep_drops_expired_entries_and_keeps_live_ones() {
    let (be, clk, cache) = fixture(&[("r", "key-one-0123456789"), ("bad", "")]);
    be.fail("bad");
    cache.lookup(A, &id("r")).await.expect("resolved");
    assert!(cache.lookup(B, &id("bad")).await.is_err());
    assert_eq!(cache.entry_count(), 2, "a key and a remembered failure");
    clk.advance(ms(4_999));
    cache.sweep(clk.now());
    assert_eq!(cache.entry_count(), 2, "nothing has expired");
    clk.advance(2 * MS);
    cache.sweep(clk.now());
    assert_eq!(cache.entry_count(), 1, "the failure is past 5 s");
    clk.advance(ms(25_000));
    cache.sweep(clk.now());
    assert_eq!(cache.entry_count(), 0, "the key is past 30 s");
    let _ = cache.lookup(A, &id("r")).await;
    assert_eq!(be.resolves_of("r"), 2, "a swept entry resolves again");
}

// ---- the 5 s negative lifetime -------------------------------------------------------------------------

async fn negative_is_remembered_for_five_seconds(make_bad: impl Fn(&TestBackend)) {
    let (be, clk, cache) = fixture(&[]);
    make_bad(&be);
    let first = cache.lookup(A, &id("r")).await.expect_err("no key");
    assert_eq!(first, KeyRefusal::SecretUnavailable);
    assert_eq!(first.audit_reason().as_str(), "secret-unavailable");
    assert_eq!(be.resolves(), 1);
    clk.advance(ms(4_999));
    assert_eq!(cache.lookup(A, &id("r")).await.expect_err("still remembered"), KeyRefusal::SecretUnavailable);
    assert_eq!(cache.lookup(B, &id("r")).await.expect_err("remembered for any owner"), KeyRefusal::SecretUnavailable);
    assert_eq!(be.resolves(), 1, "no call inside the window");
    clk.advance(2 * MS);
    assert_eq!(cache.lookup(A, &id("r")).await.expect_err("retried, still bad"), KeyRefusal::SecretUnavailable);
    assert_eq!(be.resolves(), 2, "one retry after the window");
    be.heal("r");
    be.set("r", b"key-one-0123456789");
    clk.advance(6 * secs(1));
    assert!(cache.lookup(A, &id("r")).await.is_ok(), "a recovered backend serves the key");
    assert_eq!(be.resolves(), 3);
}

async fn a_backend_error_is_remembered_for_five_seconds_then_retried() {
    negative_is_remembered_for_five_seconds(|be| be.fail("r")).await;
}

async fn an_empty_resolve_is_remembered_for_five_seconds_then_retried() {
    negative_is_remembered_for_five_seconds(|be| be.remove("r")).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn single_flight_lifetimes_and_negative_caching() {
    crate::tests::test_support::run_async_cases!(
        fifty_concurrent_misses_for_one_reference_make_one_backend_call,
        a_key_serves_for_thirty_seconds_then_resolves_again,
        sweep_drops_expired_entries_and_keeps_live_ones,
        a_backend_error_is_remembered_for_five_seconds_then_retried,
        an_empty_resolve_is_remembered_for_five_seconds_then_retried,
    );
}

// ---- one resolve per owner -----------------------------------------------------------------------------

async fn a_second_resolve_for_one_owner_is_refused_at_once_and_holds_no_permit() {
    let (be, _clk, cache) =
        fixture(&[("r1", "key-r1-0123456789ab"), ("r2", "key-r2-0123456789ab"), ("r3", "key-r3-0123456789ab")]);
    assert_eq!(cache.free_permits(), 4);
    let l1 = be.hold("r1");
    let first = spawn_lookup(&cache, A, "r1");
    l1.entered().await;
    assert_eq!(cache.free_permits(), 3, "the in-flight resolve holds one permit");

    let refused = tokio::time::timeout(secs(5), cache.lookup(A, &id("r2"))).await.expect("refused at once, not queued");
    assert_eq!(refused.expect_err("owner A already has a resolve in flight"), KeyRefusal::RateLimited);
    assert_eq!(KeyRefusal::RateLimited.audit_reason().as_str(), "rate-limited");
    assert_eq!(be.resolves_of("r2"), 0, "no backend call");
    assert_eq!(cache.free_permits(), 3, "no permit taken");

    let sharer = spawn_lookup(&cache, A, "r1");
    let other_owner = tokio::time::timeout(secs(5), cache.lookup(B, &id("r3")))
        .await
        .expect("B resolves in parallel")
        .expect("B's key");
    assert_eq!(bytes(&other_owner), b"key-r3-0123456789ab");

    l1.release();
    assert_eq!(bytes(&done(first).await.expect("A's R1")), b"key-r1-0123456789ab");
    assert_eq!(bytes(&done(sharer).await.expect("shares R1's resolve")), b"key-r1-0123456789ab");
    assert_eq!(be.resolves_of("r1"), 1, "one call served both R1 lookups");

    eventually("every permit back", || cache.free_permits() == 4).await;
    let next = cache.lookup(A, &id("r2")).await.expect("R2 resolves once R1's resolve ended");
    assert_eq!(bytes(&next), b"key-r2-0123456789ab");
    assert_eq!(be.resolves_of("r2"), 1);
}

// ---- four permits --------------------------------------------------------------------------------------

async fn a_fifth_owners_miss_waits_for_a_permit_and_then_proceeds() {
    let refs = ["p0", "p1", "p2", "p3"];
    let mut pairs: Vec<(&str, &str)> = refs.iter().map(|r| (*r, "held-key-0123456789")).collect();
    pairs.push(("p4", "fifth-key-0123456789"));
    let (be, _clk, cache) = fixture(&pairs);
    let latches: Vec<_> = refs.iter().map(|r| be.hold(r)).collect();
    let owners: [OwnerTag; 4] = [[1; 16], [2; 16], [3; 16], [4; 16]];
    let held: Vec<_> = refs.iter().zip(owners).map(|(r, o)| spawn_lookup(&cache, o, r)).collect();
    for l in &latches {
        l.entered().await;
    }
    assert_eq!(cache.free_permits(), 0);

    let mut fifth = spawn_lookup(&cache, [5; 16], "p4");
    assert!(tokio::time::timeout(ms(200), &mut fifth).await.is_err(), "the fifth waits, it is not refused");
    assert_eq!(be.resolves_of("p4"), 0, "no call before a permit frees");

    latches[0].release();
    let k = done(fifth).await.expect("it proceeds once a permit frees");
    assert_eq!(bytes(&k), b"fifth-key-0123456789");
    for l in &latches[1..] {
        l.release();
    }
    for h in held {
        done(h).await.expect("held lookups finish");
    }
    eventually("every permit back", || cache.free_permits() == 4).await;
}

// ---- the refresh after a mismatch ----------------------------------------------------------------------

async fn a_mismatch_on_an_old_key_refreshes_once_and_returns_the_rotated_key() {
    let (be, clk, cache) = fixture(&[("r", "old-key-0123456789ab")]);
    let old = cache.lookup(A, &id("r")).await.expect("resolved");
    clk.advance(ms(5_001));
    be.set("r", b"rotated-key-0123456789");
    match cache.refresh(A, &id("r"), old.resolved_at).await {
        RefreshOutcome::Refreshed(k) => {
            assert_eq!(bytes(&k), b"rotated-key-0123456789");
            assert!(k.resolved_at > old.resolved_at);
        }
        other => panic!("want a refreshed key, got {other:?}"),
    }
    assert_eq!(be.resolves(), 2, "one call");
    let served = cache.lookup(A, &id("r")).await.expect("cached");
    assert_eq!(bytes(&served), b"rotated-key-0123456789", "the refresh replaced the entry");
    assert_eq!(be.resolves(), 2);
}

async fn a_mismatch_on_a_key_under_five_seconds_old_is_final_and_makes_no_call() {
    let (be, clk, cache) = fixture(&[("r", "old-key-0123456789ab")]);
    let k = cache.lookup(A, &id("r")).await.expect("resolved");
    clk.advance(ms(4_999));
    be.set("r", b"rotated-key-0123456789");
    let out = cache.refresh(A, &id("r"), k.resolved_at).await;
    assert!(matches!(out, RefreshOutcome::Mismatch), "got {out:?}");
    assert_eq!(out.audit_reason(), Some("mismatch"));
    assert_eq!(be.resolves(), 1, "no call");
}

async fn failed_refresh_is_a_mismatch_and_spends_the_five_second_window(make_bad: impl Fn(&TestBackend)) {
    let (be, clk, cache) = fixture(&[("r", "old-key-0123456789ab")]);
    let old = cache.lookup(A, &id("r")).await.expect("resolved");
    clk.advance(ms(5_001));
    make_bad(&be);
    let first = cache.refresh(A, &id("r"), old.resolved_at).await;
    assert!(matches!(first, RefreshOutcome::Mismatch), "got {first:?}");
    assert_eq!(first.audit_reason(), Some("mismatch"));
    assert_eq!(be.resolves(), 2, "the failed attempt reached the backend once");
    clk.advance(ms(4_999));
    let flood = cache.refresh(A, &id("r"), old.resolved_at).await;
    assert!(matches!(flood, RefreshOutcome::Mismatch), "got {flood:?}");
    assert_eq!(be.resolves(), 2, "a refresh inside 5 s of the failed attempt makes no call");
    assert_eq!(
        bytes(&cache.lookup(A, &id("r")).await.expect("still cached")),
        b"old-key-0123456789ab",
        "the cached key serves out its 30 s"
    );
    assert_eq!(be.resolves(), 2);
    clk.advance(2 * MS);
    be.heal("r");
    be.set("r", b"rotated-key-0123456789");
    match cache.refresh(A, &id("r"), old.resolved_at).await {
        RefreshOutcome::Refreshed(k) => assert_eq!(bytes(&k), b"rotated-key-0123456789"),
        other => panic!("a refresh past the window resolves again, got {other:?}"),
    }
    assert_eq!(be.resolves(), 3);
}

async fn a_refresh_whose_resolve_fails_is_a_mismatch_and_counts_for_the_window() {
    failed_refresh_is_a_mismatch_and_spends_the_five_second_window(|be| be.fail("r")).await;
}

async fn a_refresh_whose_resolve_is_empty_is_a_mismatch_and_counts_for_the_window() {
    failed_refresh_is_a_mismatch_and_spends_the_five_second_window(|be| be.remove("r")).await;
}

async fn a_refresh_with_every_permit_held_is_refused_rate_limited_and_makes_no_call() {
    let (be, clk, cache) =
        fixture(&[("r", "old-key-0123456789ab"), ("h0", "x"), ("h1", "x"), ("h2", "x"), ("h3", "x")]);
    let k = cache.lookup(A, &id("r")).await.expect("resolved");
    clk.advance(ms(5_001));
    let hs = ["h0", "h1", "h2", "h3"];
    let latches: Vec<_> = hs.iter().map(|r| be.hold(r)).collect();
    let held: Vec<_> = hs.iter().enumerate().map(|(i, r)| spawn_lookup(&cache, [10 + i as u8; 16], r)).collect();
    for l in &latches {
        l.entered().await;
    }
    assert_eq!(cache.free_permits(), 0);
    let out =
        tokio::time::timeout(secs(5), cache.refresh(A, &id("r"), k.resolved_at)).await.expect("refused, not queued");
    assert!(matches!(out, RefreshOutcome::RateLimited), "got {out:?}");
    assert_eq!(out.audit_reason(), Some("rate-limited"));
    assert_eq!(be.resolves_of("r"), 1, "no call");
    for l in &latches {
        l.release();
    }
    for h in held {
        done(h).await.expect("ok");
    }
}

async fn concurrent_refreshes_for_one_reference_make_one_call_between_them() {
    let (be, clk, cache) = fixture(&[("r", "old-key-0123456789ab")]);
    let old = cache.lookup(A, &id("r")).await.expect("resolved");
    clk.advance(ms(5_001));
    be.set("r", b"rotated-key-0123456789");
    let latch = be.hold("r");
    let stale = old.resolved_at;
    let tasks: Vec<_> = (0..10)
        .map(|_| {
            let c = cache.clone();
            tokio::spawn(async move { c.refresh(A, &id("r"), stale).await })
        })
        .collect();
    latch.entered().await;
    for _ in 0..50 {
        tokio::task::yield_now().await;
    }
    latch.release();
    for t in tasks {
        match done(t).await {
            RefreshOutcome::Refreshed(k) => assert_eq!(bytes(&k), b"rotated-key-0123456789"),
            other => panic!("every refresher gets the rotated key, got {other:?}"),
        }
    }
    assert_eq!(be.resolves(), 2, "the first lookup and one shared refresh");
}

// ---- a write that lands while a resolve is in flight ---------------------------------------------------

async fn a_lookup_started_after_a_mount_write_is_never_served_the_pre_write_key() {
    let (be, _clk, cache) = fixture(&[("r", "old-key-0123456789ab")]);
    let inner: Arc<dyn SecretsBackend> = be.clone();
    let dec = InvalidatingBackend::new(inner, cache.clone());
    let latch = be.hold_after_read("r");
    let first = spawn_lookup(&cache, A, "r");
    latch.entered().await;
    dec.put("r", b"new-key-0123456789ab").expect("the write lands while the resolve holds the old value");
    let later: Vec<_> = [B, [3; 16], [4; 16]].into_iter().map(|o| spawn_lookup(&cache, o, "r")).collect();
    for _ in 0..50 {
        tokio::task::yield_now().await;
    }
    latch.release();
    for t in later {
        let k = done(t).await.expect("served");
        assert_eq!(bytes(&k), b"new-key-0123456789ab", "a lookup begun after the write returned sees the written key");
    }
    let k = done(first).await.expect("the starter is served the written key too");
    assert_eq!(bytes(&k), b"new-key-0123456789ab");
    assert_eq!(be.resolves(), 2, "the poisoned resolve and one shared fresh one");
    assert_eq!(bytes(&cache.lookup(A, &id("r")).await.expect("cached")), b"new-key-0123456789ab");
    assert_eq!(be.resolves(), 2, "the fresh result was cached");
}

async fn a_refresh_started_after_a_mount_write_is_never_served_the_pre_write_key() {
    let (be, clk, cache) = fixture(&[("r", "old-key-0123456789ab")]);
    let inner: Arc<dyn SecretsBackend> = be.clone();
    let dec = InvalidatingBackend::new(inner, cache.clone());
    let stale = clk.now();
    clk.advance(secs(6));
    let latch = be.hold_after_read("r");
    let first = spawn_lookup(&cache, A, "r");
    latch.entered().await;
    dec.put("r", b"new-key-0123456789ab").expect("put");
    let c = cache.clone();
    let refresher = tokio::spawn(async move { c.refresh(B, &id("r"), stale).await });
    for _ in 0..50 {
        tokio::task::yield_now().await;
    }
    latch.release();
    match done(refresher).await {
        RefreshOutcome::Refreshed(k) => assert_eq!(bytes(&k), b"new-key-0123456789ab"),
        other => panic!("want the written key, got {other:?}"),
    }
    assert_eq!(bytes(&done(first).await.expect("served")), b"new-key-0123456789ab");
}

// ---- one memory of failures ----------------------------------------------------------------------------

async fn a_failed_lookup_then_a_refresh_inside_five_seconds_makes_one_backend_call() {
    let (be, clk, cache) = fixture(&[]);
    be.fail("r");
    let stale = clk.now();
    clk.advance(secs(6));
    assert_eq!(cache.lookup(A, &id("r")).await.expect_err("down"), KeyRefusal::SecretUnavailable);
    assert_eq!(be.resolves(), 1);
    clk.advance(ms(4_999));
    let out = cache.refresh(A, &id("r"), stale).await;
    assert!(matches!(out, RefreshOutcome::Mismatch), "got {out:?}");
    assert_eq!(be.resolves(), 1, "the refresh shares the lookup's failure window");
}

async fn a_failed_refresh_then_a_lookup_inside_five_seconds_makes_one_backend_call() {
    let (be, clk, cache) = fixture(&[("r", "old-key-0123456789ab")]);
    let old = cache.lookup(A, &id("r")).await.expect("resolved");
    clk.advance(secs(28));
    be.fail("r");
    assert!(matches!(cache.refresh(A, &id("r"), old.resolved_at).await, RefreshOutcome::Mismatch));
    assert_eq!(be.resolves(), 2);
    clk.advance(ms(2_001));
    assert_eq!(
        cache.lookup(A, &id("r")).await.expect_err("expired key, failure remembered"),
        KeyRefusal::SecretUnavailable
    );
    assert_eq!(be.resolves(), 2, "the lookup shares the refresh's failure window");
    clk.advance(ms(3_000));
    be.heal("r");
    assert!(cache.lookup(A, &id("r")).await.is_ok());
    assert_eq!(be.resolves(), 3, "one retry after the window");
}

// ---- the refresh path's owner bound --------------------------------------------------------------------

async fn a_refresh_for_an_owner_with_a_resolve_in_flight_is_refused_at_once() {
    let (be, clk, cache) = fixture(&[("r1", "old-key-0123456789ab"), ("r2", "key-r2-0123456789ab")]);
    let old = cache.lookup(A, &id("r1")).await.expect("resolved");
    clk.advance(ms(5_001));
    let l2 = be.hold("r2");
    let held = spawn_lookup(&cache, A, "r2");
    l2.entered().await;
    assert_eq!(cache.free_permits(), 3);
    let out =
        tokio::time::timeout(secs(5), cache.refresh(A, &id("r1"), old.resolved_at)).await.expect("refused, not queued");
    assert!(matches!(out, RefreshOutcome::RateLimited), "got {out:?}");
    assert_eq!(be.resolves_of("r1"), 1, "no call");
    assert_eq!(cache.free_permits(), 3, "no permit taken");
    l2.release();
    done(held).await.expect("ok");
}

// ---- expired entries -----------------------------------------------------------------------------------

async fn a_lookup_that_hits_an_expired_entry_drops_it_before_any_fill() {
    let (be, clk, cache) = fixture(&[("r1", "old-key-0123456789ab"), ("r2", "key-r2-0123456789ab")]);
    cache.lookup(A, &id("r1")).await.expect("resolved");
    assert_eq!(cache.entry_count(), 1);
    clk.advance(ms(30_001));
    let l2 = be.hold("r2");
    let held = spawn_lookup(&cache, A, "r2");
    l2.entered().await;
    assert_eq!(cache.lookup(A, &id("r1")).await.expect_err("owner busy"), KeyRefusal::RateLimited);
    assert_eq!(cache.entry_count(), 0, "the expired key is gone, not left for the sweep");
    l2.release();
    done(held).await.expect("ok");
}

// ---- the other invalidation and failure paths ----------------------------------------------------------

async fn a_put_through_the_decorator_drops_a_remembered_failure() {
    let (be, _clk, cache) = fixture(&[]);
    be.fail("r");
    let inner: Arc<dyn SecretsBackend> = be.clone();
    let dec = InvalidatingBackend::new(inner, cache.clone());
    assert!(cache.lookup(A, &id("r")).await.is_err());
    be.heal("r");
    dec.put("r", b"fresh-key-0123456789").expect("put");
    let k = cache.lookup(A, &id("r")).await.expect("the put cleared the remembered failure");
    assert_eq!(bytes(&k), b"fresh-key-0123456789");
    assert_eq!(be.resolves(), 2);
}

async fn invalidate_clears_a_failed_refreshs_window() {
    let (be, clk, cache) = fixture(&[("r", "old-key-0123456789ab")]);
    let old = cache.lookup(A, &id("r")).await.expect("resolved");
    clk.advance(ms(5_001));
    be.fail("r");
    assert!(matches!(cache.refresh(A, &id("r"), old.resolved_at).await, RefreshOutcome::Mismatch));
    assert_eq!(be.resolves(), 2);
    be.heal("r");
    be.set("r", b"rotated-key-0123456789");
    cache.invalidate("r");
    assert!(
        matches!(cache.refresh(A, &id("r"), old.resolved_at).await, RefreshOutcome::Refreshed(_)),
        "the write reopened the refresh"
    );
    assert_eq!(be.resolves(), 3);
}

async fn a_backend_that_panics_in_resolve_frees_the_permit_and_the_owner_and_is_remembered() {
    let (be, clk, cache) = fixture(&[("bad", "x"), ("r2", "key-r2-0123456789ab")]);
    be.panic_on("bad");
    assert_eq!(
        cache.lookup(A, &id("bad")).await.expect_err("a panic is a failed resolve"),
        KeyRefusal::SecretUnavailable
    );
    eventually("every permit back", || cache.free_permits() == 4).await;
    assert_eq!(cache.lookup(A, &id("bad")).await.expect_err("remembered"), KeyRefusal::SecretUnavailable);
    assert_eq!(be.resolves_of("bad"), 1, "the failure is remembered for 5 s");
    let k = cache.lookup(A, &id("r2")).await.expect("the owner's slot is free");
    assert_eq!(bytes(&k), b"key-r2-0123456789ab");
    clk.advance(ms(5_001));
    be.calm("bad");
    assert!(cache.lookup(A, &id("bad")).await.is_ok(), "the next lookup resolves");
    assert_eq!(be.resolves_of("bad"), 2);
}

// ---- the version is part of the key --------------------------------------------------------------------

/// Another node rotated the secret: this cache hears of it only through the version the record now names.
async fn a_kept_key_never_serves_another_version_of_its_name() {
    let (be, _clk, cache) = fixture(&[("r", "key-one-0123456789")]);
    cache.lookup(A, &at("r", "1")).await.expect("resolved");
    be.set_version("r", "2", b"key-two-0123456789");
    let k = cache.lookup(A, &at("r", "2")).await.expect("resolved at once, inside the first key's 30 s");
    assert_eq!(bytes(&k), b"key-two-0123456789");
    assert_eq!(be.resolves(), 2);
    assert_eq!(bytes(&cache.lookup(A, &at("r", "2")).await.expect("cached")), b"key-two-0123456789");
    assert_eq!(be.resolves(), 2, "the new version is kept under its own id");
}

/// A reset or a failed write left a value behind, and the record names a version it does not have.
async fn a_value_of_another_version_is_no_value() {
    let (be, _clk, cache) = fixture(&[("r", "left-behind-0123456789")]);
    assert_eq!(cache.lookup(A, &at("r", "9")).await.expect_err("no such version"), KeyRefusal::SecretUnavailable);
    be.set_version("r", "9", b"key-nine-0123456789");
    // The remembered failure is that version's own: it hides neither another version nor another name.
    be.set_version("r", "10", b"key-ten-0123456789");
    assert!(cache.lookup(A, &at("r", "10")).await.is_ok());
}

async fn a_write_drops_every_version_of_its_name() {
    let (be, _clk, cache) = fixture(&[("r", "key-one-0123456789"), ("other", "other-key-0123456789")]);
    cache.lookup(A, &at("r", "1")).await.expect("resolved");
    be.set_version("r", "2", b"key-two-0123456789");
    cache.lookup(A, &at("r", "2")).await.expect("resolved");
    cache.lookup(A, &id("other")).await.expect("resolved");
    assert_eq!(cache.entry_count(), 3);
    cache.invalidate("r");
    assert_eq!(cache.entry_count(), 1, "both versions of R are gone, the other name is not");
}

#[tokio::test(flavor = "multi_thread")]
async fn versions_of_one_name_are_kept_apart() {
    crate::tests::test_support::run_async_cases!(
        a_kept_key_never_serves_another_version_of_its_name,
        a_value_of_another_version_is_no_value,
        a_write_drops_every_version_of_its_name,
    );
}

// ---- a dropped request ---------------------------------------------------------------------------------

async fn a_dropped_lookup_leaves_its_permit_held_and_still_fills_the_cache() {
    let (be, _clk, cache) = fixture(&[("r", "key-0123456789abcdef")]);
    let latch = be.hold("r");
    let t = spawn_lookup(&cache, A, "r");
    latch.entered().await;
    t.abort();
    let _ = t.await;
    for _ in 0..20 {
        tokio::task::yield_now().await;
    }
    assert_eq!(cache.free_permits(), 3, "the permit stays with the blocking resolve");
    latch.release();
    eventually("the permit back after the resolve ended", || cache.free_permits() == 4).await;
    eventually("the result filling the cache", || cache.entry_count() == 1).await;
    let k = cache.lookup(A, &id("r")).await.expect("served from the fill");
    assert_eq!(bytes(&k), b"key-0123456789abcdef");
    assert_eq!(be.resolves(), 1, "no second call");
}

// ---- invalidation --------------------------------------------------------------------------------------

async fn a_put_or_delete_through_the_decorator_drops_the_references_entry() {
    let (be, _clk, cache) = fixture(&[("r", "key-one-0123456789"), ("other", "other-key-0123456789")]);
    let inner: Arc<dyn SecretsBackend> = be.clone();
    let dec = InvalidatingBackend::new(inner, cache.clone());
    cache.lookup(A, &id("r")).await.expect("resolved");
    cache.lookup(B, &id("other")).await.expect("resolved");
    assert_eq!(be.resolves(), 2);

    dec.put("r", b"key-two-0123456789").expect("put passes through");
    assert_eq!(be.puts.load(Ordering::SeqCst), 1, "the write reached the inner backend");
    let k = cache.lookup(A, &id("r")).await.expect("resolved");
    assert_eq!(be.resolves(), 3, "the put dropped R's entry");
    assert_eq!(bytes(&k), b"key-two-0123456789");
    cache.lookup(B, &id("other")).await.expect("cached");
    assert_eq!(be.resolves(), 3, "another reference's entry is untouched");

    dec.delete("r").expect("delete passes through");
    assert_eq!(be.deletes.load(Ordering::SeqCst), 1);
    assert_eq!(cache.lookup(A, &id("r")).await.expect_err("gone"), KeyRefusal::SecretUnavailable);
    assert_eq!(be.resolves(), 4, "the delete dropped R's entry");
}

async fn a_delete_through_the_decorator_drops_a_remembered_failure_too() {
    let (be, _clk, cache) = fixture(&[]);
    be.fail("r");
    let inner: Arc<dyn SecretsBackend> = be.clone();
    let dec = InvalidatingBackend::new(inner, cache.clone());
    assert!(cache.lookup(A, &id("r")).await.is_err());
    assert!(cache.lookup(A, &id("r")).await.is_err());
    assert_eq!(be.resolves(), 1, "the failure is remembered");
    dec.delete("r").expect("delete");
    assert!(cache.lookup(A, &id("r")).await.is_err());
    assert_eq!(be.resolves(), 2, "the delete cleared the remembered failure");
}

/// The mount's own write path (a data-plane PUT then DELETE) invalidates when the backend is wrapped the
/// way boot wraps it.
async fn the_mounts_put_and_delete_invalidate_through_the_boot_wrapping() {
    use crate::tests::grants_tests::{token, SECRET};
    use axum::body::Body;
    use axum::http::{header, Request};
    use tower::ServiceExt;

    const MOUNT: &str = "ws/{ws}/secrets/{name}";
    const REF: &str = "ws/1/secrets/hook-key";
    let dir = tempfile::tempdir().expect("tempdir");
    let file = crate::secrets::FileSecretsBackend::open(dir.path().join("secrets.json")).expect("file backend");
    let counting = Arc::new(CountingResolves { inner: file, resolves: AtomicUsize::new(0) });
    let (wired, cache) = wrap_for_boot(counting.clone());

    let store = Arc::new(crate::store::MemStore::new());
    let mut exec = crate::wasm_exec::WasmtimeExecutor::new(store).expect("executor");
    exec.set_secrets_mount_pattern(Some(MOUNT.to_string()));
    exec.set_secrets_backend(wired.clone());
    let st = crate::tests::http_tests::mk_state(Arc::new(exec), Some(SECRET.to_vec()), Default::default());
    let st = crate::tests::http_tests::with_secrets(st, MOUNT, wired);
    let tok = token("alice");

    let delete = || {
        let st = st.clone();
        let tok = tok.clone();
        async move {
            let req = Request::builder()
                .method("DELETE")
                .uri(format!("/act/{REF}"))
                .header(header::HOST, "localhost")
                .header(header::AUTHORIZATION, format!("Bearer {tok}"))
                .body(Body::empty())
                .expect("request");
            let resp = crate::build_router(st, Vec::new()).oneshot(req).await.expect("response");
            resp.status()
        }
    };

    let put1 = seal(&st, Some(&tok), REF, "first-key-0123456789abcdef").await.0;
    assert!(put1.is_success(), "setup: the mount accepted the write: {put1}");
    let k1 = cache.lookup(A, &id(REF)).await.expect("resolved");
    assert_eq!(bytes(&k1), b"first-key-0123456789abcdef");
    cache.lookup(A, &id(REF)).await.expect("cached");
    let after_fill = counting.resolves.load(Ordering::SeqCst);
    assert_eq!(after_fill, 1, "the second lookup was served from the cache");

    let put2 = seal(&st, Some(&tok), REF, "second-key-0123456789abcdef").await.0;
    assert!(put2.is_success(), "setup: the rotation was accepted: {put2}");
    let k2 = cache.lookup(A, &at(REF, "2")).await.expect("resolved");
    assert_eq!(counting.resolves.load(Ordering::SeqCst), 2, "the mount's value write dropped the entry");
    assert_eq!(bytes(&k2), b"second-key-0123456789abcdef");

    let del = delete().await;
    assert!(del.is_success(), "setup: the mount accepted the delete: {del}");
    assert_eq!(cache.lookup(A, &at(REF, "2")).await.expect_err("purged"), KeyRefusal::SecretUnavailable);
    assert_eq!(counting.resolves.load(Ordering::SeqCst), 3, "the mount's DELETE dropped the entry");
}

/// A file backend that counts resolves, so a cell sees which lookups reached it.
struct CountingResolves {
    inner: crate::secrets::FileSecretsBackend,
    resolves: AtomicUsize,
}

impl SecretsBackend for CountingResolves {
    fn put(&self, key: &str, value: &[u8]) -> io::Result<SecretMeta> {
        self.inner.put(key, value)
    }
    fn meta(&self, key: &str) -> io::Result<Option<SecretMeta>> {
        self.inner.meta(key)
    }
    fn delete(&self, key: &str) -> io::Result<()> {
        self.inner.delete(key)
    }
    fn resolve(&self, key: &str, version: &str) -> io::Result<Option<Zeroizing<Vec<u8>>>> {
        self.resolves.fetch_add(1, Ordering::SeqCst);
        self.inner.resolve(key, version)
    }
    fn ping(&self) -> io::Result<()> {
        self.inner.ping()
    }
    fn label(&self) -> &'static str {
        "counting file backend"
    }
}

/// The server's boot path must wrap through the same function the cell above uses; a cache the real
/// mount never invalidates would serve a rotated or deleted key for 30 s.
#[test]
fn the_server_boot_wraps_the_configured_backend_with_the_invalidating_decorator() {
    let serve = include_str!("../../server/serve.rs");
    assert!(serve.contains("wrap_for_boot("), "serve() hands the configured backend through keys::wrap_for_boot, so the mount and the cache share one wrapped backend");
}

// ---- no secret bytes leak ------------------------------------------------------------------------------

async fn no_debug_output_or_error_text_carries_key_bytes() {
    let (be, clk, cache) = fixture(&[("r", SENTINEL_STR), ("bad", "")]);
    be.fail("bad");
    let k = cache.lookup(A, &id("r")).await.expect("resolved");
    let refusal = cache.lookup(A, &id("bad")).await.expect_err("unavailable");
    clk.advance(ms(5_001));
    be.set("r", SENTINEL);
    let refreshed = cache.refresh(A, &id("r"), k.resolved_at).await;
    let shown = [
        format!("{cache:?}"),
        format!("{k:?}"),
        format!("{refusal:?}"),
        refusal.audit_reason().as_str().to_string(),
        format!("{refreshed:?}"),
        format!("{:?}", cache.lookup(A, &id("bad")).await),
    ];
    let needle = SENTINEL_STR;
    for text in &shown {
        assert!(!text.contains(needle), "key bytes in {text}");
        assert!(!text.contains("WEBHOOK-KEY"), "part of the key in {text}");
    }
}

// ---- permit and owner slot are back before a waiter wakes ----------------------------------------------

/// Records, at each verdict send, (free permits, owner slot still held).
fn probe(cache: &Arc<KeyCache>) -> Arc<Mutex<Vec<(usize, bool)>>> {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let s = seen.clone();
    cache.probe_verdicts(Arc::new(move |free, held| s.lock().unwrap().push((free, held))));
    seen
}

fn assert_released_at_every_wake(seen: &Arc<Mutex<Vec<(usize, bool)>>>, what: &str) {
    let seen = seen.lock().unwrap().clone();
    assert!(!seen.is_empty(), "{what}: the probe never fired, so the cell checks nothing");
    for (free, held) in seen {
        assert_eq!(free, 4, "{what}: the resolve's permit was still held when the verdict woke its waiters");
        assert!(!held, "{what}: the owner's slot was still held when the verdict woke its waiters");
    }
}

async fn a_successful_resolve_returns_its_permit_before_it_wakes_a_waiter() {
    let (_be, _clk, cache) = fixture(&[("r", "key-0123456789abcdef")]);
    let seen = probe(&cache);
    cache.lookup(A, &id("r")).await.expect("resolved");
    assert_released_at_every_wake(&seen, "success");
    assert_eq!(cache.free_permits(), 4);
}

async fn a_failed_resolve_returns_its_permit_before_it_wakes_a_waiter() {
    let (be, _clk, cache) = fixture(&[("r", "key-0123456789abcdef")]);
    be.fail("r");
    let seen = probe(&cache);
    assert_eq!(cache.lookup(A, &id("r")).await.expect_err("failed"), KeyRefusal::SecretUnavailable);
    assert_released_at_every_wake(&seen, "failure");
    assert_eq!(cache.free_permits(), 4);
}

async fn a_panicking_resolve_returns_its_permit_before_it_wakes_a_waiter() {
    let (be, _clk, cache) = fixture(&[("bad", "x")]);
    be.panic_on("bad");
    let seen = probe(&cache);
    assert_eq!(
        cache.lookup(A, &id("bad")).await.expect_err("a panic is a failed resolve"),
        KeyRefusal::SecretUnavailable
    );
    assert_released_at_every_wake(&seen, "panic");
    assert_eq!(cache.free_permits(), 4);
}

async fn a_refresh_returns_its_permit_before_it_wakes_a_waiter() {
    let (_be, clk, cache) = fixture(&[("r", "old-key-0123456789ab")]);
    let old = cache.lookup(A, &id("r")).await.expect("resolved");
    clk.advance(ms(5_001));
    let seen = probe(&cache);
    cache.refresh(A, &id("r"), old.resolved_at).await;
    assert_released_at_every_wake(&seen, "refresh");
    assert_eq!(cache.free_permits(), 4);
}

#[tokio::test(flavor = "multi_thread")]
async fn owner_and_permit_bounds() {
    crate::tests::test_support::run_async_cases!(
        a_second_resolve_for_one_owner_is_refused_at_once_and_holds_no_permit,
        a_fifth_owners_miss_waits_for_a_permit_and_then_proceeds,
        a_refresh_for_an_owner_with_a_resolve_in_flight_is_refused_at_once,
        a_refresh_with_every_permit_held_is_refused_rate_limited_and_makes_no_call,
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn refresh_after_mismatch_and_concurrency() {
    crate::tests::test_support::run_async_cases!(
        a_mismatch_on_an_old_key_refreshes_once_and_returns_the_rotated_key,
        a_mismatch_on_a_key_under_five_seconds_old_is_final_and_makes_no_call,
        a_refresh_whose_resolve_fails_is_a_mismatch_and_counts_for_the_window,
        a_refresh_whose_resolve_is_empty_is_a_mismatch_and_counts_for_the_window,
        concurrent_refreshes_for_one_reference_make_one_call_between_them,
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn inflight_mount_write_isolation() {
    crate::tests::test_support::run_async_cases!(
        a_lookup_started_after_a_mount_write_is_never_served_the_pre_write_key,
        a_refresh_started_after_a_mount_write_is_never_served_the_pre_write_key,
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn shared_failure_memory_and_expired_drop() {
    crate::tests::test_support::run_async_cases!(
        a_failed_lookup_then_a_refresh_inside_five_seconds_makes_one_backend_call,
        a_failed_refresh_then_a_lookup_inside_five_seconds_makes_one_backend_call,
        a_lookup_that_hits_an_expired_entry_drops_it_before_any_fill,
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn invalidation_and_decorator_paths() {
    crate::tests::test_support::run_async_cases!(
        a_put_through_the_decorator_drops_a_remembered_failure,
        invalidate_clears_a_failed_refreshs_window,
        a_put_or_delete_through_the_decorator_drops_the_references_entry,
        a_delete_through_the_decorator_drops_a_remembered_failure_too,
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn panic_recovery_and_dropped_lookup() {
    crate::tests::test_support::run_async_cases!(
        a_backend_that_panics_in_resolve_frees_the_permit_and_the_owner_and_is_remembered,
        a_dropped_lookup_leaves_its_permit_held_and_still_fills_the_cache,
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn mount_boot_wrapping_and_no_secret_leak() {
    crate::tests::test_support::run_async_cases!(
        the_mounts_put_and_delete_invalidate_through_the_boot_wrapping,
        no_debug_output_or_error_text_carries_key_bytes,
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn permit_and_owner_slot_returned_before_waking_waiter() {
    crate::tests::test_support::run_async_cases!(
        a_successful_resolve_returns_its_permit_before_it_wakes_a_waiter,
        a_failed_resolve_returns_its_permit_before_it_wakes_a_waiter,
        a_panicking_resolve_returns_its_permit_before_it_wakes_a_waiter,
        a_refresh_returns_its_permit_before_it_wakes_a_waiter,
    );
}
