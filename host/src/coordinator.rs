//! The `Coordinator` seam: object-write coordination + server-initiated-work
//! claims behind a trait (ADR-0050).
//!
//! Today the host coordinates concurrent object writes with a per-process map of
//! per-storage-key locks. The load→validate→persist cycle for a key is serialized
//! by holding that key's lock, so two writers of the same object (e.g. a shared
//! counter) cannot lose an update; schedules fire on a single node by construction.
//!
//! Horizontal scaling ([ADR-0050]) needs both to span NODES: a write on node A must
//! serialize against a write on node B, and a due schedule must fire on exactly one
//! node. This trait is the injection point. [`InProcessCoordinator`] reproduces
//! today's single-node behavior **exactly** (the default; dep-free, byte-identical),
//! and the PostgreSQL implementation (behind the `postgres` feature) maps the same
//! calls onto session advisory locks + a `last_fired` compare-and-swap.
//!
//! [`FileLockCoordinator`] ([ADR-0072]) closes the gap between those two: a single host
//! running `RESTACT_ISOLATION=process` executes every verb in a SEPARATE OS process, so
//! `InProcessCoordinator`'s stripes — process-local by construction — provide no mutual
//! exclusion at all for a write performed by a worker. It maps
//! [`Coordinator::with_locks`] onto `flock(LOCK_EX)` over per-stripe lock files under
//! the data dir, so the parent and every worker contend on the same locks. It is chosen
//! by [`wants_cross_process_locks`], and a failure to establish those locks is FATAL for
//! the caller (see that function's docs) — never a silent downgrade.
//!
//! The operations:
//! * [`Coordinator::lock_for`] — a single-key lock for a SNAPSHOT read
//!   (`wasm_exec`'s foreign-object load), where a per-node lock is sufficient (a
//!   row read is atomic; the commit path below is what guarantees write correctness).
//! * [`Coordinator::stripe_of`] — the stripe index a key maps to under the coordinator's own
//!   keyed hash; `lock_set_for` and `with_locks` both order by it.
//! * [`Coordinator::lock_set_for`] — the distinct `lock_for` locks for a SET of keys, in
//!   `with_locks` stripe order, so the snapshot takes each stripe once and cannot deadlock
//!   against a writer.
//! * [`Coordinator::with_locks`] — hold exclusive locks on a SET of keys across a
//!   write critical section (the `body` does the reload→validate→persist). This is
//!   where cross-node mutual exclusion for object writes lives.
//! * [`Coordinator::claim_schedule`] — atomically claim the right to fire a due
//!   schedule (advancing + persisting its `last_fired`), so it fires once cluster-wide.
//! * [`Coordinator::claim_subscription_fire`] — claim a (subscription, event) so it
//!   is decided once cluster-wide, in seq order.
//! * [`Coordinator::notify_registry_change`] — signal peer nodes that a verb's
//!   deployment record changed, so they reload that route's in-memory registry entry
//!   (the control-plane analogue of the data-plane event fan-out).
//!
//! [ADR-0050]: ../../spec/decisions/0050-postgres-active-active-backend.md
//! [ADR-0072]: ../../spec/decisions/0072-cross-process-write-coordination.md

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, TryLockError};
use std::time::{Duration, Instant};

use crate::store::{RegistrationRecord, Store};
use crate::sync::LockExt;
use crate::wasm_exec::InvokeError;

/// One subscription's outcome in a topic claim ([`Coordinator::claim_subscription_fires_on`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Claim {
    /// This node advanced the cursor and delivers.
    Won,
    /// This node advanced the cursor, but the topic was deleted after the event: it is skipped, and this node,
    /// the only one that can say so, logs it. Only a transport with a shared log can report it.
    #[cfg_attr(not(feature = "postgres"), allow(dead_code))]
    Refused,
    /// A peer decided the pair, or the claim failed (fail closed).
    Lost,
}

/// Coordinates object-write critical sections + schedule firing across the
/// deployment. The single-node default is [`InProcessCoordinator`]; the clustered
/// impl is the PostgreSQL backend (ADR-0050).
///
/// `with_locks` acquires MULTIPLE keys in **sorted order** (deadlock-free, the
/// `persist_atomic` pattern); any implementation must honor that ordering. A shared-state lock key
/// (`registry::shared_lock_key`) is one more key of that one call, or of `lock_set_for`: it is never taken by a
/// nested call or while another lock is held (ADR-0209).
pub trait Coordinator: Send + Sync {
    /// The single-key lock (a stripe) guarding `key`'s snapshot read. In-process this is
    /// an `Arc<Mutex<()>>`; the PostgreSQL impl returns a (per-node) one too
    /// — a snapshot SELECT is atomic, so the read needs no cross-node lock (the
    /// write commit in [`with_locks`](Self::with_locks) is what serializes writers).
    fn lock_for(&self, key: &str) -> Arc<Mutex<()>>;

    /// The index of the stripe `key` maps to under this coordinator's own keyed hash. The
    /// stripe hash is seeded per instance (per data directory under process isolation), so
    /// the order can only come from the instance. A coordinator that maps keys through a `LockStripes` returns its index; a
    /// wrapper must forward to what it wraps, or the snapshot order disagrees with the
    /// wrapped `with_locks` order.
    fn stripe_of(&self, key: &str) -> usize;

    /// The snapshot-read locks for a SET of keys: the distinct `lock_for` mutexes, in the
    /// global order a caller must take them in. The mutexes are non-reentrant, and two
    /// keys can share one (a stripe), so a reader that takes `lock_for` per key blocks on
    /// itself when they collide, and takes the stripes in a different order than
    /// [`with_locks`](Self::with_locks) does, which can deadlock against a concurrent
    /// writer. A caller locks the returned mutexes front to back, once each, and holds
    /// them across its reads. The default orders by [`stripe_of`](Self::stripe_of) (the order
    /// the in-process `with_locks` takes stripes in) and dedupes by identity; `stripe_of`
    /// must return the index `lock_for` uses. Like `lock_for` it takes no cross-process or cross-node lock.
    fn lock_set_for(&self, keys: &[&str]) -> Vec<Arc<Mutex<()>>> {
        let mut by_stripe: Vec<(usize, &str)> = keys.iter().map(|k| (self.stripe_of(k), *k)).collect();
        // (stripe, key) is a total order, so the result does not depend on input order.
        by_stripe.sort_unstable();
        let mut out: Vec<Arc<Mutex<()>>> = Vec::with_capacity(by_stripe.len());
        for (_, k) in by_stripe {
            let m = self.lock_for(k);
            if !out.iter().any(|o| Arc::ptr_eq(o, &m)) {
                out.push(m);
            }
        }
        out
    }

    /// Whether this coordinator's locks exclude OTHER NODES (a shared database), so the verb
    /// critical section (`management::verb_section`) must take a cluster lock and re-read the
    /// route before deciding. `false` for every single-process coordinator. An embedder's custom
    /// multi-node coordinator keeps per-process verb sections until it overrides this (restact#204).
    fn spans_nodes(&self) -> bool {
        false
    }

    /// Whether a held [`lock_for`](Self::lock_for) mutex keeps out a [`with_locks`](Self::with_locks) body on the
    /// same key. Where it does, a verb's snapshot holds its locks until it has read the ancestors, so it does not miss
    /// at both a value a writer moves from an ancestor to the object. Where it does not, the locks would only make
    /// other snapshots on the stripe wait, so the snapshot takes none. The default is the answer that is always safe.
    fn snapshot_locks_exclude_writers(&self) -> bool {
        true
    }

    /// Hold exclusive write locks on `keys` (sorted internally) for the duration of
    /// `body`, which performs the reload→validate→persist. If `body` returns `Err`
    /// the locks are still released; whatever it persisted before erroring is the
    /// impl's concern (the atomic-invocation caller validates everything before
    /// persisting anything, so an early `Err` leaves nothing written). In-process:
    /// sorted per-key mutexes. PostgreSQL: `pg_advisory_lock` per key on one held
    /// connection (the body's `Store` writes go through the pool while the lock is
    /// held → cluster-wide mutual exclusion), released after `body` returns.
    fn with_locks(&self, keys: &[&str], body: &mut dyn FnMut() -> Result<(), InvokeError>) -> Result<(), InvokeError>;

