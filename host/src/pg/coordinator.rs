//! `PgCoordinator`: the `Coordinator` trait over PostgreSQL (ADR-0050) — cross-node
//! object-write locking + single-fire schedule claims.
//!
//! * `lock_for` / `lock_set_for` — the snapshot-read locks. A snapshot SELECT is atomic,
//!   so a per-node mutex is sufficient here (the cross-node guarantee is in `with_locks`);
//!   they come from a fixed stripe array of its own (`LockStripes`), as in-process
//!   (bounded memory, the trait's default `lock_set_for`).
//! * `with_locks` / `with_locks_shared` — hold a `pg_advisory_lock` (or `_shared`) per key on ONE connection across the
//!   (synchronous) write body. The body's `PgStore` reads/writes go through the pool
//!   on OTHER connections while the lock is held, so two nodes writing the same object
//!   serialize cluster-wide. Session advisory locks persist on a pooled connection, so
//!   the holder explicitly `pg_advisory_unlock_all()`s before returning it.
//! * `claim_schedule` — a compare-and-swap on `last_fired_unix`, so exactly one node
//!   fires each due schedule.
//!
//! The lock holder runs as a parked task on the dedicated runtime (it yields its
//! worker while awaiting release), so many concurrent `with_locks` calls don't
//! exhaust the runtime threads — they're bounded only by the connection pool.

use std::io;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::coordinator::{Claim, Coordinator, LockStripes};
use crate::store::RegistrationRecord;
use crate::wasm_exec::InvokeError;

use super::{to_io, PgBackend};

/// A session advisory lock per path of `$1`, shared where `$2` says so, taken one after the other in the order given: the
/// planner keeps a subquery with an ORDER BY apart, so the locks are asked for row by row above it. `hashtextextended` maps the
/// path to the stable bigint the lock is keyed on.
const LOCK_PASS_SQL: &str = "SELECT CASE WHEN shared THEN pg_advisory_lock_shared(h) ELSE pg_advisory_lock(h) END \
     FROM (SELECT hashtextextended(k, 0) AS h, shared \
     FROM unnest($1::text[], $2::bool[]) WITH ORDINALITY AS t(k, shared, n) ORDER BY n) s";

pub struct PgCoordinator {
    backend: Arc<PgBackend>,
    /// Per-node snapshot-read locks: the fixed stripe array, as in-process.
    locks: LockStripes,
}

