//! The `SharedState` seam: idempotency single-flight + async operations behind a
//! trait (ADR-0050).
//!
//! These two tables are HTTP-layer state that today lives in `AppState` as
//! process-local `BoundedMap`s. Under horizontal scaling they must be shared
//! across nodes — an Idempotency-Key claimed on node A must block a double-submit
//! on node B, and an async operation started on A must be pollable/cancellable on
//! B. This trait is the injection point: [`InProcessSharedState`] reproduces
//! today's single-node behavior **exactly** (the default, dep-free), and an
//! optional PostgreSQL impl (behind the `postgres` Cargo feature) backs them with
//! rows.
//!
//! Per-tenant **quota** is the third shared-state concern (ADR-0050) but is kept
//! in [`crate::quota::Quotas`], which already has its own backend-pluggable shape
//! and is threaded through both the executor and the HTTP layer; it gains a PG
//! backend there rather than through this trait.
//!
//! [ADR-0050]: ../../spec/decisions/0050-postgres-active-active-backend.md

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;

use crate::app_state::BoundedMap;
use crate::failure::Failure;
use crate::sync::LockExt;
use crate::webhook_replay::{
    HolderToken, OwnerTag, ReplayClock, ReplayConfig, ReplayFill, ReplayId, Retention, WebhookClaim, WebhookStart,
};

/// Caps on the idempotency cache and operations table. Both hold attacker-
/// influenced entries (distinct Idempotency-Keys / async POSTs), so without a
/// bound they are an unbounded-memory DoS (SEC-M1). FIFO eviction past the cap
/// keeps them best-effort and ephemeral. (On the PostgreSQL backend a background prune
/// job drops idempotency keys and settled operations by age, and `op_create` also
/// bounds each owner's operations as [`MAX_OPERATIONS`] says — ADR-0050.)
pub(crate) const MAX_IDEMPOTENCY_ENTRIES: usize = 1024;

/// The most in-flight (`Pending`) claims one principal may hold in the in-process cache.
pub(crate) const MAX_IDEMPOTENCY_PENDING_PER_PRINCIPAL: usize = MAX_IDEMPOTENCY_ENTRIES / 4;
/// The operations bound. In-process [`InProcessSharedState`] applies it to the WHOLE
/// operations table (evicting the oldest settled entry, refusing once full of in-flight
/// ones). The PostgreSQL [`PgSharedState`] applies it per owner: `op_create` refuses at
/// MAX_OPERATIONS in-flight rows and deletes the owner's settled rows beyond the newest
/// MAX_OPERATIONS, so an owner holds at most twice this on PG and `op_list` returns them
/// all (ADR-0050).
pub(crate) const MAX_OPERATIONS: usize = 1024;

/// Result of claiming an Idempotency-Key for single-flight (M4).
pub(crate) enum IdemOutcome {
    /// The caller won the claim — proceed to execute the side effect, then
    /// `idem_commit` the result (or let the claim be released on failure).
    Claimed,
    /// A completed result already exists under this key — replay these bytes
    /// instead of re-executing.
    Replay(Vec<u8>),
    /// Another request holds the claim (still in flight) — refuse with `409` `request-in-flight`.
    InProgress,
    /// The store could not say who holds the key — refuse with `503` `unavailable`; nothing runs.
    #[allow(dead_code)] // only a shared store can fail
    Unavailable,
    /// The claim is pending and older than the age bound: no outcome was recorded, and the key is not granted
    /// again until retention removes it (ADR-0050).
    #[allow(dead_code)] // only a shared store can strand a claim
    Unknown,
    /// The in-process table is full of in-flight claims (none can be evicted without
    /// losing single-flight) — refuse with `503`; the client retries.
    Saturated,
    /// This principal already holds its share of the in-flight claims — refuse with
    /// `429` `quota`; the client retries once one of its own requests ends.
    PrincipalSaturated,
}

/// Result of registering a new async operation.
pub(crate) enum OpCreate {
    /// The newly allocated operation id.
    Created(String),
    /// The operations table is saturated with in-flight (non-evictable) entries —
    /// refuse with `503` (the client retries). Bounds the table at `MAX_OPERATIONS`.
    Saturated,
}

