//! The parent's artifact accessor (ADR-0180 D1, D2, D6): given a sha, the parent serves a worker the component's
//! cache entry re-tagged under a per-boot key K_b, never under the cache key K, compiling through its own
//! scheduler and compile child on a miss. Real compile child, real disk cache, real scheduler.
//!
//! The API these tests name (compile-red until it exists), in `compile_cache/artifact.rs`:
//! ```ignore
//! pub(crate) enum AskClass { First, Reload }
//! pub(crate) enum Answer { Entry(Vec<u8>), Failed(LazyFailure), Missing }      // Debug
//! pub(crate) struct ArtifactStats { hits, compiles, file_reads, verifies, memo_hits: u64 }  // Debug, Clone
//! pub(crate) struct ArtifactServer;                                            // Send + Sync
//! impl ArtifactServer {
//!     fn new(lazy: LazyCompiler) -> Self;          // K_b: 32 random bytes per call, held as a CacheKey
//!     fn boot_key(&self) -> &CacheKey;
//!     /// Blocking, run on a blocking thread. `ring_key` is the parent's own principal's `ring_key(load_key_of(p))`.
//!     /// `load_blob` reads the component through the store and is called only on a miss.
//!     fn answer(&self, sha: &str, class: AskClass, ring_key: &str, deadline: Option<Instant>,
//!               load_blob: &dyn Fn(&str) -> Option<Vec<u8>>) -> Answer;
//!     #[cfg(test)] fn stats(&self) -> ArtifactStats;
//! }
//! ```
//! `hits` counts disk entries served, `compiles` the compiles this server led, `file_reads` the entry-file reads,
//! `verifies` the K verifications (a `reseal` from K), `memo_hits` the pinned-runner memo's answers. A pinned sha is
//! a hex in `cache.pins()` (`CompileCache::pin`), read at ask time.
//! Also a `#[cfg(test)] Scheduler::queued_keys(&self) -> Vec<String>`: the ring keys whose FIFO is not empty.
//!
//! Child spawns are counted by the stub child script itself (`COUNT`), so "no compile" does not rest on the
//! server's own counter.
//!
//! Run with `cargo test -p restactd --lib artifact_accessor`.
#![allow(clippy::disallowed_methods)] // test code compiles fixtures directly (ADR-0119 D1 pins production code)
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Barrier, Mutex};
use std::time::{Duration, Instant};

use restact_cwasm::{open, reseal, CacheKey, Error, Fingerprint};
use sha2::{Digest, Sha256};

use crate::compile_cache::artifact::{Answer, ArtifactServer, AskClass};
use crate::compile_cache::lazy::{LazyCompiler, Negative};
use crate::compile_cache::sched::{LazyNegativeCache, Scheduler};
use crate::compile_cache::CompileCache;
use crate::compile_child::{ChildConfig, Class};
use crate::tests::compile_deploy_tests::{read_lines, wat_unique};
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
    let cfg = crate::compile_cache::CompileCacheConfig::resolve(lookup).expect("not fatal").expect("a fresh root enables the cache");
    // The child's own engine settings, so its fingerprint is the cache's.
    let engine = crate::compile_child::child_engine(false).expect("engine");
    let cache = Arc::new(CompileCache::for_engine(cfg, &engine));
    let child_dir = tempfile::tempdir().unwrap();
    let child = ChildConfig::new(stub_exe(child_dir.path())).memory_mb(128).cpu_seconds(2).deadline(Duration::from_secs(120));
    let sched = Scheduler::new(slots, 2);
    let lazy = LazyCompiler {
        cfg: child,
        policy: CensusPolicy::default(),
        engine,
        cache: Some(cache.clone()),
        sched: sched.clone(),
        negative: Negative::Memory(Arc::new(Mutex::new(LazyNegativeCache::new()))),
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
        let (_, _, pending, _, lease) = self.lazy.compile(bytes, None).unwrap_or_else(|f| panic!("seed compile: {f:?}"));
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

/// Serves `bytes` for any sha and counts the reads.
fn blob_of(bytes: &[u8]) -> (impl Fn(&str) -> Option<Vec<u8>> + Send + Sync, Arc<AtomicUsize>) {
    let n = Arc::new(AtomicUsize::new(0));
    let (b, c) = (bytes.to_vec(), n.clone());
    (
        move |_: &str| {
            c.fetch_add(1, Ordering::SeqCst);
            Some(b.clone())
        },
        n,
    )
}

fn entry(a: Answer) -> Vec<u8> {
    match a {
        Answer::Entry(e) => e,
        other => panic!("expected an entry, got {other:?}"),
    }
}

// ---------------------------------------------------------------------------------------------- B4

#[test]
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
    assert_eq!(r.opens(r.k(), &bytes, &e), Err(Error::Tag), "and never under K: the worker's copy carries no cache-key tag");
    assert_ne!(s.boot_key().as_bytes(), r.k().as_bytes());
}

