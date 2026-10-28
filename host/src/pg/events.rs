//! `PgEventTransport` + the per-node LISTEN loop (ADR-0050): cross-node SSE / event
//! fan-out over PostgreSQL.
//!
//! `publish` INSERTs into `event_log` (the `bigserial` is the cluster-wide seq) then
//! `pg_notify`s a tiny seq pointer (dodging the ~8 KB NOTIFY payload cap). Every node
//! runs [`spawn_listener`](PgEventTransport::spawn_listener): on each notification it
//! drains the new rows and re-injects them onto the LOCAL [`EventBus`] via
//! `publish_local`, so SSE subscribers + the subscription-delivery loop on every node
//! observe every event. `replay` serves cross-node history from `event_log` (so a
//! freshly-started node still serves a `Last-Event-ID` backlog).

use std::io;
use std::sync::Arc;
use std::time::Duration;

use sqlx::postgres::PgListener;

use crate::events::{Event, EventBus, EventTransport};

use super::{to_io, PgBackend};

/// An `event_log` row as selected for fan-out / replay.
type EventRow = (i64, String, String, String);

pub struct PgEventTransport {
    backend: Arc<PgBackend>,
    /// How often the node re-reads the whole deployment registry from the store, whatever
    /// the LISTEN connection did (see [`spawn_deployment_listener`](Self::spawn_deployment_listener)).
    resync_interval: Duration,
}

impl PgEventTransport {
    pub(crate) fn new(backend: Arc<PgBackend>, resync_interval: Duration) -> Self {
        Self { backend, resync_interval }
    }

