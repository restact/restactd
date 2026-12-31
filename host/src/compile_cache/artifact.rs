//! The parent's artifact accessor (ADR-0180 D1, D2, D6): a worker asks for a component by sha and gets the
//! cache entry re-tagged under a per-boot key K_b. The cache key K never leaves this process.
//!
//! A hit reads the entry and `reseal`s a copy K -> K_b, which verifies the tag under K first, so bytes that
//! did not carry a valid K tag are never re-tagged. The first hit of a digest is also opened here, because a worker
//! has no instance pool to refuse what the server's would. A miss compiles through the parent's own scheduler and
//! compile child, stores under K, then serves a K_b copy of what it stored. One flight per sha for a first ask;
//! reloads share the scheduler's ring item instead, so askers of one sha share a compile either way.

use std::collections::HashMap;
use std::io;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use restact_cwasm::CacheKey;

use super::lazy::{
    verified, Flights, LazyCompiler, LazyFailure, Lead, Prepared, ReadFault, Reloaded, Role, Shared, Unbuilt,
};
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
    /// The entry, tagged under K_b. Shared, so a memo hit and the frame tail copy nothing.
    Entry(Arc<[u8]>),
    /// The compile produced no component; nothing is stored.
    Failed(LazyFailure),
    /// The blob is not in the store, hashes to something else, or the sha is not a digest.
    Missing,
}

#[cfg(test)]
#[derive(Debug, Clone, Default)]
pub(crate) struct ArtifactStats {
    pub hits: u64,
    pub compiles: u64,
    pub file_reads: u64,
    pub entries_checked: u64,
    pub memo_hits: u64,
    pub opens: u64,
}

#[derive(Default)]
#[cfg_attr(not(test), allow(dead_code))] // read by `stats()`, which is a test seam
struct Counters {
    hits: AtomicU64,
    compiles: AtomicU64,
    file_reads: AtomicU64,
    entries_checked: AtomicU64,
    memo_hits: AtomicU64,
    opens: AtomicU64,
}

fn bump(c: &AtomicU64) {
    c.fetch_add(1, Ordering::Relaxed);
}

/// What an answer's length-prefixed JSON head may take: `outcome`, `class`, `retry_after` and a bounded detail.
pub(crate) const ANSWER_HEAD_MAX: usize = 8 * 1024;

/// The most runners the memo keeps. The script runners are two; a worker with store write access can get
/// records pinned, so the memo does not grow with the pins.
pub(crate) const MEMO_MAX_ENTRIES: usize = 4;

/// The most digests whose open is remembered. Past it those not in use are forgotten, which costs each one more open.
const VETTED_MAX: usize = 65_536;

/// The most re-asks one ask makes after a build whose entry is not there to serve (a leader's, or one it waited
/// on). A store that skips the write (the bound, a read-only cache) or an entry that changes under us must not
/// keep the parent compiling and verifying for an ask with no deadline: past it the worker is told to retry.
/// Waiting on another flight, which does no work for the asker, is not counted.
pub(crate) const AGAIN_MAX: usize = 3;

/// One digest's verdict: whether this server's own engine took its artifact, `None` before it was asked. Held
/// locked while the engine opens it.
type Verdict = Arc<Mutex<Option<bool>>>;

pub(crate) struct ArtifactServer {
    lazy: LazyCompiler,
    /// K_b: random per boot, wiped on drop.
    boot: CacheKey,
    flights: Arc<Flights>,
    /// K_b entries of pinned runners, which every worker asks for, at most `MEMO_MAX_ENTRIES`. Shared, so a
    /// lookup clones a pointer under the lock and copies the bytes outside it.
    memo: Mutex<HashMap<String, Arc<[u8]>>>,
    /// The verdict on each digest asked for. An entry can be older than the engine's limits
    /// (stored under another memory ceiling, or while the pool could not be reserved), and the fingerprint does
    /// not cover them.
    vetted: Mutex<HashMap<[u8; 32], Verdict>>,
    counters: Counters,
    /// The no-cache warning is logged once per server, not per ask.
    warned_no_cache: AtomicBool,
    /// While set, this server's own entry-file reads find nothing.
    #[cfg(test)]
    hide_entries: AtomicBool,
    /// While set, an open takes long enough for every asker of a burst to arrive during it.
    #[cfg(test)]
    slow_opens: AtomicBool,
}