#[test]
fn the_boot_key_is_per_boot_and_fresh_random_bytes() {
    let r = rig(1);
    let (a, b) = (r.server(), r.server());
    assert_eq!(a.boot_key().as_bytes().len(), 32);
    assert_ne!(a.boot_key().as_bytes(), b.boot_key().as_bytes(), "each boot draws its own key");
    assert_ne!(a.boot_key().as_bytes(), r.k().as_bytes());
    assert_ne!(a.boot_key().as_bytes(), [0u8; 32].as_slice());
}

#[test]
fn the_boot_key_type_is_wiped_on_drop() {
    fn wiped<T: zeroize::ZeroizeOnDrop>(_: &T) {}
    let r = rig(1);
    let s = r.server();
    wiped(s.boot_key());
}

// ---------------------------------------------------------------------------------------------- miss

#[test]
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

#[test]
fn a_missing_blob_is_missing_not_failed_and_compiles_nothing() {
    let r = rig(1);
    let bytes = wat_unique(3);
    let s = r.server();
    let a = s.answer(&hex_of(&bytes), AskClass::First, "alice", soon(), &|_| None);
    assert!(matches!(a, Answer::Missing), "{a:?}");
    assert_eq!(r.spawned(), 0);
    assert!(!r.entry_path(&bytes).exists());
}

#[test]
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

#[test]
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

#[test]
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

#[test]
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
    let s = r.server();
    let (blob, _) = blob_of(&bytes);
    let e = entry(s.answer(&hex_of(&bytes), AskClass::First, "alice", soon(), &blob));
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

#[test]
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

#[test]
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
        assert!(Instant::now() < end, "the reload ask never queued in the scheduler's ring (the intercept did not fire)");
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(r.sched.queued_keys(), vec![ring.clone()], "queued in the caller's FIFO and no other: not a key from the sha");
    assert_ne!(ring, sha);
    drop(lease);
    let e = entry(asker.join().unwrap());
    assert_eq!(r.opens(s.boot_key(), &bytes, &e), Ok(()));
}

// ---------------------------------------------------------------------------------------------- B14

#[test]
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
    assert_eq!(a.verifies, 1, "and verifies it under K once: {a:?}");
    // The memo must not depend on the file: removing it proves no later read.
    std::fs::remove_file(r.entry_path(&bytes)).unwrap();
    let second = entry(s.answer(&sha, AskClass::Reload, "bob", soon(), &blob));
    let b = s.stats();
    assert_eq!((b.file_reads, b.verifies), (a.file_reads, a.verifies), "no file read and no K verify on the second ask: {b:?}");
    assert_eq!(b.memo_hits, 1, "{b:?}");
    assert_eq!(first, second, "the memo holds the same K_b bytes");
    assert_eq!(r.opens(s.boot_key(), &bytes, &second), Ok(()));
    assert_eq!(r.spawned(), 1, "only the seed compiled");
}

#[test]
fn an_unpinned_sha_is_never_memoized() {
    let r = rig(2);
    let bytes = wat_unique(11);
    let sha = hex_of(&bytes);
    r.seed(&bytes);
    let s = r.server();
    let (blob, _) = blob_of(&bytes);
    let _ = entry(s.answer(&sha, AskClass::First, "alice", soon(), &blob));
    let _ = entry(s.answer(&sha, AskClass::Reload, "alice", soon(), &blob));
    let st = s.stats();
    assert_eq!((st.file_reads, st.verifies, st.memo_hits), (2, 2, 0), "each ask of an ordinary sha reads and verifies: {st:?}");
}

#[test]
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