    /// [`with_locks`](Self::with_locks) that gives up at `until`: `false`, and `body` did not run. The default
    /// waits as `with_locks` does.
    fn with_locks_until(
        &self,
        keys: &[&str],
        until: Option<Instant>,
        body: &mut dyn FnMut() -> Result<(), InvokeError>,
    ) -> Result<bool, InvokeError> {
        let _ = until;
        self.with_locks(keys, body).map(|()| true)
    }

    /// [`with_locks`](Self::with_locks) on `exclusive`, also holding each key of `shared` against
    /// exclusive holders only. A key in both lists is exclusive. Both lists are one acquisition in
    /// `with_locks`' order, so a caller never takes a lock while holding one (ADR-0209).
    ///
    /// The default holds every key exclusively, which is always correct. The single-process
    /// coordinators keep it: a stream of shared `flock`s can starve a waiting exclusive one.
    fn with_locks_shared(
        &self,
        exclusive: &[&str],
        shared: &[&str],
        body: &mut dyn FnMut() -> Result<(), InvokeError>,
    ) -> Result<(), InvokeError> {
        let all: Vec<&str> = exclusive.iter().chain(shared).copied().collect();
        self.with_locks(&all, body)
    }

    /// Atomically claim the right to fire schedule `rec` (whose `last_fired_unix` the
    /// caller has already advanced to "now"), given its previously-seen
    /// `prev_fired`. `Some(previous)` means THIS node won, `previous` being the stored
    /// `last_fired` the claim replaced (the firing's due time is computed from it, not from
    /// the possibly stale local copy); `None` means another node did. The winner persists the
    /// advance (so this call is the sole writer of `last_fired`, symmetric across
    /// backends). In-process: always wins (single node), `previous` is `prev_fired`, and it
    /// persists. PostgreSQL: a compare-and-swap on the row — one node wins.
    fn claim_schedule(&self, rec: &RegistrationRecord, prev_fired: u64) -> io::Result<Option<u64>>;

    /// Atomically claim the right to fire subscription `sub_id` for the event with
    /// `ev_seq`, so a subscription fires exactly ONCE cluster-wide (every node receives
    /// every event via the LISTEN fan-out, ADR-0050, so without this each would fire
    /// it). Returns `true` at most once per (subscription, seq) and never at or below a seq already claimed.
    /// In-process: always wins (single node, one loop in order). PostgreSQL: advances the subscription's
    /// cursor, and the node that moves it past `ev_seq` wins.
    fn claim_subscription_fire(&self, sub_id: &str, ev_seq: u64) -> bool;

    /// [`Self::claim_subscription_fire`] for every subscription in `sub_ids` against one event,
    /// in one call: `result[i]` is whether this node won `sub_ids[i]`. PostgreSQL overrides it so
    /// an event costs a bounded number of round trips however many subscriptions match it
    /// (restact#691); the default claims one at a time.
    fn claim_subscription_fires(&self, sub_ids: &[&str], ev_seq: u64) -> Vec<bool> {
        sub_ids.iter().map(|id| self.claim_subscription_fire(id, ev_seq)).collect()
    }

    /// [`Self::claim_subscription_fires`] for an event on `topic`, which also decides under the claim's own row
    /// lock whether the topic was deleted after `ev_seq`: a subscription so refused still advances its cursor,
    /// so no node delivers the pair later, and is reported [`Claim::Refused`] to the one node that advanced it.
    /// Only PostgreSQL has a delete a peer can commit during the claim; the default has none.
    fn claim_subscription_fires_on(&self, sub_ids: &[&str], ev_seq: u64, _topic: &str) -> Vec<Claim> {
        self.claim_subscription_fires(sub_ids, ev_seq)
            .into_iter()
            .map(|won| if won { Claim::Won } else { Claim::Lost })
            .collect()
    }

    /// Signal peer nodes that the deployment record for `route` changed (a runtime
    /// deploy / remove / policy / property edit), so each peer reloads that route's
    /// in-memory registry entry from the shared store (ADR-0050 cross-node control
    /// plane). Best-effort: the record is already durably persisted, so a lost signal
    /// only delays a peer until its next reconcile (a reconnect or the periodic one). In-process: a no-op
    /// (single node — the registry is already current). PostgreSQL:
    /// `pg_notify('restact_deployments', route)`, which every node's deployment LISTEN
    /// loop receives. An empty `route` requests a FULL reconcile.
    fn notify_registry_change(&self, route: &str);

    /// Signal peer nodes that a schedule/subscription registration changed (created or
    /// deleted), so each peer reloads its in-memory `RegState` from the shared store
    /// (ADR-0050). Without this a schedule registered on one node is invisible to the
    /// others until restart, so it can't fail over (review 1B-H1). In-process: a no-op
    /// (single node). PostgreSQL: `pg_notify('restact_registrations', '')`.
    fn notify_registration_change(&self);
}

/// Number of lock stripes. A storage key hashes to one stripe, so memory is a
/// fixed `LOCK_STRIPES` mutexes regardless of how many distinct objects are
/// touched. 4096 keeps false contention negligible for a
/// reference impl while bounding memory.
const LOCK_STRIPES: usize = 4096;

/// The fixed striped lock array behind every snapshot-read lock (`lock_for`): a storage
/// key hashes to one of [`LOCK_STRIPES`] mutexes, so memory stays bounded however many
/// distinct keys are seen. Shared by [`InProcessCoordinator`] and the PostgreSQL
/// coordinator, so no backend grows a per-key lock map.
pub(crate) struct LockStripes {
    stripes: Vec<Arc<Mutex<()>>>,
    /// HMAC-SHA256 key: the stripe a key maps to cannot be predicted without the seed.
    key: ring::hmac::Key,
}

/// The OS random source failed, so the lock stripes cannot be seeded unpredictably.
#[derive(Debug)]
pub(crate) struct RandomSourceError;

impl std::fmt::Display for RandomSourceError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the OS random source failed; cannot seed the lock stripes")
    }
}

impl std::error::Error for RandomSourceError {}

impl From<RandomSourceError> for std::io::Error {
    fn from(e: RandomSourceError) -> Self {
        std::io::Error::other(e)
    }
}

impl LockStripes {
    /// Stripes keyed by a random per-process seed (no data directory to persist one in). A fixed
    /// fallback would make the stripe mapping predictable, so a dead OS random source refuses
    /// startup; the caller logs it.
    pub(crate) fn new() -> Result<Self, RandomSourceError> {
        let mut seed = zeroize::Zeroizing::new([0u8; 32]);
        if getrandom::fill(&mut seed[..]).is_err() {
            return Err(RandomSourceError);
        }
        Ok(Self::with_seed(&seed))
    }

    /// Stripes keyed by `seed` (the store's `locks/stripe.key`).
    pub(crate) fn with_seed(seed: &[u8; 32]) -> Self {
        Self {
            stripes: (0..LOCK_STRIPES).map(|_| Arc::new(Mutex::new(()))).collect(),
            key: ring::hmac::Key::new(ring::hmac::HMAC_SHA256, seed),
        }
    }

    /// Map a storage key to its stripe: HMAC-SHA256 of the key under the seed, truncated.
    /// Every process sharing the seed (the server, its isolation workers, a restart) maps
    /// a key to the same stripe, which the per-stripe lock files rely on.
    pub(crate) fn stripe_index(&self, key: &str) -> usize {
        let tag = ring::hmac::sign(&self.key, key.as_bytes());
        let mut b = [0u8; 8];
        b.copy_from_slice(&tag.as_ref()[..8]);
        (u64::from_le_bytes(b) as usize) % LOCK_STRIPES
    }

    pub(crate) fn lock_for(&self, key: &str) -> Arc<Mutex<()>> {
        self.stripes[self.stripe_index(key)].clone()
    }

    fn at(&self, i: usize) -> &Arc<Mutex<()>> {
        &self.stripes[i]
    }

    /// The stripes of `keys`, each once, in the one order every holder takes them in.
    fn ordered(&self, keys: &[&str]) -> Vec<usize> {
        let mut stripes: Vec<usize> = keys.iter().map(|k| self.stripe_index(k)).collect();
        stripes.sort_unstable();
        stripes.dedup();
        stripes
    }
}

/// `attempt` until it answers or `until` passes, pausing a little longer after each miss.
fn retry_until<T>(until: Option<Instant>, mut attempt: impl FnMut() -> Option<T>) -> Option<T> {
    let mut pause = Duration::from_micros(50);
    loop {
        if let Some(found) = attempt() {
            return Some(found);
        }
        if until.is_some_and(|d| Instant::now() >= d) {
            return None;
        }
        std::thread::sleep(pause);
        pause = (pause * 2).min(Duration::from_millis(5));
    }
}