fn parse_digest(sha: &str) -> Option<[u8; 32]> {
    // The gate is strict lowercase hex; the parse alone would take a sign or capitals.
    super::bound::is_hex64(sha).then(|| super::StoredDigest::parse(sha)).flatten().map(|d| d.0)
}

enum Led {
    Done(Answer, Option<Shared>),
    /// What another run built is gone: ask again.
    Again,
}

fn deadline_failure() -> LazyFailure {
    LazyFailure { class: Class::Deadline, detail: String::new(), retry_after: 0, charge: false }
}

fn crash_failure() -> LazyFailure {
    let f = super::crash_failure();
    LazyFailure { class: f.class, detail: f.detail, retry_after: 0, charge: false }
}

/// What a worker is told of a stored component over the upload cap; it names no principal or sha.
const OVERSIZED_BLOB_DETAIL: &str = "the stored component is larger than this host accepts";

/// The answer to an ask whose component could not be read. Only an oversize blob is told apart: the worker maps
/// `Missing` like the in-process `Trap` for an unreadable blob.
fn unread(fault: &ReadFault) -> Answer {
    match fault {
        Some(e) if crate::store::blob_oversize_len(e).is_some() => Answer::Failed(LazyFailure {
            class: Class::Refused,
            detail: OVERSIZED_BLOB_DETAIL.to_string(),
            retry_after: 0,
            charge: false,
        }),
        _ => Answer::Missing,
    }
}

impl ArtifactServer {
    /// Draws K_b from the OS; `Err` when no random bytes can be had, which the boot must refuse on.
    pub(crate) fn try_new(lazy: LazyCompiler) -> Result<Self, String> {
        let mut raw = zeroize::Zeroizing::new([0u8; 32]);
        getrandom::fill(&mut raw[..]).map_err(|e| format!("random source: {e}"))?;
        let boot = CacheKey::from_bytes(&raw[..]).map_err(|e| e.to_string())?;
        Ok(Self {
            lazy,
            boot,
            flights: Arc::default(),
            memo: Mutex::new(HashMap::new()),
            vetted: Mutex::new(HashMap::new()),
            counters: Counters::default(),
            warned_no_cache: AtomicBool::new(false),
            #[cfg(test)]
            hide_entries: AtomicBool::new(false),
            #[cfg(test)]
            slow_opens: AtomicBool::new(false),
        })
    }

    #[cfg(test)]
    pub(crate) fn new(lazy: LazyCompiler) -> Self {
        Self::try_new(lazy).expect("random source")
    }

    /// The key a worker opens its entries under.
    pub(crate) fn boot_key(&self) -> &CacheKey {
        &self.boot
    }

    /// The most an answer can hold: the cache's largest entry and its overhead, plus the JSON head. A worker
    /// applies the same number to what it reads (ADR-0180 D4).
    pub(crate) fn answer_cap(&self) -> usize {
        let entry = self.lazy.cache.as_deref().map_or(0, |c| c.cfg.max_entry_bytes.saturating_add(ENTRY_OVERHEAD));
        usize::try_from(entry).unwrap_or(usize::MAX).saturating_add(ANSWER_HEAD_MAX)
    }

    #[cfg(test)]
    pub(crate) fn hide_entry_files(&self, on: bool) {
        self.hide_entries.store(on, Ordering::Relaxed);
    }

    #[cfg(test)]
    pub(crate) fn slow_opens(&self) {
        self.slow_opens.store(true, Ordering::Relaxed);
    }

