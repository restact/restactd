//! `PgCoordinator`: the `Coordinator` trait over PostgreSQL (ADR-0050) — cross-node
//! object-write locking + single-fire schedule claims.
//!
//! * `lock_for` / `lock_set_for` — the snapshot-read locks. A snapshot SELECT is atomic,
//!   so a per-node mutex is sufficient here (the cross-node guarantee is in `with_locks`);
//!   they come from a fixed stripe array of its own (`LockStripes`), as in-process
//!   (bounded memory, the trait's default `lock_set_for`).
//! * `with_locks` — holds a `pg_advisory_lock` per key on ONE connection across the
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

use crate::coordinator::{Claim, Coordinator, LockStripes};
use crate::store::RegistrationRecord;
use crate::wasm_exec::InvokeError;

use super::{to_io, PgBackend};

pub struct PgCoordinator {
    backend: Arc<PgBackend>,
    /// Per-node snapshot-read locks: the fixed stripe array, as in-process.
    locks: LockStripes,
}

impl PgCoordinator {
    /// The set claim behind both trait methods: the UPDATE, then the presence check for the ids it did not move,
    /// then the insert arm for any with no cursor row. Without a `topic` that is at most six round trips and the
    /// cursor table alone. With one, the first transaction (BEGIN, the log lock, the row lock, the log read, the
    /// UPDATE, COMMIT) holds the log tables' ACCESS SHARE lock before the cursor rows, TRUNCATE's order, and the
    /// deletion check runs after the rows are locked and before they move, so a delete committed while the claim
    /// waited is seen. A refused subscription still advances, and is reported [`Claim::Refused`].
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
                    // out. The log is read by a later statement, which sees what committed while the lock
                    // was awaited; a subquery of the UPDATE would not.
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
                    let deleted = super::events::deleted_after_on(&mut *tx, topic, ev_seq).await?;
                    sqlx::query("UPDATE subscription_cursors SET seq = $2 WHERE sub_id = ANY($1) AND seq < $2")
                        .bind(&locked)
                        .bind(seq)
                        .execute(&mut *tx)
                        .await
                        .map_err(to_io)?;
                    tx.commit().await.map_err(to_io)?;
                    return Ok(if deleted { (Vec::new(), locked) } else { (locked, Vec::new()) });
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
                // The new cursor rows are locked until the commit, so this reads the log with them held.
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
}

impl Coordinator for PgCoordinator {
    fn spans_nodes(&self) -> bool {
        true
    }

    fn lock_for(&self, key: &str) -> Arc<Mutex<()>> {
        self.locks.lock_for(key)
    }

    fn stripe_of(&self, key: &str) -> usize {
        self.locks.stripe_index(key)
    }

    fn with_locks(
        &self,
        keys: &[&str],
        body: &mut dyn FnMut() -> Result<(), InvokeError>,
    ) -> Result<(), InvokeError> {
        // Sorted + deduped: the deadlock-free acquisition order.
        let mut sorted: Vec<String> = keys.iter().map(|k| (*k).to_string()).collect();
        sorted.sort_unstable();
        sorted.dedup();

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
        self.backend.spawn(async move {
            let mut conn = match pool.acquire().await {
                Ok(c) => c,
                Err(e) => {
                    let _ = locked_tx.send(Err(to_io(e)));
                    return;
                }
            };
            // Take a session advisory lock per key, in sorted order. `hashtextextended`
            // maps the path text to the stable bigint the lock is keyed on.
            for k in &sorted {
                if let Err(e) = sqlx::query("SELECT pg_advisory_lock(hashtextextended($1, 0))")
                    .bind(k)
                    .execute(&mut *conn)
                    .await
                {
                    // Release whatever we took before bailing.
                    let _ = sqlx::query("SELECT pg_advisory_unlock_all()").execute(&mut *conn).await;
                    let _ = locked_tx.send(Err(to_io(e)));
                    return;
                }
            }
            let _ = locked_tx.send(Ok(()));
            // Park until the body finishes. A dropped sender (body panicked) also
            // wakes us — either way we then release.
            let _ = release_rx.await;
            // Pooled sessions persist advisory locks — unlock explicitly before the
            // connection returns to the pool, else the lock leaks.
            let _ = sqlx::query("SELECT pg_advisory_unlock_all()").execute(&mut *conn).await;
        });

        // Block the calling (blocking-pool) thread until the locks are held, BOUNDED by
        // op_timeout (review SEC-H2/P-H5): unlike every other PG call this acquire does
        // not flow through `PgBackend::block`, so without this a contended advisory lock
        // with `RESTACT_PG_STATEMENT_TIMEOUT_MS=0` (no server-side bound) could pin a
        // blocking-pool thread forever. On timeout we return + drop `release_tx`, so the
        // holder task unlocks and returns its connection if/when its acquire completes.
        match locked_rx.recv_timeout(self.backend.op_timeout()) {
            Ok(Ok(())) => {}
            Ok(Err(e)) => {
                return Err(InvokeError::Trap(format!("advisory lock acquire failed: {e}")))
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                return Err(InvokeError::Trap("advisory lock acquire timed out".into()))
            }
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                return Err(InvokeError::Trap("advisory lock holder task died".into()))
            }
        }
        // Run the write body under the held locks (its store I/O uses other pooled
        // connections), then signal release.
        let result = body();
        let _ = release_tx.send(());
        result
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
            let present: bool = sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM subscription_cursors WHERE sub_id = $1)")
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
            let live: Option<String> = sqlx::query_scalar("SELECT id FROM registrations WHERE id = $1 AND kind = 'subscription'")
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
            sqlx::query("SELECT pg_notify('restact_registrations', '')")
                .execute(&pool)
                .await
                .map_err(to_io)?;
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