/// The default single-node coordinator: a fixed array of striped per-key locks
/// plus the durable store (to persist a schedule claim). Selecting it keeps the
/// host behaviorally identical to its pre-ADR-0050 self (two distinct keys may now
/// share a stripe and serialize — acceptable; the deadlock-free ordering is
/// preserved by acquiring stripes in sorted, deduped order).
pub struct InProcessCoordinator {
    /// Fixed striped lock array; bounded memory (no growth per distinct key).
    stripes: LockStripes,
    /// The same durable store the executor uses, so `claim_schedule` persists the
    /// advanced `last_fired` to the one source of truth.
    store: Arc<dyn Store>,
}

impl InProcessCoordinator {
    pub(crate) fn new(store: Arc<dyn Store>) -> Result<Self, RandomSourceError> {
        Ok(Self { stripes: LockStripes::new()?, store })
    }

    /// A coordinator whose stripe hash is keyed by `seed`.
    pub(crate) fn with_seed(store: Arc<dyn Store>, seed: &[u8; 32]) -> Self {
        Self { stripes: LockStripes::with_seed(seed), store }
    }
}

impl Coordinator for InProcessCoordinator {
    fn lock_for(&self, key: &str) -> Arc<Mutex<()>> {
        self.stripes.lock_for(key)
    }

    fn stripe_of(&self, key: &str) -> usize {
        self.stripes.stripe_index(key)
    }

    fn with_locks(&self, keys: &[&str], body: &mut dyn FnMut() -> Result<(), InvokeError>) -> Result<(), InvokeError> {
        // Acquire by sorted, deduped STRIPE INDEX (not key string): two keys that
        // hash to the same stripe must take that stripe once, and the global sorted
        // order keeps acquisition deadlock-free even when a write set's keys collide
        // on a stripe (the `persist_atomic` pattern). Guards held across `body`.
        let stripes = self.stripes.ordered(keys);
        let _guards: Vec<_> = stripes.iter().map(|&i| self.stripes.at(i).lock_safe()).collect();
        body()
    }

    fn with_locks_until(
        &self,
        keys: &[&str],
        until: Option<Instant>,
        body: &mut dyn FnMut() -> Result<(), InvokeError>,
    ) -> Result<bool, InvokeError> {
        let mut guards = Vec::new();
        for i in self.stripes.ordered(keys) {
            let taken = retry_until(until, || match self.stripes.at(i).try_lock() {
                Ok(g) => Some(g),
                Err(TryLockError::Poisoned(p)) => Some(p.into_inner()),
                Err(TryLockError::WouldBlock) => None,
            });
            let Some(guard) = taken else { return Ok(false) };
            guards.push(guard);
        }
        body().map(|()| true)
    }

    fn claim_schedule(&self, rec: &RegistrationRecord, prev_fired: u64) -> io::Result<Option<u64>> {
        // Single node always wins; persist the advance (the sole `last_fired` writer).
        self.store.put_registration(rec)?;
        Ok(Some(prev_fired))
    }

    fn claim_subscription_fire(&self, _sub_id: &str, _ev_seq: u64) -> bool {
        // Single node: no cross-node duplication to dedupe.
        true
    }

    fn notify_registry_change(&self, _route: &str) {
        // Single node: this process's registry was already updated in-place by the
        // mutating call; there are no peers to notify.
    }

    fn notify_registration_change(&self) {
        // Single node: the live registry was already updated in-place; no peers.
    }
}

/// Lock-file subdirectory: `<data-dir>/locks` holds the data-directory lock (workers inherit the
/// parent's locked descriptor), `<data-dir>/store/locks` the stripe and object-index locks workers open.
/// Not a store artifact, so neither `checkpoint` nor `wipe_all` touches it (ADR-0125 D3).
pub(crate) const LOCK_SUBDIR: &str = "locks";

/// The stripe-seed file inside the store's [`LOCK_SUBDIR`].
const STRIPE_SEED_FILE: &str = "stripe.key";

/// The directory of the stripe locks and the seed: inside the store root, the only part of the data
/// directory a worker opens. The data-directory lock stays out of it, in `<data-dir>/locks`.
fn stripe_locks_dir(data_dir: &Path) -> PathBuf {
    crate::store::fs_store_root(data_dir).join(LOCK_SUBDIR)
}

/// A missing or invalid stripe seed, kept distinct so boot can give the seed's own remedy.
#[derive(Debug)]
pub(crate) struct StripeSeedError(String);

impl std::fmt::Display for StripeSeedError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for StripeSeedError {}

/// Whether `e` came from [`seed_error`].
pub(crate) fn is_seed_error(e: &io::Error) -> bool {
    e.get_ref().is_some_and(|r| r.is::<StripeSeedError>())
}

fn seed_error(data_dir: &Path, why: &str) -> io::Error {
    io::Error::other(StripeSeedError(format!(
        "cannot load the lock-stripe seed {}: {why}",
        FileLockCoordinator::stripe_seed_path(data_dir).display()
    )))
}

/// Acquire an exclusive advisory lock on `f`, blocking until it is available.
///
/// `flock(2)` via `rustix` — a SAFE wrapper, because `unsafe_code = "forbid"` is a
/// workspace lint (chosen before std `File::lock()` was available at the
/// toolchain floor; it would now also work). Retries `EINTR`: a signal must not be mistaken for "lock unavailable".
#[cfg(unix)]
fn lock_file_exclusive(f: &fs::File) -> io::Result<()> {
    use rustix::fs::{flock, FlockOperation};
    loop {
        match flock(f, FlockOperation::LockExclusive) {
            Ok(()) => return Ok(()),
            Err(rustix::io::Errno::INTR) => continue,
            Err(e) => return Err(io::Error::from(e)),
        }
    }
}

/// Try to take the exclusive lock without blocking; `ErrorKind::WouldBlock` means
/// another holder has it — which is itself proof the lock is real (see
/// [`FileLockCoordinator::open_server`]'s boot probe).
#[cfg(unix)]
fn try_lock_file_exclusive(f: &fs::File) -> io::Result<()> {
    use rustix::fs::{flock, FlockOperation};
    loop {
        match flock(f, FlockOperation::NonBlockingLockExclusive) {
            Ok(()) => return Ok(()),
            Err(rustix::io::Errno::INTR) => continue,
            Err(e) => return Err(io::Error::from(e)),
        }
    }
}

/// Release the advisory lock held on `f`.
#[cfg(unix)]
fn unlock_file(f: &fs::File) -> io::Result<()> {
    use rustix::fs::{flock, FlockOperation};
    flock(f, FlockOperation::Unlock).map_err(io::Error::from)
}

// No `rustix::fs` backend off Unix. Rather than downgrade silently to process-local
// locks (the exact false claim this module exists to prevent), report the platform as
// unable to provide them; `FileLockCoordinator::open_server`'s boot probe then fails and its
// caller refuses to start.
#[cfg(not(unix))]
fn lock_file_exclusive(_f: &fs::File) -> io::Result<()> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "cross-process advisory file locks (flock) are unavailable on this platform",
    ))
}
#[cfg(not(unix))]
fn try_lock_file_exclusive(f: &fs::File) -> io::Result<()> {
    lock_file_exclusive(f)
}
#[cfg(not(unix))]
fn unlock_file(_f: &fs::File) -> io::Result<()> {
    Ok(())
}

/// A held per-stripe `flock(LOCK_EX)`.
///
/// Dropping it releases the lock. Two independent mechanisms guarantee that: the
/// explicit unlock in `Drop`, and — decisively — closing the file descriptor, which the
/// kernel also does when the process **dies**. That second path is why a worker killed
/// by `process_exec`'s `RESTACT_WORKER_TIMEOUT_MS` deadline cannot wedge the host: there
/// is no lease to expire and no cleanup to run.
struct StripeLock {
    file: fs::File,
}

impl Drop for StripeLock {
    fn drop(&mut self) {
        // Best-effort: the fd closes immediately after, which releases the lock
        // regardless. Unlocking explicitly keeps the release point unambiguous.
        let _ = unlock_file(&self.file);
    }
}

