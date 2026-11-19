//! The parent's artifact accessor (ADR-0180 D1, D2, D6): a worker asks for a component by sha and gets the
//! cache entry re-tagged under a per-boot key K_b. The cache key K never leaves this process.
//!
//! A hit reads the entry and `reseal`s a copy K -> K_b, which verifies the tag under K first, so bytes that
//! did not carry a valid K tag are never re-tagged. A miss compiles through the parent's own scheduler and
//! compile child, stores under K, then serves a K_b copy of what it stored. One flight per sha, so concurrent
//! askers share a compile.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use restact_cwasm::CacheKey;
use sha2::{Digest, Sha256};

use super::lazy::{Flights, LazyCompiler, LazyFailure, Reloaded, Role, Shared};
use super::{read_entry, CompileCache, ENTRY_OVERHEAD};
use crate::compile_child::Class;
use crate::sync::LockExt;

/// How the worker came to ask: its first ask for a sha, or a repeat after its own cache evicted the component.
/// The parent derives it, so a worker cannot buy the priority class.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AskClass {
    First,
    Reload,
}

/// What an ask came to.
#[derive(Debug)]
pub(crate) enum Answer {
    /// The entry, tagged under K_b.
    Entry(Vec<u8>),
    /// The compile produced no component; nothing is stored.
    Failed(LazyFailure),
    /// The blob is not in the store.
    Missing,
}

#[derive(Debug, Clone, Default)]
pub(crate) struct ArtifactStats {
    pub hits: u64,
    pub compiles: u64,
    pub file_reads: u64,
    pub verifies: u64,
    pub memo_hits: u64,
}

#[derive(Default)]
#[cfg_attr(not(test), allow(dead_code))] // read by `stats()`, which is a test seam
struct Counters {
    hits: AtomicU64,
    compiles: AtomicU64,
    file_reads: AtomicU64,
    verifies: AtomicU64,
    memo_hits: AtomicU64,
}

fn bump(c: &AtomicU64) {
    c.fetch_add(1, Ordering::Relaxed);
}

pub(crate) struct ArtifactServer {
    lazy: LazyCompiler,
    /// K_b: random per boot, never equal to K, wiped on drop.
    boot: CacheKey,
    flights: Arc<Flights>,
    /// K_b entries of pinned runners, which every worker asks for. Only pinned shas, so it holds as many
    /// entries as the host has runners.
    memo: Mutex<HashMap<String, Vec<u8>>>,
    counters: Counters,
}

fn parse_digest(sha: &str) -> Option<[u8; 32]> {
    if sha.len() != 64 {
        return None;
    }
    let mut out = [0u8; 32];
    for (i, b) in out.iter_mut().enumerate() {
        let pair = sha.get(2 * i..2 * i + 2)?;
        if !pair.bytes().all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c)) {
            return None;
        }
        *b = u8::from_str_radix(pair, 16).ok()?;
    }
    Some(out)
}

fn crash_failure() -> LazyFailure {
    LazyFailure { class: Class::Crash, detail: "the host could not compile the component".to_string(), retry_after: 0, charge: false }
}

impl ArtifactServer {
    /// Draws K_b from the OS; `Err` when no random bytes can be had, which the boot must refuse on.
    pub(crate) fn try_new(lazy: LazyCompiler) -> Result<Self, String> {
        let mut raw = zeroize::Zeroizing::new([0u8; 32]);
        getrandom::fill(&mut raw[..]).map_err(|e| format!("random source: {e}"))?;
        let boot = CacheKey::from_bytes(&raw[..]).map_err(|e| e.to_string())?;
        Ok(Self { lazy, boot, flights: Arc::default(), memo: Mutex::new(HashMap::new()), counters: Counters::default() })
    }

    #[cfg(test)]
    pub(crate) fn new(lazy: LazyCompiler) -> Self {
        Self::try_new(lazy).expect("random source")
    }

    /// The key a worker opens its entries under.
    pub(crate) fn boot_key(&self) -> &CacheKey {
        &self.boot
    }

    #[cfg(test)]
    pub(crate) fn stats(&self) -> ArtifactStats {
        let c = &self.counters;
        ArtifactStats {
            hits: c.hits.load(Ordering::Relaxed),
            compiles: c.compiles.load(Ordering::Relaxed),
            file_reads: c.file_reads.load(Ordering::Relaxed),
            verifies: c.verifies.load(Ordering::Relaxed),
            memo_hits: c.memo_hits.load(Ordering::Relaxed),
        }
    }

    /// Serve `sha`. Blocking: run it on a blocking thread. `ring_key` is the parent's own principal's ring key
    /// (never derived from the ask); `load_blob` reads the component through the store and runs only on a miss.
    pub(crate) fn answer(
        &self,
        sha: &str,
        class: AskClass,
        ring_key: &str,
        deadline: Option<Instant>,
        load_blob: &dyn Fn(&str) -> Option<Vec<u8>>,
    ) -> Answer {
        // Without a cache there is no K to re-tag from.
        let Some(cache) = self.lazy.cache.as_deref() else { return Answer::Failed(crash_failure()) };
        // A malformed sha names no component.
        let Some(digest) = parse_digest(sha) else { return Answer::Missing };
        let pinned = cache.is_pinned(sha);
        let answer = loop {
            if let Some(e) = self.cached(cache, sha, &digest) {
                break Answer::Entry(e);
            }
            match self.flights.join(sha, deadline) {
                Role::TimedOut => break Answer::Failed(LazyFailure { class: Class::Deadline, detail: String::new(), retry_after: 0, charge: false }),
                Role::Follower(Some(Shared::Failed(f))) => break Answer::Failed(f),
                // Built: the leader stored it, so the next pass hits. Nothing shared: this caller takes the lead.
                Role::Follower(_) => continue,
                Role::Leader(lead) => {
                    let (answer, shared) = self.lead(cache, sha, &digest, class, ring_key, deadline, load_blob);
                    lead.finish(shared);
                    break answer;
                }
            }
        };
        if let (true, Answer::Entry(e)) = (pinned, &answer) {
            self.memo.lock_safe().insert(sha.to_string(), e.clone());
        }
        answer
    }