impl PgCoordinator {
    /// The set claim behind both trait methods: the UPDATE, then the presence check for the ids it did not move,
    /// then the insert arm for any with no cursor row. Without a `topic` that is at most six round trips and the
    /// cursor table alone. With one, the first transaction (BEGIN, the log lock, the row lock, the UPDATE,
    /// COMMIT) holds the log tables' ACCESS SHARE lock before the cursor rows, TRUNCATE's order, and the UPDATE
    /// also reads the log: it starts after the rows are locked, so a delete committed while the claim waited is
    /// seen. A refused subscription still advances, and is reported [`Claim::Refused`].
    fn claim_fires(&self, sub_ids: &[&str], ev_seq: u64, topic: Option<&str>) -> Vec<Claim> {
        use std::collections::HashSet;
        if sub_ids.is_empty() {
            return Vec::new();
        }
        let pool = self.backend.pool();
        let ids: Vec<String> = sub_ids.iter().map(|s| s.to_string()).collect();
        let seq = ev_seq as i64;
        let topic: Option<String> = topic.map(str::to_string);
        let (won, refused, err): (HashSet<String>, HashSet<String>, Option<io::Error>) = self.backend.block(async move {
            let stepped: io::Result<(Vec<String>, Vec<String>)> = async {
                if let Some(topic) = &topic {
                    let mut tx = pool.begin().await.map_err(to_io)?;
                    // The reset's TRUNCATE takes the log tables before the cursor table, so this claim takes
                    // them first too; reading the log after the row lock would form a cycle with it.
                    sqlx::query("LOCK TABLE event_log, event_prune_marks IN ACCESS SHARE MODE")
                        .execute(&mut *tx)
                        .await
                        .map_err(to_io)?;
                    // Rows are locked in `sub_id` order, so two nodes' batches over overlapping id sets take
                    // their row locks in the same order and cannot deadlock. Under READ COMMITTED a row a
                    // peer moved meanwhile is re-checked against `seq < $2` after its lock frees, and drops
                    // out. The log is read by the UPDATE below, a later statement, which sees what committed
                    // while the lock was awaited; a subquery of this one would not.
                    let locked: Vec<String> = sqlx::query_scalar(
                        "SELECT sub_id FROM subscription_cursors WHERE sub_id = ANY($1) AND seq < $2 ORDER BY sub_id FOR UPDATE",
                    )
                    .bind(&ids)
                    .bind(seq)
                    .fetch_all(&mut *tx)
                    .await
                    .map_err(to_io)?;
                    if locked.is_empty() {
                        tx.commit().await.map_err(to_io)?;
                        return Ok((Vec::new(), Vec::new()));
                    }
                    // No row waits here, since this transaction holds them all.
                    let moved: Vec<(String, bool)> = sqlx::query_as(concat!(
                        "WITH log AS MATERIALIZED (SELECT ",
                        super::events::deleted_after_sql!(),
                        " AS deleted) \
                         UPDATE subscription_cursors SET seq = $3 FROM log \
                         WHERE sub_id = ANY($4) AND seq < $3 RETURNING sub_id, log.deleted"
                    ))
                    .bind(crate::events::topic_key(topic).to_vec())
                    .bind(topic)
                    .bind(seq)
                    .bind(&locked)
                    .fetch_all(&mut *tx)
                    .await
                    .map_err(to_io)?;
                    tx.commit().await.map_err(to_io)?;
                    let (refused, won): (Vec<_>, Vec<_>) = moved.into_iter().partition(|(_, deleted)| *deleted);
                    let ids = |v: Vec<(String, bool)>| v.into_iter().map(|(id, _)| id).collect();
                    return Ok((ids(won), ids(refused)));
                }
                // Rows are locked in `sub_id` order, so two nodes' batches over overlapping id sets take
                // their row locks in the same order and cannot deadlock. A plain multi-row UPDATE locks
                // in scan order. Under READ COMMITTED a row a peer moved meanwhile is re-checked
                // against `seq < $2` after its lock frees, and drops out.
                let updated: Vec<String> = sqlx::query_scalar(
                    "WITH locked AS (SELECT sub_id FROM subscription_cursors \
                       WHERE sub_id = ANY($1) AND seq < $2 ORDER BY sub_id FOR UPDATE) \
                     UPDATE subscription_cursors c SET seq = $2 FROM locked \
                     WHERE c.sub_id = locked.sub_id AND c.seq < $2 RETURNING c.sub_id",
                )
                .bind(&ids)
                .bind(seq)
                .fetch_all(&pool)
                .await
                .map_err(to_io)?;
                Ok((updated, Vec::new()))
            }
            .await;
            let (updated, refused) = match stepped {
                Ok(v) => v,
                Err(e) => return Ok((HashSet::new(), HashSet::new(), Some(e))),
            };
            let mut won: HashSet<String> = updated.into_iter().collect();
            let mut refused: HashSet<String> = refused.into_iter().collect();
            let rest: Vec<String> = ids.into_iter().filter(|i| !won.contains(i) && !refused.contains(i)).collect();
            if rest.is_empty() {
                return Ok((won, refused, None));
            }
            let tail: io::Result<(Vec<String>, bool)> = async {
                let present: HashSet<String> =
                    sqlx::query_scalar("SELECT sub_id FROM subscription_cursors WHERE sub_id = ANY($1)")
                        .bind(&rest)
                        .fetch_all(&pool)
                        .await
                        .map_err(to_io)?
                        .into_iter()
                        .collect();
                // A present cursor the UPDATE didn't move loses, as in the single claim.
                let absent: Vec<String> = rest.into_iter().filter(|i| !present.contains(i)).collect();
                if absent.is_empty() {
                    return Ok((Vec::new(), false));
                }
                let mut tx = pool.begin().await.map_err(to_io)?;
                // Load-bearing, not dead: it locks `registrations` BEFORE the INSERT locks the cursor
                // table, TRUNCATE's order (see the single claim), so the two cannot deadlock.
                sqlx::query("SELECT id FROM registrations WHERE id = ANY($1) AND kind = 'subscription'")
                    .bind(&absent)
                    .execute(&mut *tx)
                    .await
                    .map_err(to_io)?;
                let inserted: Vec<String> = sqlx::query_scalar(
                    "INSERT INTO subscription_cursors (sub_id, seq) \
                     SELECT r.id, $2 FROM registrations r WHERE r.id = ANY($1) AND r.kind = 'subscription' ORDER BY r.id \
                     ON CONFLICT (sub_id) DO UPDATE SET seq = EXCLUDED.seq \
                     WHERE subscription_cursors.seq < EXCLUDED.seq RETURNING sub_id",
                )
                .bind(&absent)
                .bind(seq)
                .fetch_all(&mut *tx)
                .await
                .map_err(to_io)?;
                // The new cursor rows are locked until the commit, so this reads the log with them held. It is a
                // statement of its own because the INSERT can wait on a peer's row, and its snapshot is older.
                let deleted = match &topic {
                    Some(t) if !inserted.is_empty() => super::events::deleted_after_on(&mut *tx, t, ev_seq).await?,
                    _ => false,
                };
                tx.commit().await.map_err(to_io)?;
                Ok((inserted, deleted))
            }
            .await;
            match tail {
                Ok((inserted, deleted)) => {
                    if deleted {
                        refused.extend(inserted);
                    } else {
                        won.extend(inserted);
                    }
                    Ok((won, refused, None))
                }
                Err(e) => Ok((won, refused, Some(e))),
            }
        })
        .unwrap_or_else(|e| (HashSet::new(), HashSet::new(), Some(e)));
        if let Some(e) = err {
            // Fail CLOSED for the undecided ids: a missed delivery beats a duplicate across nodes.
            tracing::warn!(
                target: crate::telemetry::facade::TARGET_STORE_PG,
                "warning: subscription-fire claim failed for a batch of {} subscription(s), {} already won: {e}",
                sub_ids.len(),
                won.len()
            );
        }
        sub_ids
            .iter()
            .map(|id| {
                if won.contains(*id) {
                    Claim::Won
                } else if refused.contains(*id) {
                    Claim::Refused
                } else {
                    Claim::Lost
                }
            })
            .collect()
    }