/// A `Coordinator` whose write-critical-section mutual exclusion spans **processes**
/// (ADR-0072), for a single host running `RESTACT_ISOLATION=process` over a filesystem
/// data dir.
///
/// `RESTACT_ISOLATION=process` runs every verb invocation in a worker subprocess
/// (`process_exec.rs`), while all object-write atomicity flows through
/// [`Coordinator::with_locks`]. With [`InProcessCoordinator`] that lock is a
/// process-local mutex stripe, so a worker's `obj.set-at`/`set-at-if` write is
/// serialized against nothing: concurrent writers lose updates, `write_atomic` publishes
/// torn state, and a torn `$policy` degrades OPEN (`get_attrs` Err →
/// `unwrap_or_default()` → no `$owner` and no `$policy`, i.e. public read). The advertised
/// `atomic-conditional` / `object-cas` guarantees are then claims the server does not
/// provide, which the draft forbids.
///
/// This impl maps `with_locks` onto `flock(LOCK_EX)` on
/// `<data_dir>/store/locks/stripe-<n>.lock`, one file per lock stripe, acquired in the same
/// **sorted + deduped stripe-index** order [`InProcessCoordinator`] uses. Dedup is
/// load-bearing here rather than merely tidy: `flock` is per open-file-description, so
/// acquiring one stripe twice in a single write set would self-deadlock.
///
/// Everything that is NOT a write critical section delegates to an inner
/// [`InProcessCoordinator`]:
/// * [`Coordinator::lock_for`] — the deadlock-safe SNAPSHOT READ lock. Reads
///   deliberately take **no** file lock: `write_atomic` publishes by `rename`, which is
///   atomic, so a reader sees either the old file or the new one, never a mix. Making
///   the read path take an exclusive cross-process lock would add a syscall pair (and a
///   contention point) to every object read for no correctness gain.
/// * `claim_schedule` / `claim_subscription_fire` / the notify hooks — single-host
///   concerns. Schedules and subscription delivery fire in the PARENT only (a worker
///   serves one invocation and exits), so there is no second claimant to arbitrate.
///   Spanning multiple hosts is the PostgreSQL backend's job (ADR-0050); a filesystem
///   data dir is not a cluster backend.
pub struct FileLockCoordinator {
    /// `<data_dir>/store/locks` — the directory holding `stripe-<n>.lock`.
    dir: PathBuf,
    /// Delegate for the snapshot-read lock and the single-host claim/notify calls.
    inner: InProcessCoordinator,
}

/// The error for a `locks` directory that cannot be created. The data-directory lock reports it
/// in the same words when it is the one that hits the failure first.
pub(crate) fn locks_dir_error(dir: &Path, e: &io::Error) -> io::Error {
    io::Error::new(e.kind(), format!("cannot create the cross-process lock directory {}: {e}", dir.display()))
}

impl FileLockCoordinator {
    /// Establish cross-process locks under `data_dir` with the given stripe seed, or fail.
    ///
    /// Returns `Err` when a lock cannot actually be taken in the lock directory. The caller MUST treat that as fatal: silently
    /// continuing with process-local locks while discovery still advertises
    /// `atomic-conditional` / `object-cas` is precisely the claim the draft forbids
    /// ("a server MUST NOT claim a level it does not provide"), and it corrupts object
    /// state — including `$policy`, whose degradation direction is OPEN. This mirrors
    /// the posture `open_backends` already takes for a bad `RESTACT_DATABASE_URL`.
    fn open_with_seed(data_dir: &Path, store: Arc<dyn Store>, seed: &[u8; 32]) -> io::Result<Self> {
        let dir = stripe_locks_dir(data_dir);
        let me = Self { dir, inner: InProcessCoordinator::with_seed(store, seed) };
        // PROVE that locking works here, at boot, instead of discovering it on the
        // first object write (when the only honest response left is a 500).
        // Directory creation succeeds on filesystems and mounts where `flock` then does
        // not. The probe is NON-blocking so a peer process already holding stripe 0
        // cannot stall startup — `WouldBlock` is itself proof the lock is real.
        let probe_path = me.stripe_path(0);
        let probe = me.open_stripe_file(&probe_path)?;
        match try_lock_file_exclusive(&probe) {
            Ok(()) => {
                let _ = unlock_file(&probe);
                Ok(me)
            }
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => Ok(me),
            Err(e) => Err(io::Error::new(
                e.kind(),
                format!("cannot take a cross-process advisory lock in {}: {e}", me.dir.display()),
            )),
        }
    }

    /// The server's open: load the data directory's stripe seed, creating it first when
    /// absent, then establish the locks. The server runs this at boot, before any worker
    /// can be spawned; [`open_worker`](Self::open_worker) is the load-only counterpart.
    pub fn open_server(data_dir: &Path, store: Arc<dyn Store>) -> io::Result<Self> {
        let seed = Self::ensure_stripe_seed(data_dir)?;
        Self::open_with_seed(data_dir, store, &seed)
    }

    /// Load `<data_dir>/store/locks/stripe.key`, creating it (and the directory) when absent.
    pub(crate) fn ensure_stripe_seed(data_dir: &Path) -> io::Result<zeroize::Zeroizing<[u8; 32]>> {
        let dir = stripe_locks_dir(data_dir);
        fs::create_dir_all(&dir).map_err(|e| locks_dir_error(&dir, &e))?;
        let mut fresh = zeroize::Zeroizing::new([0u8; 32]);
        getrandom::fill(&mut fresh[..]).map_err(|e| io::Error::other(format!("stripe seed: random source: {e}")))?;
        crate::keyfile::get_or_create(&dir, STRIPE_SEED_FILE, &fresh).map_err(|e| seed_error(data_dir, &e))
    }

    /// An isolation worker's open: load the server's stripe seed, never create one. A
    /// missing or bad file is an error, so a worker can never lock under a mapping the
    /// server does not share.
    pub fn open_worker(data_dir: &Path, store: Arc<dyn Store>) -> io::Result<Self> {
        let dir = stripe_locks_dir(data_dir);
        let seed = match crate::keyfile::read_if_present(&dir, STRIPE_SEED_FILE) {
            Ok(Some(k)) => k,
            Ok(None) => return Err(seed_error(data_dir, "absent; the server creates it at boot")),
            Err(e) => return Err(seed_error(data_dir, &e)),
        };
        Self::open_with_seed(data_dir, store, &seed)
    }

    /// The stripe seed file: 32 random bytes, 0600, one per data directory.
    pub(crate) fn stripe_seed_path(data_dir: &Path) -> PathBuf {
        stripe_locks_dir(data_dir).join(STRIPE_SEED_FILE)
    }

    /// The lock file backing stripe `i`. Zero-length by design — the file is a name for
    /// the kernel's lock, never a data carrier.
    fn stripe_path(&self, i: usize) -> PathBuf {
        self.dir.join(format!("stripe-{i:04}.lock"))
    }

    fn open_stripe_file(&self, path: &Path) -> io::Result<fs::File> {
        fs::OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(path)
            .map_err(|e| io::Error::new(e.kind(), format!("cannot open the stripe lock file {}: {e}", path.display())))
    }

    /// Take stripe `i`'s exclusive lock, blocking until it is ours.
    fn acquire(&self, i: usize) -> io::Result<StripeLock> {
        let path = self.stripe_path(i);
        // A FRESH open file description per acquisition. `flock` is per-OFD, so a fresh
        // handle makes this lock exclude other THREADS of this process exactly as it
        // excludes other processes. A cached, shared handle would not: re-locking one
        // OFD is an upgrade, not a wait, so two threads would both believe they held
        // the stripe.
        let file = self.open_stripe_file(&path)?;
        lock_file_exclusive(&file)?;
        Ok(StripeLock { file })
    }

    /// [`acquire`](Self::acquire) that gives up at `until`, with `None`.
    fn acquire_until(&self, i: usize, until: Option<Instant>) -> io::Result<Option<StripeLock>> {
        let file = self.open_stripe_file(&self.stripe_path(i))?;
        let taken = retry_until(until, || match try_lock_file_exclusive(&file) {
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => None,
            other => Some(other),
        });
        match taken {
            Some(locked) => locked.map(|()| Some(StripeLock { file })),
            None => Ok(None),
        }
    }
}

/// The error for a write lock that could not be taken at all.
fn stripe_unavailable(i: usize, e: &io::Error) -> InvokeError {
    InvokeError::Trap(format!("cross-process write lock (stripe {i}) unavailable: {e}"))
}

impl Coordinator for FileLockCoordinator {
    fn lock_for(&self, key: &str) -> Arc<Mutex<()>> {
        // Snapshot READS take no file lock — see the type-level docs.
        self.inner.lock_for(key)
    }

