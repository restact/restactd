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
//! The operations:
//! * [`Coordinator::lock_for`] — a single-key lock for the deadlock-safe SNAPSHOT
//!   read (`wasm_exec`'s object-data load), where a per-node lock is sufficient (a
//!   row read is atomic; the commit path below is what guarantees write correctness).
//! * [`Coordinator::with_locks`] — hold exclusive locks on a SET of keys across a
//!   write critical section (the `body` does the reload→validate→persist). This is
//!   where cross-node mutual exclusion for object writes lives.
//! * [`Coordinator::claim_schedule`] — atomically claim the right to fire a due
//!   schedule (advancing + persisting its `last_fired`), so it fires once cluster-wide.
//! * [`Coordinator::claim_subscription_fire`] — claim a (subscription, event) so it
//!   fires once cluster-wide.
//! * [`Coordinator::notify_registry_change`] — signal peer nodes that a verb's
//!   deployment record changed, so they reload that route's in-memory registry entry
//!   (the control-plane analogue of the data-plane event fan-out).
//!
//! [ADR-0050]: ../../spec/decisions/0050-postgres-active-active-backend.md

use std::collections::HashMap;
use std::io;
use std::sync::{Arc, Mutex};

use crate::store::{RegistrationRecord, Store};
use crate::sync::LockExt;
use crate::wasm_exec::InvokeError;

/// Coordinates object-write critical sections + schedule firing across the
/// deployment. The single-node default is [`InProcessCoordinator`]; the clustered
/// impl is the PostgreSQL backend (ADR-0050).
///
/// `with_locks` acquires MULTIPLE keys in **sorted order** (deadlock-free, the
/// `persist_atomic` pattern); any implementation must honor that ordering.
pub trait Coordinator: Send + Sync {
    /// Get-or-create the single-key lock guarding `key`'s snapshot read. In-process
    /// this is an `Arc<Mutex<()>>`; the PostgreSQL impl returns a (per-node) one too
    /// — a snapshot SELECT is atomic, so the read needs no cross-node lock (the
    /// write commit in [`with_locks`](Self::with_locks) is what serializes writers).
    fn lock_for(&self, key: &str) -> Arc<Mutex<()>>;

    /// Hold exclusive write locks on `keys` (sorted internally) for the duration of
    /// `body`, which performs the reload→validate→persist. If `body` returns `Err`
    /// the locks are still released; whatever it persisted before erroring is the
    /// impl's concern (the atomic-invocation caller validates everything before
    /// persisting anything, so an early `Err` leaves nothing written). In-process:
    /// sorted per-key mutexes. PostgreSQL: `pg_advisory_lock` per key on one held
    /// connection (the body's `Store` writes go through the pool while the lock is
    /// held → cluster-wide mutual exclusion), released after `body` returns.
    fn with_locks(
        &self,
        keys: &[&str],
        body: &mut dyn FnMut() -> Result<(), InvokeError>,
    ) -> Result<(), InvokeError>;

    /// Atomically claim the right to fire schedule `rec` (whose `last_fired_unix` the
    /// caller has already advanced to "now"), given its previously-seen
    /// `prev_fired`. Returns whether THIS node won the claim; the winner persists the
    /// advance (so this call is the sole writer of `last_fired`, symmetric across
    /// backends). In-process: always wins (single node) and persists. PostgreSQL: a
    /// compare-and-swap `UPDATE … WHERE last_fired_unix = prev_fired` — one node wins.
    fn claim_schedule(&self, rec: &RegistrationRecord, prev_fired: u64) -> io::Result<bool>;

    /// Atomically claim the right to fire subscription `sub_id` for the event with
    /// `ev_seq`, so a subscription fires exactly ONCE cluster-wide (every node receives
    /// every event via the LISTEN fan-out, ADR-0050, so without this each would fire
    /// it). In-process: always wins (single node). PostgreSQL: an
    /// `INSERT … ON CONFLICT DO NOTHING` on `(sub_id, ev_seq)` — one node wins.
    fn claim_subscription_fire(&self, sub_id: &str, ev_seq: u64) -> bool;