    /// Spawn the LISTEN loop on the dedicated runtime: tail `restact_events`, draining
    /// new `event_log` rows onto `event_bus` (`publish_local`). Reconnects on error and
    /// catches up via the `seq > last_seen` drain (covers the reconnect gap), so a
    /// missed notification never drops an event from a still-connected node.
    pub(crate) fn spawn_listener(&self, event_bus: Arc<EventBus>) {
        let pool = self.backend.pool();
        let listen_pool = self.backend.listener_pool(); // dedicated LISTEN conn (review P-M2)
        self.backend.spawn(async move {
            let mut last_seen: i64 = 0;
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
                if let Err(e) = listener.listen("restact_events").await {
                    tracing::warn!(
                        target: crate::telemetry::facade::TARGET_STORE_PG,
                        "event LISTEN failed: {e}; retrying"
                    );
                    tokio::time::sleep(Duration::from_secs(1)).await;
                    continue;
                }
                // Catch up everything published while (re)connecting, then tail.
                deliver_since(&pool, &event_bus, &mut last_seen).await;
                loop {
                    match listener.recv().await {
                        // Drain all new rows (not just this seq) — idempotent + covers
                        // any notification coalescing/loss.
                        Ok(_notif) => deliver_since(&pool, &event_bus, &mut last_seen).await,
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
    pub(crate) fn spawn_registration_listener(
        &self,
        regs: Arc<crate::registrations::RegState>,
    ) {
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
                            let _ =
                                tokio::task::spawn_blocking(move || regs.reload_from_store()).await;
                        }
                        Ok(Some(_notif)) => {
                            let regs = regs.clone();
                            let _ =
                                tokio::task::spawn_blocking(move || regs.reload_from_store()).await;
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
/// `last_seen`. Routing is by `ev.topic` inside `publish_local`.
async fn deliver_since(pool: &sqlx::PgPool, bus: &EventBus, last_seen: &mut i64) {
    let rows: Result<Vec<EventRow>, _> =
        sqlx::query_as("SELECT seq, topic, name, data FROM event_log WHERE seq > $1 ORDER BY seq")
            .bind(*last_seen)
            .fetch_all(pool)
            .await;
    match rows {
        Ok(rows) => {
            for (seq, topic, name, data) in rows {
                bus.publish_local(Event { seq: seq as u64, topic, name, data, ..Default::default() });
                *last_seen = seq;
            }
        }
        Err(e) => tracing::warn!(
            target: crate::telemetry::facade::TARGET_STORE_PG,
            "event catch-up query failed: {e}"
        ),
    }
}

impl EventTransport for PgEventTransport {
    fn publish(&self, topic: &str, name: &str, data: &str) -> u64 {
        let pool = self.backend.pool();
        let (t, n, d) = (topic.to_string(), name.to_string(), data.to_string());
        let now = crate::store::now_unix() as i64;
        let r: io::Result<u64> = self.backend.block(async move {
            // INSERT allocates the cluster seq (bigserial); NOTIFY carries only the seq
            // pointer, so arbitrary-size `data` is fine.
            let seq: i64 = sqlx::query_scalar(
                "INSERT INTO event_log (topic, name, data, created_at) \
                 VALUES ($1, $2, $3, $4) RETURNING seq",
            )
            .bind(&t)
            .bind(&n)
            .bind(&d)
            .bind(now)
            .fetch_one(&pool)
            .await
            .map_err(to_io)?;
            sqlx::query("SELECT pg_notify('restact_events', $1)")
                .bind(seq.to_string())
                .execute(&pool)
                .await
                .map_err(to_io)?;
            Ok(seq as u64)
        });
        r.unwrap_or_else(|e| {
            // Best-effort (events are push notifications): log + 0 (un-persisted).
            tracing::warn!(
                target: crate::telemetry::facade::TARGET_STORE_PG,
                "event publish failed: {e}"
            );
            0
        })
    }

    fn replay(&self, topic: &str, after: u64, max_events: usize, max_bytes: usize) -> (Vec<Event>, u64) {
        let pool = self.backend.pool();
        let t = topic.to_string();
        let after_i = after as i64;
        let limit = max_events as i64;
        let r: io::Result<(Vec<Event>, u64)> = self.backend.block(async move {
            // The newest rows first, so the read stops at the count cap whatever the log holds.
            let rows: Vec<EventRow> = sqlx::query_as(
                "SELECT seq, topic, name, data FROM event_log \
                 WHERE topic = $1 AND seq > $2 ORDER BY seq DESC LIMIT $3",
            )
            .bind(&t)
            .bind(after_i)
            .bind(limit)
            .fetch_all(&pool)
            .await
            .map_err(to_io)?;
            let mut kept: Vec<Event> = Vec::with_capacity(rows.len());
            let mut bytes = 0usize;
            for (seq, topic, name, data) in rows {
                bytes = bytes.saturating_add(data.len() + name.len() + topic.len());
                if bytes > max_bytes && !kept.is_empty() {
                    break;
                }
                kept.push(Event { seq: seq as u64, topic, name, data, ..Default::default() });
            }
            kept.reverse();
            // A resume whose cursor predates the oldest row returned is told how many rows it missed,
            // and so is one whose cursor predates what the count-only prune left in the log at all (an
            // upper bound: the removed rows may belong to other topics).
            let mut missed = 0u64;
            if after > 0 {
                if let Some(oldest) = kept.first() {
                    let n: i64 = sqlx::query_scalar(
                        "SELECT count(*) FROM event_log WHERE topic = $1 AND seq > $2 AND seq < $3",
                    )
                    .bind(&t)
                    .bind(after_i)
                    .bind(oldest.seq as i64)
                    .fetch_one(&pool)
                    .await
                    .map_err(to_io)?;
                    missed = n.max(0) as u64;
                }
                let first: i64 = sqlx::query_scalar("SELECT COALESCE(min(seq), 0) FROM event_log")
                    .fetch_one(&pool)
                    .await
                    .map_err(to_io)?;
                missed += pruned_after(after, first.max(0) as u64);
            }
            Ok((kept, missed))
        });
        r.unwrap_or_else(|e| {
            tracing::warn!(
                target: crate::telemetry::facade::TARGET_STORE_PG,
                "event replay failed: {e}"
            );
            (Vec::new(), 0)
        })
    }
}

/// How many seqs between a resume cursor and the oldest row the log still holds were pruned.
fn pruned_after(after: u64, oldest_in_log: u64) -> u64 {
    if oldest_in_log == 0 {
        return 0;
    }
    oldest_in_log.saturating_sub(after.saturating_add(1))
}

#[cfg(test)]
mod tests {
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
        let _g = crate::pg::tests::ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        std::env::set_var("RESTACT_PG_ALLOW_PLAINTEXT", "1");
        Some(crate::pg::connect(&url).expect("connect postgres"))
    }

    fn unique_topic(tag: &str) -> String {
        let n = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
        format!("pgev{}x{n}/{tag}", std::process::id())
    }

    /// restact#645: a subscribe reads at most the newest `max_events` rows within `max_bytes`, oldest first,
    /// and a resume whose cursor predates them is told how many rows it missed.
    #[tokio::test(flavor = "multi_thread")]
    async fn pg_event_replay_is_bounded_per_subscribe_and_reports_the_gap() {
        let Some(pg) = connect() else { return };
        let t = &pg.event_transport;
        let topic = unique_topic("bounded");
        let data = format!(r#"{{"p":"{}"}}"#, "r".repeat(20 * 1024));
        let seqs: Vec<u64> = (0..300).map(|i| t.publish(&topic, &format!("e{i}"), &data)).collect();
        assert!(seqs.iter().all(|s| *s > 0));

        // Count cap: 300 rows, the newest 256 within a roomy byte budget.
        let (rows, missed) = t.replay(&topic, seqs[0], 256, 64 * 1024 * 1024);
        assert_eq!(rows.len(), 256);
        assert_eq!(rows[0].seq, seqs[300 - 256]);
        assert_eq!(rows.last().unwrap().seq, seqs[299]);
        assert!(rows.windows(2).all(|w| w[0].seq < w[1].seq), "oldest first");
        assert_eq!(missed, (300 - 256 - 1) as u64, "rows after the cursor that were cut");

        // Byte budget: about 100 rows of 20 KiB fit in 2 MiB.
        let (rows, missed) = t.replay(&topic, seqs[0], 256, 2 * 1024 * 1024);
        let held: usize = rows.iter().map(|e| e.data.len()).sum();
        assert!(held <= 2 * 1024 * 1024 && rows.len() < 120 && rows.len() > 50, "{} rows, {held} bytes", rows.len());
        assert_eq!(rows.last().unwrap().seq, seqs[299]);
        assert_eq!(missed as usize, 299 - rows.len());

        // No cursor: bounded, no gap. A cursor inside the window: no gap.
        let (rows, missed) = t.replay(&topic, 0, 256, 2 * 1024 * 1024);
        assert!(rows.len() < 120);
        assert_eq!(missed, 0);
        let (rows, missed) = t.replay(&topic, seqs[290], 256, 2 * 1024 * 1024);
        assert_eq!((rows.len(), missed), (9, 0));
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
        let (rows, _rx, missed) = bus.subscribe_with_gap(&topic, first);
        let held: usize = rows.iter().map(|e| e.data.len()).sum();
        assert!(held <= 4 * 1024 * 1024, "{held}");
        assert!(missed > 0 && (rows.len() as u64) + missed == 99, "{} rows, missed {missed}", rows.len());
    }

    /// Run `body` against a freshly created database, so a test may delete log rows the way the prune does
    /// without touching rows any other test reads.
    async fn with_scratch_db<F, Fut>(body: F)
    where
        F: FnOnce(crate::pg::PgBackends, String) -> Fut,
        Fut: std::future::Future<Output = ()>,
    {
        use sqlx::Connection;
        let Some(url) = std::env::var("RESTACT_DATABASE_URL").ok().filter(|s| !s.is_empty()) else {
            assert!(std::env::var("RESTACT_TEST_REQUIRE_PG").is_err(), "RESTACT_TEST_REQUIRE_PG is set but RESTACT_DATABASE_URL is not");
            eprintln!("SKIP pg event replay: RESTACT_DATABASE_URL unset");
            return;
        };
        let (base, query) = url.split_once('?').map(|(a, b)| (a.to_string(), format!("?{b}"))).unwrap_or((url.clone(), String::new()));
        let slash = base.rfind('/').expect("database url has a database name");
        let name = format!("evgap{}x{}", std::process::id(), std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0));
        let scratch = format!("{}/{name}{query}", &base[..slash]);
        let mut admin = sqlx::PgConnection::connect(&url).await.expect("admin connection");
        sqlx::query(sqlx::AssertSqlSafe(format!("CREATE DATABASE {name}"))).execute(&mut admin).await.expect("create scratch database");
        let pg = {
            let _g = crate::pg::tests::ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            std::env::set_var("RESTACT_PG_ALLOW_PLAINTEXT", "1");
            crate::pg::connect(&scratch).expect("connect scratch database")
        };
        body(pg, scratch).await;
        let _ = sqlx::query(sqlx::AssertSqlSafe(format!("DROP DATABASE IF EXISTS {name} WITH (FORCE)"))).execute(&mut admin).await;
    }

    /// Rows the count-only prune removed are not silent: a resume whose cursor predates the oldest row
    /// the log still holds is told of a gap, with or without retained rows on its topic.
    #[tokio::test(flavor = "multi_thread")]
    async fn pg_replay_signals_a_gap_for_rows_the_prune_removed() {
        with_scratch_db(|pg, url| async move {
            use sqlx::Connection;
            let t = &pg.event_transport;
            let seqs: Vec<u64> = (0..5).map(|i| t.publish("pgev/a", &format!("e{i}"), "{}")).collect();
            let other: Vec<u64> = (0..2).map(|i| t.publish("pgev/b", &format!("o{i}"), "{}")).collect();
            let cut = seqs[2] as i64;
            let mut conn = sqlx::PgConnection::connect(&url).await.expect("connect");
            sqlx::query("DELETE FROM event_log WHERE seq <= $1").bind(cut).execute(&mut conn).await.expect("prune");
            // Retained rows on the topic, cursor in the pruned span.
            let (rows, missed) = t.replay("pgev/a", seqs[0], 256, 1 << 20);
            assert_eq!(rows.len(), 2);
            assert_eq!(missed, 2, "the two pruned rows after the cursor");
            // Nothing retained on the topic at all.
            let (rows, missed) = t.replay("pgev/gone", seqs[0], 256, 1 << 20);
            assert!(rows.is_empty());
            assert!(missed > 0, "a topic with no rows still signals what the prune removed");
            // A cursor inside the retained rows and a fresh subscriber see no gap.
            assert_eq!(t.replay("pgev/a", seqs[3], 256, 1 << 20).1, 0);
            assert_eq!(t.replay("pgev/b", other[0] - 1, 256, 1 << 20).1, 0);
            assert_eq!(t.replay("pgev/a", 0, 256, 1 << 20).1, 0);
        })
        .await;
    }
}