    fn snapshot_locks_exclude_writers(&self) -> bool {
        // `with_locks` takes the stripe's file lock, never its mutex.
        false
    }

    fn stripe_of(&self, key: &str) -> usize {
        self.inner.stripe_of(key)
    }

    fn with_locks(&self, keys: &[&str], body: &mut dyn FnMut() -> Result<(), InvokeError>) -> Result<(), InvokeError> {
        // Same discipline as `InProcessCoordinator::with_locks`, and here it is
        // load-bearing twice over: SORTED so two write sets naming the same keys in
        // opposite order cannot deadlock, and DEDUPED because `flock` is per
        // open-file-description — one stripe taken twice would block on itself forever,
        // with no self-deadlock detection to save us.
        let stripes = self.inner.stripes.ordered(keys);
        let mut guards: Vec<StripeLock> = Vec::with_capacity(stripes.len());
        for i in stripes {
            match self.acquire(i) {
                Ok(g) => guards.push(g),
                // Fail the write rather than run `body` unprotected: an unlocked write
                // is the corruption this coordinator exists to prevent. Guards taken so
                // far drop here, releasing what we held.
                Err(e) => return Err(stripe_unavailable(i, &e)),
            }
        }
        let result = body();
        drop(guards);
        result
    }

    fn with_locks_until(
        &self,
        keys: &[&str],
        until: Option<Instant>,
        body: &mut dyn FnMut() -> Result<(), InvokeError>,
    ) -> Result<bool, InvokeError> {
        let mut guards = Vec::new();
        for i in self.inner.stripes.ordered(keys) {
            let Some(guard) = self.acquire_until(i, until).map_err(|e| stripe_unavailable(i, &e))? else {
                return Ok(false);
            };
            guards.push(guard);
        }
        let result = body();
        drop(guards);
        result.map(|()| true)
    }

    fn claim_schedule(&self, rec: &RegistrationRecord, prev_fired: u64) -> io::Result<Option<u64>> {
        self.inner.claim_schedule(rec, prev_fired)
    }

    fn claim_subscription_fire(&self, sub_id: &str, ev_seq: u64) -> bool {
        self.inner.claim_subscription_fire(sub_id, ev_seq)
    }

    fn claim_subscription_fires(&self, sub_ids: &[&str], ev_seq: u64) -> Vec<bool> {
        self.inner.claim_subscription_fires(sub_ids, ev_seq)
    }

    fn claim_subscription_fires_on(&self, sub_ids: &[&str], ev_seq: u64, topic: &str) -> Vec<Claim> {
        self.inner.claim_subscription_fires_on(sub_ids, ev_seq, topic)
    }

    fn notify_registry_change(&self, route: &str) {
        self.inner.notify_registry_change(route)
    }

    fn notify_registration_change(&self) {
        self.inner.notify_registration_change()
    }
}