/// A snapshot of an async operation's **observable** state (AIP-151) — what the
/// poll/list responses render. The internal `owner`/`cancelled` bookkeeping stays
/// behind the seam.
#[derive(Default)]
pub(crate) struct OperationView {
    pub(crate) done: bool,
    pub(crate) result: Option<Vec<u8>>,
    pub(crate) error: Option<serde_json::Value>,
    /// The failed verb's text. No read shows it before testing the reader (ADR-0214).
    pub(crate) failure: Option<Box<Failure>>,
}

/// What a failed operation records: the problem every read shows, and the typed failure of the verb that failed.
pub(crate) struct OpError {
    pub(crate) problem: serde_json::Value,
    pub(crate) failure: Option<Box<Failure>>,
}

/// How an operation ended.
pub(crate) type OpOutcome = Result<Vec<u8>, OpError>;

/// Cross-node (or, by default, in-process) HTTP-layer shared state: idempotency
/// single-flight + async operations. See ADR-0050.
pub(crate) trait SharedState: Send + Sync {
    // --- Idempotency single-flight (M4) ---

    /// Atomically claim `ck` ("principal\0route\0key"): `Claimed` if this caller
    /// reserved it (a `Pending` marker is recorded), `Replay` if a completed result
    /// exists, `InProgress` if another request already holds it.
    fn idem_claim(&self, ck: &str) -> IdemOutcome;
    /// How many blocking hops may call the idempotency and webhook-replay seams at once (the claim limiter's
    /// size, ADR-0183): a store that parks its caller on a connection reports its pool size.
    fn claim_capacity(&self) -> usize {
        crate::claim_limiter::DEFAULT_SIZE
    }
    /// Record the successful `result` under `ck`, replacing the `Pending` claim with
    /// a replayable `Done` entry.
    fn idem_commit(&self, ck: &str, result: Vec<u8>);
    /// Release a still-`Pending` claim under `ck` (the verb failed, or never started).
    /// A `Done` result a racing path already committed is left untouched.
    fn idem_release(&self, ck: &str);
    /// Take back the outcome `result` committed under `ck`, so the key is new again. Any other state of the key, a
    /// later outcome included, is left untouched.
    fn idem_forget(&self, ck: &str, result: &[u8]);

    // --- Async operations (AIP-151), owner-scoped ---

    /// Register a new in-flight operation owned by `owner`, returning its id (or
    /// `Saturated` when the table is full of in-flight ops).
    fn op_create(&self, owner: &str) -> OpCreate;
    /// The observable view of operation `id`, but only if owned by `owner` (else
    /// `None`, so a sequential id is not a cross-tenant handle — absent and
    /// not-owner are indistinguishable).
    fn op_get(&self, id: &str, owner: &str) -> Option<OperationView>;
    /// Settle a running operation with its `outcome`. A no-op if the operation was cancelled while running (the result is
    /// discarded) or no longer present. Called by the background task that ran it,
    /// so no owner check is needed.
    fn op_settle(&self, id: &str, outcome: OpOutcome);
    /// Best-effort cancel of operation `id` owned by `owner`: marks it cancelled +
    /// done (if not already done) and returns the post-cancel view; `None` if absent
    /// or not owned.
    fn op_cancel(&self, id: &str, owner: &str) -> Option<OperationView>;
    /// All of the caller's operations, oldest-first (insertion order), or the store
    /// error that kept the list from being read in full.
    fn op_list(&self, owner: &str) -> std::io::Result<Vec<(String, OperationView)>>;

    /// The operator clean-reset (ADR-0047): drop the idempotency cache + operations
    /// table, exactly as a restart would. Any monotonic id counter SURVIVES so
    /// async-operation ids stay unique across the reset.
    fn reset(&self);

    // --- Webhook replay guard (ADR-0161 D21) ---

    /// Claim the identity: `Claimed` with the holder's token, `Accepted` or `InFlight` for an identity
    /// already present (answered before either cap is tested), `Full`, or `Unavailable` when the guard fails.
    fn webhook_claim(&self, id: &ReplayId, owner: &OwnerTag, retention: Retention) -> WebhookClaim;
    /// The holder's start re-stamp. Anything but `Run` means the claim was lost and the verb must not run.
    fn webhook_start(&self, id: &ReplayId, token: &HolderToken) -> WebhookStart;
    /// Accept for the holder; `false` (and a `claim-lost` audit line) when `token` is not the holder's.
    fn webhook_accept(&self, id: &ReplayId, token: &HolderToken) -> bool;
    /// Release for the holder; `false` (and a `claim-lost` audit line) when `token` is not the holder's.
    fn webhook_release(&self, id: &ReplayId, token: &HolderToken) -> bool;
    /// Fill of the guard for `owner` and for the host (node-local on Mem and Fs).
    #[allow(dead_code)]
    fn webhook_replay_fill(&self, owner: &OwnerTag) -> ReplayFill;
}