    pub(crate) fn new(backend: Arc<PgBackend>) -> Result<Self, crate::coordinator::RandomSourceError> {
        Ok(Self { backend, locks: LockStripes::new()? })
    }

    /// One session advisory lock per key, taken in key order on one lock-pool connection by one statement, whose
    /// `statement_timeout` therefore bounds the waits of the whole pass.
    fn hold_advisory_locks(
        &self,
        exclusive: &[&str],
        shared: &[&str],
        body: &mut dyn FnMut() -> Result<(), InvokeError>,
    ) -> Result<(), InvokeError> {
        if self.hold_within(exclusive, shared, self.backend.op_timeout(), body)? {
            return Ok(());
        }
        Err(lock_timed_out())
    }

    /// `body` under the locks of [`hold_advisory_locks`](Self::hold_advisory_locks). `false`: they were not held
    /// within `wait`, and `body` did not run.
    fn hold_within(
        &self,
        exclusive: &[&str],
        shared: &[&str],
        wait: Duration,
        body: &mut dyn FnMut() -> Result<(), InvokeError>,
    ) -> Result<bool, InvokeError> {
        // Sorted + deduped: the deadlock-free acquisition order. Exclusive (`false`) sorts first, so
        // a key in both lists is taken once, exclusively, and never upgraded.
        let mut sorted: Vec<(String, bool)> = exclusive
            .iter()
            .map(|k| ((*k).to_string(), false))
            .chain(shared.iter().map(|k| ((*k).to_string(), true)))
            .collect();
        sorted.sort_unstable();
        sorted.dedup_by(|later, first| later.0 == first.0);

        // The DEDICATED lock pool (not the query pool): the holder parks on this
        // connection while the body's writes use the query pool, so they never
        // contend for the same connections (no pool-starvation deadlock).
        let pool = self.backend.lock_pool();
        // `locked` signals the locks are held (or an acquire error); `release` (a
        // oneshot the body drops) tells the holder to unlock + return the connection.
        // A 1-slot channel: the signal is sent + received exactly once (matches the
        // `run_blocking` idiom; review 4A-M1).
        let (locked_tx, locked_rx) = std::sync::mpsc::sync_channel::<io::Result<()>>(1);
        let (release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();
        #[cfg(test)]
        crate::wasm_exec::holder_task();
        self.backend.spawn(async move {
            let mut conn = match pool.acquire().await {
                Ok(c) => c,
                Err(e) => {
                    let _ = locked_tx.send(Err(to_io(e)));
                    return;
                }
            };
            let (keys, shared): (Vec<String>, Vec<bool>) = sorted.into_iter().unzip();
            if let Err(e) = sqlx::query(LOCK_PASS_SQL).bind(keys).bind(shared).execute(&mut *conn).await {
                // Session locks outlive the statement that took them: release those of a pass that failed part way.
                let _ = sqlx::query("SELECT pg_advisory_unlock_all()").execute(&mut *conn).await;
                let _ = locked_tx.send(Err(to_io(e)));
                return;
            }
            let _ = locked_tx.send(Ok(()));
            // Park until the body finishes. A dropped sender (body panicked) also
            // wakes us — either way we then release.
            let _ = release_rx.await;
            // Pooled sessions persist advisory locks — unlock explicitly before the
            // connection returns to the pool, else the lock leaks.
            let _ = sqlx::query("SELECT pg_advisory_unlock_all()").execute(&mut *conn).await;
        });

        // The wait is bounded here, not by `PgBackend::block`, which this acquire does not go through: with no
        // statement timeout a contended lock could hold a blocking-pool thread for good. Giving up drops
        // `release_tx`, so the holder unlocks and returns its connection once its acquire ends.
        match locked_rx.recv_timeout(wait) {
            Ok(Ok(())) => {}
            Ok(Err(e)) => return Err(InvokeError::Trap(format!("advisory lock acquire failed: {e}"))),
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => return Ok(false),
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                return Err(InvokeError::Trap("advisory lock holder task died".into()))
            }
        }
        // Run the write body under the held locks (its store I/O uses other pooled
        // connections), then signal release.
        let result = body();
        let _ = release_tx.send(());
        result.map(|()| true)
    }
}