    #[cfg(test)]
    pub(crate) fn stats(&self) -> ArtifactStats {
        let c = &self.counters;
        ArtifactStats {
            hits: c.hits.load(Ordering::Relaxed),
            compiles: c.compiles.load(Ordering::Relaxed),
            file_reads: c.file_reads.load(Ordering::Relaxed),
            entries_checked: c.entries_checked.load(Ordering::Relaxed),
            memo_hits: c.memo_hits.load(Ordering::Relaxed),
            opens: c.opens.load(Ordering::Relaxed),
        }
    }

    /// Serve `sha`. Blocking: run it on a blocking thread. `ring_key` is the parent's own principal's ring key
    /// (never derived from the ask); `load_blob` reads the component through the store and runs only on a miss: for a
    /// first use before the compile and again after a wait for its slot, for a reload once, by the ask that runs it.
    pub(crate) fn answer(
        &self,
        sha: &str,
        class: AskClass,
        ring_key: &str,
        deadline: Option<Instant>,
        load_blob: &dyn Fn(&str) -> io::Result<Option<Vec<u8>>>,
    ) -> Answer {
        // Without a cache there is no K to re-tag from.
        let Some(cache) = self.lazy.cache.as_deref() else {
            if !self.warned_no_cache.swap(true, Ordering::Relaxed) {
                tracing::warn!(target: crate::telemetry::facade::TARGET_WASM, "artifact accessor: no compile cache, so no entry can be served");
            }
            return Answer::Failed(crash_failure());
        };
        // A malformed sha names no component.
        let Some(digest) = parse_digest(sha) else { return Answer::Missing };
        let pinned = cache.is_pinned(sha);
        let give_up = self.lazy.sched.give_up(deadline);
        let mut again = 0;
        let answer = loop {
            if let Some(e) = self.memo_get(sha) {
                return Answer::Entry(e);
            }
            if let Some(e) = self.cached(cache, sha, &digest) {
                break Answer::Entry(e.into());
            }
            match self.flights.join(sha, deadline, Some(give_up)) {
                Role::TimedOut => break Answer::Failed(deadline_failure()),
                Role::Busy => break Answer::Failed(LazyFailure::busy()),
                Role::Follower(Some(Shared::Failed(f))) => break Answer::Failed(f),
                // Built: the leader stored it, so the next pass usually hits (the store can be skipped), and one that
                // does not is a re-ask.
                Role::Follower(Some(Shared::Built)) => {
                    again += 1;
                    if again > AGAIN_MAX {
                        break Answer::Failed(LazyFailure::busy());
                    }
                }
                // Nothing shared: the follower waited on a flight and did no work, so it takes the lead next pass.
                Role::Follower(_) => {}
                Role::Leader(lead) => {
                    let mut lead = Some(lead);
                    let by = (deadline, give_up);
                    let (answer, shared) =
                        match self.lead(&mut lead, cache, sha, &digest, class, ring_key, by, load_blob) {
                            Led::Done(a, s) => (a, s),
                            // The entry another run built is gone again: ask again while there is time.
                            Led::Again if deadline.is_some_and(|d| d <= Instant::now()) => {
                                (Answer::Failed(deadline_failure()), None)
                            }
                            Led::Again => {
                                drop(lead);
                                again += 1;
                                if again > AGAIN_MAX {
                                    break Answer::Failed(LazyFailure::busy());
                                }
                                continue;
                            }
                        };
                    if let Some(l) = lead {
                        l.finish(shared);
                    }
                    break answer;
                }
            }
        };
        if let (true, Answer::Entry(e)) = (pinned, &answer) {
            self.memoize(sha, e);
        }
        answer
    }

    fn memo_get(&self, sha: &str) -> Option<Arc<[u8]>> {
        let held = self.memo.lock_safe().get(sha).cloned()?;
        bump(&self.counters.memo_hits);
        Some(held)
    }

    /// Keep a pinned runner's entry, unless the memo is full. It shares the answer's buffer.
    fn memoize(&self, sha: &str, entry: &Arc<[u8]>) {
        let mut memo = self.memo.lock_safe();
        if memo.len() < MEMO_MAX_ENTRIES && !memo.contains_key(sha) {
            memo.insert(sha.to_string(), entry.clone());
        }
    }

