//! The parent's artifact accessor (ADR-0180 D1, D2, D6): given a sha, the parent serves a worker the component's
//! cache entry re-tagged under a per-boot key K_b, never under the cache key K, compiling through its own
//! scheduler and compile child on a miss. Real compile child, real disk cache, real scheduler.
//!
//! The API is in `compile_cache/artifact.rs`.
//!
//! Child spawns are counted by the stub child script itself (`COUNT`), so "no compile" does not rest on the
//! server's own counter.
//!
//! Run with `cargo test -p restactd --lib artifact_accessor`.
#![allow(clippy::disallowed_methods)] // test code compiles fixtures directly (ADR-0119 D1 pins production code)
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::io;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Barrier, Mutex};
use std::time::{Duration, Instant};

use restact_cwasm::{open, reseal, CacheKey, Error, Fingerprint};
use sha2::{Digest, Sha256};

use crate::compile_cache::artifact::{Answer, ArtifactServer, AskClass, SETTLED_AFTER};
use crate::compile_cache::lazy::{LazyCompiler, Negative};
use crate::compile_cache::sched::{LazyNegativeCache, Lease, Scheduler};
use crate::compile_cache::CompileCache;
use crate::compile_child::{ChildConfig, Class};
use crate::tests::compile_deploy_tests::{read_lines, wat_unique, SLOW_CPU};
use crate::tests::compile_lazy_tests::stub_exe;
use crate::wasm_exec::component_charge::CensusPolicy;

const STORED_DETAIL: &str = "the stored component could not be compiled within this host's compile limits";

struct Rig {
    child_dir: tempfile::TempDir,
    home: tempfile::TempDir,
    lazy: LazyCompiler,
    cache: Arc<CompileCache>,
    sched: Arc<Scheduler>,
}

fn rig(slots: usize) -> Rig {
    let home = tempfile::tempdir().unwrap();
    let root = home.path().join("cc");
    let lookup = move |k: &str| (k == "RESTACT_COMPILE_CACHE_DIR").then(|| root.to_string_lossy().into_owned());
    let cfg = crate::compile_cache::CompileCacheConfig::resolve(lookup)
        .expect("not fatal")
        .expect("a fresh root enables the cache");
    // The child's own engine settings, so its fingerprint is the cache's.
    let engine = crate::compile_child::child_engine(false).expect("engine");
    let cache = Arc::new(CompileCache::for_engine(cfg, &engine));
    let child_dir = tempfile::tempdir().unwrap();
    let child =
        ChildConfig::new(stub_exe(child_dir.path())).memory_mb(128).cpu_seconds(2).deadline(Duration::from_secs(120));
    let sched = Scheduler::new(slots, 2);
    let lazy = LazyCompiler {
        cfg: child,
        policy: CensusPolicy::default(),
        engine,
        cache: Some(cache.clone()),
        sched: sched.clone(),
        negative: Negative(Arc::new(Mutex::new(LazyNegativeCache::new()))),
        seams: None,
    };
    Rig { child_dir, home, lazy, cache, sched }
}

fn digest_of(bytes: &[u8]) -> [u8; 32] {
    Sha256::digest(bytes).into()
}

fn hex_of(bytes: &[u8]) -> String {
    digest_of(bytes).iter().map(|b| format!("{b:02x}")).collect()
}

impl Rig {
    fn spawned(&self) -> usize {
        read_lines(&self.child_dir.path().join("COUNT"))
    }

    fn flag(&self, name: &str, body: &str) {
        std::fs::write(self.child_dir.path().join(name), body).unwrap();
    }

    fn fp(&self) -> Fingerprint {
        *self.cache.fingerprint()
    }

    /// K, the cache key the parent alone holds.
    fn k(&self) -> &CacheKey {
        self.cache.config().key()
    }

    fn entry_path(&self, bytes: &[u8]) -> PathBuf {
        self.home.path().join("cc").join("v1").join(self.fp().prefix()).join(format!("{}.cwasm", hex_of(bytes)))
    }

    fn server(&self) -> ArtifactServer {
        ArtifactServer::new(self.lazy.clone())
    }

    /// Put the entry for `bytes` on disk under K the way a first use does, outside any server.
    fn seed(&self, bytes: &[u8]) {
        let (_, _, pending, _, lease) =
            self.lazy.compile(bytes, None).unwrap_or_else(|f| panic!("seed compile: {f:?}"));
        pending.expect("a compile yields an entry to store").store(&self.cache);
        drop(lease);
        assert!(self.entry_path(bytes).exists(), "the seed wrote the entry");
    }

    fn opens(&self, key: &CacheKey, bytes: &[u8], entry: &[u8]) -> Result<(), Error> {
        open(&self.lazy.engine, key, &self.fp(), &digest_of(bytes), entry, |_, _| Ok::<_, String>(())).map(|_| ())
    }
}

fn soon() -> Option<Instant> {
    Some(Instant::now() + Duration::from_secs(60))
}

/// What a read of the stored component answers.
type BlobRead = io::Result<Option<Vec<u8>>>;

type Blob = Arc<dyn Fn(&str) -> BlobRead + Send + Sync>;

/// Serves `bytes` for any sha and counts the reads.
fn blob_of(bytes: &[u8]) -> (impl Fn(&str) -> BlobRead + Send + Sync, Arc<AtomicUsize>) {
    let n = Arc::new(AtomicUsize::new(0));
    let (b, c) = (bytes.to_vec(), n.clone());
    (
        move |_: &str| {
            c.fetch_add(1, Ordering::SeqCst);
            Ok(Some(b.clone()))
        },
        n,
    )
}

fn entry(a: Answer) -> Vec<u8> {
    match a {
        Answer::Entry(e) => e.to_vec(),
        other => panic!("expected an entry, got {other:?}"),
    }
}

// ---------------------------------------------------------------------------------------------- B4

fn a_hit_is_served_as_boot_key_bytes_without_a_compile() {
    let r = rig(2);
    let bytes = wat_unique(1);
    r.seed(&bytes);
    let before = r.spawned();
    let s = r.server();
    let (blob, reads) = blob_of(&bytes);
    let e = entry(s.answer(&hex_of(&bytes), AskClass::First, "alice", soon(), &blob));
    assert_eq!(r.spawned(), before, "a disk hit spawns no compile child");
    assert_eq!(reads.load(Ordering::SeqCst), 0, "a hit reads the entry file, not the blob");
    let st = s.stats();
    assert_eq!((st.hits, st.compiles), (1, 0), "{st:?}");
    assert_eq!(r.opens(s.boot_key(), &bytes, &e), Ok(()), "the bytes open under K_b");
    assert_eq!(
        r.opens(r.k(), &bytes, &e),
        Err(Error::Tag),
        "and never under K: the worker's copy carries no cache-key tag"
    );
    assert_ne!(s.boot_key().as_bytes(), r.k().as_bytes());
}

fn the_boot_key_is_per_boot_and_fresh_random_bytes() {
    let r = rig(1);
    let (a, b) = (r.server(), r.server());
    assert_eq!(a.boot_key().as_bytes().len(), 32);
    assert_ne!(a.boot_key().as_bytes(), b.boot_key().as_bytes(), "each boot draws its own key");
    assert_ne!(a.boot_key().as_bytes(), r.k().as_bytes());
    assert_ne!(a.boot_key().as_bytes(), [0u8; 32].as_slice());
}

fn the_boot_key_type_is_wiped_on_drop() {
    fn wiped<T: zeroize::ZeroizeOnDrop>(_: &T) {}
    let r = rig(1);
    let s = r.server();
    wiped(s.boot_key());
}

// ---------------------------------------------------------------------------------------------- miss

fn a_miss_compiles_stores_under_the_cache_key_and_serves_boot_key_bytes() {
    let r = rig(2);
    let bytes = wat_unique(2);
    let s = r.server();
    let (blob, reads) = blob_of(&bytes);
    let e = entry(s.answer(&hex_of(&bytes), AskClass::First, "alice", soon(), &blob));
    assert_eq!(r.spawned(), 1, "one compile child");
    assert_eq!(reads.load(Ordering::SeqCst), 1, "the blob was loaded through the caller's store reader");
    assert_eq!(r.opens(s.boot_key(), &bytes, &e), Ok(()));
    assert_eq!(r.opens(r.k(), &bytes, &e), Err(Error::Tag));
    // What is stored is the parent's entry: K-tagged, so the next ask is a hit.
    let on_disk = std::fs::read(r.entry_path(&bytes)).expect("stored");
    assert_eq!(r.opens(r.k(), &bytes, &on_disk), Ok(()), "the disk entry verifies under K");
    assert_eq!(r.opens(s.boot_key(), &bytes, &on_disk), Err(Error::Tag), "and carries no K_b tag");
    assert_eq!(s.stats().compiles, 1);
    let _ = entry(s.answer(&hex_of(&bytes), AskClass::First, "alice", soon(), &blob));
    assert_eq!((r.spawned(), s.stats().hits), (1, 1), "the second ask is a hit");
}

