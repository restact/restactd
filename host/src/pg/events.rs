//! `PgEventTransport` + the per-node LISTEN loop (ADR-0050): cross-node SSE / event
//! fan-out over PostgreSQL.
//!
//! `publish` runs `restact_event_append`: under one ledger lock it trims the oldest rows until the
//! event fits the byte and row bounds, INSERTs it (the `bigserial` is the cluster-wide seq, allocated
//! in commit order) and `pg_notify`s a tiny seq pointer (dodging the ~8 KB NOTIFY payload cap). Every node
//! runs [`spawn_listener`](PgEventTransport::spawn_listener): on each notification it
//! drains the new rows and re-injects them onto the LOCAL [`EventBus`] via
//! `publish_local`, so SSE subscribers + the subscription-delivery loop on every node
//! observe every event. `replay` serves cross-node history from `event_log` (so a
//! freshly-started node still serves a `Last-Event-ID` backlog). A node's listener starts at the log head it
//! read when it connected, so its local bus carries only events committed after that.

use std::io;
use std::sync::Arc;
use std::time::Duration;

use sqlx::postgres::PgListener;

use crate::events::{Event, EventBus, EventTransport};

use super::{to_io, EventLogBounds, PgBackend};

/// The channel of an ephemeral event, whose notification is the event itself. Migration 0026 names it too.
const EPHEMERAL_CHANNEL: &str = "restact_events_ephemeral";

/// What follows the number in that notification: `<topic bytes> <name bytes> <topic><name><data>`. The lengths
/// keep the three apart and nothing is escaped, so the largest event stays under a notification's 8000 bytes.
fn ephemeral_body(topic: &str, name: &str, data: &str) -> String {
    format!("{} {} {topic}{name}{data}", topic.len(), name.len())
}

/// The event of a `<seq> <body>` notification.
fn ephemeral_event(payload: &str) -> Option<Event> {
    let mut parts = payload.splitn(4, ' ');
    let seq = parts.next()?.parse().ok()?;
    let topic_len: usize = parts.next()?.parse().ok()?;
    let name_len: usize = parts.next()?.parse().ok()?;
    let rest = parts.next()?;
    let name_end = topic_len.checked_add(name_len)?;
    Some(Event {
        seq,
        topic: rest.get(..topic_len)?.to_string(),
        name: rest.get(topic_len..name_end)?.to_string(),
        data: rest.get(name_end..)?.to_string(),
        ..Default::default()
    })
}

/// A catch-up row: the ledger's `trimmed_to` beside one `event_log` row's `(seq, topic, name, data,
/// pre_delete_read)` (all `None` when the log is empty).
type CatchUpRow = (i64, Option<i64>, Option<String>, Option<String>, Option<String>, Option<String>);

pub struct PgEventTransport {
    backend: Arc<PgBackend>,
    /// How often the node re-reads the whole deployment registry from the store, whatever
    /// the LISTEN connection did (see [`spawn_deployment_listener`](Self::spawn_deployment_listener)).
    resync_interval: Duration,
    /// The byte and row bounds each publish from this node applies.
    bounds: EventLogBounds,
    /// The newest `event_log` seq when the node connected (0 for an empty log): the listener starts after it.
    start_head: i64,
    /// Every failed publish's error, so a test that sees a 0 can name why (the `warn!` is not captured there).
    #[cfg(test)]
    publish_errors: std::sync::Mutex<Vec<String>>,
}

impl PgEventTransport {
    pub(crate) fn new(
        backend: Arc<PgBackend>,
        resync_interval: Duration,
        bounds: EventLogBounds,
        start_head: i64,
    ) -> Self {
        Self {
            backend,
            resync_interval,
            bounds,
            start_head,
            #[cfg(test)]
            publish_errors: std::sync::Mutex::new(Vec::new()),
        }
    }