/// An idempotency-cache entry (M4 single-flight): a key is claimed `Pending` before
/// the side effect runs, then replaced with `Done` (the cached result) on success.
enum IdemEntry {
    Pending,
    Done(Vec<u8>),
}

/// An asynchronous operation resource (AIP-151), with the internal bookkeeping the
/// observable [`OperationView`] omits.
#[derive(Default)]
struct Operation {
    done: bool,
    result: Option<Vec<u8>>,
    error: Option<serde_json::Value>,
    failure: Option<Box<Failure>>,
    cancelled: bool,
    /// The principal that started it (its `label()`); poll/cancel are owner-scoped.
    owner: String,
}

impl Operation {
    fn view(&self) -> OperationView {
        OperationView {
            done: self.done,
            result: self.result.clone(),
            error: self.error.clone(),
            failure: self.failure.clone(),
        }
    }
}

/// The in-memory claim table and, on a filesystem store, the log that makes accepted identities survive a restart.
struct ReplayGuard {
    table: crate::webhook_replay::ReplayTable,
    log: Option<crate::webhook_replay_fs::ReplayLog>,
}

/// The default single-node shared state: the process-local `BoundedMap`s that used
/// to live directly on `AppState`. Selecting it keeps the host byte-identical to
/// its pre-ADR-0050 self.
pub(crate) struct InProcessSharedState {
    idempotency: Mutex<BoundedMap<IdemEntry>>,
    operations: Mutex<BoundedMap<Operation>>,
    op_counter: AtomicU64,
    replay: Mutex<ReplayGuard>,
    replay_clock: std::sync::Arc<dyn ReplayClock>,
}

impl Default for InProcessSharedState {
    fn default() -> Self {
        Self::new()
    }
}

impl InProcessSharedState {
    pub(crate) fn new() -> Self {
        let caps = crate::webhook_replay::ReplayCaps {
            host: crate::webhook_replay::DEFAULT_HOST_CAP,
            per_owner: Some(crate::webhook_replay::DEFAULT_HOST_CAP / 4),
        };
        let cfg = ReplayConfig { caps, lease_secs: 0, count_refresh_secs: 0 };
        Self::with_replay(cfg, std::sync::Arc::new(crate::webhook_replay::SystemClock))
    }

    /// A state whose replay guard is in memory, aged by `clock`.
    pub(crate) fn with_replay(cfg: ReplayConfig, clock: std::sync::Arc<dyn ReplayClock>) -> Self {
        Self {
            idempotency: Mutex::new(BoundedMap::new(MAX_IDEMPOTENCY_ENTRIES)),
            operations: Mutex::new(BoundedMap::new(MAX_OPERATIONS)),
            op_counter: AtomicU64::new(0),
            replay: Mutex::new(ReplayGuard { table: crate::webhook_replay::ReplayTable::new(cfg.caps), log: None }),
            replay_clock: clock,
        }
    }

    /// The switch that makes the Fs log's writes fail, for a test.
    #[cfg(test)]
    pub(crate) fn replay_fault(&self) -> std::sync::Arc<std::sync::atomic::AtomicBool> {
        self.replay.lock_safe().log.as_ref().map(|l| l.fault.clone()).unwrap_or_default()
    }

    /// A state whose replay guard is the file `webhook-replay.log` in the data directory `root` (beside
    /// `store/`, not in it): loaded and compacted here, never in `FsStore::open`.
    pub(crate) fn with_replay_fs(
        root: &std::path::Path,
        cfg: ReplayConfig,
        clock: std::sync::Arc<dyn ReplayClock>,
    ) -> std::io::Result<Self> {
        let state = Self::with_replay(cfg, clock);
        {
            let mut g = state.replay.lock_safe();
            let now = state.replay_clock.now_secs();
            let log = crate::webhook_replay_fs::ReplayLog::open(root, &mut g.table, now)?;
            g.log = Some(log);
        }
        Ok(state)
    }
}