fn a_missing_blob_is_missing_not_failed_and_compiles_nothing() {
    let r = rig(1);
    let bytes = wat_unique(3);
    let s = r.server();
    let a = s.answer(&hex_of(&bytes), AskClass::First, "alice", soon(), &|_| Ok(None));
    assert!(matches!(a, Answer::Missing), "{a:?}");
    assert_eq!(r.spawned(), 0);
    assert!(!r.entry_path(&bytes).exists());
}

fn a_compile_that_produces_no_component_is_failed_with_the_lazy_failure_and_stores_nothing() {
    let r = rig(1);
    let bytes = wat_unique(4);
    r.flag("mode", "refused");
    let s = r.server();
    let (blob, _) = blob_of(&bytes);
    match s.answer(&hex_of(&bytes), AskClass::First, "alice", soon(), &blob) {
        Answer::Failed(f) => {
            assert_eq!(f.class, Class::Refused);
            assert_eq!(f.detail, STORED_DETAIL, "the parent's fixed detail, naming no principal");
            assert_eq!(f.retry_after, 0);
        }
        other => panic!("expected failed, got {other:?}"),
    }
    assert!(!r.entry_path(&bytes).exists(), "a refused compile writes no entry");
}

fn a_busy_compile_is_failed_busy_with_retry_after() {
    let r = rig(1);
    let bytes = wat_unique(5);
    r.flag("mode", "busy");
    let s = r.server();
    let (blob, _) = blob_of(&bytes);
    match s.answer(&hex_of(&bytes), AskClass::First, "alice", soon(), &blob) {
        Answer::Failed(f) => assert_eq!((f.class, f.retry_after), (Class::Busy, 1), "{f:?}"),
        other => panic!("expected failed, got {other:?}"),
    }
}

// ---------------------------------------------------------------------------------------------- B5

fn a_tampered_entry_is_recompiled_by_the_parent_and_served() {
    let r = rig(2);
    let bytes = wat_unique(6);
    r.seed(&bytes);
    let path = r.entry_path(&bytes);
    let mut bad = std::fs::read(&path).unwrap();
    let last = bad.len() - 1;
    bad[last] ^= 0x01;
    std::fs::write(&path, &bad).unwrap();
    let before = r.spawned();
    let s = r.server();
    let (blob, _) = blob_of(&bytes);
    let e = entry(s.answer(&hex_of(&bytes), AskClass::First, "alice", soon(), &blob));
    assert_eq!(r.spawned(), before + 1, "a tag failure falls to the miss path: the parent compiles");
    assert_eq!(r.opens(s.boot_key(), &bytes, &e), Ok(()), "the answer is a good K_b entry");
    let healed = std::fs::read(&path).unwrap();
    assert_ne!(healed, bad, "the tampered entry was overwritten");
    assert_eq!(r.opens(r.k(), &bytes, &healed), Ok(()), "the rewritten entry verifies under K (ADR-0119 D5)");
}

fn a_tampered_entry_never_reaches_the_worker_even_resealed() {
    // The attacker-controlled bytes must not be re-tagged: reseal verifies under K first.
    let r = rig(2);
    let bytes = wat_unique(7);
    r.seed(&bytes);
    let path = r.entry_path(&bytes);
    let mut bad = std::fs::read(&path).unwrap();
    let mid = bad.len() / 2;
    bad[mid] ^= 0xFF;
    std::fs::write(&path, &bad).unwrap();
    let before = r.spawned();
    let s = r.server();
    let (blob, _) = blob_of(&bytes);
    let e = entry(s.answer(&hex_of(&bytes), AskClass::First, "alice", soon(), &blob));
    assert_eq!(r.spawned(), before + 1, "the bad entry was not served or re-tagged: the parent compiled afresh");
    let mut forged = bad.clone();
    assert_eq!(
        reseal(r.k(), s.boot_key(), &r.fp(), &digest_of(&bytes), &mut forged),
        Err(Error::Tag),
        "the fixture really is a bad entry"
    );
    assert_ne!(e, forged);
    assert_eq!(r.opens(s.boot_key(), &bytes, &e), Ok(()));
}

// ---------------------------------------------------------------------------------------------- B6

fn concurrent_asks_for_one_sha_compile_once() {
    const N: usize = 6;
    let r = rig(4);
    let bytes = wat_unique(8);
    let sha = hex_of(&bytes);
    let s = Arc::new(r.server());
    let barrier = Arc::new(Barrier::new(N));
    let (blob, _) = blob_of(&bytes);
    let blob = Arc::new(blob);
    let handles: Vec<_> = (0..N)
        .map(|i| {
            let (s, sha, barrier, blob) = (s.clone(), sha.clone(), barrier.clone(), blob.clone());
            std::thread::spawn(move || {
                barrier.wait();
                s.answer(&sha, AskClass::First, &format!("p{i}"), soon(), &*blob)
            })
        })
        .collect();
    let answers: Vec<Vec<u8>> = handles.into_iter().map(|h| entry(h.join().unwrap())).collect();
    assert_eq!(r.spawned(), 1, "one compile child for {N} askers");
    assert_eq!(s.stats().compiles, 1);
    for a in &answers {
        assert_eq!(r.opens(s.boot_key(), &bytes, a), Ok(()));
    }
    assert!(answers.windows(2).all(|w| w[0] == w[1]), "every asker gets the one entry");
}

// ---------------------------------------------------------------------------------------------- B7