    /// The errors of this node's failed publishes so far.
    #[cfg(test)]
    pub(crate) fn publish_errors(&self) -> Vec<String> {
        self.publish_errors.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// The shared backend, for the test connection budget.
    #[cfg(test)]
    pub(super) fn backend(&self) -> &Arc<PgBackend> {
        &self.backend
    }

    /// Spawn the LISTEN loop on the dedicated runtime: tail `restact_events`, draining
    /// new `event_log` rows onto `event_bus` (`publish_local`). Reconnects on error and
    /// catches up via the `seq > last_seen` drain (covers the reconnect gap, also when the
    /// driver reconnects by itself), so a missed notification never drops a stored event from a
    /// still-connected node. The same session hears the ephemeral events, which nothing catches
    /// up (ADR-0233 D8).
    pub(crate) fn spawn_listener(&self, event_bus: Arc<EventBus>) {
        let pool = self.backend.pool();
        let listen_pool = self.backend.listener_pool(); // dedicated LISTEN conn (review P-M2)
        let start_head = self.start_head;
        event_bus.note_head(start_head.max(0) as u64);
        // Weak: the bus owns this transport, so a strong one here would keep the bus and the backend alive for good.
        let event_bus = Arc::downgrade(&event_bus);
        self.backend.spawn(async move {
            let mut last_seen: i64 = start_head;
            loop {
                let mut listener = match PgListener::connect_with(&listen_pool).await {
                    Ok(l) => l,
                    Err(e) => {
                        tracing::warn!(
                            target: crate::telemetry::facade::TARGET_STORE_PG,
                            "event listener connect failed: {e}; retrying"
                        );
                        tokio::time::sleep(Duration::from_secs(1)).await;
                        continue;
                    }
                };
                if let Err(e) = listener.listen_all(["restact_events", EPHEMERAL_CHANNEL]).await {
                    tracing::warn!(
                        target: crate::telemetry::facade::TARGET_STORE_PG,
                        "event LISTEN failed: {e}; retrying"
                    );
                    tokio::time::sleep(Duration::from_secs(1)).await;
                    continue;
                }
                // Catch up everything published while (re)connecting, then tail.
                let Some(bus) = event_bus.upgrade() else { return };
                deliver_since(&pool, &bus, &mut last_seen).await;
                drop(bus);
                loop {
                    let received = listener.try_recv().await;
                    let Some(bus) = event_bus.upgrade() else { return };
                    match received {
                        // The driver lost the connection, reconnected and re-LISTENed on its own: what was
                        // notified in the gap is gone.
                        Ok(None) => {
                            tracing::warn!(
                                target: crate::telemetry::facade::TARGET_STORE_PG,
                                "event LISTEN connection re-established; catching up"
                            );
                            deliver_since(&pool, &bus, &mut last_seen).await;
                        }
                        // Drain all new rows (not just this seq) — idempotent + covers
                        // any notification coalescing/loss.
                        Ok(Some(n)) if n.channel() != EPHEMERAL_CHANNEL => {
                            deliver_since(&pool, &bus, &mut last_seen).await
                        }
                        Ok(Some(n)) => match ephemeral_event(n.payload()) {
                            Some(ev) => bus.publish_local_ephemeral(ev),
                            None => tracing::warn!(
                                target: crate::telemetry::facade::TARGET_STORE_PG,
                                "an ephemeral event notification could not be read; it is dropped"
                            ),
                        },
                        Err(e) => {
                            tracing::warn!(
                                target: crate::telemetry::facade::TARGET_STORE_PG,
                                "event LISTEN dropped: {e}; reconnecting"
                            );
                            break;
                        }
                    }
                }
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
        });
    }

    /// Run `reload` on a blocking thread every `resync_interval`, whatever the LISTEN
    /// connection did: the periodic half of the convergence bound for the deployment
    /// registry and for the registrations alike.
    fn spawn_resync_tick(&self, reload: impl Fn() + Send + Sync + 'static) {
        let interval = self.resync_interval;
        let reload = Arc::new(reload);
        self.backend.spawn(async move {
            let mut tick = tokio::time::interval_at(tokio::time::Instant::now() + interval, interval);
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                tick.tick().await;
                let reload = reload.clone();
                let _ = tokio::task::spawn_blocking(move || reload()).await;
            }
        });
    }

    /// Spawn the deployment LISTEN loop (ADR-0050 cross-node control plane): tail
    /// `restact_deployments`. Each notification's payload is one route a peer node
    /// changed (deploy / remove / policy / props) — this node reloads just that route
    /// from the shared store so its in-memory registry converges (an empty payload
    /// requests a full reconcile). On every (re)connect it first reconciles the WHOLE
    /// registry, so a notification missed during a disconnect can't leave a route
    /// stale. The reload is the SYNC, store-bridging `Executor` path, so it runs on a
    /// blocking thread rather than stalling a runtime worker.
    ///
    /// Convergence bound: a node reconciles the whole registry (a) when its LISTEN
    /// connection is re-established, including a short drop the driver heals on its own
    /// (`try_recv` reports it as `Ok(None)`), and (b) every `resync_interval`, so a
    /// notification that never arrived or a single-route reload that failed is healed
    /// within one interval.
    pub(crate) fn spawn_deployment_listener(&self, exec: Arc<dyn crate::executors::Executor>) {
        let pool = self.backend.listener_pool(); // dedicated LISTEN conn (review P-M2)
        let periodic = exec.clone();
        self.spawn_resync_tick(move || periodic.reload_all());
        self.backend.spawn(async move {
            loop {
                let mut listener = match PgListener::connect_with(&pool).await {
                    Ok(l) => l,
                    Err(e) => {
                        tracing::warn!(
                            target: crate::telemetry::facade::TARGET_STORE_PG,
                            "deployment listener connect failed: {e}; retrying"
                        );
                        tokio::time::sleep(Duration::from_secs(1)).await;
                        continue;
                    }
                };
                if let Err(e) = listener.listen("restact_deployments").await {
                    tracing::warn!(
                        target: crate::telemetry::facade::TARGET_STORE_PG,
                        "deployment LISTEN failed: {e}; retrying"
                    );
                    tokio::time::sleep(Duration::from_secs(1)).await;
                    continue;
                }
                // Reconcile everything on (re)connect — covers any change missed while
                // disconnected (the control-plane analogue of the event catch-up drain).
                let reconcile = exec.clone();
                let _ = tokio::task::spawn_blocking(move || reconcile.reload_all()).await;
                loop {
                    match listener.try_recv().await {
                        // The driver lost the connection, reconnected and re-LISTENed on
                        // its own: anything notified in the gap is gone, so reconcile.
                        Ok(None) => {
                            tracing::warn!(
                                target: crate::telemetry::facade::TARGET_STORE_PG,
                                "deployment LISTEN connection re-established; reconciling the registry"
                            );
                            let exec = exec.clone();
                            let _ = tokio::task::spawn_blocking(move || exec.reload_all()).await;
                        }
                        Ok(Some(notif)) => {
                            let route = notif.payload().to_string();
                            let exec = exec.clone();
                            let _ = tokio::task::spawn_blocking(move || {
                                if route.is_empty() {
                                    exec.reload_all();
                                } else {
                                    exec.reload_route(&route);
                                }
                            })
                            .await;
                        }
                        Err(e) => {
                            tracing::warn!(
                                target: crate::telemetry::facade::TARGET_STORE_PG,
                                "deployment LISTEN dropped: {e}; reconnecting"
                            );
                            break;
                        }
                    }
                }
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
        });
    }

    /// Spawn the registration LISTEN loop (ADR-0050 cross-node control plane): tail
    /// `restact_registrations`; a peer that created/deleted a schedule or subscription
    /// notifies (empty payload), and this node reconciles its whole live `RegState` from
    /// the shared store so a schedule registered elsewhere becomes known here and can fail
    /// over (review 1B-H1). Full reconcile on every (re)connect covers a missed
    /// notification. The (sync, store-bridging) reload runs on a blocking thread.
    ///
    /// This loop's four diagnostics target `restact.registrations`, not
    /// `restact.store.pg` (this file's usual cluster default) — target-coherence
    /// ruling (2026-09-23): this is the RECEIVE side of the same registrations
    /// reload/notify path whose SEND side (`PgCoordinator::notify_registration_change`)
    /// and whose FS-backend `postgres`-feature sibling (`registrations.rs`'s
    /// `reload_failed`, cluster 1) both target `restact.registrations`.
    pub(crate) fn spawn_registration_listener(&self, regs: Arc<crate::registrations::RegState>) {
        let pool = self.backend.listener_pool(); // dedicated LISTEN conn (review P-M2)
        let periodic = regs.clone();
        self.spawn_resync_tick(move || periodic.reload_from_store());
        self.backend.spawn(async move {
            loop {
                let mut listener = match PgListener::connect_with(&pool).await {
                    Ok(l) => l,
                    Err(e) => {
                        tracing::warn!(
                            target: crate::telemetry::facade::TARGET_REGISTRATIONS,
                            "registration listener connect failed: {e}; retrying"
                        );
                        tokio::time::sleep(Duration::from_secs(1)).await;
                        continue;
                    }
                };
                if let Err(e) = listener.listen("restact_registrations").await {
                    tracing::warn!(
                        target: crate::telemetry::facade::TARGET_REGISTRATIONS,
                        "registration LISTEN failed: {e}; retrying"
                    );
                    tokio::time::sleep(Duration::from_secs(1)).await;
                    continue;
                }
                let reconcile = regs.clone();
                let _ = tokio::task::spawn_blocking(move || reconcile.reload_from_store()).await;
                loop {
                    match listener.try_recv().await {
                        // The driver reconnected and re-LISTENed on its own: anything notified
                        // in the gap is gone, so reload the whole registration set.
                        Ok(None) => {
                            tracing::warn!(
                                target: crate::telemetry::facade::TARGET_REGISTRATIONS,
                                "registration LISTEN connection re-established; reconciling registrations"
                            );
                            let regs = regs.clone();
                            let _ = tokio::task::spawn_blocking(move || regs.reload_from_store()).await;
                        }
                        Ok(Some(_notif)) => {
                            let regs = regs.clone();
                            let _ = tokio::task::spawn_blocking(move || regs.reload_from_store()).await;
                        }
                        Err(e) => {
                            tracing::warn!(
                                target: crate::telemetry::facade::TARGET_REGISTRATIONS,
                                "registration LISTEN dropped: {e}; reconnecting"
                            );
                            break;
                        }
                    }
                }
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
        });
    }
}

/// Drain `event_log` rows with `seq > *last_seen` onto the local bus, advancing
/// `last_seen`. Routing is by `ev.topic` inside `publish_local`. Rows commit in seq order, so
/// nothing at or below the cursor can still arrive. The rows and the ledger's `trimmed_to` come from
/// one statement; a cursor below `trimmed_to` means rows were trimmed before this node read them, and
/// its live subscribers are told so with a `gap` rather than left in silence. A cursor of 0 means the log
/// was empty when the node connected, with nobody waiting on what came before.
async fn deliver_since(pool: &sqlx::PgPool, bus: &EventBus, last_seen: &mut i64) {
    let rows: Result<Vec<CatchUpRow>, _> = sqlx::query_as(
        "SELECT l.trimmed_to, e.seq, e.topic, e.name, e.data, e.pre_delete_read FROM event_log_ledger l \
         LEFT JOIN event_log e ON e.seq > $1 ORDER BY e.seq",
    )
    .bind(*last_seen)
    .fetch_all(pool)
    .await;
    match rows {
        Ok(rows) => {
            let trimmed_to = rows.first().map(|r| r.0).unwrap_or(0);
            if *last_seen > 0 && trimmed_to > *last_seen {
                // The distance goes to the operator only: a stream is told a gap, never how much (ADR-0169).
                // It is a sequence distance, so reserved values and rolled-back appends make it an upper bound.
                tracing::warn!(
                    target: crate::telemetry::facade::TARGET_STORE_PG,
                    "event log trimmed up to {} rows before this node read them; live streams are told of a gap",
                    trimmed_to - *last_seen
                );
                bus.signal_gap(trimmed_to as u64);
            }
            *last_seen = (*last_seen).max(trimmed_to);
            for (_, seq, topic, name, data, read) in rows {
                if let (Some(seq), Some(topic), Some(name), Some(data)) = (seq, topic, name, data) {
                    // A missing, cleared or malformed column is no set, which the read gate withholds.
                    let pre_delete_read = read.and_then(|raw| {
                        let set = crate::policy::PreDeleteRead::decode(&raw);
                        if set.is_none() {
                            tracing::warn!(
                                target: crate::telemetry::facade::TARGET_STORE_PG,
                                "event log row seq={seq} holds an undecodable pre_delete_read; its onDelete is withheld"
                            );
                        }
                        set.map(Arc::new)
                    });
                    // The delivery gates hold it to the topic's floor; the drain runs on the PostgreSQL runtime,
                    // where a store call would stall it.
                    bus.publish_local(Event {
                        seq: seq as u64,
                        topic,
                        name,
                        data,
                        pre_delete_read,
                        floor_gap: false,
                        trimmed_to: 0,
                    });
                    *last_seen = seq;
                }
            }
        }
        Err(e) => tracing::warn!(
            target: crate::telemetry::facade::TARGET_STORE_PG,
            "event catch-up query failed: {e}"
        ),
    }
}

/// The epoch of the cluster's event sequence (ADR-0158 D2): constant, because the sequence never restarts
/// (the clean reset truncates without `RESTART IDENTITY`).
const SEQUENCE_EPOCH: &str = "pg";

impl EventTransport for PgEventTransport {
    fn publish(
        &self,
        topic: &str,
        name: &str,
        data: &str,
        pre_delete_read: Option<&crate::policy::PreDeleteRead>,
    ) -> u64 {
        let pool = self.backend.pool();
        let (t, n, d) = (topic.to_string(), name.to_string(), data.to_string());
        let now = crate::store::now_unix() as i64;
        let encoded = pre_delete_read.map(|s| s.encode().to_string());
        // The set counts against the log's byte bound like the data it travels with.
        let charge = (crate::events::event_charge(topic, name, data) + encoded.as_ref().map_or(0, String::len)) as i64;
        let key = crate::events::topic_key(topic).to_vec();
        let (max_bytes, max_rows) = (self.bounds.max_bytes as i64, self.bounds.max_rows as i64);
        let r: io::Result<u64> = self.backend.block(async move {
            // One statement: lock the ledger, trim the oldest rows until this event fits, INSERT it (the
            // bigserial allocates the cluster seq under the lock) and NOTIFY the seq pointer, so
            // arbitrary-size `data` is fine.
            let seq: i64 = sqlx::query_scalar("SELECT restact_event_append($1, $2, $3, $4, $5, $6, $7, $8, $9)")
                .bind(&t)
                .bind(&n)
                .bind(&d)
                .bind(now)
                .bind(charge)
                .bind(&key[..])
                .bind(max_bytes)
                .bind(max_rows)
                .bind(&encoded)
                .fetch_one(&pool)
                .await
                .map_err(to_io)?;
            Ok(seq as u64)
        });
        r.unwrap_or_else(|e| {
            #[cfg(test)]
            self.publish_errors.lock().unwrap_or_else(|p| p.into_inner()).push(format!("{:?}: {e}", e.kind()));
            // Best-effort (events are push notifications): log + 0 (un-persisted).
            tracing::warn!(
                target: crate::telemetry::facade::TARGET_STORE_PG,
                "event publish failed: {e}"
            );
            0
        })
    }

    fn epoch(&self) -> Option<String> {
        Some(SEQUENCE_EPOCH.to_string())
    }

    fn replay_mark(&self) -> Option<(String, u64)> {
        sequence_mark(&self.backend)
    }

    fn reserve_seq(&self) -> Option<u64> {
        reserve_sequence_value(&self.backend)
    }

    fn retains_under(&self, path: &str, up_to: u64) -> Option<bool> {
        let pool = self.backend.pool();
        // Byte-order ranges on the topic. `event_log_topic_c_seq` keys a 512-character prefix (`left` is monotone
        // under C), so the prefix bounds use the index and the full-topic predicates recheck what it returns.
        // `0` is `/` + 1. The mark counts seqs of appends not yet committed; the deletion's own committed `onDelete`
        // row at the path keeps its tombstone until that row is trimmed, which covers them.
        let (exact, from, to) = (path.to_string(), format!("{path}/"), format!("{path}0"));
        let up_to = i64::try_from(up_to).unwrap_or(i64::MAX);
        let r: io::Result<bool> = self.backend.block(async move {
            sqlx::query_scalar(
                "SELECT EXISTS (SELECT 1 FROM event_log WHERE left(topic, 512) COLLATE \"C\" = left($1, 512) COLLATE \"C\" \
                                  AND topic COLLATE \"C\" = $1 AND seq <= $4) \
                     OR EXISTS (SELECT 1 FROM event_log WHERE left(topic, 512) COLLATE \"C\" >= left($2, 512) COLLATE \"C\" \
                                  AND left(topic, 512) COLLATE \"C\" <= left($3, 512) COLLATE \"C\" \
                                  AND topic COLLATE \"C\" >= $2 AND topic COLLATE \"C\" < $3 AND seq <= $4)",
            )
            .bind(exact)
            .bind(from)
            .bind(to)
            .bind(up_to)
            .fetch_one(&pool)
            .await
            .map_err(to_io)
        });
        r.ok()
    }

    fn replay(&self, topic: &str, after: u64, max_events: usize, max_bytes: usize) -> (Vec<Event>, bool) {
        let (events, gap, _head) = self.replay_head(topic, after, max_events, max_bytes);
        (events, gap)
    }

    fn try_head(&self) -> Option<u64> {
        let pool = self.backend.pool();
        let r: io::Result<i64> = self.backend.block(async move {
            sqlx::query_scalar(
                "SELECT GREATEST(COALESCE((SELECT max(seq) FROM event_log), 0), COALESCE((SELECT trimmed_to FROM event_log_ledger LIMIT 1), 0))",
            )
            .fetch_one(&pool)
            .await
            .map_err(to_io)
        });
        match r {
            Ok(n) => Some(n.max(0) as u64),
            Err(e) => {
                tracing::warn!(target: crate::telemetry::facade::TARGET_STORE_PG, "event head read failed: {e}");
                None
            }
        }
    }

    fn deleted_after(&self, topic: &str, seq: u64) -> bool {
        let pool = self.backend.pool();
        let (t, seq) = (topic.to_string(), seq);
        let r: io::Result<bool> = self.backend.block(async move { deleted_after_on(&pool, &t, seq).await });
        r.unwrap_or_else(|e| {
            tracing::warn!(target: crate::telemetry::facade::TARGET_STORE_PG, "event deletion check failed: {e}");
            true
        })
    }

    fn deleted_since(&self, topics: &[String], mark: u64) -> Option<Vec<String>> {
        let pool = self.backend.pool();
        let (names, m) = (topics.to_vec(), mark);
        let r: io::Result<Vec<String>> = self.backend.block(async move { deleted_since_on(&pool, &names, m).await });
        match r {
            Ok(found) => Some(found),
            Err(e) => {
                tracing::warn!(target: crate::telemetry::facade::TARGET_STORE_PG, "event deletion check failed: {e}");
                None
            }
        }
    }

    fn publish_unless_deleted_since(&self, topic: &str, name: &str, data: &str, mark: u64) -> Option<u64> {
        let pool = self.backend.pool();
        let (t, n, d) = (topic.to_string(), name.to_string(), data.to_string());
        let now = crate::store::now_unix() as i64;
        let charge = crate::events::event_charge(topic, name, data) as i64;
        let key = crate::events::topic_key(topic).to_vec();
        let (max_bytes, max_rows) = (self.bounds.max_bytes as i64, self.bounds.max_rows as i64);
        let r: io::Result<Option<u64>> = self.backend.block(async move {
            // Every append holds the ledger row lock, so taking it first means no delete can commit between the
            // check and the append: the check reads committed state and the append lands behind it.
            let mut tx = pool.begin().await.map_err(to_io)?;
            sqlx::query("SELECT 1 FROM event_log_ledger WHERE id = 1 FOR UPDATE")
                .execute(&mut *tx)
                .await
                .map_err(to_io)?;
            if !deleted_since_on(&mut *tx, std::slice::from_ref(&t), mark).await?.is_empty() {
                let _ = tx.rollback().await;
                return Ok(None);
            }
            let seq: i64 = sqlx::query_scalar("SELECT restact_event_append($1, $2, $3, $4, $5, $6, $7, $8, NULL)")
                .bind(&t)
                .bind(&n)
                .bind(&d)
                .bind(now)
                .bind(charge)
                .bind(&key[..])
                .bind(max_bytes)
                .bind(max_rows)
                .fetch_one(&mut *tx)
                .await
                .map_err(to_io)?;
            tx.commit().await.map_err(to_io)?;
            Ok(Some(seq as u64))
        });
        match r {
            Ok(v) => v,
            Err(e) => {
                tracing::warn!(target: crate::telemetry::facade::TARGET_STORE_PG, "worker event republish failed: {e}");
                Some(0)
            }
        }
    }

    fn publish_ephemeral(&self, topic: &str, name: &str, data: &str, unless_deleted_since: Option<u64>) -> bool {
        let pool = self.backend.pool();
        let (t, body) = (topic.to_string(), ephemeral_body(topic, name, data));
        let key = crate::events::topic_key(topic).to_vec();
        let mark = unless_deleted_since.map(|m| i64::try_from(m).unwrap_or(i64::MAX));
        // No number back: the event was dropped for the deletion mark.
        let r: io::Result<Option<i64>> = self.backend.block(async move {
            // One statement: under the ledger lock, the deletion check, the number and the NOTIFY (ADR-0233 D6).
            sqlx::query_scalar("SELECT restact_event_send_ephemeral($1, $2, $3, $4)")
                .bind(&t)
                .bind(&key[..])
                .bind(mark)
                .bind(&body)
                .fetch_one(&pool)
                .await
                .map_err(to_io)
        });
        let dropped = matches!(r, Ok(None));
        if let Err(e) = r {
            #[cfg(test)]
            self.publish_errors.lock().unwrap_or_else(|p| p.into_inner()).push(format!("{:?}: {e}", e.kind()));
            // Best-effort: the call succeeds, and the line holds nothing of the event (ADR-0233 D8).
            tracing::warn!(target: crate::telemetry::facade::TARGET_STORE_PG, "ephemeral event send failed: {e}");
        }
        !dropped
    }

    fn replay_head(&self, topic: &str, after: u64, max_events: usize, max_bytes: usize) -> (Vec<Event>, bool, u64) {
        let pool = self.backend.pool();
        let t = topic.to_string();
        let key = crate::events::topic_key(topic).to_vec();
        let after_i = after as i64;
        let limit = max_events as i64;
        let r: io::Result<(Vec<Event>, bool, u64)> = self.backend.block(async move {
            // The reset's TRUNCATE takes the log before the marks, and the read below alone would lock the marks
            // first, so both are locked in that order before it.
            let mut tx = pool.begin().await.map_err(to_io)?;
            sqlx::query("LOCK TABLE event_log, event_prune_marks IN ACCESS SHARE MODE")
                .execute(&mut *tx)
                .await
                .map_err(to_io)?;
            // OFFSET 0 keeps the planner from inlining the onDelete lookup at each use of d.f.
            // One statement, so the newest rows, the count of the topic's rows after the cursor, its
            // prune mark and the marks floor all come from one snapshot. The newest rows first, so the
            // read stops at the count cap whatever the log holds.
            type Row = (Option<i64>, Option<String>, Option<String>, Option<String>, i64, Option<i64>, Option<i64>, i64, i64, i64);
            let rows: Vec<Row> = sqlx::query_as(
                "SELECT e.seq, e.topic, e.name, e.data, \
                        CASE WHEN $3 > 0 THEN (SELECT count(*) FROM event_log WHERE topic_key = $1 AND topic = $2 AND seq > GREATEST($3, d.f)) ELSE 0 END, \
                        m.seq, m.n, l.marks_floor, d.f, \
                        GREATEST(COALESCE((SELECT max(seq) FROM event_log), 0), l.trimmed_to) \
                 FROM event_log_ledger l \
                 LEFT JOIN event_prune_marks m ON m.topic_key = $1 \
                 CROSS JOIN LATERAL (SELECT GREATEST(COALESCE((SELECT seq FROM event_log \
                                         WHERE topic_key = $1 AND topic = $2 AND name = 'onDelete' ORDER BY seq DESC LIMIT 1), 0), \
                                         COALESCE(m.del_seq, 0)) AS f OFFSET 0) d \
                 LEFT JOIN LATERAL (SELECT seq, topic, name, data FROM event_log \
                                    WHERE topic_key = $1 AND topic = $2 AND seq > GREATEST($3, d.f) ORDER BY seq DESC LIMIT $4) e ON true \
                 ORDER BY e.seq DESC",
            )
            .bind(&key[..])
            .bind(&t)
            .bind(after_i)
            .bind(limit)
            .fetch_all(&mut *tx)
            .await
            .map_err(to_io)?;
            tx.commit().await.map_err(to_io)?;
            // The topic's last deletion (a retained onDelete row, or the one its prune mark kept) floors the count
            // (ADR-0156): the earlier incarnation's events are not the re-creator's gap.
            let (total, mark, floor, del_floor, head) = rows
                .first()
                .map(|r| (r.4.max(0) as u64, r.5.zip(r.6).map(|(s, n)| (s.max(0) as u64, n.max(0) as u64)), r.7.max(0) as u64, r.8.max(0) as u64, r.9.max(0) as u64))
                .unwrap_or((0, None, 0, 0, 0));
            let mut kept: Vec<Event> = Vec::with_capacity(rows.len());
            let mut bytes = 0usize;
            for (seq, topic, name, data, ..) in rows {
                let (Some(seq), Some(topic), Some(name), Some(data)) = (seq, topic, name, data) else { continue };
                bytes = bytes.saturating_add(data.len() + name.len() + topic.len());
                if bytes > max_bytes && !kept.is_empty() {
                    break;
                }
                kept.push(Event { seq: seq as u64, topic, name, data, ..Default::default() });
            }
            kept.reverse();
            // A resume is told whether it lost rows after the cursor: cut by the replay bounds, or trimmed by
            // the log. Never how many (ADR-0169).
            let gap = after > 0 && (total > kept.len() as u64 || trimmed_past(after.max(del_floor), mark, floor));
            Ok((kept, gap, head))
        });
        r.unwrap_or_else(|e| {
            // A failed read is a gap, never silence: the cursor may have missed anything. Without a cursor
            // there is nothing to have missed.
            tracing::warn!(
                target: crate::telemetry::facade::TARGET_STORE_PG,
                "event replay failed: {e}"
            );
            (Vec::new(), after > 0, 0)
        })
    }
}

/// Whether an `onDelete` of the topic `$2` (its key `$1`) is committed above the seq `$3`: a retained row, or the
/// one its prune mark kept. An SQL expression, so a claim can read it in the statement that moves its cursors.
macro_rules! deleted_after_sql {
    () => {
        "(EXISTS (SELECT 1 FROM event_log WHERE topic_key = $1 AND topic = $2 AND name = 'onDelete' AND seq > $3) \
          OR EXISTS (SELECT 1 FROM event_prune_marks WHERE topic_key = $1 AND del_seq > $3))"
    };
}
pub(super) use deleted_after_sql;

/// [`deleted_after_sql`] as a statement of its own.
pub(super) async fn deleted_after_on<'e, E: sqlx::PgExecutor<'e>>(ex: E, topic: &str, seq: u64) -> io::Result<bool> {
    let key = crate::events::topic_key(topic).to_vec();
    let seq = i64::try_from(seq).unwrap_or(i64::MAX);
    sqlx::query_scalar(concat!("SELECT ", deleted_after_sql!()))
        .bind(key)
        .bind(topic.to_string())
        .bind(seq)
        .fetch_one(ex)
        .await
        .map_err(to_io)
}

/// Which of `topics` had an `onDelete` committed above `mark`, or may have lost history past it (a prune mark
/// above it, or the marks floor above it, which answers every topic).
async fn deleted_since_on<'e, E: sqlx::PgExecutor<'e>>(ex: E, topics: &[String], mark: u64) -> io::Result<Vec<String>> {
    let keys: Vec<Vec<u8>> = topics.iter().map(|t| crate::events::topic_key(t).to_vec()).collect();
    let mark = i64::try_from(mark).unwrap_or(i64::MAX);
    let (floor, found): (i64, Vec<String>) = sqlx::query_as(
        "SELECT COALESCE((SELECT marks_floor FROM event_log_ledger LIMIT 1), 0), \
                ARRAY(SELECT t.topic FROM unnest($1::bytea[], $2::text[]) AS t(k, topic) \
                      WHERE EXISTS (SELECT 1 FROM event_log WHERE topic_key = t.k AND topic = t.topic AND name = 'onDelete' AND seq > $3) \
                         OR EXISTS (SELECT 1 FROM event_prune_marks m WHERE m.topic_key = t.k AND (m.seq > $3 OR m.del_seq > $3)))",
    )
    .bind(keys)
    .bind(topics.to_vec())
    .bind(mark)
    .fetch_one(ex)
    .await
    .map_err(to_io)?;
    Ok(if floor > mark { topics.to_vec() } else { found })
}

/// The cluster's `(epoch, high-water)` mark (ADR-0158 D2), for the transport and for `restactd reown`, which
/// reads it with no transport. `None` when the sequence cannot be read.
pub(super) fn sequence_mark(backend: &PgBackend) -> Option<(String, u64)> {
    let pool = backend.pool();
    // The sequence's `last_value`, never `max(seq)`: an append still in flight holds a number above every
    // committed row, and the mark must bound it (the same expression as migration 0010).
    let r: io::Result<i64> = backend.block(async move {
        sqlx::query_scalar("SELECT CASE WHEN is_called THEN last_value ELSE 0 END FROM event_log_seq_seq")
            .fetch_one(&pool)
            .await
            .map_err(to_io)
    });
    match r {
        Ok(n) => Some((SEQUENCE_EPOCH.to_string(), n.max(0) as u64)),
        Err(e) => {
            tracing::warn!(target: crate::telemetry::facade::TARGET_STORE_PG, "event sequence read failed: {e}");
            None
        }
    }
}

/// The next value of the event sequence, spent on no event. `nextval` moves the sequence for every session at
/// once (it keeps `CACHE 1`), so a `last_value` read after it is at or above the value.
fn reserve_sequence_value(backend: &PgBackend) -> Option<u64> {
    let pool = backend.pool();
    let r: io::Result<i64> = backend.block(async move {
        sqlx::query_scalar("SELECT nextval('event_log_seq_seq')").fetch_one(&pool).await.map_err(to_io)
    });
    match r {
        Ok(n) => Some(n.max(0) as u64),
        Err(e) => {
            tracing::warn!(target: crate::telemetry::facade::TARGET_STORE_PG, "event sequence reservation failed: {e}");
            None
        }
    }
}

/// Whether the log trimmed rows a resume at `after` would have received: its topic's prune mark
/// `(highest trimmed seq, rows trimmed since the mark was made)` above the cursor, or the marks floor (every
/// mark at or below it was folded away) above it.
fn trimmed_past(after: u64, mark: Option<(u64, u64)>, floor: u64) -> bool {
    mark.is_some_and(|(m, n)| after < m && n > 0) || floor > after
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    fn connect() -> Option<crate::pg::PgBackends> {
        let Some(url) = std::env::var("RESTACT_DATABASE_URL").ok().filter(|s| !s.is_empty()) else {
            assert!(
                std::env::var("RESTACT_TEST_REQUIRE_PG").is_err(),
                "RESTACT_TEST_REQUIRE_PG is set but RESTACT_DATABASE_URL is not"
            );
            eprintln!("SKIP pg event replay: RESTACT_DATABASE_URL unset");
            return None;
        };
        Some(crate::pg::test_support::connect(&url).expect("connect postgres"))
    }

    /// `<pid>x<nanos>x<seq>`: the counter keeps parallel tests apart, since macOS clocks tick in microseconds (restact#1209).
    fn unique_suffix() -> String {
        static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let n = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
        format!("{}x{n}x{}", std::process::id(), SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed))
    }

    fn unique_topic(tag: &str) -> String {
        format!("pgev{}/{tag}", unique_suffix())
    }

    /// restact#983: an append that PostgreSQL rejects (a NUL byte is invalid in `text`) is reported as seq 0 and
    /// leaves nothing in the log, which `publish_delete_checked` turns into a refused delete.
    #[tokio::test(flavor = "multi_thread")]
    async fn pg_publish_returns_zero_and_records_nothing_when_the_append_fails() {
        let Some(pg) = connect() else { return };
        let t = &pg.event_transport;
        let topic = unique_topic("failed-append");
        assert_eq!(t.publish(&topic, "onDelete", "a\0b", None), 0, "a rejected append reports 0");
        let (rows, _gap) = t.replay(&topic, 0, 16, 1024 * 1024);
        assert!(rows.is_empty(), "nothing was recorded: {rows:?}");
        assert!(t.publish(&topic, "onChange", "{}", None) > 0, "the transport still works afterwards");
    }

    /// restact#645: a subscribe reads at most the newest `max_events` rows within `max_bytes`, oldest first,
    /// and a resume whose cursor predates them is told of a gap.
    #[tokio::test(flavor = "multi_thread")]
    async fn pg_event_replay_is_bounded_per_subscribe_and_reports_the_gap() {
        let Some(pg) = connect() else { return };
        let t = &pg.event_transport;
        let topic = unique_topic("bounded");
        let data = format!(r#"{{"p":"{}"}}"#, "r".repeat(20 * 1024));
        let seqs: Vec<u64> = (0..300).map(|i| t.publish(&topic, &format!("e{i}"), &data, None)).collect();
        assert!(seqs.iter().all(|s| *s > 0));

        // Count cap: 300 rows, the newest 256 within a roomy byte budget.
        let (rows, gap) = t.replay(&topic, seqs[0], 256, 64 * 1024 * 1024);
        assert_eq!(rows.len(), 256);
        assert_eq!(rows[0].seq, seqs[300 - 256]);
        assert_eq!(rows.last().unwrap().seq, seqs[299]);
        assert!(rows.windows(2).all(|w| w[0].seq < w[1].seq), "oldest first");
        assert!(gap, "rows after the cursor were cut: a gap");

        // Byte budget: about 100 rows of 20 KiB fit in 2 MiB.
        let (rows, gap) = t.replay(&topic, seqs[0], 256, 2 * 1024 * 1024);
        let held: usize = rows.iter().map(|e| e.data.len()).sum();
        assert!(held <= 2 * 1024 * 1024 && rows.len() < 120 && rows.len() > 50, "{} rows, {held} bytes", rows.len());
        assert_eq!(rows.last().unwrap().seq, seqs[299]);
        assert!(gap, "rows after the cursor were cut: a gap");

        // No cursor: bounded, no gap. A cursor inside the window: no gap.
        let (rows, gap) = t.replay(&topic, 0, 256, 2 * 1024 * 1024);
        assert!(rows.len() < 120);
        assert!(!gap);
        let (rows, gap) = t.replay(&topic, seqs[290], 256, 2 * 1024 * 1024);
        assert_eq!((rows.len(), gap), (9, false));
    }

    /// The same through the bus: `subscribe_with_gap` reports the transport's figure.
    #[tokio::test(flavor = "multi_thread")]
    async fn pg_bus_subscribe_surfaces_the_transport_gap() {
        let Some(pg) = connect() else { return };
        let bus = EventBus::new();
        bus.set_transport(pg.event_transport.clone());
        let topic = unique_topic("bus");
        let data = format!(r#"{{"p":"{}"}}"#, "b".repeat(60 * 1024));
        let first = bus.publish(&topic, "e", &data).seq;
        for _ in 0..99 {
            bus.publish(&topic, "e", &data);
        }
        let (rows, _rx, gap) = bus.subscribe_with_gap(&topic, first);
        let held: usize = rows.iter().map(|e| e.data.len()).sum();
        assert!(held <= 4 * 1024 * 1024, "{held}");
        assert!(gap, "{} rows replayed of 100: a gap", rows.len());
    }

    // ---- restact#669: the event log's byte and row bounds, per-topic prune marks -------------------------

    use crate::pg::EventLogBounds;
    use sqlx::Connection;
    use std::sync::atomic::{AtomicBool, Ordering};

    fn bounds(max_bytes: u64, max_rows: u64) -> EventLogBounds {
        EventLogBounds { max_bytes, max_rows }
    }

    /// What one event costs against the byte bound (the ring's charge, no delete snapshot).
    fn charge(topic: &str, name: &str, data: &str) -> i64 {
        (64 + topic.len() + name.len() + data.len()) as i64
    }

    /// Create a scratch database and hand `body` its URL; dropped afterwards. The shared database's log is
    /// global, and these tests trim it, so none of them use it.
    async fn scratch<F, Fut>(body: F)
    where
        F: FnOnce(String) -> Fut,
        Fut: std::future::Future<Output = ()>,
    {
        scratch_nodes(1, body).await
    }

    /// [`scratch`] for a test that runs `nodes` nodes: their connections and the admin and probe
    /// connections are reserved together before any opens.
    pub(in crate::pg) async fn scratch_nodes<F, Fut>(nodes: u32, body: F)
    where
        F: FnOnce(String) -> Fut,
        Fut: std::future::Future<Output = ()>,
    {
        let Some(url) = std::env::var("RESTACT_DATABASE_URL").ok().filter(|s| !s.is_empty()) else {
            assert!(
                std::env::var("RESTACT_TEST_REQUIRE_PG").is_err(),
                "RESTACT_TEST_REQUIRE_PG is set but RESTACT_DATABASE_URL is not"
            );
            eprintln!("SKIP pg event log: RESTACT_DATABASE_URL unset");
            return;
        };
        let (base, query) =
            url.split_once('?').map(|(a, b)| (a.to_string(), format!("?{b}"))).unwrap_or((url.clone(), String::new()));
        let slash = base.rfind('/').expect("database url has a database name");
        let _budget = crate::pg::test_support::scope_for(nodes, crate::pg::test_support::MAX_EXTRA_LOCKERS);
        let mut admin = crate::pg::test_support::raw_connect(&url).await.expect("admin connection");
        let name = crate::pg::test_support::create_scratch_database(&mut admin, "evlog")
            .await
            .expect("create scratch database");
        let scratch_url = format!("{}/{name}{query}", &base[..slash]);
        body(scratch_url).await;
        let _ = sqlx::query(sqlx::AssertSqlSafe(format!("DROP DATABASE IF EXISTS {name} WITH (FORCE)")))
            .execute(&mut admin)
            .await;
    }

    /// One node on `url` with the given bounds. Several calls on one URL are several nodes of one cluster.
    pub(in crate::pg) fn node(url: &str, b: EventLogBounds) -> crate::pg::PgBackends {
        crate::pg::test_support::connect_with_bounds(url, b).expect("connect scratch database")
    }

    /// [`node`] for a test whose publishers outnumber the test pool: see `test_support::PATIENT_LIMITS`.
    fn patient_node(url: &str, b: EventLogBounds) -> crate::pg::PgBackends {
        crate::pg::test_support::connect_patient_with_bounds(url, b).expect("connect scratch database")
    }

    async fn with_scratch_db<F, Fut>(b: EventLogBounds, body: F)
    where
        F: FnOnce(crate::pg::PgBackends, String) -> Fut,
        Fut: std::future::Future<Output = ()>,
    {
        with_scratch_db_nodes(1, b, body).await
    }

    async fn with_scratch_db_nodes<F, Fut>(nodes: u32, b: EventLogBounds, body: F)
    where
        F: FnOnce(crate::pg::PgBackends, String) -> Fut,
        Fut: std::future::Future<Output = ()>,
    {
        scratch_nodes(nodes, |url| async move {
            let pg = node(&url, b);
            body(pg, url).await;
        })
        .await;
    }

    pub(in crate::pg) async fn conn(url: &str) -> sqlx::PgConnection {
        crate::pg::test_support::raw_connect(url).await.expect("connect")
    }

    /// `(Σ charge, row count)` of the rows actually in `event_log`.
    async fn log_totals(c: &mut sqlx::PgConnection) -> (i64, i64) {
        sqlx::query_as(
            "SELECT COALESCE(sum(64 + octet_length(topic) + octet_length(name) + octet_length(data)), 0)::bigint, count(*) FROM event_log",
        )
        .fetch_one(c)
        .await
        .expect("log totals")
    }

    #[derive(Debug, PartialEq, Eq)]
    struct Ledger {
        bytes: i64,
        n_rows: i64,
        n_marks: i64,
        trimmed_to: i64,
        floor: i64,
    }

    async fn ledger(c: &mut sqlx::PgConnection) -> Ledger {
        let r: (i64, i64, i64, i64, i64) =
            sqlx::query_as("SELECT bytes, n_rows, n_marks, trimmed_to, marks_floor FROM event_log_ledger")
                .fetch_one(c)
                .await
                .expect("the one ledger row");
        Ledger { bytes: r.0, n_rows: r.1, n_marks: r.2, trimmed_to: r.3, floor: r.4 }
    }

    async fn retained_seqs(c: &mut sqlx::PgConnection) -> Vec<u64> {
        let v: Vec<i64> =
            sqlx::query_scalar("SELECT seq FROM event_log ORDER BY seq").fetch_all(c).await.expect("seqs");
        v.into_iter().map(|s| s as u64).collect()
    }

    async fn mark_seqs(c: &mut sqlx::PgConnection) -> Vec<u64> {
        let v: Vec<i64> =
            sqlx::query_scalar("SELECT seq FROM event_prune_marks ORDER BY seq").fetch_all(c).await.expect("marks");
        v.into_iter().map(|s| s as u64).collect()
    }

    /// What `drain` reads from: the bus's live receiver or the global tap.
    pub(in crate::pg) trait Recv {
        async fn recv(&mut self) -> Result<Event, tokio::sync::broadcast::error::RecvError>;
        fn try_recv(&mut self) -> Result<Event, tokio::sync::broadcast::error::TryRecvError>;
    }
    impl Recv for crate::events::LiveReceiver {
        async fn recv(&mut self) -> Result<Event, tokio::sync::broadcast::error::RecvError> {
            crate::events::LiveReceiver::recv(self).await
        }
        fn try_recv(&mut self) -> Result<Event, tokio::sync::broadcast::error::TryRecvError> {
            crate::events::LiveReceiver::try_recv(self)
        }
    }
    impl Recv for tokio::sync::broadcast::Receiver<Event> {
        async fn recv(&mut self) -> Result<Event, tokio::sync::broadcast::error::RecvError> {
            tokio::sync::broadcast::Receiver::recv(self).await
        }
        fn try_recv(&mut self) -> Result<Event, tokio::sync::broadcast::error::TryRecvError> {
            tokio::sync::broadcast::Receiver::try_recv(self)
        }
    }

    /// What a live receiver gets until `last` arrives, for 60 s in all, and what is queued behind it: whether it
    /// was told of a gap (a `Lagged` error or a `gap` event) and the seqs it saw. The queue is complete only if
    /// the sender is done.
    pub(in crate::pg) async fn drain(rx: &mut impl Recv, last: u64) -> (bool, Vec<u64>) {
        use tokio::sync::broadcast::error::{RecvError, TryRecvError};
        let (mut gap, mut seen, mut reached) = (false, Vec::new(), false);
        let end = tokio::time::Instant::now() + Duration::from_secs(60);
        loop {
            let next = if reached {
                rx.try_recv().map_err(|e| match e {
                    TryRecvError::Lagged(n) => RecvError::Lagged(n),
                    TryRecvError::Empty | TryRecvError::Closed => RecvError::Closed,
                })
            } else {
                tokio::time::timeout_at(end, rx.recv()).await.unwrap_or(Err(RecvError::Closed))
            };
            match next {
                Ok(ev) if ev.name == "gap" => gap = true,
                Ok(ev) => {
                    seen.push(ev.seq);
                    reached |= ev.seq >= last;
                }
                Err(RecvError::Lagged(_)) => gap = true,
                Err(RecvError::Closed) => break,
            }
        }
        (gap, seen)
    }

    async fn seq_state(c: &mut sqlx::PgConnection) -> (i64, bool) {
        sqlx::query_as("SELECT last_value, is_called FROM event_log_seq_seq").fetch_one(c).await.expect("sequence")
    }

    fn xorshift(state: &mut u64) -> u64 {
        *state ^= *state << 13;
        *state ^= *state >> 7;
        *state ^= *state << 17;
        *state
    }

    /// Publishing past the byte bound never leaves more than the bound in the log, at any instant after a
    /// publish, and the ledger agrees with the rows. The oldest events go, the newest stay. A publish that lands
    /// exactly on the bound trims nothing.
    /// Kills: dropping the byte condition; `>` for `>=` (exact fit); no ledger decrement.
    #[tokio::test(flavor = "multi_thread")]
    async fn pg_event_log_bytes_never_exceed_the_budget() {
        const B: u64 = 1 << 20;
        with_scratch_db(bounds(B, 10_000), |pg, url| async move {
            let mut c = conn(&url).await;
            let data = "d".repeat(20 * 1024);
            let mut seqs = Vec::new();
            for i in 0..200 {
                seqs.push(pg.event_transport.publish("pgev/budget", &format!("e{i}"), &data, None));
                let (sum, n) = log_totals(&mut c).await;
                assert!(sum as u64 <= B, "publish {i}: the log holds {sum} bytes, the bound is {B}");
                let _ = n;
            }
            let (sum, n) = log_totals(&mut c).await;
            let l = ledger(&mut c).await;
            assert_eq!((l.bytes, l.n_rows), (sum, n), "the ledger matches the rows");
            let kept = retained_seqs(&mut c).await;
            assert!(kept.len() >= 40 && kept.len() < 200, "{} rows kept", kept.len());
            assert_eq!(kept, seqs[200 - kept.len()..], "the newest events are the ones kept");
        })
        .await;

        // Exact fit: five events of equal charge fill B exactly and trim nothing; the sixth trims one.
        let data = "x".repeat(1000);
        let c1 = charge("pgev/fit", "e0", &data) as u64;
        with_scratch_db(bounds(5 * c1, 10_000), |pg, url| async move {
            let mut c = conn(&url).await;
            let seqs: Vec<u64> =
                (0..5).map(|i| pg.event_transport.publish("pgev/fit", &format!("e{i}"), &data, None)).collect();
            assert_eq!(retained_seqs(&mut c).await, seqs, "an event that lands exactly on the bound trims nothing");
            let sixth = pg.event_transport.publish("pgev/fit", "e5", &data, None);
            let mut want = seqs[1..].to_vec();
            want.push(sixth);
            assert_eq!(retained_seqs(&mut c).await, want, "one over the bound trims exactly the oldest");
        })
        .await;
    }

    /// The newest event stays even when it alone exceeds the bound, and a later publish evicts it.
    /// Kills: refusing or dropping the oversized event; leaving older rows beside it.
    #[tokio::test(flavor = "multi_thread")]
    async fn pg_event_log_keeps_the_newest_event_even_when_it_alone_exceeds_the_budget() {
        with_scratch_db(bounds(10_000, 10_000), |pg, url| async move {
            let mut c = conn(&url).await;
            let t = &pg.event_transport;
            let small = t.publish("pgev/big", "s", "{}", None);
            let big = t.publish("pgev/big", "b", &"B".repeat(50_000), None);
            assert!(small > 0 && big > small);
            assert_eq!(retained_seqs(&mut c).await, vec![big], "only the oversized newest event remains");
            let after = t.publish("pgev/big", "s", "{}", None);
            assert_eq!(retained_seqs(&mut c).await, vec![after]);
            let l = ledger(&mut c).await;
            assert_eq!((l.bytes, l.n_rows), (charge("pgev/big", "s", "{}"), 1));
        })
        .await;
    }

    /// The row cap is hard: the log holds exactly the newest N events.
    /// Kills: dropping the row condition; trimming the newest instead of the oldest.
    #[tokio::test(flavor = "multi_thread")]
    async fn pg_event_log_rows_never_exceed_the_cap() {
        with_scratch_db(bounds(1 << 30, 50), |pg, url| async move {
            let mut c = conn(&url).await;
            let mut seqs = Vec::new();
            for i in 0..120 {
                seqs.push(pg.event_transport.publish("pgev/rows", &format!("e{i}"), "{}", None));
                let n = log_totals(&mut c).await.1;
                assert!(n <= 50, "publish {i}: {n} rows against a cap of 50");
            }
            assert_eq!(retained_seqs(&mut c).await, seqs[70..], "exactly the newest 50 remain");
            assert_eq!(ledger(&mut c).await.n_rows, 50);
        })
        .await;
    }

    /// Two nodes and sixteen publishers: the committed bytes stay under the bound on every sampled read, and the
    /// ledger equals the rows at the end.
    /// Kills: taking the lock after the INSERT (probabilistic); no `FOR UPDATE`.
    #[tokio::test(flavor = "multi_thread")]
    async fn pg_event_log_bound_holds_across_two_nodes() {
        const B: u64 = 512 * 1024;
        scratch_nodes(2, |url| async move {
            let (a, b) = (patient_node(&url, bounds(B, 10_000)), patient_node(&url, bounds(B, 10_000)));
            let done = Arc::new(AtomicBool::new(false));
            // Opened here, not in the task: a worker thread has no budget scope and would wait on the gate.
            let mut sampler_conn = conn(&url).await;
            let sampler = {
                let done = done.clone();
                tokio::spawn(async move {
                    let c = &mut sampler_conn;
                    let (mut worst, mut reads) = (0i64, 0u32);
                    while !done.load(Ordering::SeqCst) {
                        worst = worst.max(log_totals(c).await.0);
                        reads += 1;
                    }
                    (worst, reads)
                })
            };
            let publishers = tokio::task::spawn_blocking(move || {
                let hs: Vec<_> = (0..16u64)
                    .map(|i| {
                        let t = if i % 2 == 0 { a.event_transport.clone() } else { b.event_transport.clone() };
                        std::thread::spawn(move || {
                            let mut st = 0x9E37_79B9_7F4A_7C15u64 ^ (i + 1);
                            for k in 0..40 {
                                let len = 1 + (xorshift(&mut st) % 40_000) as usize;
                                let seq = t.publish(&format!("pgev/two/{i}"), &format!("e{k}"), &"z".repeat(len), None);
                                assert!(seq > 0, "publish {k} of thread {i} returned 0: {:?}", t.publish_errors());
                            }
                        })
                    })
                    .collect();
                for h in hs {
                    h.join().expect("publisher");
                }
            });
            publishers.await.expect("publishers");
            done.store(true, Ordering::SeqCst);
            let (worst, reads) = sampler.await.expect("sampler");
            assert!(reads >= 5, "the sampler ran ({reads} reads)");
            assert!(worst as u64 <= B, "a sampled read saw {worst} bytes against a bound of {B}");
            let mut c = conn(&url).await;
            let (sum, n) = log_totals(&mut c).await;
            let l = ledger(&mut c).await;
            assert_eq!((l.bytes, l.n_rows), (sum, n), "the ledger equals the rows after concurrent publishes");
        })
        .await;
    }

    /// Every returned seq reaches every node's local bus under concurrent publishers on two nodes (a roomy
    /// bound, nothing trimmed). Regression guard for restact#681; the deterministic case is the next test.
    #[tokio::test(flavor = "multi_thread")]
    async fn pg_concurrent_publishers_reach_every_node() {
        scratch_nodes(2, |url| async move {
            let (a, b) = (patient_node(&url, bounds(1 << 30, 100_000)), patient_node(&url, bounds(1 << 30, 100_000)));
            let (bus_a, bus_b) = (Arc::new(EventBus::new()), Arc::new(EventBus::new()));
            a.event_transport.spawn_listener(bus_a.clone());
            b.event_transport.spawn_listener(bus_b.clone());
            let (ta, tb) = (a.event_transport.clone(), b.event_transport.clone());
            let got: Vec<(String, Vec<u64>)> = tokio::task::spawn_blocking(move || {
                let hs: Vec<_> = (0..16usize)
                    .map(|i| {
                        let t = if i % 2 == 0 { ta.clone() } else { tb.clone() };
                        std::thread::spawn(move || {
                            let topic = format!("pgev/all/{i}");
                            // Asserted per publish, so a wedged log fails with its error inside the job's time limit.
                            let seqs: Vec<u64> = (0..60)
                                .map(|k| {
                                    let seq = t.publish(&topic, &format!("e{k}"), "{}", None);
                                    assert!(seq > 0, "publish {k} on {topic} returned 0: {:?}", t.publish_errors());
                                    seq
                                })
                                .collect();
                            (topic, seqs)
                        })
                    })
                    .collect();
                hs.into_iter().map(|h| h.join().expect("publisher")).collect()
            })
            .await
            .expect("publishers");
            for (name, bus) in [("A", &bus_a), ("B", &bus_b)] {
                for (topic, seqs) in &got {
                    let end = std::time::Instant::now() + Duration::from_secs(20);
                    loop {
                        let have: Vec<u64> = bus.subscribe(topic, 0).0.iter().map(|e| e.seq).collect();
                        if *seqs == have {
                            break;
                        }
                        assert!(
                            std::time::Instant::now() < end,
                            "node {name} never saw every event of {topic}: {} of {}",
                            have.len(),
                            seqs.len()
                        );
                        tokio::time::sleep(Duration::from_millis(100)).await;
                    }
                }
            }
        })
        .await;
    }

    /// A stream that opens on a node whose drain has not caught up with the log gets each retained event
    /// once, from its replay, and no `gap` for the rows the log trimmed before the stream's snapshot: the
    /// drain's catch-up reaches the stream's receiver afterwards, and every frame in it is already covered.
    /// Kills: no snapshot-head filter on live delivery; a drain gap that ignores what the replay covered.
    #[tokio::test(flavor = "multi_thread")]
    async fn pg_late_drain_adds_nothing_to_a_stream_whose_replay_covers_the_log() {
        with_scratch_db_nodes(2, bounds(1 << 30, 3), |pg, url| async move {
            let other = node(&url, bounds(1 << 30, 3));
            let bus = EventBus::new();
            bus.set_transport(pg.event_transport.clone());
            let pool = pg.event_transport.backend.pool();
            // This node is caught up to a seed event, then the peer publishes past the cap.
            let seed = other.event_transport.publish("pgev/seed", "e", "{}", None);
            let mut last_seen = seed as i64;
            let topic = "pgev/late";
            for i in 0..6 {
                other.event_transport.publish(topic, &format!("e{i}"), "{}", None);
            }
            let mut sub = bus.subscribe_live(topic, 0).expect("head");
            assert_eq!(sub.replay.len(), 3, "the replay is the retained rows");
            deliver_since(&pool, &bus, &mut last_seen).await;
            let mut shown = Vec::new();
            while let Ok(ev) = sub.rx.try_recv() {
                if bus.live_floor_refusal(&ev, crate::events::live_head_for(&ev, sub.head, sub.pre_head)).is_none() {
                    shown.push((ev.seq, ev.name));
                }
            }
            assert!(shown.is_empty(), "the drain repeated or gapped what the replay covered: {shown:?}");
        })
        .await;
    }

    /// restact#681: a publish whose commit lands after a later seq was allocated is never skipped by the
    /// listener. Here one publisher holds its transaction open while another publishes; the second must wait
    /// (seqs are allocated in commit order) and both reach the node's bus.
    /// Kills: a publish that does not wait for the ledger lock; a `seq > last_seen` drain over out-of-order commits.
    #[tokio::test(flavor = "multi_thread")]
    async fn pg_late_commit_is_never_skipped_by_deliver_since_681() {
        scratch_nodes(2, |url| async move {
            let (a, b) = (node(&url, bounds(1 << 30, 100_000)), node(&url, bounds(1 << 30, 100_000)));
            let bus = Arc::new(EventBus::new());
            a.event_transport.spawn_listener(bus.clone());
            let topic = "pgev/late";
            let mut c = conn(&url).await;
            let mut tx = c.begin().await.expect("begin");
            let s1: i64 = sqlx::query_scalar(
                "SELECT restact_event_append($1, 'held', '{}', 0, $2, sha256(convert_to($1, 'UTF8')), 1073741824, 100000, NULL)",
            )
            .bind(topic)
            .bind(charge(topic, "held", "{}"))
            .fetch_one(&mut *tx)
            .await
            .expect("restact_event_append must exist and take (topic, name, data, created_at, bytes, key, max_bytes, max_rows, pre_delete_read)");
            let t = b.event_transport.clone();
            let h = std::thread::spawn(move || t.publish("pgev/late", "second", "{}", None));
            let waited = crate::pg::test_support::waits_on_held_rows(&mut tx, || h.is_finished()).await;
            assert_eq!(
                waited,
                Some(true),
                "the second publish must wait for the first transaction, or seq order is not commit order"
            );
            tx.commit().await.expect("commit");
            let s2 = tokio::task::spawn_blocking(move || h.join().expect("publisher")).await.expect("join");
            assert!(s2 as i64 > s1, "the later commit has the later seq ({s1} then {s2})");
            let end = std::time::Instant::now() + Duration::from_secs(60);
            loop {
                let have: Vec<u64> = bus.subscribe(topic, 0).0.iter().map(|e| e.seq).collect();
                if have == vec![s1 as u64, s2] {
                    break;
                }
                assert!(std::time::Instant::now() < end, "the node's bus has {have:?}, want [{s1}, {s2}]");
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        })
        .await;
    }

    /// A quiet topic's resume gets no false gap after other topics' rows were trimmed, a resume below its own
    /// topic's mark gets a gap.
    /// Kills: no mark written; `<` for `<=` against the mark; keeping the bus-wide `min(seq)` gap.
    #[tokio::test(flavor = "multi_thread")]
    async fn pg_quiet_topic_resume_has_no_false_gap() {
        with_scratch_db(bounds(1 << 30, 5), |pg, _url| async move {
            let t = &pg.event_transport;
            let q1 = t.publish("pgev/q", "q1", "{}", None);
            let q2 = t.publish("pgev/q", "q2", "{}", None);
            let t1 = t.publish("pgev/t", "t1", "{}", None);
            let _x1 = t.publish("pgev/x", "x1", "{}", None);
            let _t2 = t.publish("pgev/t", "t2", "{}", None);
            let _x2 = t.publish("pgev/x", "x2", "{}", None);
            let t3 = t.publish("pgev/t", "t3", "{}", None);
            for i in 0..10 {
                t.publish("pgev/flood", &format!("f{i}"), "{}", None);
            }
            // Q's own events are gone (cap 5), and so are the others'.
            let (rows, gap) = t.replay("pgev/q", q2, 256, 1 << 20);
            assert_eq!((rows.len(), gap), (0, false), "a cursor at the topic's own last event: no gap");
            let (rows, gap) = t.replay("pgev/q", q1, 256, 1 << 20);
            assert!(rows.is_empty() && gap, "one Q event after the cursor was trimmed: a gap");
            assert!(!t.replay("pgev/q", 0, 256, 1 << 20).1, "no cursor, no gap");
            assert!(!t.replay("pgev/never", q1, 256, 1 << 20).1, "a topic that never lost a row has no gap");
            // T lost t1..t3, interleaved with X's rows.
            assert!(t3 - q2 > 3, "the fixture interleaves another topic ({q2}..{t3})");
            assert!(t.replay("pgev/t", q2, 256, 1 << 20).1, "T lost rows after the cursor: a gap");
            assert!(t.replay("pgev/t", t1, 256, 1 << 20).1, "never silence for a cursor below a trimmed row");
            assert!(!t.replay("pgev/t", t3, 256, 1 << 20).1);
        })
        .await;
    }

    /// bob reads `t`; alice narrows it, publishes events he cannot read, and restores his read; the log then
    /// trims past them. He resumes at the restore. The gap names no count: the trimmed rows of `t` include
    /// ones published while he was shut out, and a number would tell him how many (ADR-0169).
    /// Kills: a replay gap that reports the topic's trimmed rows or the marks-floor distance.
    #[tokio::test(flavor = "multi_thread")]
    async fn pg_a_resume_gap_after_a_narrow_and_restore_names_no_count() {
        use crate::tests::replay_floor_tests::{parse_mark, policy, Cur, Fx, FLOOR};
        with_scratch_db(bounds(1 << 30, 12), |pg, _url| async move {
            let exec = crate::wasm_exec::WasmtimeExecutor::new(pg.store.clone()).expect("executor");
            let bus = exec.event_bus();
            bus.set_transport(pg.event_transport.clone());
            let fx = Fx::over(pg.store.clone(), Arc::new(exec), bus, false);
            let t = fx.p("gap1");
            let noise = fx.p("noise");
            let readable = format!(r#"{{"k":"v",{}"#, &policy(&["owner", "sub:bob"], false)[1..]);
            fx.must_put(&fx.alice, &t, &readable).await;
            fx.must_put(&fx.alice, &t, &policy(&["owner"], false)).await;
            for i in 0..8 {
                fx.publish(&t, &format!("HIDDEN{i}"));
            }
            fx.must_put(&fx.alice, &t, &readable).await;
            let restore = parse_mark(fx.stored(&t).get(FLOOR).and_then(|v| v.as_str()).expect("the restore's mark")).1;
            // Other topics' rows between the restore and t's next event, so a distance over the sequence
            // cannot pass for a count of t's own rows.
            for i in 0..20 {
                fx.publish(&noise, &format!("n{i}"));
            }
            fx.publish(&t, "AFTER");
            for i in 0..20 {
                fx.publish(&noise, &format!("m{i}"));
            }
            let s = fx.sse(&fx.bob, &t, Cur::Header(restore), "event: gap").await;
            let gaps = s.gaps();
            assert_eq!(gaps.len(), 1, "control: the resume past trimmed rows is told with one gap: {}", s.text);
            assert!(!s.text.contains("HIDDEN"), "an event published while bob was shut out reached him: {}", s.text);
            let v: serde_json::Value = serde_json::from_str(&gaps[0].data).expect("gap data is JSON");
            assert!(
                v.get("missed").is_none(),
                "the gap counts rows trimmed while bob could not read t: {}",
                gaps[0].data
            );
        })
        .await;
    }

    /// A resume gaps for its own topic's trimmed rows and replays the retained ones; a topic with no trimmed
    /// rows does not gap.
    #[tokio::test(flavor = "multi_thread")]
    async fn pg_replay_signals_a_gap_for_rows_the_bound_removed() {
        with_scratch_db(bounds(1 << 30, 3), |pg, _url| async move {
            let t = &pg.event_transport;
            let a: Vec<u64> = (0..5).map(|i| t.publish("pgev/a", &format!("e{i}"), "{}", None)).collect();
            let b: Vec<u64> = (0..2).map(|i| t.publish("pgev/b", &format!("o{i}"), "{}", None)).collect();
            let (rows, gap) = t.replay("pgev/a", a[0], 256, 1 << 20);
            assert_eq!(rows.iter().map(|e| e.seq).collect::<Vec<_>>(), vec![a[4]]);
            assert!(gap, "a1..a3 were trimmed: a gap");
            assert!(!t.replay("pgev/a", a[4], 256, 1 << 20).1);
            assert!(!t.replay("pgev/a", 0, 256, 1 << 20).1);
            assert!(!t.replay("pgev/b", b[0] - 1, 256, 1 << 20).1, "B lost nothing");
            assert!(!t.replay("pgev/gone", a[0], 256, 1 << 20).1, "a topic that never had a row has no gap");
        })
        .await;
    }

    /// The marks are bounded by the row cap and fold toward a gap: the lowest-seq marks fold into the floor,
    /// the floor is the highest folded seq, and a cursor below the floor gaps on every topic.
    /// Kills: folding the highest marks; the floor not raised; `n_marks` drift; unbounded marks.
    #[tokio::test(flavor = "multi_thread")]
    async fn pg_marks_are_bounded_and_fold_toward_a_gap() {
        with_scratch_db(bounds(1 << 30, 8), |pg, url| async move {
            let mut c = conn(&url).await;
            let mut seqs: Vec<u64> = Vec::new();
            for i in 0..40usize {
                seqs.push(pg.event_transport.publish(&format!("pgev/m{i}"), "e", "{}", None));
                let trimmed: Vec<u64> = seqs[..(i + 1).saturating_sub(8)].to_vec();
                let marks = mark_seqs(&mut c).await;
                let l = ledger(&mut c).await;
                assert!(marks.len() <= 8, "publish {i}: {} marks against a cap of 8", marks.len());
                assert_eq!(marks.len() as i64, l.n_marks, "publish {i}: n_marks matches the table");
                let folded: Vec<u64> = trimmed.iter().copied().filter(|s| !marks.contains(s)).collect();
                assert_eq!(
                    l.floor as u64,
                    folded.iter().copied().max().unwrap_or(0),
                    "publish {i}: the floor is the highest folded seq"
                );
                let want: Vec<u64> = trimmed.iter().copied().filter(|s| *s as i64 > l.floor).collect();
                assert_eq!(marks, want, "publish {i}: the marks kept are the highest-seq ones");
            }
            let l = ledger(&mut c).await;
            assert!(l.floor > 0, "40 topics against a cap of 8 must have folded");
            let t = &pg.event_transport;
            // A folded topic: a cursor at its own event is below the floor, so it gaps.
            let gap = t.replay("pgev/m0", seqs[0], 256, 1 << 20).1;
            assert!(gap, "a resume below the floor is told of a gap");
            // A topic that never existed gaps below the floor too, and not at or above it.
            assert!(t.replay("pgev/never", seqs[3], 256, 1 << 20).1);
            assert!(!t.replay("pgev/never", l.floor as u64, 256, 1 << 20).1);
            // A topic still holding its mark: cursor at its trimmed event, no gap.
            assert!(!t.replay("pgev/m30", seqs[30], 256, 1 << 20).1);
        })
        .await;
    }

    /// ADR-0156: a gap is decided by rows after the topic's last `onDelete`, whether or not the replay bounds cut
    /// the rows before it. The cursor is an earlier incarnation's event.
    /// Kills: the count taking rows at or before the deletion (the first assertion); a bound that ignores the
    /// cursor being above it.
    #[tokio::test(flavor = "multi_thread")]
    async fn pg_replay_gap_starts_after_the_topics_last_delete() {
        with_scratch_db(bounds(1 << 30, 100), |pg, _url| async move {
            let t = &pg.event_transport;
            let a: Vec<u64> =
                (0..3).map(|i| t.publish("pgev/del", "onChange", &format!("{{\"a\":{i}}}"), None)).collect();
            t.publish("pgev/del", "onDelete", "{}", None);
            let m: Vec<u64> =
                (0..3).map(|i| t.publish("pgev/del", "onChange", &format!("{{\"m\":{i}}}"), None)).collect();
            assert!(!t.replay("pgev/del", a[0], 256, 1 << 20).1, "the earlier incarnation's rows are not a gap");
            // Replay bounded to 2 rows: only the one post-delete row it cuts is missed, never alice's.
            let (rows, gap) = t.replay("pgev/del", a[0], 2, 1 << 20);
            assert_eq!(rows.iter().map(|e| e.seq).collect::<Vec<_>>(), vec![m[1], m[2]]);
            assert!(gap, "the post-delete row the bound cut is a gap");
            assert!(t.replay("pgev/del", a[0], 1, 1 << 20).1);
            // Guard (passes before the fix): a cursor already past the deletion is unaffected.
            assert!(t.replay("pgev/del", m[0], 1, 1 << 20).1);
            assert!(!t.replay("pgev/del", m[0], 256, 1 << 20).1);
        })
        .await;
    }

    /// ADR-0156: the floor survives the trimming of the `onDelete` row itself (the prune mark keeps it), and
    /// rows trimmed after the deletion still gap.
    /// Pins: once the `onDelete` row is trimmed, a cursor from the earlier incarnation still gets no gap for
    /// that incarnation's rows, and does get one when rows after the deletion are trimmed.
    #[tokio::test(flavor = "multi_thread")]
    async fn pg_replay_gap_keeps_the_delete_floor_after_the_delete_row_is_trimmed() {
        with_scratch_db(bounds(1 << 30, 4), |pg, url| async move {
            let t = &pg.event_transport;
            let a: Vec<u64> =
                (0..2).map(|i| t.publish("pgev/trim", "onChange", &format!("{{\"a\":{i}}}"), None)).collect();
            let del = t.publish("pgev/trim", "onDelete", "{}", None);
            let m: Vec<u64> =
                (0..4).map(|i| t.publish("pgev/trim", "onChange", &format!("{{\"m\":{i}}}"), None)).collect();
            let mut c = conn(&url).await;
            assert!(!retained_seqs(&mut c).await.contains(&del), "the onDelete row was trimmed (setup)");
            assert_eq!(retained_seqs(&mut c).await, m, "only the topic's post-delete rows remain (setup)");
            // Nothing after the deletion was trimmed yet: alice's trimmed rows are not mallory's gap.
            assert!(!t.replay("pgev/trim", a[0], 256, 1 << 20).1);
            // Two more rows push m[0], m[1] out: a gap for the topic's own trimmed rows, none for alice's.
            let n: Vec<u64> =
                (0..2).map(|i| t.publish("pgev/trim", "onChange", &format!("{{\"n\":{i}}}"), None)).collect();
            assert_eq!(retained_seqs(&mut c).await, vec![m[2], m[3], n[0], n[1]], "setup");
            assert!(t.replay("pgev/trim", a[0], 256, 1 << 20).1, "m0 and m1 were trimmed after the deletion: a gap");
            // Guard (passes before the fix): a cursor past the trimmed delete sees only later trims.
            assert!(t.replay("pgev/trim", m[0], 256, 1 << 20).1, "m1 was trimmed after the cursor: a gap");
        })
        .await;
    }

    /// ADR-0156: rows trimmed before the deletion, while the `onDelete` row is still in the log, are not the
    /// re-creator's gap; the prune mark sits above the cursor but below the deletion.
    /// Kills: a mark compared against the cursor instead of the deletion floor (`after.max(del_floor)`); a count
    /// that takes rows at or before the deletion.
    #[tokio::test(flavor = "multi_thread")]
    async fn pg_replay_gap_ignores_rows_trimmed_before_a_retained_delete() {
        with_scratch_db(bounds(1 << 30, 4), |pg, url| async move {
            let t = &pg.event_transport;
            let a: Vec<u64> =
                (0..3).map(|i| t.publish("pgev/pre", "onChange", &format!("{{\"a\":{i}}}"), None)).collect();
            let del = t.publish("pgev/pre", "onDelete", "{}", None);
            let m: Vec<u64> =
                (0..2).map(|i| t.publish("pgev/pre", "onChange", &format!("{{\"m\":{i}}}"), None)).collect();
            let mut c = conn(&url).await;
            assert_eq!(
                retained_seqs(&mut c).await,
                vec![a[2], del, m[0], m[1]],
                "a0 and a1 were trimmed, the delete is kept (setup)"
            );
            let (rows, gap) = t.replay("pgev/pre", a[0], 256, 1 << 20);
            assert_eq!(rows.iter().map(|e| e.seq).collect::<Vec<_>>(), vec![m[0], m[1]]);
            assert!(!gap, "only the earlier incarnation's rows were trimmed: no gap");
        })
        .await;
    }

    /// ADR-0156: another topic's rows interleaved around the trimmed `onDelete` are not the re-creator's gap, and
    /// the mark restarts at the deletion (the rows trimmed before it are not carried over).
    /// Pins: with another topic's rows between the deletion and the topic's next row, a trimmed post-deletion
    /// row still gaps a cursor from the earlier incarnation.
    #[tokio::test(flavor = "multi_thread")]
    async fn pg_replay_gap_ignores_another_topic_interleaved_around_the_delete() {
        with_scratch_db(bounds(1 << 30, 3), |pg, _url| async move {
            let t = &pg.event_transport;
            let a0 = t.publish("pgev/il", "onChange", "{}", None);
            let _a1 = t.publish("pgev/il", "onChange", "{}", None);
            let del = t.publish("pgev/il", "onDelete", "{}", None);
            for _ in 0..3 {
                t.publish("pgev/other", "onChange", "{}", None);
            }
            let m0 = t.publish("pgev/il", "onChange", "{}", None);
            for _ in 0..3 {
                t.publish("pgev/other", "onChange", "{}", None);
            }
            assert!(m0 - del >= 4, "the fixture interleaves the other topic ({del}..{m0})");
            // Only m0 is the re-creator's trimmed row; a0, a1 and the delete are the earlier incarnation's.
            assert!(t.replay("pgev/il", a0, 256, 1 << 20).1, "m0 was trimmed after the deletion: a gap");
        })
        .await;
    }

    /// ADR-0156: with the marks floor above the deletion, a cursor from the earlier incarnation still gaps, and the
    /// prune mark's `del_seq` keeps the deletion known after the delete row is trimmed.
    /// Pins: a marks floor above the deletion does not hide the topic's own trimmed post-deletion row.
    #[tokio::test(flavor = "multi_thread")]
    async fn pg_replay_gap_holds_when_the_floor_is_above_the_delete() {
        with_scratch_db(bounds(1 << 30, 3), |pg, url| async move {
            let t = &pg.event_transport;
            let a0 = t.publish("pgev/fl", "onChange", "{}", None);
            let _a1 = t.publish("pgev/fl", "onChange", "{}", None);
            let del = t.publish("pgev/fl", "onDelete", "{}", None);
            let x: Vec<u64> = (0..3).map(|_| t.publish("pgev/x", "e", "{}", None)).collect();
            let m0 = t.publish("pgev/fl", "onChange", "{}", None);
            // More topics: the marks (cap 3) overflow and the lowest, X's, folds into the floor.
            for k in 0..5 {
                t.publish(&format!("pgev/f{k}"), "e", "{}", None);
            }
            let mut c = conn(&url).await;
            let floor = ledger(&mut c).await.floor as u64;
            assert_eq!(floor, x[2], "setup: X's mark folded; the floor is above the deletion ({del})");
            assert!(mark_seqs(&mut c).await.contains(&m0), "setup: the topic's own mark is retained");
            // m0 was trimmed after the deletion, and the floor sits above the cursor.
            assert!(t.replay("pgev/fl", a0, 256, 1 << 20).1);
        })
        .await;
    }

    /// A reset empties the log and the marks, keeps the seq rising, and tells a pre-reset cursor of a gap.
    /// Kills: a wipe that leaves the ledger (a stale byte total would trim, or disagree with the rows).
    #[tokio::test(flavor = "multi_thread")]
    async fn pg_wipe_resets_the_ledger_and_gives_a_gap() {
        with_scratch_db(bounds(100_000, 100), |pg, url| async move {
            let mut c = conn(&url).await;
            let t = &pg.event_transport;
            let a1 = t.publish("pgev/w", "a1", &"a".repeat(40_000), None);
            let a2 = t.publish("pgev/w", "a2", &"a".repeat(40_000), None);
            let a3 = t.publish("pgev/w", "a3", &"a".repeat(40_000), None);
            assert!(!retained_seqs(&mut c).await.contains(&a1), "the fixture trimmed");
            pg.store.wipe_all().expect("wipe");
            assert_eq!(log_totals(&mut c).await, (0, 0));
            assert!(mark_seqs(&mut c).await.is_empty(), "the marks are cleared");
            let (rows, gap) = t.replay("pgev/w", a2, 256, 1 << 20);
            assert!(rows.is_empty() && gap, "a pre-reset cursor learns of the reset as a gap");
            let (rows, gap) = t.replay("pgev/w", a3, 256, 1 << 20);
            assert!(rows.is_empty() && gap, "a cursor at the NEWEST pre-reset event is told of the reset too");
            let l = ledger(&mut c).await;
            assert_eq!((l.bytes, l.n_rows, l.n_marks), (0, 0, 0));
            let fresh = t.publish("pgev/w", "fresh", &"f".repeat(50_000), None);
            assert!(fresh > a3, "the seq survives a reset");
            assert_eq!(retained_seqs(&mut c).await, vec![fresh], "the first publish after a reset trims nothing");
            let l = ledger(&mut c).await;
            assert_eq!((l.bytes, l.n_rows), (charge("pgev/w", "fresh", &"f".repeat(50_000)), 1));
            let (rows, gap) = t.replay("pgev/w", a2, 256, 1 << 20);
            assert_eq!(rows.len(), 1);
            assert!(gap, "still a gap for a cursor from before the reset");
            assert!(!t.replay("pgev/w", fresh, 256, 1 << 20).1, "a cursor from after the reset has none");
        })
        .await;
    }

    /// restact#669: a reset is a gap to a peer node as well, even one caught up to the newest event: its
    /// drain cursor equals the newest pre-reset seq, and the reset must still raise `trimmed_to` above it.
    /// Kills: `reset_at = max(seq)` (a peer at the newest seq sees `trimmed_to == last_seen`).
    #[tokio::test(flavor = "multi_thread")]
    async fn pg_wipe_signals_a_gap_to_a_peer_caught_up_to_the_newest_event() {
        with_scratch_db_nodes(2, bounds(1 << 30, 100), |pg, url| async move {
            let t = &pg.event_transport;
            let bus = EventBus::new();
            let topic = "pgev/wp";
            let (_r, mut rx, _) = bus.subscribe_with_gap(topic, 0);
            let mut tap = bus.tap_subscribe();
            let pool = pg.event_transport.backend.pool();
            let mut last_seen = 0i64;
            let newest =
                *(0..3).map(|i| t.publish(topic, &format!("e{i}"), "{}", None)).collect::<Vec<_>>().last().unwrap();
            deliver_since(&pool, &bus, &mut last_seen).await;
            assert_eq!(last_seen, newest as i64, "the peer is caught up to the newest event");
            let (gap, seen) = drain(&mut rx, newest).await;
            assert!(!gap && seen.len() == 3, "nothing has been trimmed yet ({seen:?})");
            // A reset on another node.
            let other = node(&url, bounds(1 << 30, 100));
            other.store.wipe_all().expect("wipe");
            deliver_since(&pool, &bus, &mut last_seen).await;
            assert!(
                rx.try_recv().is_ok_and(|ev| ev.name == "gap"),
                "a peer caught up to the newest pre-reset event must be told of the reset, with the log still empty"
            );
            let after = t.publish(topic, "after", "{}", None);
            deliver_since(&pool, &bus, &mut last_seen).await;
            assert_eq!(drain(&mut rx, after).await, (false, vec![after]), "told once, and then the next event arrives");
            let (gap, _) = drain(&mut tap, after).await;
            assert!(gap, "and so is the subscription tap");
        })
        .await;
    }

    /// restact#669: the publish takes the ledger lock BEFORE the INSERT allocates a seq, so seq order is
    /// commit order. While another session holds the lock, a publish must not have touched the sequence.
    /// Kills: lock-after-INSERT (the sequence moves while the publish waits); no `FOR UPDATE`.
    #[tokio::test(flavor = "multi_thread")]
    async fn pg_publish_takes_the_ledger_lock_before_allocating_a_seq_681() {
        scratch(|url| async move {
            let pg = node(&url, bounds(1 << 30, 100_000));
            let mut holder = conn(&url).await;
            let mut probe = conn(&url).await;
            let first = pg.event_transport.publish("pgev/lock", "first", "{}", None);
            let before = seq_state(&mut probe).await;
            assert_eq!(before.0, first as i64);
            let mut tx = holder.begin().await.expect("begin");
            sqlx::query("SELECT 1 FROM event_log_ledger WHERE id = 1 FOR UPDATE")
                .execute(&mut *tx)
                .await
                .expect("lock the ledger");
            let t = pg.event_transport.clone();
            let h = std::thread::spawn(move || t.publish("pgev/lock", "second", "{}", None));
            let waited = crate::pg::test_support::waits_on_held_rows(&mut tx, || h.is_finished()).await;
            assert_eq!(waited, Some(true), "the publish must wait for the ledger lock (the intercept)");
            assert_eq!(
                seq_state(&mut probe).await,
                before,
                "the publish allocated a seq before it held the ledger lock"
            );
            tx.commit().await.expect("release");
            let second = tokio::task::spawn_blocking(move || h.join().expect("publisher")).await.expect("join");
            assert!(second > first);
        })
        .await;
    }

    /// The sweep asks whether a retained row at or under a path has a seq within a bound: the exact topic and
    /// the topics below it, never a sibling that shares the prefix.
    /// Kills: a `LIKE 'path%'` match (`t/ab` under `t/a`); a bound ignored; a trimmed row still counted.
    #[tokio::test(flavor = "multi_thread")]
    async fn pg_retains_under_matches_the_subtree_within_the_bound() {
        scratch(|url| async move {
            let pg = node(&url, bounds(1 << 30, 3));
            let t = pg.event_transport.clone();
            let s1 = t.publish("ru/a/x", "n", "{}", None);
            let s2 = t.publish("ru/ab", "n", "{}", None);
            let ask = |p: &'static str, b: u64| {
                let t = t.clone();
                async move { tokio::task::spawn_blocking(move || t.retains_under(p, b)).await.expect("join") }
            };
            assert_eq!(ask("ru/a", s1).await, Some(true), "a row below the path within the bound");
            assert_eq!(ask("ru/a", s1 - 1).await, Some(false), "past the bound");
            assert_eq!(ask("ru/ab", s2).await, Some(true), "the exact topic");
            assert_eq!(ask("ru/a", s2).await, Some(true), "ru/a/x is still within a larger bound");
            assert_eq!(ask("ru/ab/c", u64::MAX).await, Some(false), "no row under a longer path");
            assert_eq!(ask("ru", s2).await, Some(true), "any depth below");
            assert_eq!(ask("r", u64::MAX).await, Some(false), "a bare prefix of the first segment is not a path");
            // Trim ru/a/x out of the log (3 rows kept).
            for i in 0..3 {
                t.publish("ru/other", "n", &format!("{{\"i\":{i}}}"), None);
            }
            assert_eq!(ask("ru/a", u64::MAX).await, Some(false), "a trimmed row is not retained");
        })
        .await;
    }

    /// A topic far past the btree row limit still logs, and the range lookup tells paths apart that share the
    /// whole 512-character index prefix. The segment is random, since a repetitive one compresses inline and fits
    /// even a full-topic index. Kills: an index over the full topic (the append fails, seq 0); a lookup that stops
    /// at the prefix.
    #[tokio::test(flavor = "multi_thread")]
    async fn pg_long_topics_log_and_are_told_apart_past_the_index_prefix() {
        scratch(|url| async move {
            let pg = node(&url, bounds(1 << 30, 100));
            let t = pg.event_transport.clone();
            let mut x: u64 = 0x9E37_79B9_7F4A_7C15;
            let alnum = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789";
            let seg: String = (0..2687)
                .map(|_| {
                    x ^= x << 13;
                    x ^= x >> 7;
                    x ^= x << 17;
                    alnum[(x % 62) as usize] as char
                })
                .collect();
            let base = format!("lt/{seg}");
            let child = format!("{base}/x");
            let sib = format!("{base}y");
            let s1 = t.publish(&child, "n", "{}", None);
            assert!(s1 > 0, "a topic of {} bytes is logged", child.len());
            let s2 = t.publish(&sib, "n", "{}", None);
            let ask = |p: String, b: u64| {
                let t = t.clone();
                async move { tokio::task::spawn_blocking(move || t.retains_under(&p, b)).await.expect("join") }
            };
            assert_eq!(ask(base.clone(), s1).await, Some(true), "the child is under the path");
            assert_eq!(ask(base.clone(), s1 - 1).await, Some(false), "past the bound");
            assert_eq!(ask(sib.clone(), s2).await, Some(true), "the exact topic");
            assert_eq!(
                ask(format!("{base}z"), u64::MAX).await,
                Some(false),
                "a sibling that shares the prefix is not under it"
            );
            assert_eq!(ask(child.clone(), u64::MAX).await, Some(true));
            assert_eq!(ask(format!("{child}/deeper"), u64::MAX).await, Some(false));
        })
        .await;
    }

    /// `sweep_once` over a PostgreSQL log: a tombstone stays while a retained row at or under its path is at or
    /// below its mark, goes once the log trims that row, and a path with no row goes at once (a host with events
    /// off, whose mark sits above rows other paths left). A tombstone of another epoch stays while any row is
    /// under its path. Kills: a sweep that ignores the log's rows; one that removes by the ledger alone.
    #[tokio::test(flavor = "multi_thread")]
    async fn pg_sweep_keeps_a_tombstone_while_a_row_under_its_path_is_retained() {
        scratch(|url| async move {
            let pg = node(&url, bounds(1 << 30, 4));
            let bus = Arc::new(EventBus::new());
            bus.set_transport(pg.event_transport.clone());
            let store = pg.store.clone();
            let t = pg.event_transport.clone();
            let epoch = bus.floor_basis().expect("basis").0;
            let row = t.publish("sw/a/x", "n", "{}", None);
            t.publish("sw/f/x", "n", "{}", None);
            t.publish("sw/other", "n", "{}", None);
            let head = t.publish("sw/other", "n", "{}", None);
            let mark = |key: &str, e: &str, seq: u64| {
                let mut a = crate::store::Attrs::new();
                crate::replay_floor::stamp(&mut a, &(e.to_string(), seq));
                store.put_attrs(key, &a).expect("seed");
            };
            let has = |key: &str| store.get_attrs(key).expect("read").contains_key(crate::replay_floor::ATTR);
            mark("@replay-floor/sw/a", &epoch, head);
            mark("@replay-floor/sw/off", &epoch, head);
            mark("@replay-floor/sw/f", "other-epoch", 1);
            mark("@replay-floor/sw/g", "other-epoch", 1);
            let sweep = || {
                let (store, bus) = (store.clone(), bus.clone());
                async move {
                    tokio::task::spawn_blocking(move || {
                        let coord = crate::coordinator::InProcessCoordinator::new(store.clone()).expect("coordinator");
                        crate::replay_floor::sweep_once(&*store, &bus, &coord);
                    })
                    .await
                    .expect("join")
                }
            };
            sweep().await;
            assert!(has("@replay-floor/sw/a"), "a retained row {row} under it is at or below its mark");
            assert!(!has("@replay-floor/sw/off"), "no row under the path: removed though the log holds rows");
            assert!(has("@replay-floor/sw/f"), "another epoch's tombstone stays while any row is under its path");
            assert!(!has("@replay-floor/sw/g"), "...and goes when none is");
            for i in 0..4 {
                t.publish("sw/other", "n", &format!("{{\"i\":{i}}}"), None);
            }
            sweep().await;
            assert!(!has("@replay-floor/sw/a"), "the log trimmed the row, so nothing under the path remains");
        })
        .await;
    }

    /// restact#669: the function pins its `search_path`.
    /// Kills: a function without `SET search_path`.
    #[tokio::test(flavor = "multi_thread")]
    async fn pg_append_function_pins_search_path() {
        scratch(|url| async move {
            let _pg = node(&url, bounds(1 << 30, 100));
            let mut c = conn(&url).await;
            let cfg: Option<Vec<String>> =
                sqlx::query_scalar("SELECT proconfig FROM pg_proc WHERE proname = 'restact_event_append'")
                    .fetch_one(&mut c)
                    .await
                    .expect("pg_proc");
            assert!(
                cfg.unwrap_or_default().iter().any(|x| x.starts_with("search_path=")),
                "restact_event_append must set its own search_path"
            );
        })
        .await;
    }

    /// restact#669: a missing ledger row is an error, not a silent insert that skips every bound.
    /// Kills: no `IF NOT FOUND THEN RAISE` after the ledger lock.
    #[tokio::test(flavor = "multi_thread")]
    async fn pg_append_function_refuses_a_missing_ledger_row() {
        scratch(|url| async move {
            let pg = node(&url, bounds(1 << 30, 100));
            let mut c = conn(&url).await;
            assert!(pg.event_transport.publish("pgev/nl", "ok", "{}", None) > 0);
            sqlx::query("DELETE FROM event_log_ledger").execute(&mut c).await.expect("remove the ledger row");
            let r = sqlx::query(
                "SELECT restact_event_append('pgev/nl', 'x', '{}', 0, 70, sha256(convert_to('pgev/nl', 'UTF8')), 1073741824, 100, NULL)",
            )
            .execute(&mut c)
            .await;
            assert!(r.is_err(), "a missing ledger row must raise");
            assert_eq!(log_totals(&mut c).await.1, 1, "and nothing was inserted");
        })
        .await;
    }

    // ---- restact#683: one claim cursor per subscription ---------------------------------------------------

    fn sub_rec(id: &str, topic: &str) -> crate::store::RegistrationRecord {
        crate::store::RegistrationRecord {
            target_owner: None,
            id: id.into(),
            kind: "subscription".into(),
            owner: "alice".into(),
            target: "root:act".into(),
            interval_seconds: None,
            topic: Some(topic.into()),
            event: None,
            created_at_unix: 1_700_000_000,
            last_fired_unix: 0,
            grant: None,
            outcome: Default::default(),
        }
    }

    fn claim(pg: &crate::pg::PgBackends, id: &str, seq: u64) -> bool {
        pg.coordinator.claim_subscription_fire(id, seq)
    }

    async fn reg_rows(c: &mut sqlx::PgConnection) -> Vec<(String, String, i64)> {
        sqlx::query_as("SELECT id, record::text, last_fired_unix FROM registrations ORDER BY id")
            .fetch_all(c)
            .await
            .expect("rows")
    }

    /// The subscription's claim cursor, or `None` when it has no row.
    async fn cursor(c: &mut sqlx::PgConnection, id: &str) -> Option<i64> {
        sqlx::query_scalar("SELECT seq FROM subscription_cursors WHERE sub_id = $1")
            .bind(id)
            .fetch_optional(c)
            .await
            .expect("subscription_cursors must exist")
    }

    async fn count_cursors(c: &mut sqlx::PgConnection) -> i64 {
        sqlx::query_scalar("SELECT count(*) FROM subscription_cursors")
            .fetch_one(c)
            .await
            .expect("subscription_cursors must exist")
    }

    async fn table_exists(c: &mut sqlx::PgConnection, name: &str) -> bool {
        let r: Option<String> =
            sqlx::query_scalar("SELECT to_regclass($1)::text").bind(name).fetch_one(c).await.expect("to_regclass");
        r.is_some()
    }

    pub(in crate::pg) fn big_bounds() -> EventLogBounds {
        bounds(1 << 30, 100_000)
    }

    /// A claim advances the subscription's one cursor: it wins only when the cursor was below the event's seq,
    /// so a seq at or below the cursor loses, and the state is one row per subscription.
    /// Kills: `<` for `<=`; the `seq <` predicate dropped (a lower seq wins); per-pair rows (an earlier seq
    /// still wins, the count is 4); one cursor shared by every subscription; a missing `sub_id` filter.
    #[tokio::test(flavor = "multi_thread")]
    async fn pg_subscription_claim_advances_one_cursor() {
        with_scratch_db(big_bounds(), |pg, url| async move {
            let mut c = conn(&url).await;
            pg.store.put_registration(&sub_rec("s683a", "pgev/c1")).expect("put S1");
            pg.store.put_registration(&sub_rec("s683b", "pgev/c1")).expect("put S2");
            assert!(claim(&pg, "s683a", 10), "the first claim above the cursor wins");
            assert!(!claim(&pg, "s683a", 10), "the same event is never claimed twice");
            assert!(!claim(&pg, "s683a", 5), "an earlier event loses once a later one is decided");
            assert!(claim(&pg, "s683a", 11), "a later event wins");
            assert!(claim(&pg, "s683b", 5), "another subscription's cursor is its own");
            assert_eq!(cursor(&mut c, "s683a").await, Some(11));
            assert_eq!(cursor(&mut c, "s683b").await, Some(5));
            assert_eq!(count_cursors(&mut c).await, 2);
        })
        .await;
    }

    /// Sixteen claimers on two nodes race for each seq: exactly one wins every seq, and the cursor ends at the
    /// highest.
    /// Kills: a read-then-write claim in two statements; a node-local cache; an error path that returns true.
    #[tokio::test(flavor = "multi_thread")]
    async fn pg_subscription_claim_has_one_winner_across_two_nodes() {
        const ROUNDS: usize = 200;
        scratch_nodes(2, |url| async move {
            let (a, b) = (node(&url, big_bounds()), node(&url, big_bounds()));
            a.store.put_registration(&sub_rec("s683w", "pgev/c2")).expect("put");
            let coords: Vec<_> =
                (0..16).map(|i| if i % 2 == 0 { a.coordinator.clone() } else { b.coordinator.clone() }).collect();
            let barrier = Arc::new(std::sync::Barrier::new(16));
            let wins: Vec<Vec<bool>> = tokio::task::spawn_blocking(move || {
                let hs: Vec<_> = coords
                    .into_iter()
                    .map(|co| {
                        let barrier = barrier.clone();
                        std::thread::spawn(move || {
                            (1..=ROUNDS)
                                .map(|seq| {
                                    barrier.wait();
                                    co.claim_subscription_fire("s683w", seq as u64)
                                })
                                .collect::<Vec<bool>>()
                        })
                    })
                    .collect();
                hs.into_iter().map(|h| h.join().expect("claimer")).collect()
            })
            .await
            .expect("claimers");
            for seq in 0..ROUNDS {
                let n = wins.iter().filter(|w| w[seq]).count();
                assert_eq!(n, 1, "seq {} was won {n} times", seq + 1);
            }
            let mut c = conn(&url).await;
            assert_eq!(
                cursor(&mut c, "s683w").await,
                Some(ROUNDS as i64),
                "the cursor ends at the highest decided seq"
            );
        })
        .await;
    }

    /// restact#691: the batched claim gives each id the single claim's answer, in the caller's order: a cursor
    /// below the seq wins, one at it loses, a live subscription with no cursor row wins through the insert arm,
    /// and an id that is no live subscription loses and leaves no row.
    /// Kills: a batch that answers in the database's row order; the insert arm dropped; the
    /// `kind`/`registrations` filter dropped. (Dropping the presence check is not caught here: the insert arm's
    /// `ON CONFLICT … WHERE seq <` still refuses an at-seq cursor. The check keeps the common losing path out of
    /// a transaction.)
    #[tokio::test(flavor = "multi_thread")]
    async fn pg_batched_subscription_claim_matches_the_single_claim() {
        with_scratch_db(big_bounds(), |pg, url| async move {
            let mut c = conn(&url).await;
            for id in ["s691a", "s691b", "s691c"] {
                pg.store.put_registration(&sub_rec(id, "pgev/c691")).expect("put");
            }
            assert!(claim(&pg, "s691b", 9), "setup: b's cursor at 9");
            sqlx::query("DELETE FROM subscription_cursors WHERE sub_id = 's691c'")
                .execute(&mut c)
                .await
                .expect("delete");
            let won = pg.coordinator.claim_subscription_fires(&["s691c", "nope", "s691b", "s691a"], 9);
            assert_eq!(won, vec![true, false, false, true]);
            assert_eq!(cursor(&mut c, "s691a").await, Some(9));
            assert_eq!(cursor(&mut c, "s691c").await, Some(9), "the insert arm created c's cursor");
            assert_eq!(cursor(&mut c, "nope").await, None, "no row for a non-subscription");
            assert_eq!(
                pg.coordinator.claim_subscription_fires(&["s691a", "s691b", "s691c"], 9),
                vec![false, false, false],
                "a decided event is never claimed twice"
            );
            assert!(pg.coordinator.claim_subscription_fires(&[], 10).is_empty());
        })
        .await;
    }

    /// The topic claim's answer for each state of the log: an event before the topic's delete is refused, whether
    /// the delete row is retained or only its prune mark is, and an event after it, on a topic never deleted or on
    /// one only trimmed is won. Every decided cursor moves, so nothing is claimed twice, and an id with no cursor
    /// row gets the same answer through the insert arm.
    #[tokio::test(flavor = "multi_thread")]
    async fn pg_topic_claim_answers_by_the_log() {
        use crate::coordinator::Claim::{Lost, Refused, Won};
        with_scratch_db(bounds(1 << 30, 6), |pg, url| async move {
            let mut c = conn(&url).await;
            let t = &pg.event_transport;
            for id in ["s1339a", "s1339b", "s1339n"] {
                pg.store.put_registration(&sub_rec(id, "pgev/c1339")).expect("put");
            }
            let on = |ids: &[&str], seq: u64, topic: &str| pg.coordinator.claim_subscription_fires_on(ids, seq, topic);
            let plain = t.publish("pgev/plain", "onChange", "{}", None);
            assert_eq!(on(&["s1339a"], plain, "pgev/plain"), [Won], "no delete");

            let before = t.publish("pgev/c1339", "onChange", "{}", None);
            let del = t.publish("pgev/c1339", "onDelete", "{}", None);
            sqlx::query("DELETE FROM subscription_cursors WHERE sub_id = 's1339n'")
                .execute(&mut c)
                .await
                .expect("delete");
            assert_eq!(
                on(&["s1339n", "nope", "s1339a"], before, "pgev/c1339"),
                [Refused, Lost, Refused],
                "before the delete"
            );
            for id in ["s1339n", "s1339a"] {
                assert_eq!(cursor(&mut c, id).await, Some(before as i64), "a refused claim moves {id}'s cursor");
            }
            assert_eq!(on(&["s1339n", "s1339a"], before, "pgev/c1339"), [Lost, Lost], "decided once");
            assert_eq!(on(&["s1339a"], del, "pgev/c1339"), [Won], "the delete itself");
            let after = t.publish("pgev/c1339", "onCreate", "{}", None);
            assert_eq!(on(&["s1339a"], after, "pgev/c1339"), [Won], "after the delete");

            let trimmed = t.publish("pgev/trim", "onChange", "{}", None);
            for _ in 0..12 {
                t.publish("pgev/trim", "onChange", "{}", None);
            }
            let kept: i64 = sqlx::query_scalar("SELECT count(*) FROM event_log WHERE name = 'onDelete'")
                .fetch_one(&mut c)
                .await
                .expect("count");
            assert_eq!(kept, 0, "setup: the delete row is trimmed and only its mark is left");
            assert_eq!(on(&["s1339b"], before, "pgev/c1339"), [Refused], "before a delete only the mark knows");
            assert_eq!(on(&["s1339b"], trimmed, "pgev/trim"), [Won], "a trim is not a deletion");
        })
        .await;
    }

    /// The statement that moves the cursors reads the log itself, so the deletion check costs no round trip of
    /// its own. A statement trigger on the cursor table records the text of each statement that updates it.
    #[tokio::test(flavor = "multi_thread")]
    async fn pg_topic_claim_reads_the_log_in_the_statement_that_moves_the_cursors() {
        with_scratch_db(big_bounds(), |pg, url| async move {
            let mut c = conn(&url).await;
            for id in ["s1339x", "s1339y"] {
                pg.store.put_registration(&sub_rec(id, "pgev/one")).expect("put");
            }
            for ddl in [
                "CREATE TABLE claim_log (q text NOT NULL)",
                "CREATE FUNCTION log_claim() RETURNS trigger LANGUAGE plpgsql AS \
                 $$ BEGIN INSERT INTO claim_log VALUES (current_query()); RETURN NULL; END $$",
                "CREATE TRIGGER log_claim AFTER UPDATE ON subscription_cursors \
                 FOR EACH STATEMENT EXECUTE FUNCTION log_claim()",
            ] {
                sqlx::query(ddl).execute(&mut c).await.expect("statement log");
            }
            let seq = pg.event_transport.publish("pgev/one", "onChange", "{}", None);
            let got = pg.coordinator.claim_subscription_fires_on(&["s1339x", "s1339y"], seq, "pgev/one");
            assert_eq!(got, [crate::coordinator::Claim::Won; 2]);
            let ran: Vec<String> = sqlx::query_scalar("SELECT q FROM claim_log").fetch_all(&mut c).await.expect("log");
            assert_eq!(ran.len(), 1, "one statement moves every cursor: {ran:?}");
            assert!(ran[0].contains("event_log") && ran[0].contains("event_prune_marks"), "{ran:?}");
        })
        .await;
    }

    /// Two nodes race batched claims over the same subscriptions for each seq: every (subscription, seq) has
    /// exactly one winner. Before each round one id's cursor row is deleted, so its insert arm races too.
    /// Kills: a batch whose statements let both nodes take the same id, on the UPDATE or on the insert arm
    /// (`WHERE subscription_cursors.seq < EXCLUDED.seq` dropped).
    #[tokio::test(flavor = "multi_thread")]
    async fn pg_batched_subscription_claim_has_one_winner_across_two_nodes() {
        const ROUNDS: usize = 100;
        const IDS: [&str; 3] = ["s691x", "s691y", "s691z"];
        scratch_nodes(2, |url| async move {
            let (a, b) = (node(&url, big_bounds()), node(&url, big_bounds()));
            for id in IDS {
                a.store.put_registration(&sub_rec(id, "pgev/c691w")).expect("put");
            }
            let mut admin = Some(conn(&url).await);
            let coords: Vec<_> =
                (0..8).map(|i| if i % 2 == 0 { a.coordinator.clone() } else { b.coordinator.clone() }).collect();
            let barrier = Arc::new(std::sync::Barrier::new(8));
            let wins: Vec<Vec<Vec<bool>>> = tokio::task::spawn_blocking(move || {
                let rt = tokio::runtime::Handle::current();
                let hs: Vec<_> = coords
                    .into_iter()
                    .enumerate()
                    .map(|(t, co)| {
                        let (barrier, rt) = (barrier.clone(), rt.clone());
                        let mut admin = if t == 0 { admin.take() } else { None };
                        std::thread::spawn(move || {
                            (1..=ROUNDS)
                                .map(|seq| {
                                    // Everyone finished the previous round; one thread drops z's cursor; go.
                                    barrier.wait();
                                    if let Some(c) = admin.as_mut() {
                                        rt.block_on(
                                            sqlx::query("DELETE FROM subscription_cursors WHERE sub_id = 's691z'")
                                                .execute(c),
                                        )
                                        .expect("delete cursor");
                                    }
                                    barrier.wait();
                                    co.claim_subscription_fires(&IDS, seq as u64)
                                })
                                .collect::<Vec<_>>()
                        })
                    })
                    .collect();
                hs.into_iter().map(|h| h.join().expect("claimer")).collect()
            })
            .await
            .expect("claimers");
            for seq in 0..ROUNDS {
                for (i, id) in IDS.iter().enumerate() {
                    let n = wins.iter().filter(|w| w[seq][i]).count();
                    assert_eq!(n, 1, "{id} seq {} was won {n} times", seq + 1);
                }
            }
        })
        .await;
    }

    /// A claim for a subscription that has been deleted loses and leaves no row behind; a claim for a schedule's
    /// id never wins and never touches the schedule.
    /// Kills: an upsert with no join to `registrations`; no `ON DELETE CASCADE`; the `kind` filter dropped.
    #[tokio::test(flavor = "multi_thread")]
    async fn pg_subscription_claim_refuses_after_the_subscription_is_deleted() {
        with_scratch_db(big_bounds(), |pg, url| async move {
            let mut c = conn(&url).await;
            pg.store.put_registration(&sub_rec("s683d", "pgev/c3")).expect("put");
            assert!(claim(&pg, "s683d", 1));
            pg.store.delete_registration("s683d").expect("delete");
            assert_eq!(cursor(&mut c, "s683d").await, None, "the cursor goes with its subscription");
            assert!(!claim(&pg, "s683d", 2), "a deleted subscription's claim loses");
            assert_eq!(cursor(&mut c, "s683d").await, None, "and leaves no row");
            if table_exists(&mut c, "subscription_fires").await {
                let n: i64 = sqlx::query_scalar("SELECT count(*) FROM subscription_fires WHERE sub_id = 's683d'")
                    .fetch_one(&mut c)
                    .await
                    .expect("fires");
                assert_eq!(n, 0, "no marker either");
            }

            let sched = crate::store::RegistrationRecord {
                target_owner: None,
                id: "sch683".into(),
                kind: "schedule".into(),
                owner: "alice".into(),
                target: "root:act".into(),
                interval_seconds: Some(60),
                topic: None,
                event: None,
                created_at_unix: 1_700_000_000,
                last_fired_unix: 1_700_000_000,
                grant: None,
                outcome: Default::default(),
            };
            pg.store.put_registration(&sched).expect("put schedule");
            let before: (String, i64) =
                sqlx::query_as("SELECT record::text, last_fired_unix FROM registrations WHERE id = 'sch683'")
                    .fetch_one(&mut c)
                    .await
                    .expect("schedule row");
            assert!(!claim(&pg, "sch683", 1), "a schedule is not a subscription");
            assert_eq!(cursor(&mut c, "sch683").await, None, "no cursor for a schedule");
            let after: (String, i64) =
                sqlx::query_as("SELECT record::text, last_fired_unix FROM registrations WHERE id = 'sch683'")
                    .fetch_one(&mut c)
                    .await
                    .expect("schedule row");
            assert_eq!(before, after, "the schedule row is unchanged");
        })
        .await;
    }

    fn sched_rec(id: &str, interval: Option<u64>, last_fired: u64) -> crate::store::RegistrationRecord {
        crate::store::RegistrationRecord {
            target_owner: None,
            id: id.into(),
            kind: "schedule".into(),
            owner: "alice".into(),
            target: "root:act".into(),
            interval_seconds: interval,
            topic: None,
            event: None,
            created_at_unix: 1_700_000_000,
            last_fired_unix: last_fired,
            grant: None,
            outcome: Default::default(),
        }
    }

    /// The claim for a schedule `rec` at `now`: the caller has advanced `last_fired` to `now`.
    fn claim_sched(pg: &crate::pg::PgBackends, rec: &crate::store::RegistrationRecord, now: u64) -> Option<u64> {
        let mut r = rec.clone();
        r.last_fired_unix = now;
        pg.coordinator.claim_schedule(&r, 0).expect("claim")
    }

    /// An interval claim reports the row's previous `last_fired`, whatever the claiming node believed, so the
    /// firing's due time is the row's.
    /// Kills: returning the caller's `prev`; returning the new value; a bool-only result.
    #[tokio::test(flavor = "multi_thread")]
    async fn pg_interval_claim_reports_the_rows_previous_last_fired() {
        with_scratch_db(big_bounds(), |pg, _url| async move {
            let every = sched_rec("s1004i", Some(60), 1_000);
            pg.store.put_registration(&every).expect("put");
            assert_eq!(claim_sched(&pg, &every, 1_059), None, "not yet due");
            assert_eq!(claim_sched(&pg, &every, 1_100), Some(1_000), "wins, reporting the stored last-fired");
            assert_eq!(claim_sched(&pg, &every, 1_130), None, "a stale node's claim 30 s later loses");
            assert_eq!(
                claim_sched(&pg, &every, 1_160),
                Some(1_100),
                "the next winner reports the row's 1100, not 1000"
            );
        })
        .await;
    }

    /// A new subscription's cursor starts at the log head: an event published before it was registered never
    /// wins a claim, one published after does.
    /// Kills: a cursor initialised at 0; at `min(seq)` or `trimmed_to`; no cursor row at registration.
    #[tokio::test(flavor = "multi_thread")]
    async fn pg_subscription_cursor_starts_at_the_log_head() {
        with_scratch_db(big_bounds(), |pg, url| async move {
            let t = &pg.event_transport;
            let _a = t.publish("pgev/c4", "a", "{}", None);
            let b = t.publish("pgev/c4", "b", "{}", None);
            let cc = t.publish("pgev/c4", "c", "{}", None);
            pg.store.put_registration(&sub_rec("s683h", "pgev/c4")).expect("put");
            let mut c = conn(&url).await;
            assert_eq!(
                cursor(&mut c, "s683h").await,
                Some(cc as i64),
                "the cursor is created with the registration, at the head"
            );
            assert!(!claim(&pg, "s683h", cc), "the newest event before registration loses");
            assert!(!claim(&pg, "s683h", b), "an older one loses");
            let d = t.publish("pgev/c4", "d", "{}", None);
            assert!(claim(&pg, "s683h", d), "an event published after the registration wins");
        })
        .await;
    }

    /// Re-putting a subscription (a changed field) keeps its cursor exactly where it was.
    /// Kills: the cursor reset to 0 on conflict (d wins again); reset to the head (e loses).
    #[tokio::test(flavor = "multi_thread")]
    async fn pg_registration_rewrite_keeps_the_cursor() {
        with_scratch_db(big_bounds(), |pg, _url| async move {
            let t = &pg.event_transport;
            let a = t.publish("pgev/c5", "a", "{}", None);
            pg.store.put_registration(&sub_rec("s683r", "pgev/c5")).expect("put");
            let d = t.publish("pgev/c5", "d", "{}", None);
            assert!(claim(&pg, "s683r", d));
            let e = t.publish("pgev/c5", "e", "{}", None);
            let mut changed = sub_rec("s683r", "pgev/c5");
            changed.target = "root:other".into();
            pg.store.put_registration(&changed).expect("re-put");
            assert!(!claim(&pg, "s683r", d), "the decided event stays decided after a rewrite");
            assert!(!claim(&pg, "s683r", a), "an event from before the registration stays refused after a rewrite");
            assert!(claim(&pg, "s683r", e), "the undecided later event is still claimable after a rewrite");
        })
        .await;
    }

    /// Claims, deliveries and skips alike, never change the stored registration: the cursor is not part of the
    /// record the registrant can read. (Green today: a guard.)
    /// Kills: a cursor kept in `record` or `last_fired_unix`.
    #[tokio::test(flavor = "multi_thread")]
    async fn pg_subscription_claim_leaves_the_registration_unchanged() {
        with_scratch_db(big_bounds(), |pg, url| async move {
            let mut c = conn(&url).await;
            pg.store.put_registration(&sub_rec("s683g", "pgev/c6")).expect("put");
            let before = reg_rows(&mut c).await;
            let recs_before = serde_json::to_string(&pg.store.registrations().expect("registrations")).expect("json");
            for seq in 1..=50u64 {
                claim(&pg, "s683g", seq);
            }
            assert_eq!(reg_rows(&mut c).await, before, "the stored row is byte-identical");
            assert_eq!(
                serde_json::to_string(&pg.store.registrations().expect("registrations")).expect("json"),
                recs_before
            );
        })
        .await;
    }

    /// The claim state does not grow with events: one row per subscription however many claims, and the old
    /// per-event table is gone.
    /// Kills: per-event rows kept beside the cursor.
    #[tokio::test(flavor = "multi_thread")]
    async fn pg_claims_add_no_rows() {
        with_scratch_db(big_bounds(), |pg, url| async move {
            let mut c = conn(&url).await;
            for i in 0..4 {
                pg.store.put_registration(&sub_rec(&format!("s683n{i}"), "pgev/c7")).expect("put");
            }
            for i in 0..4 {
                for seq in 1..=500u64 {
                    claim(&pg, &format!("s683n{i}"), seq);
                }
            }
            assert_eq!(count_cursors(&mut c).await, 4);
            assert!(!table_exists(&mut c, "subscription_fires").await, "the per-event marker table is gone");
        })
        .await;
    }

    /// The leader prune leaves the cursors alone even when `trimmed_to` is far above them, and logs no failure
    /// (it no longer names the dropped table). It leaves `event_log` alone too.
    /// Kills: a leftover DELETE on the dropped table (a logged failure); a prune keyed on `trimmed_to` that
    /// deletes cursors (retained events would fire again).
    #[tokio::test(flavor = "current_thread")]
    async fn pg_prune_tick_leaves_subscription_cursors() {
        use tracing_subscriber::layer::SubscriberExt as _;
        with_scratch_db(bounds(1 << 30, 3), |pg, url| async move {
            let mut c = conn(&url).await;
            pg.store.put_registration(&sub_rec("s683p", "pgev/c8")).expect("put");
            assert!(claim(&pg, "s683p", 1));
            let seqs: Vec<u64> =
                (0..6).map(|i| pg.event_transport.publish("pgev/c8", &format!("e{i}"), "{}", None)).collect();
            assert!(ledger(&mut c).await.trimmed_to as u64 >= seqs[2], "the fixture trimmed past the cursor");
            let before = retained_seqs(&mut c).await;
            let layer = crate::telemetry::test_capture::CaptureLayer::new();
            {
                let _g = tracing::subscriber::set_default(tracing_subscriber::registry().with(layer.clone()));
                crate::pg::prune_tick(&mut c, 0, 0).await;
            }
            assert_eq!(cursor(&mut c, "s683p").await, Some(1), "the prune leaves the cursor");
            assert!(
                !layer.all_text().contains(crate::telemetry::facade::LOG_PG_PRUNE),
                "the prune logged a failure: {}",
                layer.all_text()
            );
            assert_eq!(retained_seqs(&mut c).await, before, "the prune leaves event_log alone");
        })
        .await;
    }

    /// An operator reset removes every registration and every cursor; a registration made afterwards starts at
    /// the head of the (surviving) sequence.
    /// Kills: the cursor table missing from the TRUNCATE (a foreign-key error); an init that ignores the head.
    #[tokio::test(flavor = "multi_thread")]
    async fn pg_wipe_resets_subscription_cursors() {
        with_scratch_db(big_bounds(), |pg, url| async move {
            let mut c = conn(&url).await;
            let t = &pg.event_transport;
            pg.store.put_registration(&sub_rec("s683x", "pgev/c9")).expect("put");
            t.publish("pgev/c9", "a", "{}", None);
            assert!(claim(&pg, "s683x", 99));
            pg.store.wipe_all().expect("wipe_all must succeed with the cursor table present");
            assert!(pg.store.registrations().expect("registrations").is_empty());
            assert_eq!(count_cursors(&mut c).await, 0, "no cursor outlives the reset");
            // Publish first so the head is non-trivial: after a wipe the log is empty, and a head of 0 would not tell a cursor at the head from one at 0.
            let x = t.publish("pgev/c9", "x", "{}", None);
            pg.store.put_registration(&sub_rec("s683y", "pgev/c9")).expect("put again");
            assert_eq!(cursor(&mut c, "s683y").await, Some(x as i64), "a new registration starts at the head");
            assert!(!claim(&pg, "s683y", x), "the event before it loses");
            let y = t.publish("pgev/c9", "y", "{}", None);
            assert!(claim(&pg, "s683y", y), "the next one wins");
        })
        .await;
    }

    /// Claims racing the operator reset never deadlock with it: every reset completes and no claim logs a
    /// failure. Subscriptions are re-registered between rounds so there are always live ones to claim.
    /// Three of the twelve claimers (t in 3, 7, 11) take the claim production takes, `claim_subscription_fires_on`,
    /// whose topic arm reads the event log; the rest keep the no-topic claims, which share its insert arm.
    /// Kills: a claim, single, batched or topic, that locks `subscription_cursors` before the tables the
    /// TRUNCATE takes first (`event_log`, `event_prune_marks`, `registrations`), on the hot path or on the
    /// insert arm.
    #[tokio::test(flavor = "multi_thread")]
    async fn pg_wipe_races_claims_without_deadlock() {
        use std::sync::atomic::AtomicU64;
        use tracing_subscriber::layer::SubscriberExt as _;
        const ROUNDS: usize = 30;
        scratch(|url| async move {
            let mut admin = conn(&url).await;
            // Make a deadlock show up in milliseconds rather than after the default second.
            sqlx::query("DO $$ BEGIN EXECUTE format('ALTER DATABASE %I SET deadlock_timeout = ''20ms''', current_database()); END $$")
                .execute(&mut admin)
                .await
                .expect("deadlock_timeout");
            // A reset holds the pool's other connections behind its locks, and a loaded machine stretches it. So
            // the acquire, statement and op limits are all raised (statement below op, as in the host); a deadlock
            // still fails in 20 ms.
            let pg = crate::pg::test_support::connect_with_env(&url, crate::pg::test_support::PATIENT_LIMITS)
                .expect("connect scratch database");
            // The watchdog's own connection, opened inside the reserved budget before any round starts.
            let mut probe = conn(&url).await;
            let layer = crate::telemetry::test_capture::CaptureLayer::new();
            let stop = Arc::new(AtomicBool::new(false));
            let next = Arc::new(AtomicU64::new(1));
            let started = std::time::Instant::now();
            // The running round and when it began (ms since `started`), for the watchdog; u64::MAX = no round.
            let round_no = Arc::new(AtomicU64::new(0));
            let round_began = Arc::new(AtomicU64::new(u64::MAX));
            let claimers: Vec<_> = (0..12)
                .map(|t| {
                    let (co, stop, next, layer) = (pg.coordinator.clone(), stop.clone(), next.clone(), layer.clone());
                    std::thread::spawn(move || {
                        let _g = tracing::subscriber::set_default(tracing_subscriber::registry().with(layer));
                        let mut n = 0u64;
                        while !stop.load(Ordering::SeqCst) {
                            let seq = next.fetch_add(1, Ordering::SeqCst);
                            let live = format!("s683k{}", (seq / 2) % 4);
                            if t % 2 == 1 {
                                // Always an unregistered id beside a live one, so the insert arm races the
                                // TRUNCATE too. Three of the six odd claimers carry the topic.
                                if t % 4 == 1 {
                                    co.claim_subscription_fires(&[&live, "s683gone"], seq);
                                } else {
                                    co.claim_subscription_fires_on(&[&live, "s683gone"], seq, "pgev/race");
                                }
                                n += 1;
                                continue;
                            }
                            // Every second claim names a subscription that is never registered, so the insert arm
                            // (no cursor row) races the TRUNCATE too.
                            let id = if seq % 2 == 0 { "s683gone".to_string() } else { live };
                            co.claim_subscription_fire(&id, seq);
                            n += 1;
                        }
                        n
                    })
                })
                .collect();
            let store = pg.store.clone();
            let (rn, rb) = (round_no.clone(), round_began.clone());
            let wipes_task = tokio::task::spawn_blocking(move || {
                let mut failed = Vec::new();
                let mut committed = 0usize;
                for r in 0..ROUNDS {
                    // The timer covers the register step too, so a stall there is captured.
                    rn.store(r as u64, Ordering::SeqCst);
                    rb.store(started.elapsed().as_millis() as u64, Ordering::SeqCst);
                    let res = (0..4)
                        .try_for_each(|i| store.put_registration(&sub_rec(&format!("s683k{i}"), "pgev/race")).map_err(|e| format!("register: {e}")))
                        .and_then(|()| {
                            std::thread::sleep(Duration::from_millis(30));
                            store.wipe_all().map_err(|e| e.to_string())
                        });
                    rb.store(u64::MAX, Ordering::SeqCst);
                    match res {
                        Ok(()) => committed += 1,
                        Err(e) => {
                            failed.push(format!("round {r}: {e}"));
                            // A stall that persists would otherwise cost every remaining round its full ceiling.
                            break;
                        }
                    }
                }
                (failed, committed)
            });
            // Once a round passes 5 s, capture who holds or awaits what, so a failing round names its blocker.
            let watchdog_stop = Arc::new(AtomicBool::new(false));
            let blockers = Arc::new(std::sync::Mutex::new(String::new()));
            let watchdog = {
                let (rn, rb, ws, blockers) = (round_no.clone(), round_began.clone(), watchdog_stop.clone(), blockers.clone());
                tokio::spawn(async move {
                    let mut captured: Option<u64> = None;
                    while !ws.load(Ordering::SeqCst) {
                        tokio::time::sleep(Duration::from_millis(500)).await;
                        let began = rb.load(Ordering::SeqCst);
                        let round = rn.load(Ordering::SeqCst);
                        if began == u64::MAX || captured == Some(round) || (started.elapsed().as_millis() as u64).saturating_sub(began) < 5_000 {
                            continue;
                        }
                        captured = Some(round);
                        let probe_query = sqlx::query_scalar::<_, String>(
                            "SELECT 'activity:' || E'\\n' || coalesce((SELECT string_agg(row_to_json(a)::text, E'\\n' ORDER BY a.pid) FROM (\
                                 SELECT pid, state, wait_event_type, wait_event, pg_blocking_pids(pid) AS blocked_by, \
                                        now() - xact_start AS xact_age, left(query, 160) AS query \
                                 FROM pg_stat_activity WHERE datname = current_database() AND pid <> pg_backend_pid()) a), '') \
                              || E'\\nlocks:\\n' || coalesce((SELECT string_agg(row_to_json(k)::text, E'\\n' ORDER BY k.granted, k.relation, k.pid) FROM (\
                                 SELECT l.pid, c.oid::regclass::text AS relation, l.mode, l.granted \
                                 FROM pg_locks l JOIN pg_class c ON c.oid = l.relation \
                                 WHERE l.database = (SELECT oid FROM pg_database WHERE datname = current_database()) \
                                   AND l.pid <> pg_backend_pid()) k), '')",
                        )
                        .fetch_one(&mut probe);
                        let text = match tokio::time::timeout(Duration::from_secs(5), probe_query).await {
                            Ok(Ok(t)) => t,
                            Ok(Err(e)) => format!("blocker query failed: {e}"),
                            Err(_) => "blocker query timed out".to_string(),
                        };
                        blockers.lock().unwrap().push_str(&format!("round {round} still running after 5s:\n{text}\n"));
                    }
                })
            };
            let wipes = wipes_task.await;
            stop.store(true, Ordering::SeqCst);
            watchdog_stop.store(true, Ordering::SeqCst);
            let wipes = wipes.expect("wipes");
            watchdog.await.expect("watchdog");
            let claims: u64 = claimers.into_iter().map(|h| h.join().expect("claimer")).sum();
            // The reset assert goes first: a failed round ends the loop early, so the claim count can be low too,
            // and only this message carries the error and the blockers.
            let (wipes, committed) = wipes;
            assert!(wipes.is_empty(), "every reset completes: {wipes:?}\n{}", blockers.lock().unwrap());
            assert!(claims > 100, "the claimers ran ({claims} claims)");
            assert_eq!(committed, ROUNDS, "control: every reset committed");
            let text = layer.all_text();
            assert!(!text.contains("claim failed"), "a claim failed during a reset: {}\n{}", &text[..text.len().min(600)], blockers.lock().unwrap());
            // A hang guard only: `deadlock_timeout` (20ms) turns a deadlock into a reset error or a "claim
            // failed" line above. Generous because CI runs the `pg_` tests in parallel.
            assert!(started.elapsed() < Duration::from_secs(240), "took {:?}\n{}", started.elapsed(), blockers.lock().unwrap());
        })
        .await;
    }

    /// Every statement that reads the log and the marks takes `event_log` first, the order of the reset's TRUNCATE,
    /// so a reader and a reset cannot each hold the table the other waits for. Each call is stopped at `event_log`
    /// and must not hold the marks there: on a new pool, and once every connection has prepared the statement,
    /// under both plan modes, since PostgreSQL takes a cached plan's locks in an order of its own.
    #[tokio::test(flavor = "multi_thread")]
    async fn pg_readers_of_the_log_and_the_marks_lock_the_log_first() {
        type Call = fn(&PgEventTransport);
        let calls: [(&str, Call); 5] = [
            ("replay", |t| {
                let _ = t.replay("pgev/order", 1, 16, 1024);
            }),
            ("deleted_after", |t| {
                let _ = t.deleted_after("pgev/order", 1);
            }),
            ("deleted_since", |t| {
                let _ = t.deleted_since(&["pgev/order".to_string()], 1);
            }),
            ("publish_unless_deleted_since", |t| {
                let _ = t.publish_unless_deleted_since("pgev/order", "onChange", "{}", i64::MAX as u64);
            }),
            ("publish", |t| {
                let _ = t.publish("pgev/order", "onChange", "{}", None);
            }),
        ];
        scratch_nodes(2, |url| async move {
            let mut locker = conn(&url).await;
            let mut wrong = Vec::new();
            for mode in ["force_custom_plan", "force_generic_plan"] {
                sqlx::query(sqlx::AssertSqlSafe(format!(
                    "DO $$ BEGIN EXECUTE format('ALTER DATABASE %I SET plan_cache_mode = {mode}', current_database()); END $$"
                )))
                .execute(&mut locker)
                .await
                .expect("plan mode");
                let pg = node(&url, big_bounds());
                for (name, call) in calls {
                    for prepared in [false, true] {
                        if prepared {
                            // More calls than the pool has connections, so each of them holds the statement.
                            (0..24).for_each(|_| call(&pg.event_transport));
                        }
                        sqlx::query("BEGIN").execute(&mut locker).await.expect("begin");
                        sqlx::query("LOCK TABLE event_log IN ACCESS EXCLUSIVE MODE").execute(&mut locker).await.expect("lock");
                        let t = pg.event_transport.clone();
                        let reader = std::thread::spawn(move || call(&t));
                        let deadline = std::time::Instant::now() + Duration::from_secs(20);
                        let holds_marks: bool = loop {
                            let waiting: Option<bool> = sqlx::query_scalar(
                                "SELECT EXISTS (SELECT 1 FROM pg_locks m WHERE m.pid = w.pid AND m.granted \
                                                AND m.relation = 'event_prune_marks'::regclass) \
                                 FROM pg_locks w WHERE NOT w.granted AND w.relation = 'event_log'::regclass LIMIT 1",
                            )
                            .fetch_optional(&mut locker)
                            .await
                            .expect("locks");
                            if let Some(holds) = waiting {
                                break holds;
                            }
                            assert!(
                                std::time::Instant::now() < deadline && !reader.is_finished(),
                                "{name} ({mode}, prepared: {prepared}) never waited for event_log"
                            );
                            tokio::time::sleep(Duration::from_millis(10)).await;
                        };
                        sqlx::query("ROLLBACK").execute(&mut locker).await.expect("rollback");
                        reader.join().expect("the reader");
                        if holds_marks {
                            wrong.push(format!("{name} ({mode}, prepared: {prepared})"));
                        }
                    }
                }
            }
            assert!(wrong.is_empty(), "these lock event_prune_marks before event_log: {wrong:#?}");
        })
        .await;
    }

    /// After a reset with nothing published since, a new subscription starts at the ledger's `trimmed_to`
    /// (above every pre-reset seq), not at 0, so a pre-reset event still held by a lagging node loses.
    /// Kills: a head taken from `max(event_log.seq)` alone (0 on an emptied log).
    #[tokio::test(flavor = "multi_thread")]
    async fn pg_head_after_a_reset_is_the_ledger_floor() {
        with_scratch_db(big_bounds(), |pg, url| async move {
            let mut c = conn(&url).await;
            let t = &pg.event_transport;
            t.publish("pgev/head", "a", "{}", None);
            let b = t.publish("pgev/head", "b", "{}", None);
            pg.store.wipe_all().expect("wipe");
            let floor = ledger(&mut c).await.trimmed_to;
            assert!(floor as u64 > b, "fixture: the reset spent a seq above every old event ({floor} vs {b})");
            pg.store.put_registration(&sub_rec("s683f", "pgev/head")).expect("put");
            assert_eq!(
                cursor(&mut c, "s683f").await,
                Some(floor),
                "the cursor starts at the floor, with no publish since the reset"
            );
            assert!(!claim(&pg, "s683f", b), "a pre-reset event loses");
            let x = t.publish("pgev/head", "x", "{}", None);
            assert!(claim(&pg, "s683f", x), "a post-reset event wins");
        })
        .await;
    }

    /// Migration 0011 starts a subscription at the ledger floor when the log has been emptied by a reset.
    /// Kills: a migration head taken from `max(event_log.seq)` alone.
    #[tokio::test(flavor = "multi_thread")]
    async fn pg_migration_0011_head_after_a_reset_is_the_ledger_floor() {
        scratch(|url| async move {
            let mut c = conn(&url).await;
            crate::pg::MIGRATOR.run_to(10, &mut c).await.expect("migrate through 0010");
            sqlx::query("INSERT INTO registrations (id, record, kind, interval_seconds, last_fired_unix) VALUES ('s683mf', '{\"id\":\"s683mf\",\"kind\":\"subscription\",\"owner\":\"alice\",\"target\":\"root:act\",\"topic\":\"t\"}'::jsonb, 'subscription', NULL, 0)")
                .execute(&mut c)
                .await
                .expect("seed");
            // The state a reset leaves: no rows, the floor above every seq ever issued.
            sqlx::query("UPDATE event_log_ledger SET trimmed_to = 42, marks_floor = 42").execute(&mut c).await.expect("floor");
            crate::pg::MIGRATOR.run(&mut c).await.expect("migrate to the latest");
            assert_eq!(cursor(&mut c, "s683mf").await, Some(42));
        })
        .await;
    }

    // ---- restact#1002: registration firing outcomes ---------------------------------------------------

    /// An AppState whose registration registry is `store` (a node of the cluster), holding `rec`.
    fn node_state(
        store: Arc<dyn crate::store::Store>,
        rec: &crate::store::RegistrationRecord,
    ) -> Arc<crate::app_state::AppState> {
        let exec = Arc::new(
            crate::wasm_exec::WasmtimeExecutor::new(Arc::new(crate::store::MemStore::new())).expect("executor"),
        );
        let st = crate::tests::http_tests::mk_state(exec, None, Default::default());
        let regs = Arc::new(crate::registrations::RegState::new(store, true, 1, 1000, 1000, 0));
        regs.test_insert(rec.clone());
        crate::tests::http_tests::with_regs(st, regs)
    }

    async fn outcome_row(c: &mut sqlx::PgConnection, id: &str) -> (Option<String>, Option<String>, i64, i64) {
        sqlx::query_as("SELECT last_outcome, last_error_code, consecutive_failures, last_error_at FROM registrations WHERE id = $1")
            .bind(id)
            .fetch_one(c)
            .await
            .expect("row")
    }

    /// Two nodes over one database: B records ok, A records an error, B records ok again. B's own copy still
    /// says ok, so deciding locally would write nothing and leave the row at error for good. The row decides.
    /// Kills: a node skipping the write from its own stale copy; an ok that does not reset the streak.
    #[tokio::test(flavor = "multi_thread")]
    async fn pg_an_ok_after_a_peers_error_is_recorded_though_this_nodes_copy_says_ok() {
        scratch_nodes(2, |url| async move {
            let mut c = conn(&url).await;
            let (a, b) = (node(&url, big_bounds()), node(&url, big_bounds()));
            let rec = sub_rec("s1002c", "pgev/outc");
            a.store.put_registration(&rec).expect("put");
            let (sa, sb) = (node_state(a.store.clone(), &rec), node_state(b.store.clone(), &rec));
            crate::registrations::record_outcome(&sb, "s1002c", 100, "ok", None);
            crate::registrations::record_outcome(&sa, "s1002c", 200, "error", Some("trap"));
            assert_eq!(outcome_row(&mut c, "s1002c").await, (Some("error".into()), Some("trap".into()), 1, 200));
            crate::registrations::record_outcome(&sb, "s1002c", 300, "ok", None);
            let row = outcome_row(&mut c, "s1002c").await;
            assert_eq!((row.0.as_deref(), row.2), (Some("ok"), 0), "the ok after the peer's error was lost: {row:?}");
            assert_eq!(row.1.as_deref(), Some("trap"), "an ok keeps the last error");
            let live = sb.regs.snapshot().get("s1002c").cloned().expect("live");
            assert_eq!(live.outcome.last.as_deref(), Some("ok"), "the node's copy caught up with the row");
            // Write on change still holds across nodes: an ok over a stored ok is not written.
            let before: i64 = sqlx::query_scalar("SELECT last_outcome_at FROM registrations WHERE id = 's1002c'")
                .fetch_one(&mut c)
                .await
                .expect("at");
            crate::registrations::record_outcome(&sa, "s1002c", 400, "ok", None);
            let after: i64 = sqlx::query_scalar("SELECT last_outcome_at FROM registrations WHERE id = 's1002c'")
                .fetch_one(&mut c)
                .await
                .expect("at");
            assert_eq!(before, after, "an ok over an ok wrote the row");
        })
        .await;
    }

    /// Migration 0012 adds the outcome columns to an existing row, and the store applies the outcome rules to it.
    /// Kills: a missing column default; a count that moves on a skip; an ok that clears the error; a stale
    /// outcome that lands; a repeated skip that rewrites; a deleted id that is inserted.
    #[tokio::test(flavor = "multi_thread")]
    async fn pg_migration_0012_adds_the_outcome_columns_and_the_store_applies_the_rules() {
        scratch(|url| async move {
            let mut c = conn(&url).await;
            crate::pg::MIGRATOR.run_to(11, &mut c).await.expect("migrate through 0011");
            sqlx::query("INSERT INTO registrations (id, record, kind, interval_seconds, last_fired_unix) VALUES ('s1002m', '{\"id\":\"s1002m\",\"kind\":\"subscription\",\"owner\":\"alice\",\"target\":\"root:act\",\"topic\":\"t\"}'::jsonb, 'subscription', NULL, 0)")
                .execute(&mut c)
                .await
                .expect("seed");
            crate::pg::MIGRATOR.run(&mut c).await.expect("migrate to the latest");
            let pg = node(&url, big_bounds());
            let seeded = pg.store.registrations().expect("load").into_iter().find(|r| r.id == "s1002m").expect("row");
            assert_eq!(seeded.outcome, crate::store::RegOutcome::default(), "an old row has no outcome");
            let rec = sub_rec("s1002m", "t");
            // A row that has never fired takes its first outcome whatever it is (the NULL column must not block it).
            for (id, o, code) in [("s1002f1", "ok", None), ("s1002f2", "skipped", Some("quota"))] {
                pg.store.put_registration(&sub_rec(id, "t")).expect("put");
                pg.store.record_registration_outcome(&sub_rec(id, "t"), 50, o, code).expect("first outcome");
                assert_eq!(outcome_row(&mut c, id).await.0.as_deref(), Some(o), "the first outcome ({o}) was not recorded");
            }
            let rec_out = |at: u64, o: &str, code: Option<&str>| pg.store.record_registration_outcome(&rec, at, o, code).expect("record");
            rec_out(100, "error", Some("trap"));
            rec_out(200, "error", Some("trap"));
            assert_eq!(outcome_row(&mut c, "s1002m").await, (Some("error".into()), Some("trap".into()), 2, 200));
            rec_out(300, "skipped", Some("quota"));
            assert_eq!(outcome_row(&mut c, "s1002m").await, (Some("skipped".into()), Some("quota".into()), 2, 300), "a skip leaves the count");
            rec_out(400, "skipped", Some("quota"));
            assert_eq!(outcome_row(&mut c, "s1002m").await.3, 300, "an identical skip is not rewritten");
            rec_out(500, "ok", None);
            assert_eq!(outcome_row(&mut c, "s1002m").await, (Some("ok".into()), Some("quota".into()), 0, 300), "ok resets the count and keeps the code");
            rec_out(450, "error", Some("trap"));
            assert_eq!(outcome_row(&mut c, "s1002m").await.0.as_deref(), Some("ok"), "a stale error is refused");
            let gone = pg.store.record_registration_outcome(&sub_rec("s1002gone", "t"), 100, "error", Some("trap")).expect("no-op");
            assert!(gone.is_none(), "a deleted id answers nothing");
            let n: i64 = sqlx::query_scalar("SELECT count(*) FROM registrations WHERE id = 's1002gone'").fetch_one(&mut c).await.expect("count");
            assert_eq!(n, 0, "a deleted id is never inserted");
        })
        .await;
    }

    /// A live subscription whose cursor row is missing (an out-of-band edit) still claims: the claim recreates
    /// the row at the claimed seq instead of silently never firing.
    /// Kills: an UPDATE-only claim.
    #[tokio::test(flavor = "multi_thread")]
    async fn pg_claim_recreates_a_missing_cursor() {
        with_scratch_db(big_bounds(), |pg, url| async move {
            let mut c = conn(&url).await;
            pg.store.put_registration(&sub_rec("s683i", "pgev/ins")).expect("put");
            assert!(claim(&pg, "s683i", 1));
            sqlx::query("DELETE FROM subscription_cursors WHERE sub_id = 's683i'")
                .execute(&mut c)
                .await
                .expect("delete");
            assert_eq!(cursor(&mut c, "s683i").await, None, "fixture: the row is gone");
            assert!(claim(&pg, "s683i", 5), "the claim wins and recreates the cursor");
            assert_eq!(cursor(&mut c, "s683i").await, Some(5));
            assert!(!claim(&pg, "s683i", 5));
            assert!(claim(&pg, "s683i", 6));
        })
        .await;
    }

    /// Migration 0011 replaces the per-event markers with cursors and starts every existing subscription at the
    /// log head, never at 0 or at its highest marker; a schedule gets none.
    /// Kills: an init of 0 or `max(ev_seq)`; a cursor for a schedule; the marker table left behind.
    #[tokio::test(flavor = "multi_thread")]
    async fn pg_migration_0011_starts_existing_subscriptions_at_the_log_head() {
        scratch(|url| async move {
            let mut c = conn(&url).await;
            crate::pg::MIGRATOR.run_to(10, &mut c).await.expect("migrate through 0010");
            for (id, kind) in [("s683m", "subscription"), ("sch683m", "schedule")] {
                sqlx::query("INSERT INTO registrations (id, record, kind, interval_seconds, last_fired_unix) VALUES ($1, $2::jsonb, $3, NULL, 0)")
                    .bind(id)
                    .bind(format!(r#"{{"id":"{id}","kind":"{kind}","owner":"alice","target":"root:act","topic":"t"}}"#))
                    .bind(kind)
                    .execute(&mut c)
                    .await
                    .expect("seed registration");
            }
            sqlx::query("INSERT INTO subscription_fires (sub_id, ev_seq, fired_at) VALUES ('s683m', 2, 0)").execute(&mut c).await.expect("marker");
            let mut head = 0i64;
            for i in 0..5 {
                let topic = "pgev/c10";
                head = sqlx::query_scalar(
                    "SELECT restact_event_append($1, $2, '{}', 0, $3, sha256(convert_to($1, 'UTF8')), 1073741824, 100000)",
                )
                .bind(topic)
                .bind(format!("e{i}"))
                .bind(charge(topic, &format!("e{i}"), "{}"))
                .fetch_one(&mut c)
                .await
                .expect("append");
            }
            assert!(head > 2, "fixture: the head is above the marker");
            crate::pg::MIGRATOR.run(&mut c).await.expect("migrate to the latest");
            assert!(!table_exists(&mut c, "subscription_fires").await, "the marker table is dropped");
            assert_eq!(cursor(&mut c, "s683m").await, Some(head), "an existing subscription starts at the log head");
            assert_eq!(cursor(&mut c, "sch683m").await, None, "a schedule gets no cursor");
            assert_eq!(count_cursors(&mut c).await, 1);
        })
        .await;
    }

    /// A node's local bus sees only events committed after the node connected; its tap yields nothing older,
    /// while cross-node replay still serves the whole log.
    /// Kills: the listener starting at 0; at head-1 (e2 appears); at head+1 (e3 is missed); the head read when
    /// the listener spawns instead of when the node connected (e3 is lost); a change that also moves replay.
    #[tokio::test(flavor = "multi_thread")]
    async fn pg_listener_starts_at_the_log_head() {
        scratch_nodes(2, |url| async move {
            let a = node(&url, big_bounds());
            let topic = "pgev/c11";
            let e1 = a.event_transport.publish(topic, "e1", "{}", None);
            let e2 = a.event_transport.publish(topic, "e2", "{}", None);
            let b = node(&url, big_bounds());
            let bus = Arc::new(EventBus::new());
            bus.set_transport(b.event_transport.clone());
            let mut tap = bus.tap_subscribe();
            let e3 = a.event_transport.publish(topic, "e3", "{}", None);
            b.event_transport.spawn_listener(bus.clone());
            let e4 = a.event_transport.publish(topic, "e4", "{}", None);
            let (gap, seen) = drain(&mut tap, e4).await;
            assert!(!gap, "no gap was signalled");
            assert_eq!(seen, vec![e3, e4], "the tap yields what committed after the node connected, and nothing older");
            let e5 = a.event_transport.publish(topic, "e5", "{}", None);
            assert_eq!(drain(&mut tap, e5).await, (false, vec![e5]), "and each of them once");
            let (rows, _rx, gap) = bus.subscribe_with_gap(topic, 0);
            assert_eq!(
                rows.iter().map(|e| e.seq).collect::<Vec<_>>(),
                vec![e1, e2, e3, e4, e5],
                "replay still comes from event_log"
            );
            assert!(!gap);
        })
        .await;
    }

    /// The leader prune leaves `event_log` alone whatever `RESTACT_PG_EVENT_LOG_CAP` says at tick time: the
    /// log is bounded on insert only. Here the variable is set far below the rows held and the cutoff is the
    /// far future, so a prune that still trimmed by the old max-minus-cap rule, by age, or by count would
    /// delete rows and the ledger would no longer match.
    /// Kills: a prune that deletes from `event_log` by the old cap rule or by age.
    #[tokio::test(flavor = "multi_thread")]
    async fn pg_prune_tick_never_deletes_from_the_event_log() {
        with_scratch_db(bounds(1 << 30, 1000), |pg, url| async move {
            let mut c = conn(&url).await;
            let seqs: Vec<u64> =
                (0..6).map(|i| pg.event_transport.publish("pgev/keep", &format!("e{i}"), "{}", None)).collect();
            {
                // Set, run and restore under one hold of the lock, so no other pg test connects
                // while the variable is set. The guard is synchronous, so the await is driven
                // with `block_in_place` rather than held across.
                struct Restore(Option<std::ffi::OsString>);
                impl Drop for Restore {
                    fn drop(&mut self) {
                        match self.0.take() {
                            Some(v) => std::env::set_var("RESTACT_PG_EVENT_LOG_CAP", v),
                            None => std::env::remove_var("RESTACT_PG_EVENT_LOG_CAP"),
                        }
                    }
                }
                let _g = crate::pg::tests::ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
                let _restore = Restore(std::env::var_os("RESTACT_PG_EVENT_LOG_CAP"));
                std::env::set_var("RESTACT_PG_EVENT_LOG_CAP", "2");
                tokio::task::block_in_place(|| {
                    tokio::runtime::Handle::current().block_on(crate::pg::prune_tick(&mut c, i64::MAX, 0))
                });
            }
            assert_eq!(retained_seqs(&mut c).await, seqs, "the prune does not touch event_log");
            let l = ledger(&mut c).await;
            assert_eq!((l.n_rows, l.trimmed_to), (6, 0));
        })
        .await;
    }

    /// The Rust topic key and the migration's SQL agree, for a non-ASCII topic.
    #[tokio::test(flavor = "multi_thread")]
    async fn pg_topic_key_matches_sql() {
        scratch(|url| async move {
            let mut c = conn(&url).await;
            for topic in ["pgev/h\u{e9}llo/\u{65e5}\u{672c}", "plain", ""] {
                let sql: Vec<u8> = sqlx::query_scalar("SELECT sha256(convert_to($1, 'UTF8'))")
                    .bind(topic)
                    .fetch_one(&mut c)
                    .await
                    .expect("sha256");
                assert_eq!(sql, crate::events::topic_key(topic).to_vec(), "{topic:?}");
            }
        })
        .await;
    }

    /// Boot refuses a bad bound: `connect` returns an error naming the variable instead of starting.
    #[tokio::test(flavor = "multi_thread")]
    async fn pg_connect_refuses_a_bad_event_log_bound() {
        let Some(url) = std::env::var("RESTACT_DATABASE_URL").ok().filter(|s| !s.is_empty()) else {
            assert!(
                std::env::var("RESTACT_TEST_REQUIRE_PG").is_err(),
                "RESTACT_TEST_REQUIRE_PG is set but RESTACT_DATABASE_URL is not"
            );
            return;
        };
        for (var, val) in [
            ("RESTACT_PG_EVENT_LOG_CAP", "0"),
            ("RESTACT_PG_EVENT_LOG_CAP", "junk"),
            ("RESTACT_PG_EVENT_LOG_MAX_BYTES", "1000"),
            ("RESTACT_PG_EVENT_LOG_MAX_BYTES", "0"),
        ] {
            let r = crate::pg::test_support::connect_with_env(&url, &[(var, val)]);
            let e = r.err().unwrap_or_else(|| panic!("{var}={val} must be refused at connect"));
            assert!(e.to_string().contains(var), "{var}={val}: {e}");
        }
    }

    /// restact#682, deterministic: a catch-up whose cursor is below `trimmed_to` signals a gap to a topic's
    /// live subscriber and to the tap, then delivers the retained rows; a catch-up at or above it signals
    /// nothing, and neither does a node's first read (cursor 0). Calls the drain directly, so no reconnect
    /// race decides whether the node lagged.
    /// Kills: no signal; a signal on every drain; a signal on the first read.
    #[tokio::test(flavor = "multi_thread")]
    async fn pg_catch_up_below_trimmed_to_signals_a_gap_682() {
        with_scratch_db(bounds(1 << 30, 3), |pg, _url| async move {
            let t = &pg.event_transport;
            let bus = EventBus::new();
            let topic = "pgev/catchup";
            let (_r, mut rx, _) = bus.subscribe_with_gap(topic, 0);
            let mut tap = bus.tap_subscribe();
            let pool = pg.event_transport.backend.pool();
            let mut last_seen = 0i64;
            let first = t.publish(topic, "first", "{}", None);
            deliver_since(&pool, &bus, &mut last_seen).await;
            assert_eq!(last_seen, first as i64);
            let (gap, seen) = drain(&mut rx, first).await;
            assert!(!gap && seen == vec![first], "the first read of a log with nothing trimmed signals nothing");
            let last =
                *(0..8).map(|i| t.publish(topic, &format!("e{i}"), "{}", None)).collect::<Vec<_>>().last().unwrap();
            deliver_since(&pool, &bus, &mut last_seen).await;
            assert_eq!(last_seen, last as i64);
            let (gap, seen) = drain(&mut rx, last).await;
            assert!(gap && seen.len() == 3, "a lagging catch-up gaps, then delivers the 3 retained rows ({seen:?})");
            let (gap, _) = drain(&mut tap, last).await;
            assert!(gap, "the tap is told too");
            // Caught up: the next drain is quiet.
            let next = t.publish(topic, "next", "{}", None);
            deliver_since(&pool, &bus, &mut last_seen).await;
            let (gap, seen) = drain(&mut rx, next).await;
            assert!(!gap && seen == vec![next], "a node that kept up gets no gap ({seen:?})");
        })
        .await;
    }

    /// A drain that crosses a trim tells live streams and the tap with a `gap` that names no count: the number
    /// of trimmed rows is bus-wide, every topic's included (ADR-0169).
    /// Kills: a trim gap carrying `missed`.
    #[tokio::test(flavor = "multi_thread")]
    async fn pg_a_trim_gap_carries_no_count() {
        with_scratch_db(bounds(1 << 30, 3), |pg, _url| async move {
            let t = &pg.event_transport;
            let bus = EventBus::new();
            let topic = "pgev/nocount";
            let (_r, mut rx, _) = bus.subscribe_with_gap(topic, 0);
            let mut tap = bus.tap_subscribe();
            let pool = pg.event_transport.backend.pool();
            let mut last_seen = 0i64;
            let first = t.publish(topic, "first", "{}", None);
            deliver_since(&pool, &bus, &mut last_seen).await;
            let _ = drain(&mut rx, first).await;
            for i in 0..8 {
                t.publish("pgev/other", &format!("e{i}"), "{}", None);
            }
            deliver_since(&pool, &bus, &mut last_seen).await;
            let live =
                tokio::time::timeout(Duration::from_secs(10), rx.recv()).await.expect("a frame").expect("an event");
            assert_eq!(live.name, "gap", "control: the stream is told of the trim");
            for (what, data) in [
                ("the live stream", live.data),
                ("the tap", {
                    let mut got = None;
                    while let Ok(Ok(ev)) = tokio::time::timeout(Duration::from_secs(2), tap.recv()).await {
                        if ev.name == "gap" {
                            got = Some(ev.data);
                            break;
                        }
                    }
                    got.expect("the tap is told too")
                }),
            ] {
                let v: serde_json::Value = serde_json::from_str(&data).expect("gap data is JSON");
                assert!(v.get("missed").is_none(), "{what}: a trim gap names a bus-wide count: {data}");
                assert_eq!(v["$publisher"]["kind"], "host", "{what}: the host stamp stays: {data}");
            }
        })
        .await;
    }

    /// restact#684: a replay whose query fails is a gap, not silence.
    /// Kills: `(vec![], 0)` on a query error.
    #[tokio::test(flavor = "multi_thread")]
    async fn pg_replay_error_fails_toward_a_gap_684() {
        with_scratch_db(bounds(1 << 30, 100), |pg, url| async move {
            let mut c = conn(&url).await;
            let t = &pg.event_transport;
            let e1 = t.publish("pgev/err", "e1", "{}", None);
            let e2 = t.publish("pgev/err", "e2", "{}", None);
            sqlx::query("ALTER TABLE event_log RENAME TO event_log_renamed")
                .execute(&mut c)
                .await
                .expect("break the table");
            assert!(
                sqlx::query("SELECT 1 FROM event_log").execute(&mut c).await.is_err(),
                "the replay query will fail"
            );
            let (rows, gap) = t.replay("pgev/err", e1, 256, 1 << 20);
            assert!(rows.is_empty());
            assert!(gap, "a failed replay with a cursor must report a gap, not silence");
            sqlx::query("ALTER TABLE event_log_renamed RENAME TO event_log").execute(&mut c).await.expect("restore");
            assert_eq!(t.replay("pgev/err", e1, 256, 1 << 20).0.iter().map(|e| e.seq).collect::<Vec<_>>(), vec![e2]);
        })
        .await;
    }

    // ---- ADR-0156 D6: live delivery stops at the snapshot head and the deletion floor ----------------------

    /// One request to the in-process router; the body, for a non-stream answer.
    async fn http(st: &Arc<crate::app_state::AppState>, method: &str, uri: &str, body: &str) -> axum::http::StatusCode {
        use tower::ServiceExt as _;
        let req = axum::http::Request::builder()
            .method(method)
            .uri(uri)
            .header(axum::http::header::CONTENT_TYPE, "application/json")
            .body(axum::body::Body::from(body.to_string()))
            .unwrap();
        crate::grants::test_router(st).oneshot(req).await.unwrap().status()
    }

    /// A node's catch-up drain handing a stream rows the stream's own replay already cut or delivered: the
    /// earlier incarnation's event, then its onDelete, then the re-created object's own onCreate again. Only
    /// events published after the stream opened reach it. The drain runs the listener's `deliver_since`
    /// by hand, so no reconnect race decides what the node had already drained.
    /// Kills: no live filter (the earlier incarnation's event, the boundary and the duplicate arrive).
    #[tokio::test(flavor = "multi_thread")]
    async fn pg_a_catch_up_drain_does_not_hand_a_live_stream_events_from_before_the_delete() {
        use tower::ServiceExt as _;
        with_scratch_db(big_bounds(), |pg, _url| async move {
            let exec = crate::wasm_exec::WasmtimeExecutor::new(pg.store.clone()).expect("executor");
            let bus = exec.event_bus();
            bus.set_transport(pg.event_transport.clone());
            let mut st = crate::tests::http_tests::mk_state(Arc::new(exec), None, Default::default());
            Arc::get_mut(&mut st).expect("sole owner").event_bus = bus.clone();
            let t = &pg.event_transport;
            let topic = "pgfl/x";
            assert_eq!(http(&st, "PUT", "/act/pgfl/x", r#"{"k":"v"}"#).await, axum::http::StatusCode::CREATED);
            let earlier = t.publish(topic, "note", "{\"m\":\"EARLIER-INCARNATION\"}", None);
            assert!(earlier > 0, "setup: the earlier incarnation's event is in the log");
            assert_eq!(http(&st, "DELETE", "/act/pgfl/x", "").await, axum::http::StatusCode::NO_CONTENT);
            assert_eq!(http(&st, "PUT", "/act/pgfl/x", r#"{"k":"again"}"#).await, axum::http::StatusCode::CREATED);

            let resp = crate::grants::test_router(&st)
                .oneshot(
                    axum::http::Request::builder()
                        .method("GET")
                        .uri("/act/pgfl/x")
                        .header(axum::http::header::ACCEPT, "text/event-stream")
                        .body(axum::body::Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(resp.status(), axum::http::StatusCode::OK);
            let mut stream = resp.into_body().into_data_stream();
            // The replay carries the re-created object's onCreate, so the stream is open and past its replay.
            let mut text = crate::tests::http_tests::read_until(&mut stream, "event: onCreate").await;
            assert!(
                text.contains("event: onCreate"),
                "setup: the replay holds the new incarnation's onCreate: {text:?}"
            );
            assert!(
                !text.contains("EARLIER-INCARNATION"),
                "setup: the replay already cut the earlier incarnation: {text:?}"
            );
            let creates_in_replay = text.matches("event: onCreate").count();

            let pool = pg.event_transport.backend.pool();
            let mut last_seen = 0i64;
            deliver_since(&pool, &bus, &mut last_seen).await;
            let fresh = t.publish(topic, "mine-note", "{\"m\":\"own\"}", None);
            deliver_since(&pool, &bus, &mut last_seen).await;
            assert_eq!(last_seen, fresh as i64, "setup: the drain reached the newest row");
            text.push_str(&crate::tests::http_tests::read_until(&mut stream, "mine-note").await);
            assert!(
                text.contains("event: mine-note"),
                "control: an event published after the stream opened arrives: {text:?}"
            );
            assert!(
                !text.contains("EARLIER-INCARNATION"),
                "the drain handed the stream an event from before the delete: {text:?}"
            );
            assert!(
                !text.contains("event: onDelete"),
                "the drain handed the stream the earlier incarnation's onDelete: {text:?}"
            );
            assert_eq!(
                text.matches("event: onCreate").count(),
                creates_in_replay,
                "a row the replay already delivered arrived again live: {text:?}"
            );
        })
        .await;
    }

    /// ADR-0156 D7: the claim's log check counts a later `onDelete` of the topic only: a topic with newer events
    /// of other names, or another topic's delete, does not read as deleted.
    #[tokio::test(flavor = "multi_thread")]
    async fn pg_deleted_after_counts_only_a_later_ondelete_of_the_topic() {
        let Some(pg) = connect() else { return };
        let t = &pg.event_transport;
        let (topic, other) = (unique_topic("da"), unique_topic("da-other"));
        let first = t.publish(&topic, "note", "{}", None);
        let later = t.publish(&topic, "note", "{}", None);
        assert!(!t.deleted_after(&topic, first), "a later event is not a deletion");
        t.publish(&other, "onDelete", "{}", None);
        assert!(!t.deleted_after(&topic, first), "another topic's delete does not count");
        let del = t.publish(&topic, "onDelete", "{}", None);
        assert!(t.deleted_after(&topic, later), "an onDelete above the seq counts");
        assert!(!t.deleted_after(&topic, del), "the onDelete itself does not");
    }

    /// ADR-0156 D7: rows trimmed from a topic that was never deleted leave a prune mark but no deletion, so the
    /// claim's log check says not deleted.
    /// Kills: a prune-mark clause on `seq` in `deleted_after` (a trimmed topic reads as deleted).
    #[tokio::test(flavor = "multi_thread")]
    async fn pg_deleted_after_does_not_count_a_trim_of_a_never_deleted_topic() {
        with_scratch_db(bounds(1 << 30, 3), |pg, url| async move {
            let t = &pg.event_transport;
            let topic = "pgda/trim";
            let first = t.publish(topic, "note", "{}", None);
            for _ in 0..8 {
                t.publish(topic, "note", "{}", None);
            }
            let mut c = conn(&url).await;
            assert!(!mark_seqs(&mut c).await.is_empty(), "setup: the trim left a prune mark");
            assert!(!t.deleted_after(topic, first), "a trim is not a deletion");
        })
        .await;
    }

    /// ADR-0156 D6: once the delete reaches this node's bus, an earlier event of the topic is below the floor
    /// whatever the stream, and the `onDelete` at it is not.
    #[tokio::test(flavor = "multi_thread")]
    async fn pg_the_floor_refuses_an_event_below_a_drained_delete() {
        with_scratch_db(big_bounds(), |pg, _url| async move {
            let bus = EventBus::new();
            bus.set_transport(pg.event_transport.clone());
            let t = &pg.event_transport;
            let topic = "pgfl/pin";
            t.publish(topic, "note", "{}", None);
            let (rows, _) = t.replay(topic, 0, 10, 1 << 20);
            let note = rows.into_iter().next().expect("the note");
            t.publish(topic, "onDelete", "{}", Some(&rset(vec![])));
            let pool = pg.event_transport.backend.pool();
            let mut last_seen = 0i64;
            deliver_since(&pool, &bus, &mut last_seen).await;
            assert_eq!(bus.live_floor_refusal(&note, 0), Some("pre-delete"));
            let del = Event {
                seq: bus.deletion_floor(topic),
                topic: topic.to_string(),
                name: "onDelete".to_string(),
                ..note.clone()
            };
            assert!(bus.live_floor_refusal(&del, 0).is_none(), "the onDelete at the floor is delivered");
        })
        .await;
    }

    // ---- ADR-0156 D6: an onDelete committed between a stream's receiver and its replay statement ------------

    /// The real transport, except that the first replay statement first commits the armed delete: the stream's
    /// receiver already exists when it commits and the replay runs after it.
    type Commit = Box<dyn FnOnce(&PgEventTransport) + Send>;

    struct CommitBeforeReplay {
        inner: Arc<PgEventTransport>,
        armed: std::sync::Mutex<Option<Commit>>,
    }

    impl EventTransport for CommitBeforeReplay {
        fn publish(&self, topic: &str, name: &str, data: &str, read: Option<&crate::policy::PreDeleteRead>) -> u64 {
            self.inner.publish(topic, name, data, read)
        }
        fn replay(&self, topic: &str, after: u64, max_events: usize, max_bytes: usize) -> (Vec<Event>, bool) {
            self.inner.replay(topic, after, max_events, max_bytes)
        }
        fn replay_head(&self, topic: &str, after: u64, max_events: usize, max_bytes: usize) -> (Vec<Event>, bool, u64) {
            if let Some(commit) = self.armed.lock().unwrap().take() {
                commit(&self.inner);
            }
            self.inner.replay_head(topic, after, max_events, max_bytes)
        }
        fn try_head(&self) -> Option<u64> {
            self.inner.try_head()
        }
        fn deleted_since(&self, topics: &[String], mark: u64) -> Option<Vec<String>> {
            self.inner.deleted_since(topics, mark)
        }
        fn deleted_after(&self, topic: &str, seq: u64) -> bool {
            self.inner.deleted_after(topic, seq)
        }
        fn replay_mark(&self) -> Option<(String, u64)> {
            self.inner.replay_mark()
        }
        fn epoch(&self) -> Option<String> {
            self.inner.epoch()
        }
        fn retains_under(&self, path: &str, up_to: u64) -> Option<bool> {
            self.inner.retains_under(path, up_to)
        }
    }

    /// How many `onDelete` frames an exact SSE stream shows for one delete. With `race`, the delete commits after
    /// the stream's receiver exists and before its replay statement; without, after the stream is open. Either
    /// way the node's catch-up drain then hands the stream the row, as the listener would.
    async fn ondelete_frames_after_a_delete(race: bool) -> usize {
        use tower::ServiceExt as _;
        let mut frames = 0;
        with_scratch_db(big_bounds(), |pg, _url| {
            let frames = &mut frames;
            async move {
                let exec = crate::wasm_exec::WasmtimeExecutor::new(pg.store.clone()).expect("executor");
                let bus = exec.event_bus();
                let wrapper =
                    Arc::new(CommitBeforeReplay { inner: pg.event_transport.clone(), armed: Default::default() });
                bus.set_transport(wrapper.clone());
                let mut st = crate::tests::http_tests::mk_state(Arc::new(exec), None, Default::default());
                Arc::get_mut(&mut st).expect("sole owner").event_bus = bus.clone();
                let topic = "pgrace/x";
                assert_eq!(http(&st, "PUT", "/act/pgrace/x", r#"{"k":"v"}"#).await, axum::http::StatusCode::CREATED);
                let pool = pg.event_transport.backend.pool();
                let mut last_seen = 0i64;
                deliver_since(&pool, &bus, &mut last_seen).await;

                let committed = Arc::new(std::sync::atomic::AtomicU64::new(0));
                let commit = {
                    let committed = committed.clone();
                    move |t: &PgEventTransport| {
                        let set = crate::policy::PreDeleteRead::from_atoms(vec![crate::policy::ReadAtom::Everyone]);
                        committed.store(t.publish(topic, "onDelete", "{}", Some(&set)), Ordering::SeqCst);
                    }
                };
                let mut commit = Some(commit);
                if race {
                    *wrapper.armed.lock().unwrap() =
                        commit.take().map(|c| Box::new(c) as Box<dyn FnOnce(&PgEventTransport) + Send>);
                }
                let resp = crate::grants::test_router(&st)
                    .oneshot(
                        axum::http::Request::builder()
                            .method("GET")
                            .uri("/act/pgrace/x")
                            .header(axum::http::header::ACCEPT, "text/event-stream")
                            .body(axum::body::Body::empty())
                            .unwrap(),
                    )
                    .await
                    .unwrap();
                assert_eq!(resp.status(), axum::http::StatusCode::OK);
                if race {
                    assert!(
                        committed.load(Ordering::SeqCst) > 0,
                        "setup: the delete committed inside the stream's open (the intercept did not fire)"
                    );
                } else {
                    (commit.take().expect("unarmed"))(&pg.event_transport);
                    assert!(committed.load(Ordering::SeqCst) > 0, "setup: the delete committed");
                }
                deliver_since(&pool, &bus, &mut last_seen).await;
                pg.event_transport.publish(topic, "note", "{\"m\":\"LAST\"}", None);
                deliver_since(&pool, &bus, &mut last_seen).await;
                let mut stream = resp.into_body().into_data_stream();
                let text = crate::tests::http_tests::read_until(&mut stream, "LAST").await;
                assert!(text.contains("LAST"), "control: the event after the delete arrives: {text:?}");
                *frames = text.matches("event: onDelete").count();
            }
        })
        .await;
        frames
    }

    /// A delete that commits after an exact stream's receiver exists and before its replay statement runs is
    /// neither in the replay (it sits at the deletion floor) nor, today, delivered live (it is at or below the
    /// snapshot head): the stream must still get it, once.
    /// Kills: a live filter that drops the boundary row as already delivered; a replay that also serves it.
    #[tokio::test(flavor = "multi_thread")]
    async fn pg_a_stream_gets_the_ondelete_that_commits_between_its_receiver_and_its_replay() {
        if std::env::var("RESTACT_DATABASE_URL").map_or(true, |u| u.is_empty()) {
            assert!(
                std::env::var("RESTACT_TEST_REQUIRE_PG").is_err(),
                "RESTACT_TEST_REQUIRE_PG is set but RESTACT_DATABASE_URL is not"
            );
            eprintln!("SKIP pg event log: RESTACT_DATABASE_URL unset");
            return;
        }
        assert_eq!(
            ondelete_frames_after_a_delete(true).await,
            1,
            "the stream must receive the racing onDelete exactly once"
        );
    }

    /// A delete that commits between a stream's first head read and its replay, and that the log then trims
    /// while the node's drain lags, is in neither the replay nor the live rows: the stream must at least get the
    /// catch-up gap.
    /// Kills: dropping every catch-up gap; measuring a gap against the replay's head rather than the earlier one.
    #[tokio::test(flavor = "multi_thread")]
    async fn pg_a_trimmed_racing_ondelete_leaves_the_stream_a_gap() {
        use tower::ServiceExt as _;
        if std::env::var("RESTACT_DATABASE_URL").map_or(true, |u| u.is_empty()) {
            assert!(
                std::env::var("RESTACT_TEST_REQUIRE_PG").is_err(),
                "RESTACT_TEST_REQUIRE_PG is set but RESTACT_DATABASE_URL is not"
            );
            eprintln!("SKIP pg event log: RESTACT_DATABASE_URL unset");
            return;
        }
        with_scratch_db(bounds(1 << 30, 3), |pg, _url| async move {
            let exec = crate::wasm_exec::WasmtimeExecutor::new(pg.store.clone()).expect("executor");
            let bus = exec.event_bus();
            let wrapper = Arc::new(CommitBeforeReplay { inner: pg.event_transport.clone(), armed: Default::default() });
            bus.set_transport(wrapper.clone());
            let mut st = crate::tests::http_tests::mk_state(Arc::new(exec), None, Default::default());
            Arc::get_mut(&mut st).expect("sole owner").event_bus = bus.clone();
            assert_eq!(http(&st, "PUT", "/act/pgrace/y", r#"{"k":"v"}"#).await, axum::http::StatusCode::CREATED);
            let pool = pg.event_transport.backend.pool();
            let mut last_seen = 0i64;
            deliver_since(&pool, &bus, &mut last_seen).await;
            // The delete and three rows on another topic commit inside the stream's open: the log trims through the delete.
            let commit = |t: &PgEventTransport| {
                let set = crate::policy::PreDeleteRead::from_atoms(vec![crate::policy::ReadAtom::Everyone]);
                t.publish("pgrace/y", "onDelete", "{}", Some(&set));
                for i in 0..3 {
                    t.publish("pgrace/other", &format!("e{i}"), "{}", None);
                }
            };
            *wrapper.armed.lock().unwrap() = Some(Box::new(commit) as Box<dyn FnOnce(&PgEventTransport) + Send>);
            let resp = crate::grants::test_router(&st)
                .oneshot(
                    axum::http::Request::builder()
                        .method("GET")
                        .uri("/act/pgrace/y")
                        .header(axum::http::header::ACCEPT, "text/event-stream")
                        .body(axum::body::Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(resp.status(), axum::http::StatusCode::OK);
            assert!(wrapper.armed.lock().unwrap().is_none(), "setup: the commit ran inside the stream's open");
            deliver_since(&pool, &bus, &mut last_seen).await;
            let mut stream = resp.into_body().into_data_stream();
            let text = crate::tests::http_tests::read_until(&mut stream, "event: gap").await;
            assert!(text.contains("event: gap"), "the delete was trimmed unseen, so the stream must be told: {text:?}");
        })
        .await;
    }

    /// Control: a delete committed after the stream is open arrives once.
    #[tokio::test(flavor = "multi_thread")]
    async fn pg_a_stream_gets_a_later_ondelete_exactly_once() {
        if std::env::var("RESTACT_DATABASE_URL").map_or(true, |u| u.is_empty()) {
            assert!(
                std::env::var("RESTACT_TEST_REQUIRE_PG").is_err(),
                "RESTACT_TEST_REQUIRE_PG is set but RESTACT_DATABASE_URL is not"
            );
            eprintln!("SKIP pg event log: RESTACT_DATABASE_URL unset");
            return;
        }
        assert_eq!(ondelete_frames_after_a_delete(false).await, 1);
    }

    // ---- ADR-0158 D7/D8: a drain does not deliver late what an authorization change has since withheld ----

    /// A node whose bus reads the shared log, with an open exact-topic stream and an open subtree stream on
    /// the object's parent. Both streams are open BEFORE the events below exist, so every one of those rows
    /// sits above their snapshot heads, as a peer's rows do on a node that drains late.
    struct LateNode {
        st: Arc<crate::app_state::AppState>,
        bus: Arc<EventBus>,
        exact: axum::body::BodyDataStream,
        subtree: axum::body::BodyDataStream,
    }

    async fn open_stream(st: &Arc<crate::app_state::AppState>, uri: &str) -> axum::body::BodyDataStream {
        use tower::ServiceExt as _;
        let resp = crate::grants::test_router(st)
            .oneshot(
                axum::http::Request::builder()
                    .method("GET")
                    .uri(uri)
                    .header(axum::http::header::ACCEPT, "text/event-stream")
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), axum::http::StatusCode::OK, "open {uri}");
        resp.into_body().into_data_stream()
    }

    /// The object `topic` exists and is public, a peer then publishes `LATE-A` and `LATE-B`, the owner changes
    /// the object's `$policy` (a mark above both, still readable by everyone), and the peer publishes
    /// `AFTER`. Nothing has reached this node's bus yet. Returns the node and the three events' seqs.
    async fn late_node(pg: &crate::pg::PgBackends, topic: &str, subscription: Option<&str>) -> (LateNode, [u64; 3]) {
        let exec = crate::wasm_exec::WasmtimeExecutor::new(pg.store.clone()).expect("executor");
        let bus = exec.event_bus();
        bus.set_transport(pg.event_transport.clone());
        let mut st = crate::tests::http_tests::mk_state(Arc::new(exec), None, Default::default());
        Arc::get_mut(&mut st).expect("sole owner").event_bus = bus.clone();
        if let Some(id) = subscription {
            let rec = sub_rec(id, topic);
            pg.store.put_registration(&rec).expect("put");
            let regs = Arc::new(crate::registrations::RegState::new(pg.store.clone(), true, 1, 1000, 1000, 0));
            regs.test_insert(rec);
            st = crate::tests::http_tests::with_regs(st, regs);
        }
        assert_eq!(http(&st, "PUT", &format!("/act/{topic}"), r#"{"k":"v"}"#).await, axum::http::StatusCode::CREATED);
        let parent = topic.rsplit_once('/').map(|(p, _)| p).expect("a nested topic");
        assert_eq!(
            http(&st, "PUT", &format!("/act/{parent}"), r#"{"k":"anchor"}"#).await,
            axum::http::StatusCode::CREATED
        );
        let mut exact = open_stream(&st, &format!("/act/{topic}")).await;
        let mut subtree = open_stream(&st, &format!("/act/{parent}?scope=subtree")).await;
        // The streams are open past their replay once their keep-alive-free preamble has been read.
        let _ = tokio::time::timeout(Duration::from_millis(300), tokio_stream::StreamExt::next(&mut exact)).await;
        let _ = tokio::time::timeout(Duration::from_millis(300), tokio_stream::StreamExt::next(&mut subtree)).await;
        let t = &pg.event_transport;
        let a = t.publish(topic, "note", "{\"m\":\"LATE-A\"}", None);
        let b = t.publish(topic, "note", "{\"m\":\"LATE-B\"}", None);
        assert!(a > 0 && b > a, "setup: both events are in the log");
        assert_eq!(
            http(&st, "PUT", &format!("/act/{topic}"), r#"{"k":"v2","$policy":{"read":["public"]}}"#).await,
            axum::http::StatusCode::NO_CONTENT,
            "setup: the policy change commits"
        );
        let after = t.publish(topic, "note", "{\"m\":\"AFTER\"}", None);
        assert!(after > b, "setup: the event after the change follows");
        (LateNode { st, bus, exact, subtree }, [a, b, after])
    }

    /// The exact-topic subscriber of a topic whose `$policy` changed after two events were published but
    /// before this node drained them is told one `gap` with no `missed` for the pair, never given the events;
    /// the change's own `onChange` and the event after it arrive normally.
    /// Kills: a drain that delivers late rows through the open-time decision (LATE-A and LATE-B arrive); a gap
    /// per refused event; a gap with a count (the floor cannot split what it withheld).
    #[tokio::test(flavor = "multi_thread")]
    async fn pg_a_late_drain_gives_an_exact_subscriber_a_gap_not_the_events_before_a_policy_change() {
        with_scratch_db(big_bounds(), |pg, _url| async move {
            let (mut n, _) = late_node(&pg, "pglate/exact", None).await;
            let pool = pg.event_transport.backend.pool();
            let mut last_seen = 0i64;
            deliver_since(&pool, &n.bus, &mut last_seen).await;
            let text = crate::tests::http_tests::read_until(&mut n.exact, "AFTER").await;
            assert!(text.contains("AFTER"), "control: the event published after the change arrives: {text:?}");
            assert!(text.contains("event: onChange"), "control: the change's own onChange arrives: {text:?}");
            assert!(
                !text.contains("LATE-A") && !text.contains("LATE-B"),
                "a drained event from before the policy change reached the subscriber: {text:?}"
            );
            assert_eq!(text.matches("event: gap").count(), 1, "one gap for the whole refused run: {text:?}");
            let gap = text.split("event: gap").nth(1).and_then(|g| g.split("\n\n").next()).unwrap_or_default();
            assert!(!gap.contains("missed"), "the gap must not count what the floor withheld: {gap:?}");
        })
        .await;
    }

    /// A subtree subscriber has no gap to carry the news: the late events are simply not delivered, and the
    /// event after the change is.
    /// Kills: a subtree path that skips the late floor; a gap frame on a subtree stream.
    #[tokio::test(flavor = "multi_thread")]
    async fn pg_a_late_drain_gives_a_subtree_subscriber_nothing_from_before_a_policy_change() {
        with_scratch_db(big_bounds(), |pg, _url| async move {
            let (mut n, _) = late_node(&pg, "pglate/sub/x", None).await;
            let pool = pg.event_transport.backend.pool();
            let mut last_seen = 0i64;
            deliver_since(&pool, &n.bus, &mut last_seen).await;
            // The stream merges the object's events with the parent's own, so each side needs its own last event.
            pg.event_transport.publish("pglate/sub", "note", "{\"m\":\"PARENT-LAST\"}", None);
            deliver_since(&pool, &n.bus, &mut last_seen).await;
            let mut text = crate::tests::http_tests::read_until(&mut n.subtree, "AFTER").await;
            if !text.contains("PARENT-LAST") {
                text.push_str(&crate::tests::http_tests::read_until(&mut n.subtree, "PARENT-LAST").await);
            }
            assert!(text.contains("PARENT-LAST"), "control: the parent's own event arrives: {text:?}");
            assert!(text.contains("AFTER"), "control: the event published after the change arrives: {text:?}");
            assert!(
                !text.contains("LATE-A") && !text.contains("LATE-B"),
                "a drained event from before the policy change reached the subtree subscriber: {text:?}"
            );
            assert!(
                !text.contains("event: gap"),
                "a subtree stream is told nothing about what the floor withheld: {text:?}"
            );
        })
        .await;
    }

    /// A verb subscription skips the late events as `not-readable` (ADR-0110 D3's reason set does not grow),
    /// though its registrant can read the object now, and runs for the event after the change.
    /// Kills: a delivery gate that decides late events against current state only (both LATE events run the
    /// target); a new reason word in the log.
    #[tokio::test(flavor = "multi_thread")]
    async fn pg_a_late_drain_is_skipped_by_a_verb_subscription_as_not_readable() {
        use tracing_subscriber::layer::SubscriberExt as _;
        with_scratch_db(big_bounds(), |pg, _url| async move {
            let (n, seqs) = late_node(&pg, "pglate/sub2/x", Some("s1278late")).await;
            let st = n.st.clone();
            let mut tap = n.bus.tap_subscribe();
            let pool = pg.event_transport.backend.pool();
            let mut last_seen = 0i64;
            deliver_since(&pool, &n.bus, &mut last_seen).await;
            let mut drained = Vec::new();
            while let Ok(ev) = tap.try_recv() {
                if ev.name == "note" {
                    drained.push(ev);
                }
            }
            assert_eq!(drained.len(), 3, "setup: the drain handed the bus all three notes: {drained:?}");
            let layer = crate::telemetry::test_capture::CaptureLayer::new();
            let _g = tracing::subscriber::set_default(tracing_subscriber::registry().with(layer.clone()));
            tracing::callsite::rebuild_interest_cache();
            let mut delivered = Vec::new();
            for ev in &drained {
                if crate::registrations::deliver_event(&st, ev).await == 1 {
                    delivered.push(ev.seq);
                }
            }
            st.regs.firings_idle().await;
            assert_eq!(delivered, vec![seqs[2]], "only the event after the change is delivered to the subscription");
            let lines: Vec<String> = layer
                .events()
                .iter()
                .filter_map(|e| e.fields.get("message").cloned())
                .filter(|m| m.contains("delivery skipped by the read gate"))
                .collect();
            for late in &seqs[..2] {
                assert!(
                    lines.iter().any(|m| m.contains("reason=not-readable") && m.contains(&format!("seq={late}"))),
                    "the late event {late} is skipped as not-readable: {lines:?}"
                );
            }
        })
        .await;
    }

    /// Each local subscriber's gate reads the floor for itself. A drained event A was admitted against is held
    /// back from B when a change committed between the two gates, though B shares A's event.
    /// Kills: a floor read shared by the subscribers of one event (B is given the event on A's old answer).
    #[tokio::test(flavor = "multi_thread")]
    async fn pg_a_second_subscribers_gate_reads_the_floor_after_a_change_the_first_did_not_see() {
        with_scratch_db(big_bounds(), |pg, _url| async move {
            let exec = crate::wasm_exec::WasmtimeExecutor::new(pg.store.clone()).expect("executor");
            let bus = exec.event_bus();
            bus.set_transport(pg.event_transport.clone());
            let mut st = crate::tests::http_tests::mk_state(Arc::new(exec), None, Default::default());
            Arc::get_mut(&mut st).expect("sole owner").event_bus = bus.clone();
            let topic = "pgfloor/shared";
            assert_eq!(
                http(&st, "PUT", &format!("/act/{topic}"), r#"{"k":"v","$policy":{"read":["public"]}}"#).await,
                axum::http::StatusCode::CREATED
            );
            let mut a = open_stream(&st, &format!("/act/{topic}")).await;
            let mut b = open_stream(&st, &format!("/act/{topic}")).await;
            let _ = tokio::time::timeout(Duration::from_millis(300), tokio_stream::StreamExt::next(&mut a)).await;
            let _ = tokio::time::timeout(Duration::from_millis(300), tokio_stream::StreamExt::next(&mut b)).await;
            pg.event_transport.publish(topic, "note", "{\"m\":\"SHARED\"}", None);
            let pool = pg.event_transport.backend.pool();
            let mut last_seen = 0i64;
            deliver_since(&pool, &bus, &mut last_seen).await;
            let text_a = crate::tests::http_tests::read_until(&mut a, "SHARED").await;
            assert!(
                text_a.contains("SHARED"),
                "control: the first subscriber's gate ran before the change and admits the event: {text_a:?}"
            );
            assert_eq!(
                http(&st, "PUT", &format!("/act/{topic}"), r#"{"k":"v2","$policy":{"read":["public","owner"]}}"#).await,
                axum::http::StatusCode::NO_CONTENT,
                "setup: the harmless change commits"
            );
            pg.event_transport.publish(topic, "note", "{\"m\":\"LAST\"}", None);
            deliver_since(&pool, &bus, &mut last_seen).await;
            let text_b = crate::tests::http_tests::read_until(&mut b, "LAST").await;
            assert!(text_b.contains("LAST"), "control: the event published after the change arrives: {text_b:?}");
            assert!(
                !text_b.contains("SHARED"),
                "the second subscriber was given an event published before a change its gate ran after: {text_b:?}"
            );
            assert_eq!(text_b.matches("event: gap").count(), 1, "one gap for the withheld event: {text_b:?}");
        })
        .await;
    }

    /// Without any authorization change the same drain delivers everything normally, to the stream and to the
    /// subscription: the late-delivery floor costs nothing where nothing changed.
    /// Kills: a floor that refuses every drained event.
    #[tokio::test(flavor = "multi_thread")]
    async fn pg_a_drain_with_no_policy_change_delivers_every_event() {
        with_scratch_db(big_bounds(), |pg, _url| async move {
            let exec = crate::wasm_exec::WasmtimeExecutor::new(pg.store.clone()).expect("executor");
            let bus = exec.event_bus();
            bus.set_transport(pg.event_transport.clone());
            let mut st = crate::tests::http_tests::mk_state(Arc::new(exec), None, Default::default());
            Arc::get_mut(&mut st).expect("sole owner").event_bus = bus.clone();
            let topic = "pglate/plain/x";
            assert_eq!(
                http(&st, "PUT", &format!("/act/{topic}"), r#"{"k":"v"}"#).await,
                axum::http::StatusCode::CREATED
            );
            let mut exact = open_stream(&st, &format!("/act/{topic}")).await;
            let _ = tokio::time::timeout(Duration::from_millis(300), tokio_stream::StreamExt::next(&mut exact)).await;
            let t = &pg.event_transport;
            t.publish(topic, "note", "{\"m\":\"ONE\"}", None);
            assert_eq!(
                http(&st, "PUT", &format!("/act/{topic}"), r#"{"k":"v2"}"#).await,
                axum::http::StatusCode::NO_CONTENT
            );
            t.publish(topic, "note", "{\"m\":\"TWO\"}", None);
            let pool = pg.event_transport.backend.pool();
            let mut last_seen = 0i64;
            deliver_since(&pool, &bus, &mut last_seen).await;
            let text = crate::tests::http_tests::read_until(&mut exact, "TWO").await;
            assert!(
                text.contains("ONE") && text.contains("TWO"),
                "an unchanged object's drained events must arrive: {text:?}"
            );
            assert!(!text.contains("event: gap"), "and no gap: {text:?}");
        })
        .await;
    }

    // ---- ADR-0158 D7: a mark that took no event after it must not leave the next runs' events dropped ----

    /// A node whose isolated runs are answered by a stub worker reading whatever `reply` holds, over a
    /// scratch database, with an HTTP front for the data plane and the operator's reown.
    #[cfg(unix)]
    struct IsoNode {
        fx: crate::tests::replay_floor_tests::Fx,
        pe: Arc<crate::process_exec::ProcessExecutor>,
        reply: std::path::PathBuf,
        _dir: tempfile::TempDir,
    }

    #[cfg(unix)]
    fn iso_node(pg: &crate::pg::PgBackends) -> IsoNode {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempfile::tempdir().unwrap();
        let reply = dir.path().join("reply.json");
        let script = dir.path().join("stub-worker.sh");
        std::fs::write(&script, format!("#!/bin/sh\ncat '{}'\n", reply.display())).unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        let inner = crate::wasm_exec::WasmtimeExecutor::new(pg.store.clone()).expect("executor");
        crate::tests::test_support::register_stub_route(&inner, "any:thing");
        let bus = inner.event_bus();
        bus.set_transport(pg.event_transport.clone());
        let mut pe = crate::process_exec::ProcessExecutor::new(inner, None).unwrap();
        pe.set_confinement(None);
        pe.set_exe(script);
        let pe = Arc::new(pe);
        let fx = crate::tests::replay_floor_tests::Fx::over(pg.store.clone(), pe.clone(), bus, false);
        IsoNode { fx, pe, reply, _dir: dir }
    }

    /// One isolated run whose reply publishes `marker` as a verb on `topic` (and reports `pending` marks).
    #[cfg(unix)]
    async fn iso_run(n: &IsoNode, topic: &str, marker: &str, extra: serde_json::Value, pending: &[&str]) {
        use crate::executors::Executor as _;
        let mut events = vec![serde_json::json!([topic, "note", format!(r#"{{"m":"{marker}"}}"#), true])];
        events.extend(extra.as_array().cloned().unwrap_or_default());
        let body = serde_json::json!({ "ok": true, "output_b64": "", "consumed_fuel": 0, "events": events, "pending_marks": pending });
        std::fs::write(&n.reply, crate::frames::reply_frame(body.to_string().as_bytes())).unwrap();
        let pe = n.pe.clone();
        tokio::task::spawn_blocking(move || {
            let _ = pe.invoke(
                "any:thing",
                Some(crate::wasm_exec::VerbKind::Action),
                &crate::auth::Principal::anonymous(),
                Vec::new(),
            );
        })
        .await
        .expect("the run");
    }

    /// The data of every event the shared log holds for `topic`.
    #[cfg(unix)]
    async fn logged(n: &IsoNode, topic: &str) -> String {
        let (bus, t) = (n.fx.st.event_bus.clone(), topic.to_string());
        tokio::task::spawn_blocking(move || {
            bus.subscribe(&t, 0).0.into_iter().map(|e| e.data).collect::<Vec<_>>().join(" ")
        })
        .await
        .expect("replay")
    }

    /// Three isolated runs in a row, each publishing its own marker: the markers the log does not hold.
    #[cfg(unix)]
    async fn undelivered(n: &IsoNode, topic: &str, markers: [&str; 3]) -> Vec<String> {
        let mut missing = Vec::new();
        for m in markers {
            iso_run(n, topic, m, serde_json::json!([]), &[]).await;
            if !logged(n, topic).await.contains(m) {
                missing.push(m.to_string());
            }
        }
        missing
    }

    /// A worker's event on a topic PostgreSQL cannot hold does not cost the reply its other events.
    /// Kills: the parent asking the log about a topic that is not an object path.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread")]
    async fn pg_a_worker_event_on_a_topic_with_u0000_leaves_the_other_events_of_the_reply() {
        with_scratch_db(big_bounds(), |pg, _url| async move {
            let n = iso_node(&pg);
            let topic = n.fx.p("nul");
            n.fx.must_put(&n.fx.alice, &topic, r#"{"k":"v"}"#).await;
            let nul = format!("{topic}{}x", char::from(0u8));
            iso_run(&n, &topic, "KEPT", serde_json::json!([[nul, "note", "{}", true]]), &[]).await;
            let log = logged(&n, &topic).await;
            assert!(log.contains("KEPT"), "the ordinary event is in the log: {log:?}");
        })
        .await;
    }

    /// An online reown stamps its mark and publishes nothing after it. The next isolated run on that object
    /// is dispatched after the change, so its events are delivered, and so are the runs after it. At the
    /// dispatch the cluster's last allocated seq equals that mark, which a floor test of `at or above` reads
    /// as a change during the run: every later run on a quiet cluster loses its events too.
    /// Kills: a dispatch mark that a mark stamped before it can equal (the runs' events are dropped, run
    /// after run, until an unrelated publish moves the sequence).
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread")]
    async fn pg_isolated_runs_after_an_online_reown_deliver_their_events() {
        with_scratch_db(big_bounds(), |pg, _url| async move {
            let n = iso_node(&pg);
            let topic = n.fx.p("ro");
            n.fx.must_put(
                &n.fx.alice,
                &topic,
                &format!(r#"{{"k":"v",{}"#, &crate::tests::replay_floor_tests::policy(&["owner"], false)[1..]),
            )
            .await;
            let body =
                serde_json::json!({"from": "alice", "to": "carol", "path": topic, "subtree": false, "dryRun": false})
                    .to_string();
            let r = n.fx.call("POST", "/admin/reown", &n.fx.op, Some("application/json"), body.as_bytes()).await;
            assert_eq!(r.status, axum::http::StatusCode::OK, "setup: the reown ran: {}", r.text());
            let mark = n.fx.mark(&topic).expect("setup: the reown stamped a mark").1;
            assert_eq!(
                crate::events::EventTransport::replay_mark(&*pg.event_transport).map(|m| m.1),
                Some(mark),
                "setup: no seq was allocated after the reown's mark"
            );
            let missing = undelivered(&n, &topic, ["P1", "P2", "P3"]).await;
            assert!(missing.is_empty(), "isolated runs after an online reown lost their events: {missing:?}");
        })
        .await;
    }

    /// The parent dates a worker's `pending` mark after the run, and takes no event after it. A later
    /// isolated run on the object is delivered, three in a row.
    /// Kills: a dispatch mark equal to the mark the parent just stamped (the next runs are dropped, run after
    /// run, until an unrelated publish moves the sequence).
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread")]
    async fn pg_isolated_runs_after_a_parent_dates_a_pending_mark_deliver_their_events() {
        with_scratch_db(big_bounds(), |pg, _url| async move {
            let n = iso_node(&pg);
            let topic = n.fx.p("pend");
            n.fx.must_put(&n.fx.alice, &topic, r#"{"k":"v"}"#).await;
            let mut attrs = pg.store.get_attrs(&topic).expect("read");
            attrs.insert(crate::replay_floor::ATTR.to_string(), crate::replay_floor::PENDING.into());
            pg.store.put_attrs(&topic, &attrs).expect("store the worker's pending mark");
            // The run that reported the mark: whether its own events are kept is the republish's own rule.
            iso_run(
                &n,
                &topic,
                "RUN-WITH-THE-COMMIT",
                serde_json::json!([[topic, "onChange", "{}", false]]),
                &[&topic],
            )
            .await;
            let stored = n.fx.stored(&topic);
            let v = stored.get(crate::replay_floor::ATTR).and_then(|v| v.as_str()).unwrap_or_default().to_string();
            assert!(
                !v.is_empty() && !crate::replay_floor::is_pending(&v),
                "setup: the parent replaced the pending mark with a dated one: {v:?}"
            );
            let missing = undelivered(&n, &topic, ["Q1", "Q2", "Q3"]).await;
            assert!(
                missing.is_empty(),
                "isolated runs after the parent dated a pending mark lost their events: {missing:?}"
            );
        })
        .await;
    }

    // ---- ADR-0161 D10: an HTTP frame reserves its sequence value before it starts -------------------------

    /// An HTTP frame's buffered event is dropped, with a seq-0 gap, when a `$policy` change lands on its topic
    /// mid-frame, and kept when the change came first: the frame's `S0` is reserved from the cluster's
    /// sequence, so a mark stamped before it is strictly below it even on a quiet log.
    /// Kills: an `S0` read from the sequence's `last_value` (equal to the earlier change's mark, so it drops the
    /// event the earlier change does not govern), and a frame that publishes its buffer without the floor check.
    #[tokio::test(flavor = "multi_thread")]
    async fn pg_an_http_frame_reserves_its_floor_mark_and_drops_events_a_mid_frame_change_governs() {
        with_scratch_db(big_bounds(), |pg, _url| async move {
            let e = crate::wasm_exec::http_commit_tests::rig_on(pg.store.clone(), false);
            e.event_bus().set_transport(pg.event_transport.clone());
            let t = pg.event_transport.clone();
            let (run, before_topic) =
                tokio::task::block_in_place(|| crate::wasm_exec::http_commit_tests::floor_cells_on(&e));
            let kept =
                |topic: &str| t.replay(topic, 0, 256, 1 << 20).0.into_iter().filter(|ev| ev.name == "note").count();
            assert_eq!(kept(&run.topic), 0, "the event built before the mid-frame change was published across it");
            assert!(
                run.topic_live.iter().any(|f| f.0 == 0 && f.1 == "gap"),
                "its subscriber got no seq-0 gap: {:?}",
                run.topic_live
            );
            assert_eq!(kept(&run.other), 1, "control: the topic no change touched keeps its event");
            assert_eq!(
                kept(&before_topic),
                1,
                "control: a change made before the frame started does not drop its event"
            );
        })
        .await;
    }

    /// Under isolation the parent reserves the frame's mark from the cluster's sequence before it starts the
    /// worker, and the worker's buffered event is dropped, with a seq-0 gap, when a `$policy` change lands
    /// between the two. The worker reaches the same database.
    /// Kills: a parent that reserves nothing (or reads the sequence's high-water) and republishes the
    /// worker's events unchecked.
    #[tokio::test(flavor = "multi_thread")]
    async fn pg_an_isolated_http_frame_reserves_its_mark_before_the_worker_starts_and_drops_a_governed_event() {
        with_scratch_db(big_bounds(), |pg, url| async move {
            let r = crate::wasm_exec::http_isolation_tests::Rig::held_on_pg(pg.store.clone(), &url);
            r.set_transport(pg.event_transport.clone());
            let t = pg.event_transport.clone();
            let f = tokio::task::block_in_place(|| {
                crate::wasm_exec::http_isolation_tests::floor_across_a_policy_change(&r)
            });
            let kept =
                |topic: &str| t.replay(topic, 0, 256, 1 << 20).0.into_iter().filter(|ev| ev.name == "note").count();
            assert_eq!(
                kept(&f.topic),
                0,
                "the worker's event built before the mid-frame change was published across it"
            );
            assert!(
                f.topic_live.iter().any(|x| x.0 == 0 && x.1 == "gap"),
                "its subscriber got no seq-0 gap: {:?}",
                f.topic_live
            );
            assert_eq!(kept(&f.other), 1, "control: the topic no change touched keeps its event");
            assert_eq!(kept(&f.before), 1, "control: a change made before the frame started does not drop its event");
        })
        .await;
    }

    // ---- ADR-0158 D7/D10: a dispatch reserves its sequence value, so a mark can never equal it -------------

    /// A dispatch takes a value of its own from the cluster's sequence rather than reading its high-water, so
    /// a mark stamped before it is strictly below it and one stamped after is at or above it.
    /// Kills: a dispatch that reads `last_value` (it equals the mark a quiet cluster's last change stamped).
    #[tokio::test(flavor = "multi_thread")]
    async fn pg_a_dispatch_reserves_a_fresh_sequence_value() {
        with_scratch_db(big_bounds(), |pg, _url| async move {
            let bus = EventBus::new();
            bus.set_transport(pg.event_transport.clone());
            pg.event_transport.publish("pgev/r", "n", "{}", None);
            let m0 = bus.replay_mark().expect("a mark").1;
            let s1 = bus.dispatch_mark();
            let s2 = bus.dispatch_mark();
            assert!(m0 < s1, "a dispatch is above a mark stamped before it ({m0} < {s1})");
            assert!(s1 < s2, "and two dispatches differ ({s1} < {s2})");
            let after = bus.replay_mark().expect("a mark").1;
            assert!(after >= s2, "a mark stamped after a dispatch is at or above it ({after} >= {s2})");
        })
        .await;
    }

    /// A reserved value no event used leaves a hole in the log. Draining past it delivers the next event with
    /// no gap, and a resume across it signals no gap.
    /// Kills: a drain that requires contiguous seqs; a gap decided by a distance.
    #[tokio::test(flavor = "multi_thread")]
    async fn pg_a_reserved_value_leaves_a_hole_the_drain_and_replay_pass_without_a_gap() {
        with_scratch_db(big_bounds(), |pg, _url| async move {
            let t = &pg.event_transport;
            let bus = EventBus::new();
            bus.set_transport(t.clone());
            let e1 = t.publish("pgev/h", "first", "{}", None);
            let reserved = bus.dispatch_mark();
            let e2 = t.publish("pgev/h", "second", "{}", None);
            assert!(
                e1 < reserved && reserved < e2,
                "setup: the dispatch took a value between the two events ({e1} < {reserved} < {e2})"
            );
            let seen = drained(&pg).await;
            assert!(
                !seen.iter().any(|e| e.name == "gap"),
                "a hole is not a gap: {:?}",
                seen.iter().map(|e| e.name.as_str()).collect::<Vec<_>>()
            );
            assert_eq!(
                seen.iter().filter(|e| e.name == "second").count(),
                1,
                "the event after the hole is delivered once"
            );
            let (rows, gap) = t.replay("pgev/h", e1, 256, 1 << 20);
            assert_eq!(
                (rows.iter().map(|e| e.name.as_str()).collect::<Vec<_>>(), gap),
                (vec!["second"], false),
                "a resume across the hole replays the next event, none missed"
            );
        })
        .await;
    }

    /// Both the mark's read of the sequence (ADR-0158 D2) and a dispatch's reservation depend on the sequence
    /// handing out one value at a time, with no per-session block of cached values.
    /// Kills: a sequence with a cache above one (a `last_value` read stops bounding what another session took).
    #[tokio::test(flavor = "multi_thread")]
    async fn pg_the_event_sequence_keeps_cache_one() {
        with_scratch_db(big_bounds(), |_pg, url| async move {
            let mut c = conn(&url).await;
            let cache: i64 =
                sqlx::query_scalar("SELECT cache_size FROM pg_sequences WHERE sequencename = 'event_log_seq_seq'")
                    .fetch_one(&mut c)
                    .await
                    .expect("the event sequence");
            assert_eq!(cache, 1, "event_log_seq_seq caches values per session");
        })
        .await;
    }

    // ---- ADR-0159: an onDelete's pre-delete read set through the event log -----------------------------------

    fn rset(atoms: Vec<crate::policy::ReadAtom>) -> crate::policy::PreDeleteRead {
        crate::policy::PreDeleteRead::from_atoms(atoms)
    }

    fn sample_set() -> crate::policy::PreDeleteRead {
        use crate::policy::ReadAtom::*;
        rset(vec![Sub("alice".into()), Role("r".into()), Claim("k".into(), "v".into())])
    }

    /// Every event this node's `deliver_since` hands its local bus, as a peer's subscriber sees them.
    async fn drained(pg: &crate::pg::PgBackends) -> Vec<Event> {
        let bus = EventBus::new();
        let mut tap = bus.tap_subscribe();
        let pool = pg.event_transport.backend.pool();
        let mut last = 0i64;
        deliver_since(&pool, &bus, &mut last).await;
        let mut out = Vec::new();
        while let Ok(ev) = tap.try_recv() {
            out.push(ev);
        }
        out
    }

    /// A set published on node A reaches node B's local bus (and A's own) attached to its `onDelete`, and
    /// an `onChange` or a set-less `onDelete` published beside it carries none.
    #[tokio::test(flavor = "multi_thread")]
    async fn pg_ondelete_carries_its_read_set_to_every_node() {
        scratch_nodes(2, |url| async move {
            let (a, b) = (node(&url, big_bounds()), node(&url, big_bounds()));
            let topic = "pgev/rs/obj";
            let set = sample_set();
            let with_set = a.event_transport.publish(topic, "onDelete", "{}", Some(&set));
            let change = a.event_transport.publish(topic, "onChange", "{}", None);
            let bare = a.event_transport.publish(topic, "onDelete", "{}", None);
            assert!(with_set > 0 && change > 0 && bare > 0, "fixture: the appends committed");
            for (who, pg) in [("B", &b), ("A", &a)] {
                let evs = drained(pg).await;
                let find = |seq: u64| {
                    evs.iter().find(|e| e.seq == seq).unwrap_or_else(|| panic!("node {who} did not drain seq {seq}"))
                };
                assert_eq!(
                    find(with_set).pre_delete_read.as_deref(),
                    Some(&set),
                    "node {who}: the onDelete carries its set"
                );
                assert!(find(change).pre_delete_read.is_none(), "node {who}: an onChange carries none");
                assert!(
                    find(bare).pre_delete_read.is_none(),
                    "node {who}: an onDelete published without a set carries none"
                );
            }
        })
        .await;
    }

    /// Replay serves the log's history and never the set: it holds no `onDelete` the gate must decide
    /// (ADR-0143's incarnation rule), so it does not select the column.
    #[tokio::test(flavor = "multi_thread")]
    async fn pg_replay_carries_no_read_set() {
        with_scratch_db(big_bounds(), |pg, _url| async move {
            let topic = "pgev/rs/replay";
            let seq = pg.event_transport.publish(topic, "onDelete", "{}", Some(&sample_set()));
            assert!(seq > 0);
            let after = pg.event_transport.publish(topic, "onChange", "{}", None);
            assert!(after > 0);
            let (rows, _gap) = pg.event_transport.replay(topic, 0, 16, 1 << 20);
            // The deletion floor (ADR-0156 D5) keeps the onDelete itself out of replay, so the control is the
            // later event, which a replay does serve.
            assert!(rows.iter().any(|e| e.seq == after), "control: the post-delete event is in the replay");
            assert!(rows.iter().all(|e| e.seq != seq), "the onDelete sits at the floor and is not replayed");
            assert!(rows.iter().all(|e| e.pre_delete_read.is_none()), "a replayed event carries no set");
        })
        .await;
    }

    /// Only an `onDelete` row may hold the column (the CHECK), whatever writes it.
    #[tokio::test(flavor = "multi_thread")]
    async fn pg_only_an_ondelete_row_may_hold_a_read_set() {
        with_scratch_db(big_bounds(), |_pg, url| async move {
            let mut c = conn(&url).await;
            let insert = |name: &'static str| {
                sqlx::query(
                    "INSERT INTO event_log (topic, name, data, created_at, bytes, topic_key, pre_delete_read) \
                     VALUES ('pgev/rs/ck', $1, '{}', 0, 70, sha256(convert_to('pgev/rs/ck', 'UTF8')), '[]')",
                )
                .bind(name)
            };
            insert("onDelete").execute(&mut c).await.expect("an onDelete row may hold a set");
            let err = insert("onChange").execute(&mut c).await.expect_err("any other event may not");
            let code = err.as_database_error().and_then(|d| d.code()).map(|c| c.to_string());
            assert_eq!(
                code.as_deref(),
                Some("23514"),
                "refused by the CHECK constraint, not for another reason: {err}"
            );
        })
        .await;
    }

    /// The row's byte charge includes the encoded set, and the ledger counts it, so the bound on the log
    /// holds with sets in it.
    #[tokio::test(flavor = "multi_thread")]
    async fn pg_the_charge_of_an_ondelete_includes_its_read_set() {
        with_scratch_db(big_bounds(), |pg, url| async move {
            let mut c = conn(&url).await;
            let (topic, data) = ("pgev/rs/charge", r#"{"event":"onDelete"}"#);
            let set = sample_set();
            let encoded = set.encode().len() as i64;
            assert!(encoded > 0, "fixture: a set encodes to something");
            let before = ledger(&mut c).await.bytes;
            let del = pg.event_transport.publish(topic, "onDelete", data, Some(&set));
            let mid = ledger(&mut c).await.bytes;
            let chg = pg.event_transport.publish(topic, "onChange", data, None);
            let after = ledger(&mut c).await.bytes;
            let row_bytes = |seq: u64| {
                let url = url.clone();
                async move {
                    let mut c = conn(&url).await;
                    sqlx::query_scalar::<_, i64>("SELECT bytes FROM event_log WHERE seq = $1")
                        .bind(seq as i64)
                        .fetch_one(&mut c)
                        .await
                        .expect("row")
                }
            };
            assert_eq!(
                row_bytes(del).await,
                charge(topic, "onDelete", data) + encoded,
                "the row's charge is the event's plus the set's"
            );
            assert_eq!(mid - before, charge(topic, "onDelete", data) + encoded, "the ledger moved by the same");
            assert_eq!(row_bytes(chg).await, charge(topic, "onChange", data), "an onChange pays for no set");
            assert_eq!(after - mid, charge(topic, "onChange", data));
        })
        .await;
    }

    /// A malformed column decodes to no set, with one log line naming the seq, and the gate then withholds
    /// the event: it never reads as an empty (deny) or a full set.
    #[tokio::test(flavor = "multi_thread")]
    async fn pg_a_malformed_read_set_column_is_withheld_with_one_log_line() {
        use crate::telemetry::test_capture::CaptureLayer;
        use tracing_subscriber::layer::SubscriberExt;
        with_scratch_db(big_bounds(), |pg, url| async move {
            let mut c = conn(&url).await;
            let set = sample_set();
            let good = pg.event_transport.publish("pgev/rs/bad", "onDelete", "{}", Some(&set));
            let bogus = pg.event_transport.publish("pgev/rs/bad", "onDelete", "{}", Some(&set));
            let junk = pg.event_transport.publish("pgev/rs/bad", "onDelete", "{}", Some(&set));
            for (seq, raw) in [(bogus, r#"{"t":"bogus"}"#), (junk, "not json")] {
                sqlx::query("UPDATE event_log SET pre_delete_read = $1 WHERE seq = $2")
                    .bind(raw)
                    .bind(seq as i64)
                    .execute(&mut c)
                    .await
                    .expect("corrupt");
            }
            let layer = CaptureLayer::new();
            let _g = tracing::subscriber::set_default(tracing_subscriber::registry().with(layer.clone()));
            let evs = drained(&pg).await;
            let get = |seq: u64| evs.iter().find(|e| e.seq == seq).expect("drained");
            assert_eq!(get(good).pre_delete_read.as_deref(), Some(&set), "control: the intact row decodes");
            assert!(
                get(bogus).pre_delete_read.is_none() && get(junk).pre_delete_read.is_none(),
                "a malformed column is no set"
            );
            let warns: Vec<String> = layer
                .events()
                .into_iter()
                .filter(|e| e.level == "WARN")
                .map(|e| e.fields.values().cloned().collect::<Vec<_>>().join(" "))
                .collect();
            for seq in [bogus, junk] {
                let n = warns.iter().filter(|l| l.contains(&seq.to_string())).count();
                assert_eq!(n, 1, "exactly one log line names seq {seq}: {warns:?}");
            }
            assert!(!warns.iter().any(|l| l.contains(&good.to_string())), "the intact row logs nothing: {warns:?}");
            let exec = crate::wasm_exec::WasmtimeExecutor::new(Arc::new(crate::store::MemStore::new())).expect("exec");
            let who = crate::auth::Principal { subject: Some("alice".into()), ..Default::default() };
            assert_eq!(
                crate::registrations::event_read_gate(&exec, get(good), &who),
                Ok(()),
                "control: the intact set admits alice"
            );
            for seq in [bogus, junk] {
                assert_eq!(
                    crate::registrations::event_read_gate(&exec, get(seq), &who),
                    Err("no-pre-delete-snapshot"),
                    "a malformed column is withheld as no snapshot"
                );
            }
        })
        .await;
    }

    /// The leader prune clears the set from rows older than the cutoff and nothing else: the rows stay for
    /// replay and gap accounting, and the ledger does not move.
    #[tokio::test(flavor = "multi_thread")]
    async fn pg_prune_tick_clears_old_read_sets_and_keeps_the_rows() {
        with_scratch_db(big_bounds(), |pg, url| async move {
            let mut c = conn(&url).await;
            let t = &pg.event_transport;
            let (topic, set) = ("pgev/rs/clear", sample_set());
            let old1 = t.publish(topic, "onDelete", "{}", Some(&set));
            let old2 = t.publish(topic, "onDelete", "{}", Some(&set));
            let old_change = t.publish(topic, "onChange", "{}", None);
            let fresh = t.publish(topic, "onDelete", "{}", Some(&set));
            let now = crate::store::now_unix() as i64;
            sqlx::query("UPDATE event_log SET created_at = $1 WHERE seq = ANY($2)")
                .bind(now - 7200)
                .bind(vec![old1 as i64, old2 as i64, old_change as i64])
                .execute(&mut c)
                .await
                .expect("age the rows");
            // One connection serves every read: a test's raw connections are budgeted up front.
            async fn held(c: &mut sqlx::PgConnection, seq: u64) -> Option<String> {
                sqlx::query_scalar::<_, Option<String>>("SELECT pre_delete_read FROM event_log WHERE seq = $1")
                    .bind(seq as i64)
                    .fetch_one(c)
                    .await
                    .expect("row")
            }
            assert!(
                held(&mut c, old1).await.is_some() && held(&mut c, fresh).await.is_some(),
                "fixture: the sets are stored"
            );
            let ledger_before = ledger(&mut c).await;
            crate::pg::prune_tick(&mut c, now - 3600, 0).await;
            assert!(
                held(&mut c, old1).await.is_none() && held(&mut c, old2).await.is_none(),
                "an old row's set is cleared"
            );
            assert!(held(&mut c, fresh).await.is_some(), "a row inside the window keeps its set");
            assert_eq!(retained_seqs(&mut c).await, vec![old1, old2, old_change, fresh], "every row stays");
            assert_eq!(
                ledger(&mut c).await,
                ledger_before,
                "n_rows and bytes are unchanged (the ledger stays an upper bound)"
            );
            // A node draining after the clear sees no set, so the gate withholds.
            let evs = drained(&pg).await;
            assert!(
                evs.iter().find(|e| e.seq == old1).expect("drained").pre_delete_read.is_none(),
                "cleared means withheld"
            );
            assert!(evs.iter().find(|e| e.seq == fresh).expect("drained").pre_delete_read.is_some());
        })
        .await;
    }

    /// The clear does not wait on a row another transaction holds (it skips it and takes the rest).
    #[tokio::test(flavor = "multi_thread")]
    async fn pg_the_read_set_clear_does_not_wait_on_locked_rows() {
        with_scratch_db(big_bounds(), |pg, url| async move {
            let t = &pg.event_transport;
            let set = sample_set();
            let seqs: Vec<i64> =
                (0..4).map(|_| t.publish("pgev/rs/lock", "onDelete", "{}", Some(&set)) as i64).collect();
            let mut c = conn(&url).await;
            sqlx::query("UPDATE event_log SET created_at = 0 WHERE seq = ANY($1)")
                .bind(&seqs)
                .execute(&mut c)
                .await
                .expect("age");
            let (locked, free) = (seqs[..2].to_vec(), seqs[2..].to_vec());
            let mut other = conn(&url).await;
            let mut held = other.begin().await.expect("begin");
            let got: Vec<i64> = sqlx::query_scalar("SELECT seq FROM event_log WHERE seq = ANY($1) FOR UPDATE")
                .bind(&locked)
                .fetch_all(&mut *held)
                .await
                .expect("lock the rows");
            assert_eq!(got.len(), 2, "fixture: the rows are held");
            let mut pc = conn(&url).await;
            let now = crate::store::now_unix() as i64;
            let prune = tokio::spawn(async move { crate::pg::prune_tick(&mut pc, now - 3600, 0).await });
            let (waited, _) = crate::pg::test_support::waited_on_held_rows(held, prune).await;
            assert!(!waited, "prune_tick waited on rows another transaction holds");
            let cleared: Vec<i64> = sqlx::query_scalar(
                "SELECT seq FROM event_log WHERE pre_delete_read IS NULL AND seq = ANY($1) ORDER BY seq",
            )
            .bind(&free)
            .fetch_all(&mut c)
            .await
            .expect("cleared");
            assert_eq!(cleared, free, "the rows that were free are cleared");
        })
        .await;
    }

    /// The append function takes the set as its ninth parameter, with no 8-argument overload left behind
    /// (a stale caller must fail, not silently drop the set).
    #[tokio::test(flavor = "multi_thread")]
    async fn pg_append_function_takes_the_read_set_and_leaves_no_old_overload() {
        scratch(|url| async move {
            let _pg = node(&url, bounds(1 << 30, 100));
            let mut c = conn(&url).await;
            let sigs: Vec<(i16, String)> = sqlx::query_as(
                "SELECT pronargs, pg_get_function_identity_arguments(oid) FROM pg_proc WHERE proname = 'restact_event_append'",
            )
            .fetch_all(&mut c)
            .await
            .expect("pg_proc");
            assert_eq!(sigs.len(), 1, "one signature only: {sigs:?}");
            assert_eq!(sigs[0].0, 9, "the nine-argument form: {sigs:?}");
            assert!(sigs[0].1.contains("p_pre_delete_read text"), "the set is a text parameter: {sigs:?}");
            let old = sqlx::query(
                "SELECT restact_event_append('pgev/old', 'x', '{}', 0, 70, sha256(convert_to('pgev/old', 'UTF8')), 1073741824, 100)",
            )
            .execute(&mut c)
            .await;
            assert!(old.is_err(), "the old eight-argument call no longer exists");
        })
        .await;
    }

    // ---- ADR-0158 D2: the authorization mark's high-water -------------------------------------------------

    /// The bus mark on PostgreSQL is the `event_log` sequence's high-water (`last_value`, 0 when never called),
    /// the same on every node, never `max(seq)` of the table: a number allocated by an append still in flight
    /// sits above every committed row.
    /// Kills: a mark read from `max(seq)`; a mark of 0 on a fresh sequence read as 1; a per-node epoch.
    #[tokio::test(flavor = "multi_thread")]
    async fn pg_replay_mark_is_the_sequence_high_water_with_a_constant_epoch() {
        scratch_nodes(2, |url| async move {
            let (a, b) = (node(&url, big_bounds()), node(&url, big_bounds()));
            let (bus_a, bus_b) = (EventBus::new(), EventBus::new());
            bus_a.set_transport(a.event_transport.clone());
            bus_b.set_transport(b.event_transport.clone());
            let (epoch_a, fresh) = bus_a.replay_mark().expect("a transport-backed bus has a mark");
            assert_eq!(fresh, 0, "the sequence has never been called");
            assert_eq!(bus_b.replay_mark().map(|m| m.0), Some(epoch_a.clone()), "the epoch is the same on every node");
            let published = bus_a.publish("pgev/mark", "e", "{}").seq;
            assert_eq!(bus_a.replay_mark(), Some((epoch_a.clone(), published)));
            assert_eq!(
                bus_b.replay_mark(),
                Some((epoch_a.clone(), published)),
                "another node reads the cluster's high-water, not its own counter"
            );
            // A number allocated and never committed (a rolled-back append) still bounds every later event.
            let mut c = conn(&url).await;
            let burned: i64 =
                sqlx::query_scalar("SELECT nextval('event_log_seq_seq')").fetch_one(&mut c).await.expect("nextval");
            assert_eq!(
                bus_a.replay_mark(),
                Some((epoch_a, burned as u64)),
                "the mark is an upper bound on every allocated seq, committed or not"
            );
        })
        .await;
    }

    // ---- pure -------------------------------------------------------------------------------------------

    /// Whether a resume lost rows to the log's trim: its own topic's mark above the cursor, or the marks floor
    /// above it.
    /// Kills: `<` for `<=` on either term; a mark with no rows; a floor term dropped.
    #[test]
    fn trimmed_past_flags_the_topics_own_mark_and_the_floor() {
        assert!(!trimmed_past(5, None, 0), "no mark, no floor");
        assert!(trimmed_past(7, Some((10, 3)), 0), "below the topic's mark");
        assert!(!trimmed_past(10, Some((10, 3)), 0), "a cursor at the mark");
        assert!(!trimmed_past(11, Some((10, 3)), 0));
        assert!(!trimmed_past(5, Some((10, 0)), 0), "a mark that trimmed no rows");
        assert!(trimmed_past(15, None, 20), "below the floor");
        assert!(!trimmed_past(20, None, 20), "a cursor at the floor");
        assert!(!trimmed_past(21, None, 20));
        assert!(!trimmed_past(u64::MAX, Some((u64::MAX, u64::MAX)), u64::MAX), "nothing is above the maximum");
    }
}