/// The principal label of an idempotency cache key: its first NUL-delimited field. A label
/// never holds a control character (auth.rs `classify` refuses one), so the split is exact.
fn idem_principal(ck: &str) -> &str {
    ck.split('\0').next().unwrap_or_default()
}

fn is_done(e: &IdemEntry) -> bool {
    matches!(e, IdemEntry::Done(_))
}

impl SharedState for InProcessSharedState {
    fn idem_claim(&self, ck: &str) -> IdemOutcome {
        // Single-flight under one lock: replay a completed result, refuse a
        // concurrent in-flight one, or CLAIM the key (`Pending`) before dispatch.
        let mut cache = self.idempotency.lock_safe();
        match cache.get(ck) {
            Some(IdemEntry::Done(bytes)) => IdemOutcome::Replay(bytes.clone()),
            Some(IdemEntry::Pending) => IdemOutcome::InProgress,
            None => {
                // Like the operations table: evict only settled entries, never
                // an in-flight claim, whose eviction would let a second run start.
                if cache.count_non_evictable(is_done) >= MAX_IDEMPOTENCY_ENTRIES {
                    return IdemOutcome::Saturated;
                }
                // One principal may hold only a share of the in-flight claims, so it
                // cannot fill the table and refuse everyone else's keyed requests.
                let principal = idem_principal(ck);
                let held = cache.entries().filter(|(k, e)| !is_done(e) && idem_principal(k) == principal).count();
                if held >= MAX_IDEMPOTENCY_PENDING_PER_PRINCIPAL {
                    return IdemOutcome::PrincipalSaturated;
                }
                cache.insert_evicting_fair(ck.to_string(), IdemEntry::Pending, is_done, idem_principal);
                IdemOutcome::Claimed
            }
        }
    }

    fn idem_commit(&self, ck: &str, result: Vec<u8>) {
        // The key is the run's own Pending claim; it is missing only after an admin reset,
        // when dropping a full table's insert loses nothing a retry needs.
        self.idempotency.lock_safe().insert_evicting_fair(
            ck.to_string(),
            IdemEntry::Done(result),
            is_done,
            idem_principal,
        );
    }

    fn idem_release(&self, ck: &str) {
        let mut cache = self.idempotency.lock_safe();
        // Only clear a still-`Pending` claim — never a `Done` result a racing path
        // may have already committed under the same key.
        if matches!(cache.get(ck), Some(IdemEntry::Pending)) {
            cache.remove(ck);
        }
    }

    fn idem_forget(&self, ck: &str, result: &[u8]) {
        let mut cache = self.idempotency.lock_safe();
        if matches!(cache.get(ck), Some(IdemEntry::Done(r)) if r == result) {
            cache.remove(ck);
        }
    }

    fn op_create(&self, owner: &str) -> OpCreate {
        // MOD-C5: evict only a SETTLED op at cap, never an in-flight one — so a
        // long-running op's result is not silently lost. The table FIFO-evicts only
        // settled ops, so check + insert under ONE lock and refuse (503) once it is
        // already full of in-flight ops, keeping it bounded by MAX_OPERATIONS.
        let mut ops = self.operations.lock_safe();
        if ops.count_non_evictable(|op| op.done) >= MAX_OPERATIONS {
            return OpCreate::Saturated;
        }
        // M3: an unguessable id — the monotonic counter keeps it unique, the random
        // suffix keeps it unenumerable (owner-scoping alone is insufficient when
        // every anonymous caller shares the owner label).
        let id =
            format!("op-{}-{}", self.op_counter.fetch_add(1, Ordering::Relaxed), crate::invoke::random_op_suffix());
        ops.insert_evicting_fair_by(
            id.clone(),
            Operation { owner: owner.to_string(), ..Operation::default() },
            |op| op.done,
            |_, op| op.owner.as_str(),
        );
        OpCreate::Created(id)
    }

    fn op_get(&self, id: &str, owner: &str) -> Option<OperationView> {
        self.operations.lock_safe().get(id).filter(|op| op.owner == owner).map(Operation::view)
    }