fn a_reload_ask_takes_the_principals_ring_turn() {
    let r = rig(1);
    let bytes = wat_unique(9);
    // `pre_cache::ring_key(load_key_of(principal))` of subject alice: a subject's ring key is the subject.
    let ring = "alice".to_string();
    // Hold the only slot so the reload waits in the ring instead of running.
    let rt = tokio::runtime::Builder::new_current_thread().enable_time().build().unwrap();
    let lease = rt.block_on(r.sched.acquire_lazy(None)).expect("the free slot");
    let s = Arc::new(r.server());
    let (blob, _) = blob_of(&bytes);
    let sha = hex_of(&bytes);
    let asker = {
        let (s, sha, ring) = (s.clone(), sha.clone(), ring.clone());
        std::thread::spawn(move || s.answer(&sha, AskClass::Reload, &ring, soon(), &blob))
    };
    let end = Instant::now() + Duration::from_secs(10);
    while r.sched.queued_keys().is_empty() {
        assert!(
            Instant::now() < end,
            "the reload ask never queued in the scheduler's ring (the intercept did not fire)"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(
        r.sched.queued_keys(),
        vec![ring.clone()],
        "queued in the caller's FIFO and no other: not a key from the sha"
    );
    assert_ne!(ring, sha);
    drop(lease);
    let e = entry(asker.join().unwrap());
    assert_eq!(r.opens(s.boot_key(), &bytes, &e), Ok(()));
}

// ---------------------------------------------------------------------------------------------- B14

fn the_pinned_runner_is_served_from_the_memo() {
    let r = rig(2);
    let bytes = wat_unique(10);
    let sha = hex_of(&bytes);
    r.seed(&bytes);
    r.cache.pin(&sha);
    let s = r.server();
    let (blob, _) = blob_of(&bytes);
    let first = entry(s.answer(&sha, AskClass::First, "alice", soon(), &blob));
    let a = s.stats();
    assert_eq!(a.file_reads, 1, "the first ask reads the entry file once: {a:?}");
    assert_eq!(a.entries_checked, 1, "and checks it once: {a:?}");
    // The memo must not depend on the file: removing it proves no later read.
    std::fs::remove_file(r.entry_path(&bytes)).unwrap();
    let second = entry(s.answer(&sha, AskClass::Reload, "bob", soon(), &blob));
    let b = s.stats();
    assert_eq!(
        (b.file_reads, b.entries_checked),
        (a.file_reads, a.entries_checked),
        "no file read and no K verify on the second ask: {b:?}"
    );
    assert_eq!(b.memo_hits, 1, "{b:?}");
    assert_eq!(first, second, "the memo holds the same K_b bytes");
    assert_eq!(r.opens(s.boot_key(), &bytes, &second), Ok(()));
    assert_eq!(r.spawned(), 1, "only the seed compiled");
}

/// Asks for `bytes` once and returns the entry, which must open under this boot's key.
fn ask_ok(r: &Rig, s: &ArtifactServer, bytes: &[u8]) -> Vec<u8> {
    let (blob, _) = blob_of(bytes);
    let e = entry(s.answer(&hex_of(bytes), AskClass::First, "alice", soon(), &blob));
    assert_eq!(r.opens(s.boot_key(), bytes, &e), Ok(()));
    e
}

/// Makes the entry of `bytes` one the server keeps: changed long enough ago, and with no use to record for 19 s.
fn settle(r: &Rig, bytes: &[u8]) {
    let ahead = std::time::SystemTime::now() + Duration::from_secs(9);
    std::fs::File::open(r.entry_path(bytes)).unwrap().set_modified(ahead).unwrap();
    std::thread::sleep(SETTLED_AFTER + Duration::from_millis(50));
}

/// Reads, checked entries and memo answers so far.
fn counts(s: &ArtifactServer) -> (u64, u64, u64) {
    let st = s.stats();
    assert_eq!(st.file_reads, st.entries_checked, "every entry read passed its check: {st:?}");
    (st.file_reads, st.entries_checked, st.memo_hits)
}

fn a_second_ask_of_an_ordinary_sha_reads_and_verifies_nothing() {
    let r = rig(2);
    let bytes = wat_unique(11);
    r.seed(&bytes);
    settle(&r, &bytes);
    let s = r.server();
    let first = ask_ok(&r, &s, &bytes);
    let (blob, _) = blob_of(&bytes);
    let second = entry(s.answer(&hex_of(&bytes), AskClass::Reload, "bob", soon(), &blob));
    assert_eq!(first, second);
    assert_eq!(counts(&s), (1, 1, 1));
    assert_eq!(s.stats().hot_bytes, first.len());
    let other = r.server();
    let theirs = ask_ok(&r, &other, &bytes);
    assert_eq!(r.opens(s.boot_key(), &bytes, &theirs), Err(Error::Tag), "one boot's entry is no other boot's");
    assert_eq!(counts(&other), (1, 1, 0));
}

fn a_hot_entry_whose_file_is_gone_is_not_served() {
    let r = rig(2);
    let bytes = wat_unique(12);
    r.seed(&bytes);
    settle(&r, &bytes);
    let s = r.server();
    let _ = ask_ok(&r, &s, &bytes);
    std::fs::remove_file(r.entry_path(&bytes)).unwrap();
    let a = s.answer(&hex_of(&bytes), AskClass::First, "alice", soon(), &|_| Ok(None));
    assert!(matches!(a, Answer::Missing), "a deleted component whose entry was evicted: {a:?}");
    assert_eq!(s.stats().hot_bytes, 0, "and its bytes are let go");
    let before = r.spawned();
    let _ = ask_ok(&r, &s, &bytes);
    assert_eq!(r.spawned(), before + 1, "with the component back it is compiled again");
}

fn a_hot_entry_damaged_on_disk_is_recompiled_and_overwritten() {
    let r = rig(2);
    let bytes = wat_unique(13);
    r.seed(&bytes);
    settle(&r, &bytes);
    let s = r.server();
    let _ = ask_ok(&r, &s, &bytes);
    let path = r.entry_path(&bytes);
    // Same file, same length, one bit: only the times tell.
    let mut bad = std::fs::read(&path).unwrap();
    let mid = bad.len() / 2;
    bad[mid] ^= 1;
    std::fs::write(&path, &bad).unwrap();
    let before = r.spawned();
    let (blob, _) = blob_of(&bytes);
    let again = entry(s.answer(&hex_of(&bytes), AskClass::First, "alice", soon(), &blob));
    let st = s.stats();
    assert!(st.file_reads > 1 && st.entries_checked == 1, "the damaged file is read and passes no check: {st:?}");
    assert_eq!(r.opens(s.boot_key(), &bytes, &again), Ok(()));
    assert_eq!(r.spawned(), before + 1, "the damage is found on the next ask");
    assert_eq!(r.opens(r.k(), &bytes, &std::fs::read(&path).unwrap()), Ok(()), "and the entry is written again");
    assert_eq!(s.stats().memo_hits, 0);
}

fn a_change_that_puts_the_modification_time_back_is_still_seen() {
    let r = rig(2);
    let bytes = wat_unique(14);
    r.seed(&bytes);
    settle(&r, &bytes);
    let s = r.server();
    let _ = ask_ok(&r, &s, &bytes);
    let path = r.entry_path(&bytes);
    let mtime = std::fs::metadata(&path).unwrap().modified().unwrap();
    let mut bad = std::fs::read(&path).unwrap();
    bad[0] ^= 1;
    std::fs::write(&path, &bad).unwrap();
    std::fs::File::options().write(true).open(&path).unwrap().set_modified(mtime).unwrap();
    let before = r.spawned();
    let _ = ask_ok(&r, &s, &bytes);
    assert_eq!((r.spawned(), s.stats().memo_hits), (before + 1, 0));
}

fn a_replaced_file_is_read_and_verified_again() {
    let r = rig(2);
    let bytes = wat_unique(15);
    r.seed(&bytes);
    settle(&r, &bytes);
    let s = r.server();
    let _ = ask_ok(&r, &s, &bytes);
    let path = r.entry_path(&bytes);
    let copy = path.with_extension("copy");
    std::fs::copy(&path, &copy).unwrap();
    std::fs::rename(&copy, &path).unwrap();
    let before = r.spawned();
    let _ = ask_ok(&r, &s, &bytes);
    assert_eq!((counts(&s), r.spawned()), ((2, 2, 0), before), "the good copy is a disk hit, not a memo answer");
}

fn a_file_written_just_now_is_served_but_not_kept() {
    let r = rig(2);
    let bytes = wat_unique(16);
    r.seed(&bytes);
    settle(&r, &bytes);
    let s = r.server();
    s.set_settled_after(Duration::from_secs(3600));
    let _ = ask_ok(&r, &s, &bytes);
    let _ = ask_ok(&r, &s, &bytes);
    assert_eq!(counts(&s), (2, 2, 0), "a second change could carry the same time");
    assert_eq!(s.stats().hot_bytes, 0);
    s.set_settled_after(SETTLED_AFTER);
    let _ = ask_ok(&r, &s, &bytes);
    assert!(s.stats().hot_bytes > 0);
}

fn a_use_that_is_recorded_makes_the_next_ask_verify_again() {
    let r = rig(2);
    let bytes = wat_unique(17);
    r.seed(&bytes);
    let path = r.entry_path(&bytes);
    let old = std::time::SystemTime::now() - Duration::from_secs(11);
    let age = || std::fs::File::open(&path).unwrap().set_modified(old).unwrap();
    let mtime = || std::fs::metadata(&path).unwrap().modified().unwrap();
    age();
    std::thread::sleep(SETTLED_AFTER + Duration::from_millis(50));
    let s = r.server();
    let _ = ask_ok(&r, &s, &bytes);
    assert!(mtime() > old, "the use is recorded in the entry's time");
    assert_eq!(s.stats().hot_bytes, 0, "the file changed after it was read");
    settle(&r, &bytes);
    let _ = ask_ok(&r, &s, &bytes);
    let _ = ask_ok(&r, &s, &bytes);
    assert_eq!(counts(&s), (2, 2, 1));
    // A memo answer records the use too, or the bound would remove the busiest entries first.
    s.age_hot(&hex_of(&bytes), age);
    let _ = ask_ok(&r, &s, &bytes);
    assert_eq!(counts(&s), (2, 2, 2));
    assert!(mtime() > old, "a memo answer counts as a use of the entry");
    let _ = ask_ok(&r, &s, &bytes);
    assert_eq!(counts(&s), (3, 3, 2));
}

fn the_hot_entries_stay_within_their_bound_and_the_least_used_goes_first() {
    let r = rig(2);
    let all: Vec<Vec<u8>> = (0..5).map(|i| wat_unique(220 + i)).collect();
    all.iter().for_each(|b| r.seed(b));
    all.iter().for_each(|b| settle(&r, b));
    let largest = all.iter().map(|b| ask_ok(&r, &r.server(), b).len()).max().unwrap();
    let small = r.server();
    small.set_hot_bound(largest * 2 - 1);
    let whole = all.iter().find(|b| ask_ok(&r, &r.server(), b).len() == largest).unwrap();
    let _ = ask_ok(&r, &small, whole);
    assert_eq!(small.stats().hot_bytes, 0, "an entry over half of the bound is served, not kept");

    // Room for four of the five. A read-only cache records no use, so the time this takes changes nothing.
    r.cache.set_read_only();
    let s = r.server();
    let bound = largest * 4;
    s.set_hot_bound(bound);
    let mut asked = 0;
    for b in &all[..4] {
        asked += ask_ok(&r, &s, b).len();
        assert_eq!(s.stats().hot_bytes, asked);
    }
    // The first is used again, so the second is the least recently used when room is needed.
    let _ = ask_ok(&r, &s, &all[0]);
    let _ = ask_ok(&r, &s, &all[4]);
    assert_eq!(counts(&s), (5, 5, 1));
    assert!(s.stats().hot_bytes <= bound, "{:?}", s.stats());
    let _ = ask_ok(&r, &s, &all[0]);
    assert_eq!(counts(&s), (5, 5, 2), "the one used again is still kept");
    let _ = ask_ok(&r, &s, &all[1]);
    assert_eq!(counts(&s), (6, 6, 2), "the least recently used was let go");
    assert!(s.stats().hot_bytes <= bound, "{:?}", s.stats());
}

fn concurrent_asks_while_the_file_changes_keep_the_byte_count_right() {
    let r = rig(2);
    let bytes = wat_unique(19);
    r.seed(&bytes);
    settle(&r, &bytes);
    let s = r.server();
    let len = ask_ok(&r, &s, &bytes).len();
    std::thread::scope(|t| {
        for _ in 0..4 {
            t.spawn(|| (0..50).for_each(|_| drop(ask_ok(&r, &s, &bytes))));
        }
        t.spawn(|| {
            for _ in 0..5 {
                settle(&r, &bytes);
            }
        });
    });
    settle(&r, &bytes);
    let _ = ask_ok(&r, &s, &bytes);
    assert_eq!(s.stats().hot_bytes, len);
    let before = s.stats().memo_hits;
    let _ = ask_ok(&r, &s, &bytes);
    assert_eq!(s.stats().memo_hits, before + 1);
    assert_eq!(s.stats().compiles, 0);
}

fn an_unchanged_entry_of_a_read_only_cache_stays_in_memory() {
    let r = rig(2);
    let bytes = wat_unique(21);
    r.seed(&bytes);
    let old = std::time::SystemTime::now() - Duration::from_secs(3600);
    std::fs::File::open(r.entry_path(&bytes)).unwrap().set_modified(old).unwrap();
    std::thread::sleep(SETTLED_AFTER + Duration::from_millis(50));
    r.cache.set_read_only();
    let s = r.server();
    for _ in 0..3 {
        let _ = ask_ok(&r, &s, &bytes);
    }
    assert_eq!(counts(&s), (1, 1, 2), "no use is recorded, so the file does not change");
}

fn a_hidden_entry_file_hides_its_hot_entry_too() {
    let r = rig(2);
    let bytes = wat_unique(18);
    r.seed(&bytes);
    settle(&r, &bytes);
    let s = r.server();
    let _ = ask_ok(&r, &s, &bytes);
    s.hide_entry_files(true);
    let a = s.answer(&hex_of(&bytes), AskClass::First, "alice", soon(), &|_| Ok(None));
    assert!(matches!(a, Answer::Missing), "{a:?}");
}

fn a_memo_is_per_boot_key_so_a_new_server_serves_its_own_key() {
    let r = rig(2);
    let bytes = wat_unique(12);
    let sha = hex_of(&bytes);
    r.seed(&bytes);
    r.cache.pin(&sha);
    let (blob, _) = blob_of(&bytes);
    let (a, b) = (r.server(), r.server());
    let ea = entry(a.answer(&sha, AskClass::First, "alice", soon(), &blob));
    let eb = entry(b.answer(&sha, AskClass::First, "alice", soon(), &blob));
    assert_eq!(r.opens(a.boot_key(), &bytes, &ea), Ok(()));
    assert_eq!(r.opens(b.boot_key(), &bytes, &eb), Ok(()));
    assert_eq!(r.opens(a.boot_key(), &bytes, &eb), Err(Error::Tag), "one boot's memo is no other boot's entry");
}

// ------------------------------------------------------------------------------ reload, flights, memo bound

fn a_tampered_entry_is_recompiled_on_a_reload_ask_too() {
    let r = rig(2);
    let bytes = wat_unique(20);
    r.seed(&bytes);
    let path = r.entry_path(&bytes);
    let mut bad = std::fs::read(&path).unwrap();
    let last = bad.len() - 1;
    bad[last] ^= 0x01;
    std::fs::write(&path, &bad).unwrap();
    let before = r.spawned();
    let s = r.server();
    let (blob, _) = blob_of(&bytes);
    let e = entry(s.answer(&hex_of(&bytes), AskClass::Reload, "alice", soon(), &blob));
    assert_eq!(r.spawned(), before + 1, "a reload of an entry that fails its tag compiles too");
    assert_eq!(r.opens(s.boot_key(), &bytes, &e), Ok(()));
    let healed = std::fs::read(&path).unwrap();
    assert_ne!(healed, bad);
    assert_eq!(r.opens(r.k(), &bytes, &healed), Ok(()), "rewritten and verifying under K");
}

/// With the slot held, a reload of S waits in the ring. A first ask of S must take its own turn in the priority
/// class, not queue behind that reload's flight: with a 2 s deadline (the compile CPU limit) it waits half of it
/// for a slot and answers busy. As a follower of the reload's flight it would wait out its whole deadline and
/// answer deadline.
fn a_first_ask_does_not_wait_behind_another_principals_reload_turn() {
    let r = rig(1);
    let bytes = wat_unique(21);
    let sha = hex_of(&bytes);
    let rt = tokio::runtime::Builder::new_current_thread().enable_time().build().unwrap();
    let lease = rt.block_on(r.sched.acquire_lazy(None)).expect("the free slot");
    let s = Arc::new(r.server());
    let (blob, _) = blob_of(&bytes);
    let blob = Arc::new(blob);
    let reloader = {
        let (s, sha, blob) = (s.clone(), sha.clone(), blob.clone());
        std::thread::spawn(move || s.answer(&sha, AskClass::Reload, "p", soon(), &*blob))
    };
    let end = Instant::now() + Duration::from_secs(10);
    while r.sched.queued_keys().is_empty() {
        assert!(Instant::now() < end, "the reload never queued in the ring (the intercept did not fire)");
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(r.sched.queued_keys(), vec!["p".to_string()]);
    let t = Instant::now();
    let a = s.answer(&sha, AskClass::First, "q", Some(Instant::now() + Duration::from_secs(2)), &*blob);
    let took = t.elapsed();
    match a {
        Answer::Failed(f) => assert_eq!(f.class, Class::Busy, "its own acquire found no slot, after {took:?}: {f:?}"),
        other => panic!("expected busy from its own turn, got {other:?}"),
    }
    assert!(
        took >= Duration::from_millis(900) && took < Duration::from_millis(1900),
        "about half of its 2 s, not the whole of it behind the other principal's reload: {took:?}"
    );
    assert_eq!(r.sched.queued_keys(), vec!["p".to_string()], "the reload still holds its ring turn");
    drop(lease);
    let e = entry(reloader.join().unwrap());
    assert_eq!(r.opens(s.boot_key(), &bytes, &e), Ok(()));
}

/// A first use waiting for a slot holds no component bytes, so it reads them again once it has one.
fn a_waiting_first_use_reads_the_component_again_once_it_has_the_slot() {
    let r = rig(1);
    let bytes = wat_unique(22);
    let sha = hex_of(&bytes);
    let rt = tokio::runtime::Builder::new_current_thread().enable_time().build().unwrap();
    let lease = rt.block_on(r.sched.acquire_lazy(None)).expect("the free slot");
    let s = Arc::new(r.server());
    let (blob, reads) = blob_of(&bytes);
    let asker = {
        let (s, sha) = (s.clone(), sha.clone());
        std::thread::spawn(move || s.answer(&sha, AskClass::First, "p", soon(), &blob))
    };
    let end = Instant::now() + Duration::from_secs(10);
    while r.sched.priority_waiters() == 0 {
        assert!(Instant::now() < end, "the first use never waited for a slot (the intercept did not fire)");
        std::thread::sleep(Duration::from_millis(10));
    }
    let while_waiting = reads.load(Ordering::SeqCst);
    drop(lease);
    let e = entry(asker.join().unwrap());
    assert_eq!(r.opens(s.boot_key(), &bytes, &e), Ok(()));
    let all = reads.load(Ordering::SeqCst);
    assert!(all > while_waiting, "no read after the grant ({while_waiting} before, {all} in all): the bytes were held");
}

/// A rig whose child and scheduler outlast these cells, so only a request deadline or a slot wait ends one.
fn slow_rig() -> Rig {
    let mut r = rig(1);
    r.lazy.cfg = r.lazy.cfg.clone().cpu_seconds(SLOW_CPU);
    r.sched = Scheduler::new(1, SLOW_CPU);
    r.lazy.sched = r.sched.clone();
    r
}

fn in_secs(n: u64) -> Option<Instant> {
    Some(Instant::now() + Duration::from_secs(n))
}

fn wait_for(what: &str, mut f: impl FnMut() -> bool) {
    let end = Instant::now() + Duration::from_secs(30);
    while !f() {
        assert!(Instant::now() < end, "timed out waiting for: {what}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn assert_busy(a: Answer) {
    match a {
        Answer::Failed(f) => assert_eq!((f.class, f.retry_after), (Class::Busy, 1), "{f:?}"),
        other => panic!("expected busy, got {other:?}"),
    }
}

/// One ask on its own thread, returning the answer and how long it took.
fn ask<'s, 'e>(
    t: &'s std::thread::Scope<'s, 'e>,
    s: &'e ArtifactServer,
    sha: &'e str,
    who: &'static str,
    secs: u64,
    blob: &'e (dyn Fn(&str) -> BlobRead + Sync),
) -> std::thread::ScopedJoinHandle<'s, (Answer, Duration)> {
    t.spawn(move || {
        let start = Instant::now();
        let a = s.answer(sha, AskClass::First, who, in_secs(secs), blob);
        (a, start.elapsed())
    })
}

fn flag(r: &Rig, name: &str) {
    std::fs::write(r.child_dir.path().join(name), "").unwrap();
}

fn held_slot(r: &Rig) -> Lease {
    let rt = tokio::runtime::Builder::new_current_thread().enable_time().build().unwrap();
    rt.block_on(r.sched.acquire_lazy(None)).expect("the free slot")
}

fn a_sharer_that_outlives_the_queued_phase_waits_for_the_leaders_compile() {
    let r = slow_rig();
    let bytes = wat_unique(24);
    let sha = hex_of(&bytes);
    let s = r.server();
    let (blob, _) = blob_of(&bytes);
    std::thread::scope(|t| {
        let lease = held_slot(&r);
        let first = ask(t, &s, &sha, "p", 60, &blob);
        wait_for("the leader to queue", || r.sched.priority_waiters() == 1);
        let started = Instant::now();
        let second = ask(t, &s, &sha, "q", 14, &blob);
        std::thread::sleep(Duration::from_millis(500));
        flag(&r, "gate.1");
        drop(lease);
        wait_for("the leader's child", || r.spawned() == 1);
        // Past the sharer's give-up time of 7 s, short of its deadline.
        std::thread::sleep(Duration::from_secs(8).saturating_sub(started.elapsed()));
        assert!(!second.is_finished(), "a sharer of a running compile waits to its deadline");
        flag(&r, "go.1");
        entry(first.join().unwrap().0);
        entry(second.join().unwrap().0);
    });
    assert_eq!(r.spawned(), 1);
}

fn a_sharer_that_takes_the_lead_keeps_its_first_give_up_time() {
    let r = slow_rig();
    let bytes = wat_unique(25);
    let sha = hex_of(&bytes);
    let s = r.server();
    let (blob, _) = blob_of(&bytes);
    std::thread::scope(|t| {
        let _lease = held_slot(&r);
        // The leader gives up at 6 s and the sharer at 9 s; half of what the sharer has left at 6 s would end at 12 s.
        let first = ask(t, &s, &sha, "p", 12, &blob);
        wait_for("the leader to queue", || r.sched.priority_waiters() == 1);
        let second = ask(t, &s, &sha, "q", 18, &blob);
        let mut took_the_lead = false;
        wait_for("the second asker to give up", || {
            took_the_lead |= first.is_finished() && r.sched.priority_waiters() == 1;
            second.is_finished()
        });
        assert_busy(first.join().unwrap().0);
        let (a, took) = second.join().unwrap();
        assert!(took_the_lead, "the second asker never queued for the slot itself");
        assert_busy(a);
        assert!(
            took >= Duration::from_secs(7) && took < Duration::from_millis(10_500),
            "9 s from its arrival: {took:?}"
        );
    });
}

fn a_sharer_past_its_give_up_time_still_takes_a_free_slot() {
    let r = slow_rig();
    let bytes = wat_unique(26);
    let sha = hex_of(&bytes);
    let s = r.server();
    let (blob, _) = blob_of(&bytes);
    flag(&r, "gate.1");
    std::thread::scope(|t| {
        // The leader's compile ends on its deadline at 12 s, after the sharer's give-up time of 8 s.
        let first = ask(t, &s, &sha, "p", 12, &blob);
        wait_for("the leader's child", || r.spawned() == 1);
        let second = ask(t, &s, &sha, "q", 16, &blob);
        match first.join().unwrap().0 {
            Answer::Failed(f) => assert_eq!(f.class, Class::Deadline, "{f:?}"),
            other => panic!("expected the leader's deadline, got {other:?}"),
        }
        let (a, took) = second.join().unwrap();
        assert!(took > Duration::from_secs(8), "the sharer led only after its give-up time: {took:?}");
        entry(a);
    });
    assert_eq!(r.spawned(), 2);
}

fn a_sharer_past_its_give_up_time_answers_busy_as_soon_as_the_leader_queues() {
    let r = slow_rig();
    let bytes = wat_unique(27);
    let sha = hex_of(&bytes);
    let s = r.server();
    let (read, _) = blob_of(&bytes);
    let (entered, at_read) = std::sync::mpsc::channel();
    let (release, released) = std::sync::mpsc::channel::<()>();
    let (entered, released) = (Mutex::new(Some(entered)), Mutex::new(released));
    let blob = move |sha: &str| {
        if let Some(e) = entered.lock().unwrap().take() {
            e.send(()).unwrap();
            let _ = released.lock().unwrap().recv_timeout(Duration::from_secs(30));
        }
        read(sha)
    };
    std::thread::scope(|t| {
        let lease = held_slot(&r);
        let first = ask(t, &s, &sha, "p", 60, &blob);
        at_read.recv_timeout(Duration::from_secs(30)).expect("the leader reads");
        let second = ask(t, &s, &sha, "q", 12, &blob);
        // Past the sharer's give-up time of 6 s, with the leader not yet queued.
        std::thread::sleep(Duration::from_secs(7));
        assert!(!second.is_finished(), "a sharer of a compile that is not queued yet waits");
        release.send(()).unwrap();
        let (a, took) = second.join().unwrap();
        assert_busy(a);
        assert!(took < Duration::from_secs(11), "at once, not at its deadline: {took:?}");
        drop(lease);
        entry(first.join().unwrap().0);
    });
}

fn a_waiting_sharer_holds_no_component_bytes() {
    let r = slow_rig();
    let bytes = wat_unique(28);
    let sha = hex_of(&bytes);
    let s = r.server();
    let (blob, reads) = blob_of(&bytes);
    std::thread::scope(|t| {
        let lease = held_slot(&r);
        let first = ask(t, &s, &sha, "p", 60, &blob);
        wait_for("the leader to queue", || r.sched.priority_waiters() == 1);
        let sharers: Vec<_> = (0..4).map(|_| ask(t, &s, &sha, "q", 60, &blob)).collect();
        std::thread::sleep(Duration::from_secs(1));
        assert!(sharers.iter().all(|h| !h.is_finished()), "control: the sharers are waiting");
        assert_eq!(reads.load(Ordering::SeqCst), 1, "only the leader has read the component");
        drop(lease);
        for h in std::iter::once(first).chain(sharers) {
            entry(h.join().unwrap().0);
        }
    });
    assert_eq!(reads.load(Ordering::SeqCst), 2, "the leader's two reads, before and after its wait, are all");
    assert_eq!(r.spawned(), 1);
}

#[test]
fn artifact_accessor_sharers_of_one_compile() {
    crate::tests::test_support::run_cases!(
        a_sharer_that_outlives_the_queued_phase_waits_for_the_leaders_compile,
        a_sharer_that_takes_the_lead_keeps_its_first_give_up_time,
        a_sharer_past_its_give_up_time_still_takes_a_free_slot,
        a_sharer_past_its_give_up_time_answers_busy_as_soon_as_the_leader_queues,
        a_waiting_sharer_holds_no_component_bytes,
    );
}

fn two_first_asks_for_one_cold_sha_take_one_waiting_place() {
    let r = slow_rig();
    let bytes = wat_unique(23);
    let sha = hex_of(&bytes);
    let rt = tokio::runtime::Builder::new_current_thread().enable_time().build().unwrap();
    let lease = rt.block_on(r.sched.acquire_lazy(None)).expect("the free slot");
    let s = r.server();
    let (blob, _) = blob_of(&bytes);
    let (s_ref, sha_ref, blob_ref) = (&s, &sha, &blob);
    std::thread::scope(|t| {
        let first = t.spawn(|| s.answer(&sha, AskClass::First, "p", soon(), &blob));
        let end = Instant::now() + Duration::from_secs(60);
        while r.sched.priority_waiters() == 0 {
            assert!(!first.is_finished() && Instant::now() < end, "the first asker never waited for a slot");
            std::thread::sleep(Duration::from_millis(10));
        }
        let own = Some(Instant::now() + Duration::from_secs(3));
        let asked = Instant::now();
        let second = t.spawn(move || s_ref.answer(sha_ref, AskClass::First, "q", own, blob_ref));
        let mut most = 0;
        while !second.is_finished() {
            most = most.max(r.sched.priority_waiters());
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(most, 1, "the second asker took a place of its own");
        let took = asked.elapsed();
        assert_busy(second.join().unwrap());
        assert!(took >= Duration::from_millis(750) && took < Duration::from_secs(3), "about half of 3 s: {took:?}");
        drop(lease);
        entry(first.join().unwrap());
    });
    assert_eq!(r.spawned(), 1);
}

fn the_memo_holds_a_bounded_number_of_runners() {
    use crate::compile_cache::artifact::MEMO_MAX_ENTRIES;
    let r = rig(2);
    let n = MEMO_MAX_ENTRIES + 2;
    let all: Vec<Vec<u8>> = (0..n).map(|i| wat_unique(200 + i)).collect();
    for b in &all {
        r.seed(b);
        r.cache.pin(&hex_of(b));
    }
    let s = r.server();
    let ask = |b: &Vec<u8>| {
        let (blob, _) = blob_of(b);
        entry(s.answer(&hex_of(b), AskClass::First, "alice", soon(), &blob))
    };
    for b in &all {
        assert_eq!(r.opens(s.boot_key(), b, &ask(b)), Ok(()));
    }
    let mid = s.stats();
    for b in &all {
        assert_eq!(r.opens(s.boot_key(), b, &ask(b)), Ok(()), "past the cap is still served correctly");
    }
    let end = s.stats();
    assert!(end.memo_hits >= 1 && end.memo_hits <= MEMO_MAX_ENTRIES as u64, "memo answers: {end:?}");
    assert!(
        end.file_reads - mid.file_reads >= (n - MEMO_MAX_ENTRIES) as u64,
        "runners past the cap are read again: {mid:?} -> {end:?}"
    );
    assert!(
        end.entries_checked - mid.entries_checked >= (n - MEMO_MAX_ENTRIES) as u64,
        "and checked again: {mid:?} -> {end:?}"
    );
}

fn a_malformed_sha_reads_nothing_and_compiles_nothing() {
    let r = rig(1);
    let good = hex_of(&wat_unique(30));
    let bad: Vec<String> = vec![
        good.to_uppercase(),
        good[..63].to_string(),
        format!("{good}0"),
        "é".repeat(32),
        format!("{}a", "é".repeat(31)),
        "../".repeat(21) + "a",
        format!("{}/../../key", &good[..50]),
        String::new(),
    ];
    let s = r.server();
    let reads = AtomicUsize::new(0);
    let blob = |_: &str| {
        reads.fetch_add(1, Ordering::SeqCst);
        Ok(Some(wat_unique(30)))
    };
    for m in &bad {
        let a = s.answer(m, AskClass::First, "alice", soon(), &blob);
        assert!(matches!(a, Answer::Missing), "{m:?}: {a:?}");
        let a = s.answer(m, AskClass::Reload, "alice", soon(), &blob);
        assert!(matches!(a, Answer::Missing), "{m:?} (reload): {a:?}");
    }
    assert_eq!(s.stats().file_reads, 0);
    assert_eq!(reads.load(Ordering::SeqCst), 0, "no blob read");
    assert_eq!(r.spawned(), 0);
}

fn a_sha_pinned_after_the_server_is_built_is_memoized() {
    let r = rig(2);
    let bytes = wat_unique(31);
    let sha = hex_of(&bytes);
    r.seed(&bytes);
    let s = r.server();
    r.cache.pin(&sha);
    let (blob, _) = blob_of(&bytes);
    let a = entry(s.answer(&sha, AskClass::First, "alice", soon(), &blob));
    let b = entry(s.answer(&sha, AskClass::Reload, "alice", soon(), &blob));
    let st = s.stats();
    assert_eq!((st.memo_hits, st.file_reads), (1, 1), "{st:?}");
    assert_eq!(a, b);
}

fn a_blob_whose_hash_differs_from_the_asked_sha_is_missing() {
    let r = rig(1);
    let asked = wat_unique(32);
    let other = wat_unique(33);
    let s = r.server();
    let (blob, reads) = blob_of(&other);
    let a = s.answer(&hex_of(&asked), AskClass::First, "alice", soon(), &blob);
    assert!(matches!(a, Answer::Missing), "{a:?}");
    assert_eq!(reads.load(Ordering::SeqCst), 1, "the store was asked");
    assert_eq!(r.spawned(), 0, "bytes that are not the asked component are never compiled");
    assert!(!r.entry_path(&asked).exists() && !r.entry_path(&other).exists());
}

fn a_follower_gets_the_leaders_failure() {
    let r = rig(2);
    let bytes = wat_unique(34);
    let sha = hex_of(&bytes);
    r.flag("mode", "refused");
    // The first child parks until released, so the second ask arrives while the first leads.
    r.flag("gate.1", "");
    let s = Arc::new(r.server());
    let (blob, _) = blob_of(&bytes);
    let blob = Arc::new(blob);
    let spawn = |who: &'static str| {
        let (s, sha, blob) = (s.clone(), sha.clone(), blob.clone());
        std::thread::spawn(move || s.answer(&sha, AskClass::First, who, soon(), &*blob))
    };
    let a = spawn("a");
    let end = Instant::now() + Duration::from_secs(10);
    while r.spawned() < 1 {
        assert!(Instant::now() < end, "the leader's compile child never spawned");
        std::thread::sleep(Duration::from_millis(10));
    }
    let b = spawn("b");
    std::thread::sleep(Duration::from_millis(500));
    r.flag("go.1", "");
    let (a, b) = (a.join().unwrap(), b.join().unwrap());
    match (a, b) {
        (Answer::Failed(x), Answer::Failed(y)) => assert_eq!((x.class, y.class), (Class::Refused, Class::Refused)),
        other => panic!("both asks should fail refused: {other:?}"),
    }
    assert_eq!(r.spawned(), 1, "the follower did not compile again");
}

// ------------------------------------------------------------------------------------ bounded passes

/// A valid entry on disk that this server cannot read back (the seam `ArtifactServer::hide_entry_files(&self, bool)`,
/// `#[cfg(test)]`: while set, the server's own entry-file reads find nothing, as when an entry keeps vanishing after
/// the compile child's open of it). Every pass then sees a build and no usable entry. With no deadline the ask must
/// still end: busy, retry in a second.
fn an_entry_that_keeps_vanishing_answers_busy_not_forever() {
    let r = rig(2);
    let bytes = wat_unique(40);
    let sha = hex_of(&bytes);
    r.seed(&bytes);
    let s = Arc::new(r.server());
    s.hide_entry_files(true);
    let (tx, rx) = std::sync::mpsc::channel();
    let loads = Arc::new(AtomicUsize::new(0));
    let asker = {
        let (s, loads2) = (s.clone(), loads.clone());
        std::thread::spawn(move || {
            let blob = {
                let b = bytes.clone();
                move |_: &str| {
                    loads2.fetch_add(1, Ordering::SeqCst);
                    Ok(Some(b.clone()))
                }
            };
            let _ = tx.send(s.answer(&sha, AskClass::First, "alice", None, &blob));
        })
    };
    match rx.recv_timeout(Duration::from_secs(20)) {
        Ok(Answer::Failed(f)) => assert_eq!((f.class, f.retry_after), (Class::Busy, 1), "{f:?}"),
        Ok(other) => panic!("expected busy, got {other:?}"),
        Err(_) => panic!("the ask is still looping after 20 s with no deadline (the passes are not bounded)"),
    }
    asker.join().unwrap();
    // One blob read per leading pass: the bound is exact.
    assert_eq!(loads.load(Ordering::SeqCst), crate::compile_cache::artifact::AGAIN_MAX + 1, "passes before busy");
}

/// Six simultaneous reloads of one missing sha from three principals share the ring's one compile: a herd's
/// later askers must not run out of passes while the compile waits for its turn.
fn a_reload_herd_shares_one_compile_and_none_is_busy() {
    let r = rig(1);
    let bytes = wat_unique(42);
    let sha = hex_of(&bytes);
    let rt = tokio::runtime::Builder::new_current_thread().enable_time().build().unwrap();
    let lease = rt.block_on(r.sched.acquire_lazy(None)).expect("the free slot");
    let s = Arc::new(r.server());
    let blob = {
        let b = bytes.clone();
        Arc::new(move |_: &str| Ok(Some(b.clone())))
    };
    let handles: Vec<_> = (0..6)
        .map(|i| {
            let (s, sha, blob) = (s.clone(), sha.clone(), blob.clone());
            std::thread::spawn(move || s.answer(&sha, AskClass::Reload, ["p", "q", "r"][i % 3], soon(), &*blob))
        })
        .collect();
    let end = Instant::now() + Duration::from_secs(10);
    while r.sched.queued_keys().is_empty() {
        assert!(Instant::now() < end, "no reload ever queued in the ring");
        std::thread::sleep(Duration::from_millis(10));
    }
    // Let every asker pass through its flight and queue.
    std::thread::sleep(Duration::from_secs(1));
    drop(lease);
    let answers: Vec<Answer> = handles.into_iter().map(|h| h.join().unwrap()).collect();
    let entries: Vec<Vec<u8>> = answers
        .into_iter()
        .map(|a| match a {
            Answer::Entry(e) => e.to_vec(),
            other => panic!("every asker of the herd shares the compile, got {other:?}"),
        })
        .collect();
    assert_eq!(r.spawned(), 1, "one compile for the herd");
    assert!(entries.windows(2).all(|w| w[0] == w[1]));
    assert_eq!(r.opens(s.boot_key(), &bytes, &entries[0]), Ok(()));
}

/// Five reload askers of three principals wait on one sha while the slot is held. Their answers once it is free, with
/// the component reads made while they waited.
fn five_reload_askers(
    r: &Rig,
    s: &Arc<ArtifactServer>,
    sha: &str,
    blob: &Blob,
    reads: &AtomicUsize,
) -> (Vec<Answer>, usize) {
    let rt = tokio::runtime::Builder::new_current_thread().enable_time().build().unwrap();
    let lease = rt.block_on(r.sched.acquire_lazy(None)).expect("the free slot");
    let asks: Vec<_> = ["p", "p", "q", "q", "r"]
        .into_iter()
        .map(|who| {
            let (s, sha, blob) = (s.clone(), sha.to_string(), blob.clone());
            std::thread::spawn(move || s.answer(&sha, AskClass::Reload, who, soon(), &*blob))
        })
        .collect();
    let end = Instant::now() + Duration::from_secs(10);
    while r.sched.reload_waiters(sha) < 5 {
        assert!(Instant::now() < end, "only {} asks wait for the reload", r.sched.reload_waiters(sha));
        std::thread::sleep(Duration::from_millis(10));
    }
    let waiting = reads.load(Ordering::SeqCst);
    drop(lease);
    (asks.into_iter().map(|a| a.join().unwrap()).collect(), waiting)
}

fn reload_askers_share_one_read_of_the_component() {
    let r = rig(1);
    let bytes = wat_unique(43);
    let s = Arc::new(r.server());
    let (blob, reads) = blob_of(&bytes);
    let (answers, waiting) = five_reload_askers(&r, &s, &hex_of(&bytes), &(Arc::new(blob) as Blob), &reads);
    for a in answers {
        assert_eq!(r.opens(s.boot_key(), &bytes, &entry(a)), Ok(()));
    }
    assert_eq!(waiting, 0, "no asker reads the component before its turn");
    assert_eq!(reads.load(Ordering::SeqCst), 1, "one read for the five askers");
    assert_eq!(r.spawned(), 1, "and one compile");
}

/// A component that cannot be read is every asker's answer after one read, and the next ask reads again.
fn reload_askers_share_a_failed_read_that_is_not_kept() {
    let sha_other = hex_of(&wat_unique(45));
    type Read = Box<dyn Fn() -> BlobRead + Send + Sync>;
    let too_big = move || {
        let class = crate::store::BlobClass::Component;
        Err(crate::store::blob_oversize_error(&sha_other, class, class.ceiling() + 1))
    };
    let faults: [(&str, Read); 4] = [
        ("gone", Box::new(|| Ok(None))),
        ("other bytes", Box::new(|| Ok(Some(wat_unique(44))))),
        ("unreadable", Box::new(|| Err(io::Error::other("injected")))),
        ("over the cap", Box::new(too_big)),
    ];
    for (i, (what, read)) in faults.into_iter().enumerate() {
        let r = rig(1);
        let bytes = wat_unique(46 + i);
        let sha = hex_of(&bytes);
        let s = Arc::new(r.server());
        let reads = Arc::new(AtomicUsize::new(0));
        let blob: Blob = {
            let n = reads.clone();
            Arc::new(move |_: &str| {
                n.fetch_add(1, Ordering::SeqCst);
                read()
            })
        };
        let (answers, waiting) = five_reload_askers(&r, &s, &sha, &blob, &reads);
        for a in &answers {
            match a {
                Answer::Failed(f) if what == "over the cap" => {
                    assert_eq!((f.class, f.charge), (Class::Refused, false), "[{what}]");
                    assert_eq!(f.detail, "the stored component is larger than this host accepts", "[{what}]");
                }
                Answer::Missing if what != "over the cap" => {}
                other => panic!("[{what}] {other:?}"),
            }
        }
        assert_eq!((waiting, reads.load(Ordering::SeqCst)), (0, 1), "[{what}] one failed read for the five askers");
        assert_eq!(r.spawned(), 0, "[{what}] nothing was compiled");
        let (healed, _) = blob_of(&bytes);
        let e = entry(s.answer(&sha, AskClass::Reload, "p", soon(), &healed));
        assert_eq!(r.opens(s.boot_key(), &bytes, &e), Ok(()), "[{what}] the next ask reads the component again");
    }
}

/// A read that panics ends only the ask that made it: the slot and the turn go to the next waiter.
fn a_read_that_panics_leaves_the_reload_to_the_other_askers() {
    let r = rig(1);
    let bytes = wat_unique(51);
    let sha = hex_of(&bytes);
    let s = Arc::new(r.server());
    let reads = Arc::new(AtomicUsize::new(0));
    let blob: Blob = {
        let (n, b) = (reads.clone(), bytes.clone());
        Arc::new(move |_: &str| {
            assert!(n.fetch_add(1, Ordering::SeqCst) > 0, "injected: the first read panics");
            Ok(Some(b.clone()))
        })
    };
    let rt = tokio::runtime::Builder::new_current_thread().enable_time().build().unwrap();
    let lease = rt.block_on(r.sched.acquire_lazy(None)).expect("the free slot");
    let asks = ["p", "q", "r"].map(|who| {
        let (s, sha, blob) = (s.clone(), sha.clone(), blob.clone());
        std::thread::spawn(move || s.answer(&sha, AskClass::Reload, who, soon(), &*blob))
    });
    let end = Instant::now() + Duration::from_secs(10);
    while r.sched.reload_waiters(&sha) < 3 {
        assert!(Instant::now() < end, "only {} asks wait for the reload", r.sched.reload_waiters(&sha));
        std::thread::sleep(Duration::from_millis(10));
    }
    drop(lease);
    let ended = asks.map(|a| a.join());
    assert_eq!(ended.iter().filter(|a| a.is_err()).count(), 1, "the ask whose read panicked");
    for a in ended.into_iter().flatten() {
        assert_eq!(r.opens(s.boot_key(), &bytes, &entry(a)), Ok(()));
    }
    assert_eq!((reads.load(Ordering::SeqCst), r.spawned()), (2, 1), "the next waiter read and compiled for both");
}

fn two_reload_askers_share_one_compile_through_the_ring() {
    let r = rig(1);
    let bytes = wat_unique(41);
    let sha = hex_of(&bytes);
    let rt = tokio::runtime::Builder::new_current_thread().enable_time().build().unwrap();
    let lease = rt.block_on(r.sched.acquire_lazy(None)).expect("the free slot");
    let s = Arc::new(r.server());
    let blob = {
        let b = bytes.clone();
        Arc::new(move |_: &str| Ok(Some(b.clone())))
    };
    let ask = |who: &'static str| {
        let (s, sha, blob) = (s.clone(), sha.clone(), blob.clone());
        std::thread::spawn(move || s.answer(&sha, AskClass::Reload, who, soon(), &*blob))
    };
    let (a, b) = (ask("p"), ask("q"));
    let end = Instant::now() + Duration::from_secs(10);
    loop {
        let mut keys = r.sched.queued_keys();
        keys.sort();
        if keys == ["p".to_string(), "q".to_string()] {
            break;
        }
        assert!(Instant::now() < end, "both reloads never queued in their own FIFOs: {keys:?}");
        std::thread::sleep(Duration::from_millis(10));
    }
    drop(lease);
    let (ea, eb) = (entry(a.join().unwrap()), entry(b.join().unwrap()));
    assert_eq!(r.spawned(), 1, "one compile for both principals' reloads");
    assert_eq!(ea, eb);
    assert_eq!(r.opens(s.boot_key(), &bytes, &ea), Ok(()));
}

// ------------------------------------------------------------------------------- the server's own engine

/// An entry stored while the pool could not be reserved, or under a higher memory ceiling, is one the pool
/// refuses. A worker has no pool, so the server must refuse it, with the failure it gives in process.
fn an_entry_the_servers_pool_refuses_never_reaches_a_worker() {
    const MIB: usize = 1024 * 1024;
    let shapes = [
        ("two tables in one module", "(table 1 funcref) (table 1 funcref)", 512 * MIB),
        ("a first memory over the ceiling", "(memory 32)", MIB),
    ];
    for (what, fields, ceiling) in shapes {
        let wat = format!("(component (core module $m {fields}) (core instance (instantiate $m)))");
        let bytes = wat::parse_str(wat).unwrap();
        let mut r = rig(2);
        r.seed(&bytes);
        let (blob, _) = blob_of(&bytes);
        let on_demand = r.server();
        entry(on_demand.answer(&hex_of(&bytes), AskClass::First, "alice", soon(), &blob));

        r.lazy.engine = crate::wasm_exec::WasmtimeExecutor::small_pool_engine(ceiling);
        assert_eq!(Fingerprint::of(&r.lazy.engine), r.fp(), "{what}: the fingerprint does not tell the pool apart");
        // Each side forgets the refusals before it, so each one compiles and refuses for itself.
        let forget = |r: &mut Rig| r.lazy.negative = Negative(Arc::new(Mutex::new(LazyNegativeCache::new())));
        let in_process = r.lazy.compile(&bytes, soon()).err().unwrap_or_else(|| panic!("{what}: in process: refused"));
        for class in [AskClass::First, AskClass::Reload] {
            forget(&mut r);
            let before = r.spawned();
            let s = r.server();
            // The second round is answered from what the first one learned: no open and no compile.
            for round in ["first", "again"] {
                match s.answer(&hex_of(&bytes), class, "alice", soon(), &blob) {
                    Answer::Failed(f) => assert_eq!(
                        (f.class, &f.detail),
                        (in_process.class, &in_process.detail),
                        "{what}, {class:?}, {round}"
                    ),
                    other => panic!("{what}, {class:?}, {round}: must be refused, got {other:?}"),
                }
                assert_eq!(r.spawned(), before + 1, "{what}, {class:?}, {round}: one compile of its own refuses it");
                assert_eq!(s.stats().opens, 1, "{what}, {class:?}, {round}: one open");
            }
        }
    }
}

/// An entry the server's pool refuses is neither kept nor sent from memory, however often it is asked for.
fn an_entry_the_servers_pool_refuses_is_never_kept_in_memory() {
    let wat = "(component (core module $m (table 1 funcref) (table 1 funcref)) (core instance (instantiate $m)))";
    let bytes = wat::parse_str(wat).unwrap();
    let mut r = rig(2);
    r.seed(&bytes);
    // Settled, so that only the refusal can keep it out of memory.
    settle(&r, &bytes);
    let on_demand = r.server();
    let _ = ask_ok(&r, &on_demand, &bytes);
    assert!(on_demand.stats().hot_bytes > 0, "without a pool this entry is kept");

    r.lazy.engine = crate::wasm_exec::WasmtimeExecutor::small_pool_engine(512 * 1024 * 1024);
    let (blob, _) = blob_of(&bytes);
    let s = r.server();
    for class in [AskClass::First, AskClass::Reload, AskClass::First] {
        let a = s.answer(&hex_of(&bytes), class, "alice", soon(), &blob);
        let st = s.stats();
        assert_eq!((st.hot_bytes, st.memo_hits), (0, 0), "{class:?}: {st:?}");
        assert!(matches!(a, Answer::Failed(_)), "{class:?}: {a:?}");
        assert_eq!(st.opens, 1, "{class:?}: {st:?}");
    }
}

/// An accepted entry is not opened again when it is answered from memory or read again.
fn an_entry_kept_in_memory_is_opened_once() {
    let r = rig(2);
    let bytes = wat_unique(42);
    r.seed(&bytes);
    settle(&r, &bytes);
    let s = r.server();
    let _ = ask_ok(&r, &s, &bytes);
    let _ = ask_ok(&r, &s, &bytes);
    assert_eq!((counts(&s), s.stats().opens), ((1, 1, 1), 1));
    let path = r.entry_path(&bytes);
    let copy = path.with_extension("copy");
    std::fs::copy(&path, &copy).unwrap();
    std::fs::rename(&copy, &path).unwrap();
    let _ = ask_ok(&r, &s, &bytes);
    assert_eq!((counts(&s), s.stats().opens), ((2, 2, 1), 1));
}

/// The server opens a digest's entry once, not at every hit, and not once for each asker of a burst.
fn a_digest_is_opened_by_the_server_once() {
    let mut r = rig(2);
    let bytes = wat_unique(41);
    r.seed(&bytes);
    r.lazy.engine = crate::wasm_exec::WasmtimeExecutor::small_pool_engine(64 * 1024 * 1024);
    let (blob, _) = blob_of(&bytes);
    const N: usize = 16;
    let (s, sha, barrier) = (r.server(), hex_of(&bytes), Barrier::new(N));
    s.slow_opens();
    std::thread::scope(|scope| {
        for _ in 0..N {
            scope.spawn(|| {
                barrier.wait();
                entry(s.answer(&sha, AskClass::First, "alice", soon(), &blob));
            });
        }
    });
    entry(s.answer(&sha, AskClass::First, "alice", soon(), &blob));
    let st = s.stats();
    // An ask can be answered from the file or from the entry kept in memory.
    assert_eq!((st.hits + st.memo_hits, st.compiles, st.opens), (N as u64 + 1, 0, 1), "{st:?}");
}

#[test]
fn artifact_accessor_hit_miss_boot_key_and_errors() {
    crate::tests::test_support::run_cases!(
        a_hit_is_served_as_boot_key_bytes_without_a_compile,
        the_boot_key_is_per_boot_and_fresh_random_bytes,
        the_boot_key_type_is_wiped_on_drop,
        a_miss_compiles_stores_under_the_cache_key_and_serves_boot_key_bytes,
        a_missing_blob_is_missing_not_failed_and_compiles_nothing,
        a_compile_that_produces_no_component_is_failed_with_the_lazy_failure_and_stores_nothing,
        a_busy_compile_is_failed_busy_with_retry_after,
        an_entry_the_servers_pool_refuses_never_reaches_a_worker,
        an_entry_the_servers_pool_refuses_is_never_kept_in_memory,
        an_entry_kept_in_memory_is_opened_once,
        a_digest_is_opened_by_the_server_once,
    );
}

#[test]
fn artifact_accessor_tampering_and_concurrency() {
    crate::tests::test_support::run_cases!(
        a_tampered_entry_is_recompiled_by_the_parent_and_served,
        a_tampered_entry_never_reaches_the_worker_even_resealed,
        concurrent_asks_for_one_sha_compile_once,
        a_reload_ask_takes_the_principals_ring_turn,
        the_pinned_runner_is_served_from_the_memo,
    );
}

#[test]
fn artifact_accessor_memo_bounds_and_validation() {
    crate::tests::test_support::run_cases!(
        a_memo_is_per_boot_key_so_a_new_server_serves_its_own_key,
        a_tampered_entry_is_recompiled_on_a_reload_ask_too,
        a_first_ask_does_not_wait_behind_another_principals_reload_turn,
        a_waiting_first_use_reads_the_component_again_once_it_has_the_slot,
        two_first_asks_for_one_cold_sha_take_one_waiting_place,
        the_memo_holds_a_bounded_number_of_runners,
        a_malformed_sha_reads_nothing_and_compiles_nothing,
        a_sha_pinned_after_the_server_is_built_is_memoized,
        a_blob_whose_hash_differs_from_the_asked_sha_is_missing,
    );
}

#[test]
fn artifact_accessor_hot_entries() {
    crate::tests::test_support::run_cases!(
        a_second_ask_of_an_ordinary_sha_reads_and_verifies_nothing,
        a_hot_entry_whose_file_is_gone_is_not_served,
        a_hot_entry_damaged_on_disk_is_recompiled_and_overwritten,
        a_change_that_puts_the_modification_time_back_is_still_seen,
        a_replaced_file_is_read_and_verified_again,
        a_file_written_just_now_is_served_but_not_kept,
        a_use_that_is_recorded_makes_the_next_ask_verify_again,
        the_hot_entries_stay_within_their_bound_and_the_least_used_goes_first,
        concurrent_asks_while_the_file_changes_keep_the_byte_count_right,
        an_unchanged_entry_of_a_read_only_cache_stays_in_memory,
        a_hidden_entry_file_hides_its_hot_entry_too,
    );
}

#[test]
fn artifact_accessor_herd_and_vanishing_entry() {
    crate::tests::test_support::run_cases!(
        a_follower_gets_the_leaders_failure,
        an_entry_that_keeps_vanishing_answers_busy_not_forever,
        a_reload_herd_shares_one_compile_and_none_is_busy,
        two_reload_askers_share_one_compile_through_the_ring,
        reload_askers_share_one_read_of_the_component,
        reload_askers_share_a_failed_read_that_is_not_kept,
        a_read_that_panics_leaves_the_reload_to_the_other_askers,
    );
}