fn lock_timed_out() -> InvokeError {
    InvokeError::Trap("advisory lock acquire timed out".into())
}

impl Coordinator for PgCoordinator {
    fn spans_nodes(&self) -> bool {
        true
    }

    fn lock_for(&self, key: &str) -> Arc<Mutex<()>> {
        self.locks.lock_for(key)
    }

    fn snapshot_locks_exclude_writers(&self) -> bool {
        // `with_locks` takes advisory locks, never these mutexes.
        false
    }

    fn stripe_of(&self, key: &str) -> usize {
        self.locks.stripe_index(key)
    }

    fn with_locks(&self, keys: &[&str], body: &mut dyn FnMut() -> Result<(), InvokeError>) -> Result<(), InvokeError> {
        self.hold_advisory_locks(keys, &[], body)
    }

    /// Reads under the lock, and waits for it no longer than `until` or the operation bound.
    fn read_settled(
        &self,
        key: &str,
        until: Option<Instant>,
        body: &mut dyn FnMut() -> Result<(), InvokeError>,
    ) -> Result<bool, InvokeError> {
        let bound = self.backend.op_timeout();
        let wait = until.map_or(bound, |at| bound.min(at.saturating_duration_since(Instant::now())));
        if self.hold_within(&[key], &[], wait, body)? {
            return Ok(true);
        }
        match until {
            Some(at) if Instant::now() >= at => Ok(false),
            _ => Err(lock_timed_out()),
        }
    }

    fn with_locks_shared(
        &self,
        exclusive: &[&str],
        shared: &[&str],
        body: &mut dyn FnMut() -> Result<(), InvokeError>,
    ) -> Result<(), InvokeError> {
        self.hold_advisory_locks(exclusive, shared, body)
    }

    fn claim_schedule(&self, rec: &RegistrationRecord, _prev_fired: u64) -> io::Result<Option<u64>> {
        let pool = self.backend.pool();
        let id = rec.id.clone();
        let now = rec.last_fired_unix as i64; // the caller advanced this to "now"
        let interval = rec.interval_seconds.unwrap_or(0) as i64;
        self.backend.block(async move {
            // Due-based CAS against the DB ROW (review 1B-H1): the winner is whichever
            // node whose UPDATE still finds the row due (`db.last_fired + interval <=
            // now`), NOT a per-node `prev` that goes stale — so if the node that usually
            // fires dies, ANY other node takes over at the next tick (HA failover), and
            // divergent node-local copies can never stall it. Updates only the
            // denormalized column (review P-M6: no full-jsonb rewrite per fire — a
            // frequently-firing schedule changed one bigint); `registrations()` reads
            // `last_fired_unix` from the column so a reload sees the authoritative value.
            // The row is locked and its previous `last_fired_unix` read in a CTE, so the winner
            // learns the value it replaced: the firing's `dueAt` comes from that, not from this
            // node's possibly stale copy. A loser matches nothing.
            let won: Option<i64> = sqlx::query_scalar(
                "WITH cur AS (SELECT id, last_fired_unix AS prev FROM registrations \
                   WHERE id = $1 FOR UPDATE) \
                 UPDATE registrations r SET last_fired_unix = $2 FROM cur \
                 WHERE r.id = cur.id AND cur.prev + $3 <= $2 \
                 RETURNING cur.prev",
            )
            .bind(&id)
            .bind(now)
            .bind(interval)
            .fetch_optional(&pool)
            .await
            .map_err(to_io)?;
            Ok(won.map(|p| p.max(0) as u64))
        })
    }