/// Does this process have to coordinate object writes with OTHER processes over the same
/// filesystem store?
///
/// The three inputs are the raw env values (`RESTACT_ISOLATION`, `RESTACT_WORKER`,
/// `RESTACT_DATA_DIR`), passed in rather than read here so the rule is a pure function
/// that both selection sites — `open_backends` (parent) and `build_worker_executor`
/// (worker) — evaluate identically, and that tests can pin.
///
/// **`RESTACT_WORKER` is not redundant.** `process_exec.rs` does
/// `.env_remove("RESTACT_ISOLATION")` before spawning a worker, so a worker CANNOT see
/// that isolation is on. Keying on `RESTACT_ISOLATION` alone would leave the parent on
/// file locks and every worker on process-local ones — no shared lock at all, and no
/// symptom until data is lost.
///
/// It is deliberately narrow, so no existing deployment newly fails to boot: only a
/// process-isolation topology over a filesystem data dir answers `true`. A plain
/// single-process host keeps [`InProcessCoordinator`] and its byte-identical semantics
/// (no lock directory, no syscalls). A PostgreSQL deployment never reaches here —
/// `open_backends` returns on that branch, and `pg_advisory_lock` already spans
/// processes and nodes.
pub(crate) fn wants_cross_process_locks(isolation: Option<&str>, worker: Option<&str>, data_dir: Option<&str>) -> bool {
    // No filesystem store → nothing to lock on the filesystem. Isolation with a
    // PostgreSQL backend coordinates via advisory locks; isolation with neither is
    // refused by `serve` (exit 1).
    let Some(dir) = data_dir else { return false };
    if dir.is_empty() {
        return false;
    }
    // The parent's own view (`v == "process"`, matching `serve`'s test), OR the worker's
    // only evidence of the topology it is part of.
    let parent_under_isolation = isolation == Some("process");
    let is_worker = worker.is_some_and(|v| !v.is_empty());
    parent_under_isolation || is_worker
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::store::MemStore;
    use crate::tests::kill_on_drop::{KillOnDrop, SpawnOwned as _};
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::{Duration, Instant};

    #[test]
    fn the_snapshot_lock_array_is_bounded_however_many_keys_are_seen() {
        let stripes = LockStripes::new().expect("stripes");
        let mut distinct: Vec<Arc<Mutex<()>>> = Vec::new();
        for n in 0..10_000 {
            let m = stripes.lock_for(&format!("bound/{n}"));
            if !distinct.iter().any(|d| Arc::ptr_eq(d, &m)) {
                distinct.push(m);
            }
        }
        assert!(distinct.len() <= LOCK_STRIPES, "{} distinct locks for 10k keys", distinct.len());
    }

    /// Whether a writer enters `with_locks` on a key whose snapshot lock is held.
    pub(crate) fn a_writer_enters_past_a_snapshot_lock(c: &dyn Coordinator, key: &str) -> bool {
        let lock = c.lock_for(key);
        let guard = lock.lock_safe();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::scope(|s| {
            let writer = s.spawn(move || {
                c.with_locks(&[key], &mut || {
                    let _ = tx.send(());
                    Ok(())
                })
            });
            let wait = if c.snapshot_locks_exclude_writers() { 300 } else { 10_000 };
            let entered = rx.recv_timeout(Duration::from_millis(wait)).is_ok();
            drop(guard);
            writer.join().expect("writer").expect("with_locks");
            entered
        })
    }

    #[test]
    fn a_coordinator_says_whether_its_snapshot_locks_exclude_writers() {
        let dir = tempfile::tempdir().unwrap();
        let flock = FileLockCoordinator::open_server(dir.path(), Arc::new(MemStore::new())).unwrap();
        let in_process = InProcessCoordinator::new(Arc::new(MemStore::new())).unwrap();
        let all: [(&str, &dyn Coordinator, bool); 2] = [("in-process", &in_process, true), ("flock", &flock, false)];
        for (name, c, excludes) in all {
            assert_eq!(c.snapshot_locks_exclude_writers(), excludes, "{name}");
            assert_eq!(a_writer_enters_past_a_snapshot_lock(c, "snap/writer"), !excludes, "{name}");
        }
    }

    // ---- #956: the stripe hash is keyed by a per-data-dir secret seed ----

    fn sample_keys() -> Vec<String> {
        (0..1000).map(|n| format!("seed956/obj-{n}")).collect()
    }

    fn file_map(c: &FileLockCoordinator, keys: &[String]) -> Vec<usize> {
        keys.iter().map(|k| c.inner.stripes.stripe_index(k)).collect()
    }

    #[test]
    fn the_seed_file_is_persisted_and_server_worker_and_restart_agree_on_every_stripe() {
        let dir = tempfile::tempdir().unwrap();
        let keys = sample_keys();
        let server = FileLockCoordinator::open_server(dir.path(), Arc::new(MemStore::new())).unwrap();
        assert!(
            FileLockCoordinator::stripe_seed_path(dir.path()).is_file(),
            "the server must persist its stripe seed so the worker and a restart share it"
        );
        let worker = FileLockCoordinator::open_worker(dir.path(), Arc::new(MemStore::new())).unwrap();
        assert_eq!(file_map(&server, &keys), file_map(&worker, &keys), "worker disagrees with server");
        drop(server);
        let restarted = FileLockCoordinator::open_server(dir.path(), Arc::new(MemStore::new())).unwrap();
        assert_eq!(file_map(&worker, &keys), file_map(&restarted, &keys), "restart changed the mapping");
    }

    #[test]
    fn different_data_dirs_map_the_same_keys_to_different_stripes() {
        let (d1, d2) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let keys = sample_keys();
        let a = FileLockCoordinator::open_server(d1.path(), Arc::new(MemStore::new())).unwrap();
        let b = FileLockCoordinator::open_server(d2.path(), Arc::new(MemStore::new())).unwrap();
        let (ma, mb) = (file_map(&a, &keys), file_map(&b, &keys));
        let same = ma.iter().zip(&mb).filter(|(x, y)| x == y).count();
        // Independent seeds agree on ~1/4096 of keys; a shared fixed hash agrees on all.
        assert!(same < 50, "{same}/1000 keys share a stripe across two data dirs: the hash is not seeded");
    }

    #[test]
    fn the_mapping_is_not_the_unkeyed_default_hasher_one() {
        use std::hash::{Hash, Hasher};
        let dir = tempfile::tempdir().unwrap();
        let c = FileLockCoordinator::open_server(dir.path(), Arc::new(MemStore::new())).unwrap();
        let keys = sample_keys();
        let same = keys
            .iter()
            .filter(|k| {
                let mut h = std::collections::hash_map::DefaultHasher::new();
                k.hash(&mut h);
                (h.finish() as usize) % LOCK_STRIPES == c.inner.stripes.stripe_index(k)
            })
            .count();
        assert!(same < 50, "{same}/1000 keys map as the predictable unkeyed hash does");
    }

    #[test]
    fn a_worker_open_without_a_seed_file_fails_and_creates_none() {
        let dir = tempfile::tempdir().unwrap();
        let r = FileLockCoordinator::open_worker(dir.path(), Arc::new(MemStore::new()));
        assert!(r.is_err(), "a worker must never mint its own seed");
        assert!(
            !FileLockCoordinator::stripe_seed_path(dir.path()).exists(),
            "the failed worker open created a seed file"
        );
    }

    #[test]
    fn a_short_seed_file_is_refused_by_server_and_worker_and_left_unchanged() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(stripe_locks_dir(dir.path())).unwrap();
        let path = FileLockCoordinator::stripe_seed_path(dir.path());
        {
            use std::io::Write;
            use std::os::unix::fs::OpenOptionsExt;
            let mut f = std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&path).unwrap();
            f.write_all(&[7u8; 31]).unwrap();
        }
        assert!(FileLockCoordinator::open_server(dir.path(), Arc::new(MemStore::new())).is_err());
        assert!(FileLockCoordinator::open_worker(dir.path(), Arc::new(MemStore::new())).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), vec![7u8; 31], "the bad seed file was rewritten");
    }

    #[test]
    fn a_worker_refuses_a_seed_file_looser_than_0600() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        FileLockCoordinator::open_server(dir.path(), Arc::new(MemStore::new())).unwrap();
        let path = FileLockCoordinator::stripe_seed_path(dir.path());
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o640)).unwrap();
        let e = FileLockCoordinator::open_worker(dir.path(), Arc::new(MemStore::new())).err().unwrap();
        assert!(e.to_string().contains("looser than 0600"), "{e}");
    }

    #[test]
    fn the_seed_file_is_created_with_mode_0600() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let _c = FileLockCoordinator::open_server(dir.path(), Arc::new(MemStore::new())).unwrap();
        let md = std::fs::metadata(FileLockCoordinator::stripe_seed_path(dir.path()))
            .expect("the server creates the seed file");
        assert_eq!(md.permissions().mode() & 0o777, 0o600);
    }

    #[test]
    fn two_in_process_coordinators_without_a_data_dir_draw_different_seeds() {
        let (a, b) = (coord(), coord());
        let same = sample_keys().iter().filter(|k| a.stripes.stripe_index(k) == b.stripes.stripe_index(k)).count();
        assert!(same < 50, "{same}/1000 keys share a stripe across two processes' seeds");
    }

    fn coord() -> InProcessCoordinator {
        InProcessCoordinator::new(Arc::new(MemStore::new())).expect("coordinator")
    }

    /// Poll `f` until it is true or `ms` elapses; returns whether it became true.
    /// Every cross-process assertion below is bounded this way so a coordinator
    /// that never releases FAILS instead of hanging the suite.
    fn within(ms: u64, f: impl Fn() -> bool) -> bool {
        let deadline = Instant::now() + Duration::from_millis(ms);
        while Instant::now() < deadline {
            if f() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        f()
    }

    /// Whether `second`, asking for one key shared or exclusive, waits while `first` holds it shared
    /// or exclusive.
    fn waits(
        first: &Arc<dyn Coordinator>,
        first_shared: bool,
        second: &Arc<dyn Coordinator>,
        second_shared: bool,
    ) -> bool {
        fn take(c: &dyn Coordinator, shared: bool, body: &mut dyn FnMut()) {
            let (mine, theirs): (&[&str], &[&str]) = if shared { (&[], &["objs/s"]) } else { (&["objs/s"], &[]) };
            c.with_locks_shared(mine, theirs, &mut || {
                body();
                Ok(())
            })
            .unwrap();
        }
        let held = Arc::new(AtomicBool::new(false));
        let release = Arc::new(AtomicBool::new(false));
        let entered = Arc::new(AtomicBool::new(false));
        let (c, h, r) = (first.clone(), held.clone(), release.clone());
        let a = std::thread::spawn(move || {
            take(c.as_ref(), first_shared, &mut || {
                h.store(true, Ordering::SeqCst);
                assert!(within(10_000, || r.load(Ordering::SeqCst)), "never released");
            });
        });
        assert!(within(10_000, || held.load(Ordering::SeqCst)), "the first never got the lock");
        let (c, e) = (second.clone(), entered.clone());
        let b = std::thread::spawn(move || take(c.as_ref(), second_shared, &mut || e.store(true, Ordering::SeqCst)));
        let waited = !within(400, || entered.load(Ordering::SeqCst));
        release.store(true, Ordering::SeqCst);
        assert!(within(10_000, || entered.load(Ordering::SeqCst)), "the second never got the lock");
        a.join().unwrap();
        b.join().unwrap();
        waited
    }

    #[test]
    fn a_shared_lock_and_an_exclusive_one_exclude_each_other() {
        let dir = tempfile::tempdir().unwrap();
        let store: Arc<dyn Store> = Arc::new(MemStore::new());
        let flock = || -> Arc<dyn Coordinator> {
            Arc::new(FileLockCoordinator::open_server(dir.path(), store.clone()).unwrap())
        };
        let one: Arc<dyn Coordinator> = Arc::new(coord());
        for (name, a, b) in [("in-process", one.clone(), one), ("flock", flock(), flock())] {
            assert!(waits(&a, true, &b, false), "{name}: an exclusive holder waits for a shared one");
            assert!(waits(&a, false, &b, true), "{name}: a shared holder waits for an exclusive one");
        }
    }

    #[test]
    fn a_key_asked_both_ways_is_taken_once() {
        let dir = tempfile::tempdir().unwrap();
        let store: Arc<dyn Store> = Arc::new(MemStore::new());
        let all: [Arc<dyn Coordinator>; 2] =
            [Arc::new(coord()), Arc::new(FileLockCoordinator::open_server(dir.path(), store).unwrap())];
        for c in all {
            let done = Arc::new(AtomicBool::new(false));
            let d = done.clone();
            std::thread::spawn(move || {
                c.with_locks_shared(&["objs/s"], &["objs/s"], &mut || Ok(())).unwrap();
                d.store(true, Ordering::SeqCst);
            });
            assert!(within(10_000, || done.load(Ordering::SeqCst)), "a key in both lists self-deadlocked");
        }
    }

    #[test]
    fn lock_for_returns_same_stripe_per_key() {
        // One key → the same stripe lock every time (writers of the same object
        // contend). With striping, two DISTINCT keys may share a stripe (bounded
        // memory) — so we no longer assert cross-key distinctness; we assert the
        // stable same-key mapping and that the array is bounded.
        let c = coord();
        let a1 = c.lock_for("counters/1");
        let a2 = c.lock_for("counters/1");
        assert!(Arc::ptr_eq(&a1, &a2), "same key yields the same stripe lock");
        assert_eq!(c.stripes.stripes.len(), LOCK_STRIPES, "fixed, bounded stripe array");
        // A different key resolves to some stripe in the same fixed array.
        let b = c.lock_for("counters/2");
        assert!(c.stripes.stripes.iter().any(|s| Arc::ptr_eq(s, &b)));
    }

    #[test]
    fn with_locks_is_deadlock_free_when_keys_collide_on_a_stripe() {
        // Two keys in one write set that hash to the SAME stripe must not
        // double-acquire and self-deadlock — the sorted+deduped-by-stripe order
        // makes the set acquire that stripe exactly once.
        let c = coord();
        // Find two distinct keys sharing a stripe (guaranteed for enough keys by
        // pigeonhole; search a small range).
        let mut collide: Option<(String, String)> = None;
        'outer: for i in 0..LOCK_STRIPES + 1 {
            for j in (i + 1)..(i + 50) {
                let (ki, kj) = (format!("k{i}"), format!("k{j}"));
                if c.stripe_of(&ki) == c.stripe_of(&kj) {
                    collide = Some((ki, kj));
                    break 'outer;
                }
            }
        }
        let (ki, kj) = collide.expect("two keys must collide on a stripe by pigeonhole");
        let mut ran = false;
        let r = c.with_locks(&[ki.as_str(), kj.as_str()], &mut || {
            ran = true;
            Ok(())
        });
        assert!(ran && r.is_ok(), "colliding keys acquire the shared stripe once");
    }

    #[test]
    fn with_locks_runs_body_and_propagates_its_result() {
        let c = coord();
        let mut ran = false;
        let r = c.with_locks(&["a", "b"], &mut || {
            ran = true;
            Ok(())
        });
        assert!(ran && r.is_ok());
        // An error from the body surfaces unchanged.
        let r = c.with_locks(&["a"], &mut || Err(InvokeError::NotFound));
        assert!(matches!(r, Err(InvokeError::NotFound)));
        // Re-entrant on DIFFERENT keys is fine (the deadlock-safe ordering is the
        // caller's contract for nested same-key access, which the host never does).
        let r = c.with_locks(&["x"], &mut || Ok(()));
        assert!(r.is_ok());
    }

    #[test]
    fn notify_registry_change_is_an_infallible_noop_in_process() {
        // The single-node coordinator has no peers; notify is a no-op (and must not
        // panic) so the always-on deploy/remove call sites are free in-process.
        let c = coord();
        c.notify_registry_change("widgets/{id}:poke");
        c.notify_registry_change(""); // the full-reconcile sentinel
    }

    #[test]
    fn claim_schedule_single_node_always_wins_and_persists() {
        let store: Arc<dyn Store> = Arc::new(MemStore::new());
        let c = InProcessCoordinator::new(store.clone()).expect("coordinator");
        let rec = RegistrationRecord {
            target_owner: None,
            id: "sch-1".into(),
            kind: "schedule".into(),
            owner: "alice".into(),
            target: "obj:act".into(),
            interval_seconds: Some(60),
            topic: None,
            event: None,
            created_at_unix: 1,
            last_fired_unix: 100,
            grant: None,
            outcome: Default::default(),
        };
        assert_eq!(
            c.claim_schedule(&rec, 40).unwrap(),
            Some(40),
            "single node always wins, reporting the previous last-fired"
        );
        // Persisted the advance to the store.
        let got = store.registrations().unwrap();
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].last_fired_unix, 100);
    }

    // ── Cross-process write coordination ────────────────────────────────────
    //
    // `RESTACT_ISOLATION=process` runs every invocation in a separate OS process
    // (`process_exec.rs` re-executes this binary with `RESTACT_WORKER=1`), while ALL
    // object-write atomicity goes through this module. `InProcessCoordinator`'s
    // stripes are process-local by construction, so under isolation the mutual
    // exclusion the host advertises (`atomic-conditional`, `object-cas`) does not
    // exist: two workers writing one object interleave freely. The draft is
    // normative about that — a server advertising `atomic-conditional` "guarantees
    // that a single-resource If-Match check-and-write is performed as one atomic
    // compare-and-swap, so at most one of two concurrent conditional writers to
    // the same resource succeeds", and "a server MUST NOT claim a level it does
    // not provide" — so these are conformance tests, not performance ones.
    //
    // The stripe-ORDERING tests further down are the discipline the existing
    // in-process coordinator already gets right; they are restated against the
    // cross-process one because `flock` is per-open-file-description, so a
    // double-acquire that is merely redundant in-process genuinely self-deadlocks
    // once it becomes a file lock.

    /// Env vars a re-exec'd child of THIS test binary reads to know its role.
    const CHILD_ROLE: &str = "RESTACT_COORD_TEST_ROLE";
    const CHILD_DIR: &str = "RESTACT_COORD_TEST_DIR";
    const CHILD_N: &str = "RESTACT_COORD_TEST_N";

    /// Re-exec this test binary as a SEPARATE OS process running
    /// [`child_process_entrypoint`]. A lock whose entire purpose is to span
    /// processes cannot be tested with threads, and the spawned process must run
    /// *coordinator* code — so unlike `process_exec.rs`'s `set_exe` seam (which
    /// redirects at the real `restactd` binary because the code under test is
    /// the PARENT half), the second process here has to be this binary.
    fn spawn_child(role: &str, dir: &Path, n: usize) -> KillOnDrop {
        crate::tests::test_support::host_command(std::env::current_exe().unwrap())
            .args(["--exact", "coordinator::tests::child_process_entrypoint", "--nocapture", "--test-threads=1"])
            .env(CHILD_ROLE, role)
            .env(CHILD_DIR, dir)
            .env(CHILD_N, n.to_string())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn_owned()
            .unwrap()
    }

    fn read_counter(p: &Path) -> u64 {
        std::fs::read_to_string(p).unwrap_or_default().trim().parse().unwrap_or(0)
    }

    /// The child half of the multi-process tests. A no-op in the ordinary suite
    /// run (no role env var), so it costs nothing and cannot recurse.
    #[test]
    fn child_process_entrypoint() {
        let Ok(role) = std::env::var(CHILD_ROLE) else { return };
        let dir = PathBuf::from(std::env::var(CHILD_DIR).unwrap());
        let n: usize = std::env::var(CHILD_N).unwrap().parse().unwrap();
        let store: Arc<dyn Store> = Arc::new(MemStore::new());
        let c = FileLockCoordinator::open_server(&dir, store).unwrap();
        match role.as_str() {
            // Read-modify-write a shared counter file under the key's write lock —
            // the exact shape of the host's load→validate→persist cycle.
            "increment" => {
                let ctr = dir.join("counter");
                for _ in 0..n {
                    c.with_locks(&["counters/shared"], &mut || {
                        let v = read_counter(&ctr);
                        // Widen the unlocked window a real verb has between its
                        // read and its write, so a missing lock LOSES updates
                        // deterministically rather than occasionally.
                        std::thread::sleep(Duration::from_millis(2));
                        std::fs::write(&ctr, (v + 1).to_string()).unwrap();
                        Ok(())
                    })
                    .unwrap();
                }
            }
            // Take the lock and never give it back: the parent then proves (a) it
            // must WAIT while another process holds it, and (b) that killing this
            // process releases it (the `process_exec` worker-timeout kill path is
            // real, so a wedged worker must not wedge the host).
            "hold" => {
                c.with_locks(&["counters/held"], &mut || {
                    std::fs::write(dir.join("ready"), b"1").unwrap();
                    loop {
                        std::thread::sleep(Duration::from_millis(50));
                    }
                })
                .unwrap();
            }
            other => panic!("unknown child role {other}"),
        }
    }

    #[test]
    fn cross_process_coordinator_serializes_read_modify_write_across_processes() {
        // FOUR separate processes, each doing 25 locked increments of one counter.
        // With a cross-process lock the total is exactly 100; with process-local
        // stripes (today) increments are lost — the same lost-update class measured
        // against a live host under `RESTACT_ISOLATION=process`.
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("counter"), b"0").unwrap();
        let kids: Vec<_> = (0..4).map(|_| spawn_child("increment", dir.path(), 25)).collect();
        for mut k in kids {
            let st = k.wait().unwrap();
            assert!(st.success(), "child writer exited unsuccessfully: {st:?}");
        }
        assert_eq!(
            read_counter(&dir.path().join("counter")),
            100,
            "4 processes x 25 locked increments must not lose an update"
        );
    }

    #[test]
    fn cross_process_lock_excludes_other_processes_and_is_released_on_holder_death() {
        let dir = tempfile::tempdir().unwrap();
        let mut child = spawn_child("hold", dir.path(), 0);
        assert!(within(20_000, || dir.path().join("ready").exists()), "child never reported that it holds the lock");

        // While the child holds the stripe, THIS process must block.
        let store: Arc<dyn Store> = Arc::new(MemStore::new());
        let c = Arc::new(FileLockCoordinator::open_server(dir.path(), store).unwrap());
        let entered = Arc::new(AtomicBool::new(false));
        let (c2, e2) = (c.clone(), entered.clone());
        let waiter = std::thread::spawn(move || {
            c2.with_locks(&["counters/held"], &mut || {
                e2.store(true, Ordering::SeqCst);
                Ok(())
            })
            .unwrap();
        });
        std::thread::sleep(Duration::from_millis(500));
        assert!(
            !entered.load(Ordering::SeqCst),
            "entered the write critical section while ANOTHER PROCESS held the lock"
        );

        // Killing the holder must release it (the kernel drops flock on exit), so a
        // worker killed by `process_exec`'s timeout cannot wedge the host forever.
        child.kill().unwrap();
        child.wait().unwrap();
        assert!(
            within(20_000, || entered.load(Ordering::SeqCst)),
            "lock was not released when the holding process died"
        );
        waiter.join().unwrap();
    }

    #[test]
    fn two_coordinators_over_one_data_dir_exclude_each_other() {
        // Parent and isolation worker are two `Coordinator` instances over ONE data
        // dir. (Also the two-hosts-sharing-a-dir case.) They must contend, which is
        // exactly what two `InProcessCoordinator`s never do.
        let dir = tempfile::tempdir().unwrap();
        let store: Arc<dyn Store> = Arc::new(MemStore::new());
        let a = Arc::new(FileLockCoordinator::open_server(dir.path(), store.clone()).unwrap());
        let b = Arc::new(FileLockCoordinator::open_server(dir.path(), store).unwrap());

        let a_in = Arc::new(AtomicBool::new(false));
        let release = Arc::new(AtomicBool::new(false));
        let b_in = Arc::new(AtomicBool::new(false));
        let (ai, rel) = (a_in.clone(), release.clone());
        let ta = std::thread::spawn(move || {
            a.with_locks(&["objs/one"], &mut || {
                ai.store(true, Ordering::SeqCst);
                while !rel.load(Ordering::SeqCst) {
                    std::thread::sleep(Duration::from_millis(5));
                }
                Ok(())
            })
            .unwrap();
        });
        assert!(within(10_000, || a_in.load(Ordering::SeqCst)), "A never took the lock");

        let bi = b_in.clone();
        let tb = std::thread::spawn(move || {
            b.with_locks(&["objs/one"], &mut || {
                bi.store(true, Ordering::SeqCst);
                Ok(())
            })
            .unwrap();
        });
        std::thread::sleep(Duration::from_millis(400));
        assert!(!b_in.load(Ordering::SeqCst), "B entered the critical section while A held the same key's lock");
        release.store(true, Ordering::SeqCst);
        assert!(within(10_000, || b_in.load(Ordering::SeqCst)), "B never got the lock after A released");
        ta.join().unwrap();
        tb.join().unwrap();
    }

    #[test]
    fn cross_process_with_locks_dedupes_colliding_stripes() {
        // The in-process twin of this test (above) only proves a redundant
        // acquisition is harmless. As a FILE lock it is not: `flock` is per
        // open-file-description, so taking one stripe twice self-deadlocks. The
        // sorted+deduped-by-stripe order is therefore load-bearing here.
        let dir = tempfile::tempdir().unwrap();
        let store: Arc<dyn Store> = Arc::new(MemStore::new());
        let c = Arc::new(FileLockCoordinator::open_server(dir.path(), store).unwrap());
        let mut collide: Option<(String, String)> = None;
        'outer: for i in 0..LOCK_STRIPES + 1 {
            for j in (i + 1)..(i + 50) {
                let (ki, kj) = (format!("k{i}"), format!("k{j}"));
                if c.stripe_of(&ki) == c.stripe_of(&kj) {
                    collide = Some((ki, kj));
                    break 'outer;
                }
            }
        }
        let (ki, kj) = collide.expect("two keys must collide on a stripe by pigeonhole");
        let done = Arc::new(AtomicBool::new(false));
        let d2 = done.clone();
        std::thread::spawn(move || {
            c.with_locks(&[ki.as_str(), kj.as_str()], &mut || Ok(())).unwrap();
            d2.store(true, Ordering::SeqCst);
        });
        assert!(
            within(10_000, || done.load(Ordering::SeqCst)),
            "a write set whose keys share a stripe self-deadlocked"
        );
    }

    #[test]
    fn cross_process_with_locks_acquires_stripes_in_sorted_order() {
        // Two coordinators repeatedly lock the SAME two keys in OPPOSITE argument
        // order. Sorted acquisition makes that deadlock-free; acquiring in the
        // caller's order would hang one of them (A holds k1 wanting k2, B holds k2
        // wanting k1).
        let dir = tempfile::tempdir().unwrap();
        let store: Arc<dyn Store> = Arc::new(MemStore::new());
        let a = Arc::new(FileLockCoordinator::open_server(dir.path(), store.clone()).unwrap());
        let b = Arc::new(FileLockCoordinator::open_server(dir.path(), store).unwrap());
        let done = Arc::new(AtomicBool::new(false));
        let d2 = done.clone();
        std::thread::spawn(move || {
            let ta = std::thread::spawn(move || {
                for _ in 0..40 {
                    a.with_locks(&["zeta/1", "alpha/1"], &mut || Ok(())).unwrap();
                }
            });
            let tb = std::thread::spawn(move || {
                for _ in 0..40 {
                    b.with_locks(&["alpha/1", "zeta/1"], &mut || Ok(())).unwrap();
                }
            });
            ta.join().unwrap();
            tb.join().unwrap();
            d2.store(true, Ordering::SeqCst);
        });
        assert!(
            within(20_000, || done.load(Ordering::SeqCst)),
            "reversed write sets deadlocked — stripes are not acquired in sorted order"
        );
    }

    #[test]
    fn opening_the_cross_process_coordinator_fails_loudly_when_locks_are_impossible() {
        // Item 4 of the fix (fail-loud): if the lock files cannot be established,
        // `open` must return `Err` so the caller can refuse to boot — the same
        // posture `open_backends` already takes for a bad `RESTACT_DATABASE_URL`
        // ("silently falling back to a per-node store would split a cluster's
        // state"). Silently succeeding with process-local locks while discovery
        // still advertises `atomic-conditional` is the false claim the draft
        // forbids.
        let store: Arc<dyn Store> = Arc::new(MemStore::new());
        // A regular FILE where the data dir must be: no lock directory can exist
        // under it on any platform.
        let f = tempfile::NamedTempFile::new().unwrap();
        let r = FileLockCoordinator::open_server(f.path(), store);
        assert!(
            r.is_err(),
            "opening cross-process locks under a non-directory must be an error, not a silent downgrade"
        );
    }

    #[test]
    fn cross_process_locks_are_selected_for_the_isolation_worker_too() {
        // THE EASIEST THING TO GET WRONG, and it fails silently: `process_exec.rs`
        // does `.env_remove("RESTACT_ISOLATION")` before spawning the worker, so a
        // worker CANNOT see that isolation is on. Keying selection on
        // `RESTACT_ISOLATION` alone leaves the parent on file locks and every
        // worker on process-local ones — i.e. no shared lock at all, with no
        // symptom until data is lost. Selection must therefore also key on
        // `RESTACT_WORKER`.
        assert!(
            wants_cross_process_locks(None, Some("1"), Some("/data")),
            "an isolation WORKER (which never sees RESTACT_ISOLATION) must still take cross-process locks"
        );
        // The parent under isolation.
        assert!(wants_cross_process_locks(Some("process"), None, Some("/data")));
        // Belt and braces: both set.
        assert!(wants_cross_process_locks(Some("process"), Some("1"), Some("/data")));

        // A plain single-process host keeps today's in-process behavior exactly —
        // no lock files, no syscalls, byte-identical semantics.
        assert!(
            !wants_cross_process_locks(None, None, Some("/data")),
            "a host with no isolation topology must keep the in-process coordinator"
        );
        // A non-`process` isolation value is not an isolation topology (matching
        // `serve`'s own `v == \"process\"` test).
        assert!(!wants_cross_process_locks(Some("thread"), None, Some("/data")));
        // No filesystem store → nothing to lock on the filesystem. Isolation with a
        // PostgreSQL backend already coordinates via `pg_advisory_lock`, and
        // isolation without either is refused by `serve`.
        assert!(!wants_cross_process_locks(Some("process"), None, None));
        assert!(!wants_cross_process_locks(None, Some("1"), None));
    }
}