    /// The disk hit: the pinned runner's memo, else the entry file re-tagged. A tag failure is ADR-0119 D5, so it
    /// is no hit and the miss path overwrites the entry.
    fn cached(&self, cache: &CompileCache, sha: &str, digest: &[u8; 32]) -> Option<Vec<u8>> {
        if let Some(e) = self.memo.lock_safe().get(sha) {
            bump(&self.counters.memo_hits);
            return Some(e.clone());
        }
        let path = self.entry_path(cache, sha);
        let found = read_entry(&path, cache.cfg.max_entry_bytes.saturating_add(ENTRY_OVERHEAD)).ok().flatten()?;
        bump(&self.counters.file_reads);
        bump(&self.counters.verifies);
        let mut entry = found.bytes;
        // Verified under K before it carries a K_b tag: bytes an attacker wrote are never re-tagged.
        restact_cwasm::reseal(&cache.cfg.key, &self.boot, &cache.fp, digest, &mut entry).ok()?;
        bump(&self.counters.hits);
        cache.hits.fetch_add(1, Ordering::Relaxed);
        cache.refresh_loaded(&found.file, found.mtime, digest);
        Some(entry)
    }

    fn entry_path(&self, cache: &CompileCache, sha: &str) -> std::path::PathBuf {
        cache.cfg.root.join("v1").join(cache.fp.prefix()).join(format!("{sha}.cwasm"))
    }

    /// The flight's leader: compile (or find what another run built) and answer. What is true of the bytes goes
    /// to the followers.
    #[allow(clippy::too_many_arguments)]
    fn lead(
        &self,
        cache: &CompileCache,
        sha: &str,
        digest: &[u8; 32],
        class: AskClass,
        ring_key: &str,
        deadline: Option<Instant>,
        load_blob: &dyn Fn(&str) -> Option<Vec<u8>>,
    ) -> (Answer, Option<Shared>) {
        // A flight that ended between this caller's miss and its election has stored the entry.
        if let Some(e) = self.cached(cache, sha, digest) {
            return (Answer::Entry(e), Some(Shared::Built));
        }
        if let Some(f) = self.lazy.remembered(digest) {
            return (Answer::Failed(f.clone()), Shared::of_failure(&f));
        }
        let Some(bytes) = load_blob(sha).filter(|b| Sha256::digest(b).as_slice() == digest) else {
            return (Answer::Missing, None);
        };
        bump(&self.counters.compiles);
        let path = self.entry_path(cache, sha);
        let (built, run) = match class {
            AskClass::First => match self.lazy.compile(&bytes, deadline) {
                Ok(b) => (Reloaded::Built(Box::new(b)), None),
                Err(f) => (Reloaded::Failed(f), None),
            },
            AskClass::Reload => self.lazy.compile_reload(&bytes, deadline, sha, ring_key, &|| path.is_file()),
        };
        let (answer, shared) = match built {
            Reloaded::Failed(f) => (Answer::Failed(f.clone()), Shared::of_failure(&f)),
            Reloaded::Shared(Shared::Failed(f)) => (Answer::Failed(f), None),
            Reloaded::Shared(_) => self.after_other_run(cache, sha, digest),
            Reloaded::Built(b) => {
                let (_component, _census, pending, opened, lease) = *b;
                match pending {
                    Some(pending) => {
                        let sealed = pending.sealed.clone();
                        // Stored before the slot is freed and the followers told: the next asker finds the entry.
                        pending.store(cache);
                        drop(lease);
                        self.retag(cache, digest, sealed)
                    }
                    None if opened => {
                        drop(lease);
                        self.after_other_run(cache, sha, digest)
                    }
                    None => {
                        drop(lease);
                        (Answer::Failed(crash_failure()), None)
                    }
                }
            }
        };
        if let Some(run) = run {
            run.finish(shared.clone());
        }
        (answer, shared)
    }

    /// Another run built the entry (or it opened): look on disk again. Gone meanwhile reads as busy, so the
    /// worker retries.
    fn after_other_run(&self, cache: &CompileCache, sha: &str, digest: &[u8; 32]) -> (Answer, Option<Shared>) {
        match self.cached(cache, sha, digest) {
            Some(e) => (Answer::Entry(e), Some(Shared::Built)),
            None => (Answer::Failed(LazyFailure::busy()), None),
        }
    }

    /// K_b bytes from the sealed entry this server just stored.
    fn retag(&self, cache: &CompileCache, digest: &[u8; 32], mut sealed: Vec<u8>) -> (Answer, Option<Shared>) {
        match restact_cwasm::reseal(&cache.cfg.key, &self.boot, &cache.fp, digest, &mut sealed) {
            Ok(()) => (Answer::Entry(sealed), Some(Shared::Built)),
            Err(e) => {
                tracing::warn!(target: crate::telemetry::facade::TARGET_WASM, "artifact accessor: could not re-tag a stored entry: {e}");
                (Answer::Failed(crash_failure()), None)
            }
        }
    }
}