    fn op_settle(&self, id: &str, outcome: OpOutcome) {
        let mut ops = self.operations.lock_safe();
        if let Some(op) = ops.get_mut(id) {
            if op.cancelled {
                return; // cancelled while running — discard the result
            }
            op.done = true;
            match outcome {
                Ok(bytes) => op.result = Some(bytes),
                Err(OpError { problem, failure }) => {
                    op.error = Some(problem);
                    op.failure = failure;
                }
            }
        }
    }

    fn op_cancel(&self, id: &str, owner: &str) -> Option<OperationView> {
        let mut ops = self.operations.lock_safe();
        match ops.get_mut(id) {
            Some(op) if op.owner == owner => {
                if !op.done {
                    op.cancelled = true;
                    op.done = true;
                    op.error = Some(crate::http_util::problem_value(
                        axum::http::StatusCode::OK,
                        "cancelled",
                        "operation cancellation requested".into(),
                        id,
                    ));
                }
                Some(op.view())
            }
            _ => None,
        }
    }

    fn op_list(&self, owner: &str) -> std::io::Result<Vec<(String, OperationView)>> {
        Ok(self
            .operations
            .lock_safe()
            .entries()
            .filter(|(_, op)| op.owner == owner)
            .map(|(id, op)| (id.clone(), op.view()))
            .collect())
    }

    fn reset(&self) {
        // Fresh idempotency cache + operations table; the op COUNTER survives so
        // async op ids stay unique (the admin-reset contract, ADR-0047).
        *self.idempotency.lock_safe() = BoundedMap::new(MAX_IDEMPOTENCY_ENTRIES);
        *self.operations.lock_safe() = BoundedMap::new(MAX_OPERATIONS);
        // The replay guard is deliberately kept: forgetting accepted identities would reopen replay.
    }

    fn webhook_claim(&self, id: &ReplayId, owner: &OwnerTag, retention: Retention) -> WebhookClaim {
        let now = self.replay_clock.now_secs();
        let (claim, warn) = {
            let mut guard = self.replay.lock_safe();
            let g = &mut *guard;
            // A log that cannot be written admits no new identity: a restart would forget it and run it again.
            // An identity already present still answers, since that refuses the replay.
            let writable = g.log.as_mut().is_none_or(|log| log.recover(&mut g.table, now));
            if writable {
                g.table.claim(now, id, owner, retention)
            } else {
                let c = g.table.peek(now, id).unwrap_or(WebhookClaim::Unavailable);
                (c, None)
            }
        };
        if let Some(w) = warn {
            crate::webhook_replay::audit_near_full(&w);
        }
        claim
    }

    fn webhook_start(&self, _id: &ReplayId, _token: &HolderToken) -> WebhookStart {
        // A pending claim never lapses here, so the holder always still holds it.
        WebhookStart::Run
    }

    fn webhook_accept(&self, id: &ReplayId, token: &HolderToken) -> bool {
        let ok = {
            let mut g = self.replay.lock_safe();
            let g = &mut *g;
            let now = self.replay_clock.now_secs();
            let ok = g.table.accept(now, id, token);
            if ok {
                if let Some(log) = g.log.as_mut() {
                    // The identity stays accepted in memory; the log then blocks new claims until it is writable again.
                    if let Err(e) = log.append_accepted(&mut g.table, now, id) {
                        tracing::error!(
                            target: crate::telemetry::facade::TARGET_STORE,
                            "webhook replay guard: cannot persist an accepted identity: {e}; new deliveries are refused until the log can be written"
                        );
                    }
                }
            }
            ok
        };
        if !ok {
            crate::webhook_replay::audit_claim_lost("accept");
        }
        ok
    }

    fn webhook_release(&self, id: &ReplayId, token: &HolderToken) -> bool {
        let ok = self.replay.lock_safe().table.release(id, token);
        if !ok {
            crate::webhook_replay::audit_claim_lost("release");
        }
        ok
    }