    /// Signal peer nodes that the deployment record for `route` changed (a runtime
    /// deploy / remove / policy / property edit), so each peer reloads that route's
    /// in-memory registry entry from the shared store (ADR-0050 cross-node control
    /// plane). Best-effort: the record is already durably persisted, so a lost signal
    /// only delays a peer until its next reconnect reconcile. In-process: a no-op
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

/// The default single-node coordinator: a per-process map of per-key locks (exactly
/// the map that used to live on `ExecCtx`) plus the durable store (to persist a
/// schedule claim). Selecting it keeps the host byte-identical to its pre-ADR-0050
/// self.
pub struct InProcessCoordinator {
    /// Get-or-create per storage key; never shrinks within a process (the
    /// unbounded-lock-map cleanup is the same deferred item as before — see
    /// DEFERRED.md "object-data performance: ... lock map").
    locks: Mutex<HashMap<String, Arc<Mutex<()>>>>,
    /// The same durable store the executor uses, so `claim_schedule` persists the
    /// advanced `last_fired` to the one source of truth.
    store: Arc<dyn Store>,
}

impl InProcessCoordinator {
    pub fn new(store: Arc<dyn Store>) -> Self {
        Self {
            locks: Mutex::new(HashMap::new()),
            store,
        }
    }
}

impl Coordinator for InProcessCoordinator {
    fn lock_for(&self, key: &str) -> Arc<Mutex<()>> {
        self.locks
            .lock_safe()
            .entry(key.to_string())
            .or_insert_with(|| Arc::new(Mutex::new(())))
            .clone()
    }

    fn with_locks(
        &self,
        keys: &[&str],
        body: &mut dyn FnMut() -> Result<(), InvokeError>,
    ) -> Result<(), InvokeError> {
        // Sorted + deduped acquisition: the deadlock-free order the write paths rely
        // on. Guards are held for the whole `body` and dropped on return.
        let mut sorted: Vec<&str> = keys.to_vec();
        sorted.sort_unstable();
        sorted.dedup();
        let locks: Vec<Arc<Mutex<()>>> = sorted.iter().map(|k| self.lock_for(k)).collect();
        let _guards: Vec<_> = locks.iter().map(|l| l.lock_safe()).collect();
        body()
    }

    fn claim_schedule(&self, rec: &RegistrationRecord, _prev_fired: u64) -> io::Result<bool> {
        // Single node always wins; persist the advance (the sole `last_fired` writer).
        self.store.put_registration(rec)?;
        Ok(true)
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::MemStore;

    fn coord() -> InProcessCoordinator {
        InProcessCoordinator::new(Arc::new(MemStore::new()))
    }

    #[test]
    fn lock_for_returns_same_lock_per_key_and_distinct_across_keys() {
        // One key → one shared lock (writers of the same object contend); distinct
        // keys → independent locks (unrelated objects don't serialize).
        let c = coord();
        let a1 = c.lock_for("counters/1");
        let a2 = c.lock_for("counters/1");
        let b = c.lock_for("counters/2");
        assert!(Arc::ptr_eq(&a1, &a2), "same key yields the same lock");
        assert!(!Arc::ptr_eq(&a1, &b), "distinct keys yield distinct locks");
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
        let c = InProcessCoordinator::new(store.clone());
        let rec = RegistrationRecord {
            id: "sch-1".into(),
            kind: "schedule".into(),
            owner: "alice".into(),
            target: "obj:act".into(),
            interval_seconds: Some(60),
            topic: None,
            event: None,
            created_at_unix: 1,
            last_fired_unix: 100,
        };
        assert!(
            c.claim_schedule(&rec, 40).unwrap(),
            "single node always wins"
        );
        // Persisted the advance to the store.
        let got = store.registrations().unwrap();
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].last_fired_unix, 100);
    }
}