    /// The entry file, read and verified under K, returned re-tagged under K_b.
    fn tagged(&self, cache: &CompileCache, sha: &str, digest: &[u8; 32]) -> Option<(Vec<u8>, super::Found)> {
        #[cfg(test)]
        if self.hide_entries.load(Ordering::Relaxed) {
            return None;
        }
        let path = self.entry_path(cache, sha);
        let mut found = read_entry(&path, cache.cfg.max_entry_bytes.saturating_add(ENTRY_OVERHEAD)).ok().flatten()?;
        bump(&self.counters.file_reads);
        bump(&self.counters.entries_checked);
        if !self.vet(cache, &path, digest, &found.bytes) {
            return None;
        }
        // Verified under K before it carries a K_b tag: bytes an attacker wrote are never re-tagged.
        let mut copy = std::mem::take(&mut found.bytes);
        restact_cwasm::reseal(&cache.cfg.key, &self.boot, &cache.fp, digest, &mut copy).ok()?;
        Some((copy, found))
    }

    /// Whether this server's engine takes the entry, asked once per digest: askers of one digest wait for the first
    /// one's open, so a burst never holds several copies of its code, and other digests are not held up. A refused
    /// entry is no hit, as in `lookup_entry`, so both backends then compile it and refuse it alike. The refusal
    /// stands until a compile here yields a component, so asking again costs no open.
    fn vet(&self, cache: &CompileCache, path: &std::path::Path, digest: &[u8; 32], entry: &[u8]) -> bool {
        let slot = self.vetted_slot(digest);
        let mut verdict = slot.lock_safe();
        if let Some(taken) = *verdict {
            return taken;
        }
        bump(&self.counters.opens);
        #[cfg(test)]
        if self.slow_opens.load(Ordering::Relaxed) {
            std::thread::sleep(std::time::Duration::from_millis(500));
        }
        let admit = |c: &[u8], n: usize| self.lazy.policy.admit(c, n).map(|_| ());
        let opened = restact_cwasm::open(&self.lazy.engine, &cache.cfg.key, &cache.fp, digest, entry, admit);
        if let Err(e) = &opened {
            cache.rejected.fetch_add(1, Ordering::Relaxed);
            cache.warn_once(path, &format!("rejected ({e}); recompiling"));
        }
        *verdict.insert(opened.is_ok())
    }

    fn vetted_slot(&self, digest: &[u8; 32]) -> Verdict {
        let mut vetted = self.vetted.lock_safe();
        if vetted.len() >= VETTED_MAX && !vetted.contains_key(digest) {
            vetted.retain(|_, slot| Arc::strong_count(slot) > 1);
        }
        vetted.entry(*digest).or_default().clone()
    }

    /// The disk hit: the entry file re-tagged. A tag failure is ADR-0119 D5, so it is no hit and the miss path
    /// overwrites the entry.
    fn cached(&self, cache: &CompileCache, sha: &str, digest: &[u8; 32]) -> Option<Vec<u8>> {
        let (entry, found) = self.tagged(cache, sha, digest)?;
        bump(&self.counters.hits);
        cache.hits.fetch_add(1, Ordering::Relaxed);
        cache.refresh_loaded(&found.file, found.mtime, digest);
        Some(entry)
    }

    fn entry_path(&self, cache: &CompileCache, sha: &str) -> std::path::PathBuf {
        cache.cfg.root.join("v1").join(cache.fp.prefix()).join(format!("{sha}.cwasm"))
    }