    fn webhook_replay_fill(&self, owner: &OwnerTag) -> ReplayFill {
        self.replay.lock_safe().table.fill(self.replay_clock.now_secs(), owner)
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    // ---- the in-process operations table: one owner's churn cannot evict another's ----

    fn new_op(s: &InProcessSharedState, owner: &str) -> String {
        match s.op_create(owner) {
            OpCreate::Created(id) => id,
            OpCreate::Saturated => panic!("{owner}: the table refused a new operation"),
        }
    }

    fn settled_op(s: &InProcessSharedState, owner: &str) -> String {
        let id = new_op(s, owner);
        s.op_settle(&id, Ok(b"r".to_vec()));
        id
    }

    #[test]
    fn one_owners_flood_does_not_evict_another_owners_settled_operations() {
        let s = InProcessSharedState::new();
        let bob: Vec<String> = (0..64).map(|_| settled_op(&s, "bob")).collect();
        for _ in 0..MAX_OPERATIONS * 3 {
            settled_op(&s, "alice");
        }
        let lost = bob.iter().filter(|id| s.op_get(id, "bob").is_none()).count();
        assert_eq!(lost, 0, "alice evicted {lost} of bob's settled operations");
        assert!(s.op_get(&bob[0], "bob").map(|v| v.done).unwrap_or(false), "bob's operation must still be settled");
    }

    #[test]
    fn the_flooding_owners_own_oldest_operations_are_evicted_first() {
        let s = InProcessSharedState::new();
        for _ in 0..64 {
            settled_op(&s, "bob");
        }
        let n = MAX_OPERATIONS * 2;
        let ids: Vec<String> = (0..n).map(|_| settled_op(&s, "alice")).collect();
        let kept: Vec<usize> = (0..n).filter(|&i| s.op_get(&ids[i], "alice").is_some()).collect();
        assert!(!kept.is_empty() && kept.len() < n, "alice keeps some but not all: kept {}", kept.len());
        let first = kept[0];
        assert!(kept.len() == n - first && kept.iter().all(|&i| i >= first), "alice keeps her newest contiguous run");
        assert!(s.op_get(&ids[0], "alice").is_none(), "alice's oldest operation must be evicted");
        assert!(s.op_get(&ids[n - 1], "alice").is_some());
    }

    #[test]
    fn an_unsettled_operation_is_never_evicted() {
        let s = InProcessSharedState::new();
        let running = new_op(&s, "alice");
        for _ in 0..MAX_OPERATIONS * 2 {
            settled_op(&s, "alice");
        }
        let v = s.op_get(&running, "alice").expect("alice's running operation was evicted");
        assert!(!v.done);
        s.op_settle(&running, Ok(b"late".to_vec()));
        assert_eq!(s.op_get(&running, "alice").and_then(|v| v.result), Some(b"late".to_vec()), "its result must land");
    }

    #[test]
    fn a_lone_owner_keeps_a_full_table_of_settled_operations() {
        let s = InProcessSharedState::new();
        let ids: Vec<String> = (0..MAX_OPERATIONS).map(|_| settled_op(&s, "alice")).collect();
        let lost = ids.iter().filter(|id| s.op_get(id, "alice").is_none()).count();
        assert_eq!(lost, 0, "a lone owner lost {lost} of a full table of its own operations");
    }

    #[test]
    fn idem_claim_is_single_flight_then_replays_and_releases() {
        let s = InProcessSharedState::new();
        // First claim wins; a concurrent repeat is in-progress.
        assert!(matches!(s.idem_claim("ck"), IdemOutcome::Claimed));
        assert!(matches!(s.idem_claim("ck"), IdemOutcome::InProgress));
        // Commit → subsequent claims replay the result.
        s.idem_commit("ck", b"result".to_vec());
        match s.idem_claim("ck") {
            IdemOutcome::Replay(b) => assert_eq!(b, b"result"),
            _ => panic!("expected replay"),
        }
        // Releasing a Done entry must NOT erase it (only a Pending claim is cleared).
        s.idem_release("ck");
        assert!(matches!(s.idem_claim("ck"), IdemOutcome::Replay(_)));
        // Releasing a Pending claim frees it for a retry.
        assert!(matches!(s.idem_claim("ck2"), IdemOutcome::Claimed));
        s.idem_release("ck2");
        assert!(matches!(s.idem_claim("ck2"), IdemOutcome::Claimed));
    }

    #[test]
    fn idem_forget_takes_back_only_the_outcome_it_names() {
        let s = InProcessSharedState::new();
        assert!(matches!(s.idem_claim("ck"), IdemOutcome::Claimed));
        s.idem_forget("ck", b"one");
        assert!(matches!(s.idem_claim("ck"), IdemOutcome::InProgress), "a pending claim is left");
        s.idem_commit("ck", b"one".to_vec());
        s.idem_forget("ck", b"two");
        assert!(matches!(s.idem_claim("ck"), IdemOutcome::Replay(_)), "another outcome is left");
        s.idem_forget("ck", b"one");
        assert!(matches!(s.idem_claim("ck"), IdemOutcome::Claimed), "the key is new again");
    }

    #[test]
    fn op_lifecycle_is_owner_scoped() {
        let s = InProcessSharedState::new();
        let id = match s.op_create("alice") {
            OpCreate::Created(id) => id,
            OpCreate::Saturated => panic!("unexpected saturation"),
        };
        // Owner sees it (not done yet); a non-owner gets None (404 indistinguishable).
        assert!(s.op_get(&id, "alice").is_some_and(|v| !v.done));
        assert!(s.op_get(&id, "bob").is_none());
        // Settle → owner sees the result.
        s.op_settle(&id, Ok(b"out".to_vec()));
        let v = s.op_get(&id, "alice").unwrap();
        assert!(v.done && v.result.as_deref() == Some(&b"out"[..]));
        // Listing is owner-scoped.
        assert_eq!(s.op_list("alice").unwrap().len(), 1);
        assert_eq!(s.op_list("bob").unwrap().len(), 0);
    }

    #[test]
    fn cancel_discards_a_late_result() {
        let s = InProcessSharedState::new();
        let id = match s.op_create("alice") {
            OpCreate::Created(id) => id,
            OpCreate::Saturated => panic!(),
        };
        // Cancel marks it done; a later settle from the still-running task is dropped.
        let v = s.op_cancel(&id, "alice").unwrap();
        assert!(v.done);
        s.op_settle(&id, Ok(b"late".to_vec()));
        let after = s.op_get(&id, "alice").unwrap();
        assert!(after.result.is_none(), "a cancelled op must not record a late result");
        // Non-owner cannot cancel.
        let id2 = match s.op_create("alice") {
            OpCreate::Created(id) => id,
            OpCreate::Saturated => panic!(),
        };
        assert!(s.op_cancel(&id2, "bob").is_none());
    }

    /// The one shape a cancelled running operation's stored `error` must have on EVERY
    /// `SharedState` backend (#1025): the full RFC 9457 problem value, member for member.
    /// Shared with the PostgreSQL backend's test so the two cannot drift.
    pub(crate) fn assert_cancelled_error_shape(s: &dyn SharedState) {
        let id = match s.op_create("alice") {
            OpCreate::Created(id) => id,
            OpCreate::Saturated => panic!("unexpected saturation"),
        };
        let cancelled = s.op_cancel(&id, "alice").expect("owner can cancel");
        let want = crate::http_util::problem_value(
            axum::http::StatusCode::OK,
            "cancelled",
            "operation cancellation requested".into(),
            &id,
        );
        assert!(cancelled.done);
        assert_eq!(cancelled.error.as_ref(), Some(&want), "op_cancel view error");
        // A later read of the stored row has the same shape (what GET /operations/{id} serves).
        let got = s.op_get(&id, "alice").expect("owner can read");
        assert_eq!(got.error.as_ref(), Some(&want), "stored error after cancel");
        for member in ["type", "title", "status", "detail", "restact_code", "restact_verb"] {
            assert!(want.get(member).is_some(), "reference problem lacks {member}");
            assert!(
                got.error.as_ref().unwrap().get(member).is_some(),
                "cancelled error is missing the problem member {member}"
            );
        }
    }

    #[test]
    fn cancelled_error_is_the_full_problem_value() {
        assert_cancelled_error_shape(&InProcessSharedState::new());
    }

    #[test]
    fn reset_clears_tables_but_keeps_id_uniqueness() {
        let s = InProcessSharedState::new();
        let id1 = match s.op_create("alice") {
            OpCreate::Created(id) => id,
            OpCreate::Saturated => panic!(),
        };
        s.idem_commit("ck", b"x".to_vec());
        s.reset();
        // Tables are clear.
        assert!(s.op_get(&id1, "alice").is_none());
        assert!(matches!(s.idem_claim("ck"), IdemOutcome::Claimed));
        // The counter survived → a new id differs from the pre-reset one.
        let id2 = match s.op_create("alice") {
            OpCreate::Created(id) => id,
            OpCreate::Saturated => panic!(),
        };
        assert_ne!(id1, id2, "op ids stay unique across a reset");
    }
}