    fn claim_subscription_fire(&self, sub_id: &str, ev_seq: u64) -> bool {
        let pool = self.backend.pool();
        let sub = sub_id.to_string();
        let seq = ev_seq as i64;
        let r: io::Result<bool> = self.backend.block(async move {
            // Advance the subscription's cursor: the node whose statement moves it past `seq` wins, so one
            // node decides each (subscription, event) and an event at or below the cursor is never decided
            // again.
            //
            // Lock order against the reset's TRUNCATE, which locks `registrations`, the log tables and then
            // `subscription_cursors`. This claim's hot path (the UPDATE and the presence check) touches
            // `subscription_cursors` alone, so it holds nothing TRUNCATE needs first. The insert arm, which
            // runs only when a live subscription has no cursor row, reads `registrations` FIRST in its own
            // transaction and writes the cursor after, the same order as TRUNCATE. The topic claim
            // (`claim_fires`) reads the log, so it takes the log tables before its cursor rows. None forms a
            // cycle.
            let won: Option<String> = sqlx::query_scalar(
                "UPDATE subscription_cursors SET seq = $2 WHERE sub_id = $1 AND seq < $2 RETURNING sub_id",
            )
            .bind(&sub)
            .bind(seq)
            .fetch_optional(&pool)
            .await
            .map_err(to_io)?;
            if won.is_some() {
                return Ok(true);
            }
            let present: bool =
                sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM subscription_cursors WHERE sub_id = $1)")
                    .bind(&sub)
                    .fetch_one(&pool)
                    .await
                    .map_err(to_io)?;
            if present {
                // The cursor exists but the UPDATE didn't move it: either it is at or past `seq`,
                // or a peer's insert arm created it between the UPDATE and this check. Either
                // way this node doesn't take `seq`; the peer decides it when it reaches it.
                return Ok(false);
            }
            let mut tx = pool.begin().await.map_err(to_io)?;
            let live: Option<String> =
                sqlx::query_scalar("SELECT id FROM registrations WHERE id = $1 AND kind = 'subscription'")
                    .bind(&sub)
                    .fetch_optional(&mut *tx)
                    .await
                    .map_err(to_io)?;
            if live.is_none() {
                return Ok(false);
            }
            let won: Option<String> = sqlx::query_scalar(
                "INSERT INTO subscription_cursors (sub_id, seq) \
                 SELECT r.id, $2 FROM registrations r WHERE r.id = $1 AND r.kind = 'subscription' \
                 ON CONFLICT (sub_id) DO UPDATE SET seq = EXCLUDED.seq \
                 WHERE subscription_cursors.seq < EXCLUDED.seq RETURNING sub_id",
            )
            .bind(&sub)
            .bind(seq)
            .fetch_optional(&mut *tx)
            .await
            .map_err(to_io)?;
            tx.commit().await.map_err(to_io)?;
            Ok(won.is_some())
        });
        r.unwrap_or_else(|e| {
            // Fail CLOSED: on a DB blip, don't fire (a missed delivery is safer than a
            // duplicated side-effecting action across nodes).
            tracing::warn!(
                target: crate::telemetry::facade::TARGET_STORE_PG,
                "warning: subscription-fire claim failed for '{sub_id}': {e}"
            );
            false
        })
    }

    /// The single claim above over a set of subscriptions, statement for statement with `= ANY`: the
    /// UPDATE, then the presence check for the ids it did not move, then the insert arm for any with no
    /// cursor row. Same lock order, same per-id outcome, at most six round trips (restact#691).
    ///
    /// The UPDATE commits on its own, so its winners are decided even if a later step fails: an error
    /// fails closed only for the ids still undecided, which, as in the single claim, wrote no row.
    fn claim_subscription_fires(&self, sub_ids: &[&str], ev_seq: u64) -> Vec<bool> {
        self.claim_fires(sub_ids, ev_seq, None).into_iter().map(|c| c == Claim::Won).collect()
    }

    fn claim_subscription_fires_on(&self, sub_ids: &[&str], ev_seq: u64, topic: &str) -> Vec<Claim> {
        self.claim_fires(sub_ids, ev_seq, Some(topic))
    }

    fn notify_registry_change(&self, route: &str) {
        let pool = self.backend.pool();
        let route = route.to_string();
        let payload = route.clone();
        let r: io::Result<()> = self.backend.block(async move {
            sqlx::query("SELECT pg_notify('restact_deployments', $1)")
                .bind(&payload)
                .execute(&pool)
                .await
                .map_err(to_io)?;
            Ok(())
        });
        if let Err(e) = r {
            // Best-effort: the deployment record is already committed, so peers still
            // converge on their next reconcile (a reconnect or the periodic one) even if this NOTIFY is lost.
            // ADR-0100 D10: `route` is the deployer's
            // own route (same forgery risk as `lifecycle.rs`'s F-1 sites).
            let route = crate::egress::escape_field(&route);
            tracing::warn!(
                target: crate::telemetry::facade::TARGET_STORE_PG,
                "warning: deployment NOTIFY for '{route}' failed: {e}"
            );
        }
    }

    fn notify_registration_change(&self) {
        let pool = self.backend.pool();
        let r: io::Result<()> = self.backend.block(async move {
            sqlx::query("SELECT pg_notify('restact_registrations', '')").execute(&pool).await.map_err(to_io)?;
            Ok(())
        });
        if let Err(e) = r {
            // Best-effort: the registration row is already committed; peers converge on
            // their next reconcile (a reconnect or the periodic one) even if this NOTIFY is lost. Targeted
            // `restact.registrations` (not `restact.store.pg`), by target-coherence
            // ruling (2026-09-23): this message shares the `LOG_PG_REGISTRATIONS`
            // text prefix with `registrations.rs`'s own postgres reload-failure site
            // (cluster 1), so it belongs with that sibling.
            tracing::warn!(
                target: crate::telemetry::facade::TARGET_REGISTRATIONS,
                "{} notify_failed err={e}",
                crate::telemetry::facade::LOG_PG_REGISTRATIONS
            );
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

    use std::sync::{mpsc, Arc};
    use std::time::{Duration, Instant};

    use crate::coordinator::Coordinator;
    use crate::pg::test_support::{
        connect, connect_in, connect_with_env, node_of, reserve, scope, StatementTap, POOLS_WEIGHT,
    };
    use crate::pg::{PgBackend, PgBackends};
    use crate::wasm_exec::InvokeError;

    /// Long enough for an acquisition that can proceed, and short for one that is meant to wait.
    const ENTERS: Duration = Duration::from_secs(10);
    const WAITS: Duration = Duration::from_millis(500);

    /// Two nodes on one database, or `None` without one.
    fn nodes(what: &str) -> Option<[PgBackends; 2]> {
        let Some(url) = std::env::var("RESTACT_DATABASE_URL").ok().filter(|s| !s.is_empty()) else {
            assert!(
                std::env::var("RESTACT_TEST_REQUIRE_PG").is_err(),
                "RESTACT_TEST_REQUIRE_PG is set but RESTACT_DATABASE_URL is not"
            );
            eprintln!("SKIP {what}: RESTACT_DATABASE_URL unset");
            return None;
        };
        let mut budget = reserve(2 * POOLS_WEIGHT);
        let first = budget.split(POOLS_WEIGHT);
        Some([connect_in(first, &url).expect("node a"), connect_in(budget, &url).expect("node b")])
    }

    fn key(name: &str) -> String {
        crate::tests::grants_tests::uniq(name)
    }

    /// A thread that holds the locks until [`Holder::release`].
    struct Holder {
        inside: mpsc::Receiver<()>,
        release: mpsc::Sender<()>,
        thread: std::thread::JoinHandle<Result<(), InvokeError>>,
    }

    impl Holder {
        fn take(node: &PgBackends, exclusive: &[&str], shared: &[&str]) -> Self {
            let c: Arc<dyn Coordinator> = node.coordinator.clone();
            let owned = |k: &[&str]| k.iter().map(|k| (*k).to_string()).collect::<Vec<_>>();
            let (exclusive, shared) = (owned(exclusive), owned(shared));
            let (entered, inside) = mpsc::channel();
            let (release, released) = mpsc::channel::<()>();
            let thread = std::thread::spawn(move || {
                let exclusive: Vec<&str> = exclusive.iter().map(String::as_str).collect();
                let shared: Vec<&str> = shared.iter().map(String::as_str).collect();
                c.with_locks_shared(&exclusive, &shared, &mut || {
                    let _ = entered.send(());
                    let _ = released.recv_timeout(ENTERS);
                    Ok(())
                })
            });
            Holder { inside, release, thread }
        }

        fn entered(&self) -> bool {
            self.inside.recv_timeout(ENTERS).is_ok()
        }

        fn is_waiting(&self) -> bool {
            self.inside.recv_timeout(WAITS).is_err()
        }

        fn release(self) {
            let _ = self.release.send(());
            self.thread.join().expect("holder thread").expect("with_locks_shared");
        }
    }

    /// The modes of the advisory locks on `key`, granted or awaited.
    fn locks(pg: &Arc<PgBackend>, key: &str, granted: bool) -> Vec<String> {
        let (pool, key) = (pg.pool(), key.to_string());
        pg.block(async move {
            sqlx::query_scalar(
                "SELECT mode FROM pg_locks WHERE locktype = 'advisory' AND objsubid = 1 AND granted = $2 \
                 AND database = (SELECT oid FROM pg_database WHERE datname = current_database()) \
                 AND ((classid::bigint << 32) | objid::bigint) = hashtextextended($1, 0)",
            )
            .bind(key)
            .bind(granted)
            .fetch_all(&pool)
            .await
            .map_err(std::io::Error::other)
        })
        .expect("read pg_locks")
    }

    fn eventually(f: impl Fn() -> bool) -> bool {
        let start = Instant::now();
        while !f() {
            if start.elapsed() > ENTERS {
                return false;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        true
    }

    #[test]
    fn a_snapshot_lock_does_not_keep_a_writer_out() {
        let Some([a, _b]) = nodes("a_snapshot_lock_does_not_keep_a_writer_out") else { return };
        assert!(!a.coordinator.snapshot_locks_exclude_writers());
        let k = key("snapshot-writer");
        assert!(crate::coordinator::tests::a_writer_enters_past_a_snapshot_lock(&*a.coordinator, &k));
    }

    #[test]
    fn two_shared_holders_overlap() {
        let Some([a, b]) = nodes("two_shared_holders_overlap") else { return };
        let k = key("shared-overlap");
        let first = Holder::take(&a, &[], &[&k]);
        assert!(first.entered());
        let second = Holder::take(&b, &[], &[&k]);
        assert!(second.entered(), "a second shared holder waited");
        second.release();
        first.release();
    }

    #[test]
    fn a_shared_lock_and_an_exclusive_one_exclude_each_other() {
        let Some([a, b]) = nodes("a_shared_lock_and_an_exclusive_one_exclude_each_other") else { return };
        for shared_first in [true, false] {
            let k = key("shared-exclusive");
            let (mine, theirs): (&[&str], &[&str]) = (&[k.as_str()], &[]);
            let (x, s) = if shared_first { (theirs, mine) } else { (mine, theirs) };
            let first = Holder::take(&a, x, s);
            assert!(first.entered());
            let second = Holder::take(&b, s, x);
            assert!(second.is_waiting(), "shared first {shared_first}: the two overlapped");
            first.release();
            assert!(second.entered());
            second.release();
        }
    }

    #[test]
    fn a_shared_request_behind_a_waiting_exclusive_one_waits() {
        let Some([a, b]) = nodes("a_shared_request_behind_a_waiting_exclusive_one_waits") else { return };
        let k = key("shared-queue");
        let reader = Holder::take(&a, &[], &[&k]);
        assert!(reader.entered());
        let writer = Holder::take(&b, &[&k], &[]);
        let pg = node_of(&a);
        assert!(eventually(|| locks(&pg, &k, false) == ["ExclusiveLock"]), "the exclusive request never queued");
        let late = Holder::take(&a, &[], &[&k]);
        assert!(late.is_waiting(), "a later shared request passed the waiting exclusive one");
        reader.release();
        assert!(writer.entered());
        assert!(late.is_waiting());
        writer.release();
        assert!(late.entered());
        late.release();
    }

    #[test]
    fn a_key_in_both_lists_is_taken_once_and_exclusively() {
        let Some([a, b]) = nodes("a_key_in_both_lists_is_taken_once_and_exclusively") else { return };
        let k = key("shared-both");
        let holder = Holder::take(&a, &[&k], &[&k]);
        assert!(holder.entered());
        assert_eq!(locks(&node_of(&a), &k, true), ["ExclusiveLock"]);
        let other = Holder::take(&b, &[], &[&k]);
        assert!(other.is_waiting());
        holder.release();
        assert!(other.entered());
        other.release();
    }

    /// Two paths of one operation whose hashes collide are one advisory key asked for twice by one
    /// session. The test does not search for such paths; it asks for one key twice.
    #[test]
    fn one_session_takes_a_key_it_holds_again_at_once() {
        const EXCLUSIVE: &str = "SELECT pg_advisory_lock(hashtextextended($1, 0))";
        const SHARED: &str = "SELECT pg_advisory_lock_shared(hashtextextended($1, 0))";
        let Some([a, _b]) = nodes("one_session_takes_a_key_it_holds_again_at_once") else { return };
        let pg = node_of(&a);
        let pool = pg.pool();
        for (first, second) in [(EXCLUSIVE, SHARED), (SHARED, SHARED), (SHARED, EXCLUSIVE), (EXCLUSIVE, EXCLUSIVE)] {
            let (k, pool) = (key("held-twice"), pool.clone());
            let again = pg.block(async move {
                let mut conn = pool.acquire().await.map_err(std::io::Error::other)?;
                sqlx::query(first).bind(&k).execute(&mut *conn).await.map_err(std::io::Error::other)?;
                let again = tokio::time::timeout(WAITS, sqlx::query(second).bind(&k).execute(&mut *conn)).await;
                let again = again.map(|r| r.map(|_| ()).map_err(std::io::Error::other));
                if again.is_ok() {
                    sqlx::query("SELECT pg_advisory_unlock_all()")
                        .execute(&mut *conn)
                        .await
                        .map_err(std::io::Error::other)?;
                } else {
                    // A session with a lock request in flight cannot be reused.
                    drop(conn.detach());
                }
                Ok(again)
            });
            let again = again.expect("the session's queries");
            assert!(matches!(again, Ok(Ok(()))), "{first} then {second} on one session waited or failed: {again:?}");
        }
    }

    #[test]
    fn one_pass_takes_its_locks_in_one_statement() {
        let Some(url) = std::env::var("RESTACT_DATABASE_URL").ok().filter(|s| !s.is_empty()) else {
            assert!(nodes("one_pass_takes_its_locks_in_one_statement").is_none());
            return;
        };
        let tap = StatementTap::new(&url);
        let a = connect_in(reserve(POOLS_WEIGHT), &tap.url).expect("connect through the tap");
        let [k1, k2, k3, k4, k5] = [1, 2, 3, 4, 5].map(|n| key(&format!("pass-count-{n}")));
        let pg = node_of(&a);
        let mut held = Vec::new();
        tap.take("");
        a.coordinator
            .with_locks_shared(&[&k4, &k2], &[&k5, &k1, &k3], &mut || {
                held = [&k1, &k2, &k3, &k4, &k5].map(|k| locks(&pg, k, true)).concat();
                Ok(())
            })
            .expect("with_locks_shared");
        assert_eq!(held, ["ShareLock", "ExclusiveLock", "ShareLock", "ExclusiveLock", "ShareLock"]);
        let sent = tap.take("pg_advisory_lock");
        assert_eq!(sent.len(), 1, "the five locks took {sent:#?}");
    }

    /// Three keys, the exclusive one between two shared ones.
    fn a_mixed_pass(what: &str) -> [String; 3] {
        let keys = [1, 2, 3].map(|n| key(&format!("{what}-{n}")));
        assert!(keys.is_sorted());
        keys
    }

    #[test]
    fn a_pass_that_waits_holds_the_keys_before_and_has_not_asked_for_those_after() {
        let Some([a, b]) = nodes("a_pass_that_waits_holds_the_keys_before_and_has_not_asked_for_those_after") else {
            return;
        };
        let [k1, k2, k3] = a_mixed_pass("pass-order");
        let pg = node_of(&a);
        let first = Holder::take(&a, &[], &[&k2]);
        assert!(first.entered());
        let pass = Holder::take(&b, &[&k2], &[&k3, &k1]);
        assert!(eventually(|| locks(&pg, &k2, false) == ["ExclusiveLock"]), "the pass never came to the held key");
        assert_eq!(locks(&pg, &k1, true), ["ShareLock"]);
        assert!(locks(&pg, &k3, true).is_empty() && locks(&pg, &k3, false).is_empty(), "a later key was asked for");
        assert!(pass.is_waiting());
        first.release();
        assert!(pass.entered());
        assert_eq!(locks(&pg, &k3, true), ["ShareLock"]);
        pass.release();
        assert!(eventually(|| [&k1, &k2, &k3].iter().all(|k| locks(&pg, k, true).is_empty())));
    }

    /// A pass that gives up with one key of three held. The server ends the wait first, or the caller does.
    #[test]
    fn a_pass_that_times_out_keeps_no_lock() {
        let Some(url) = std::env::var("RESTACT_DATABASE_URL").ok().filter(|s| !s.is_empty()) else {
            assert!(nodes("a_pass_that_times_out_keeps_no_lock").is_none());
            return;
        };
        let _scope = scope(reserve(3 * POOLS_WEIGHT));
        let a = connect(&url).expect("node a");
        let pg = node_of(&a);
        for (statement_ms, op_ms, says) in
            [("6000", "60000", "advisory lock acquire failed"), ("0", "3000", "advisory lock acquire timed out")]
        {
            let limits = [("RESTACT_PG_STATEMENT_TIMEOUT_MS", statement_ms), ("RESTACT_PG_OP_TIMEOUT_MS", op_ms)];
            let b = connect_with_env(&url, &limits).expect("node b");
            let [k1, k2, k3] = a_mixed_pass("pass-timeout");
            let first = Holder::take(&a, &[&k2], &[]);
            assert!(first.entered());
            let c = b.coordinator.clone();
            let (x, s) = (k2.clone(), [k1.clone(), k3.clone()]);
            let pass = std::thread::spawn(move || {
                let mut ran = false;
                let r = c.with_locks_shared(&[&x], &[&s[0], &s[1]], &mut || {
                    ran = true;
                    Ok(())
                });
                (r, ran)
            });
            assert!(eventually(|| locks(&pg, &k1, true) == ["ShareLock"]), "{says}: the pass never took its first key");
            let (r, ran) = pass.join().expect("the pass");
            assert!(matches!(&r, Err(InvokeError::Trap(m)) if m.starts_with(says)), "{says}: {r:?}");
            assert!(!ran, "{says}: the body ran without its locks");
            first.release();
            let free =
                || [&k1, &k2, &k3].iter().all(|k| locks(&pg, k, true).is_empty() && locks(&pg, k, false).is_empty());
            assert!(eventually(free), "{says}: a lock outlived the pass");
            let again = Holder::take(&b, &[&k1, &k2, &k3], &[]);
            assert!(again.entered(), "{says}: the node cannot take the keys again");
            again.release();
        }
    }

    #[test]
    fn a_failed_body_leaves_no_advisory_lock() {
        let Some([a, _b]) = nodes("a_failed_body_leaves_no_advisory_lock") else { return };
        let (x, s) = (key("failed-exclusive"), key("failed-shared"));
        let pg = node_of(&a);
        let mut held = (Vec::new(), Vec::new());
        let r = a.coordinator.with_locks_shared(&[&x], &[&s], &mut || {
            held = (locks(&pg, &x, true), locks(&pg, &s, true));
            Err(InvokeError::NotFound)
        });
        assert!(matches!(r, Err(InvokeError::NotFound)), "{r:?}");
        assert_eq!(held, (vec!["ExclusiveLock".to_string()], vec!["ShareLock".to_string()]));
        assert!(eventually(|| locks(&pg, &x, true).is_empty() && locks(&pg, &s, true).is_empty()));
    }
}