    /// The flight's leader: compile (or find what another run built) and answer. What is true of the bytes goes
    /// to the followers. A reload ends the flight before it waits for its ring turn: the ring is where askers of
    /// one sha de-duplicate, and a flight held across that wait would make another principal's ask wait on this
    /// one's turn.
    #[allow(clippy::too_many_arguments)]
    fn lead(
        &self,
        lead: &mut Option<Lead>,
        cache: &CompileCache,
        sha: &str,
        digest: &[u8; 32],
        class: AskClass,
        ring_key: &str,
        (deadline, give_up): (Option<Instant>, Instant),
        load_blob: &dyn Fn(&str) -> io::Result<Option<Vec<u8>>>,
    ) -> Led {
        // A flight that ended between this caller's miss and its election has stored the entry.
        if let Some(e) = self.cached(cache, sha, digest) {
            return Led::Done(Answer::Entry(e.into()), Some(Shared::Built));
        }
        if let Some(f) = self.lazy.remembered(digest) {
            return Led::Done(Answer::Failed(f.clone()), Shared::of_failure(&f));
        }
        let (built, run) = match class {
            AskClass::First => {
                let bytes = match verified(load_blob(sha), digest) {
                    Ok(b) => b,
                    Err(fault) => return Led::Done(unread(&fault), None),
                };
                bump(&self.counters.compiles);
                // `compile_first` checks these against the digest itself.
                let reread = || load_blob(sha).map_err(|e| Some(Arc::new(e)))?.ok_or(None);
                match self.lazy.compile_first(bytes, deadline, give_up, lead.as_ref(), reread) {
                    Ok(b) => (Reloaded::Built(Box::new(b)), None),
                    Err(Unbuilt::Failed(f)) => (Reloaded::Failed(f), None),
                    Err(Unbuilt::Gone(fault)) => return Led::Done(unread(&fault.flatten()), None),
                }
            }
            AskClass::Reload => {
                if let Some(l) = lead.take() {
                    l.finish(None);
                }
                bump(&self.counters.compiles);
                match self.lazy.open_reload(digest, deadline) {
                    Ok(Prepared::Opened(b)) => (Reloaded::Built(Box::new(b)), None),
                    Err(f) => (Reloaded::Failed(f), None),
                    Ok(Prepared::Compile(probe)) => {
                        let cached = || self.tagged(cache, sha, digest).is_some();
                        self.lazy.compile_reload(probe, deadline, ring_key, &cached, &|| load_blob(sha))
                    }
                }
            }
        };
        let (answer, shared) = match built {
            Reloaded::Failed(f) => (Answer::Failed(f.clone()), Shared::of_failure(&f)),
            Reloaded::Shared(Shared::Failed(f)) => (Answer::Failed(f), None),
            Reloaded::Shared(Shared::Unread(fault)) => (unread(&fault), Some(Shared::Unread(fault))),
            Reloaded::Shared(_) => match self.cached(cache, sha, digest) {
                Some(e) => (Answer::Entry(e.into()), Some(Shared::Built)),
                None => return Self::again(run),
            },
            Reloaded::Built(b) => {
                let (_component, _census, pending, opened, lease) = *b;
                *self.vetted_slot(digest).lock_safe() = Some(true);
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
                        match self.cached(cache, sha, digest) {
                            Some(e) => (Answer::Entry(e.into()), Some(Shared::Built)),
                            None => return Self::again(run),
                        }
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
        Led::Done(answer, shared)
    }

    /// Nothing was built for the waiters: the ring item goes back to them.
    fn again(run: Option<super::sched::Run>) -> Led {
        if let Some(run) = run {
            run.finish(None);
        }
        Led::Again
    }

    /// K_b bytes from the sealed entry this server just stored.
    fn retag(&self, cache: &CompileCache, digest: &[u8; 32], mut sealed: Vec<u8>) -> (Answer, Option<Shared>) {
        match restact_cwasm::reseal(&cache.cfg.key, &self.boot, &cache.fp, digest, &mut sealed) {
            Ok(()) => (Answer::Entry(sealed.into()), Some(Shared::Built)),
            Err(e) => {
                tracing::warn!(target: crate::telemetry::facade::TARGET_WASM, "artifact accessor: could not re-tag a stored entry: {e}");
                (Answer::Failed(crash_failure()), None)
            }
        }
    }
}
