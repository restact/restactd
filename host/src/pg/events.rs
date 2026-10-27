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
        let interval = self.resync_interval;
        let periodic = exec.clone();
        self.backend.spawn(async move {
            let mut tick = tokio::time::interval_at(tokio::time::Instant::now() + interval, interval);
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                tick.tick().await;
                let exec = periodic.clone();
                let _ = tokio::task::spawn_blocking(move || exec.reload_all()).await;
            }
        });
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
    /// This loop's three diagnostics target `restact.registrations`, not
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
        let interval = self.resync_interval;
        let periodic = regs.clone();
        self.backend.spawn(async move {
            let mut tick = tokio::time::interval_at(tokio::time::Instant::now() + interval, interval);
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                tick.tick().await;
                let regs = periodic.clone();
                let _ = tokio::task::spawn_blocking(move || regs.reload_from_store()).await;
            }
        });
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

    fn replay(&self, topic: &str, after: u64) -> Vec<Event> {
        let pool = self.backend.pool();
        let t = topic.to_string();
        let after_i = after as i64;
        let r: io::Result<Vec<Event>> = self.backend.block(async move {
            let rows: Vec<EventRow> = sqlx::query_as(
                "SELECT seq, topic, name, data FROM event_log \
                 WHERE topic = $1 AND seq > $2 ORDER BY seq",
            )
            .bind(&t)
            .bind(after_i)
            .fetch_all(&pool)
            .await
            .map_err(to_io)?;
            Ok(rows
                .into_iter()
                .map(|(seq, topic, name, data)| Event {
                    seq: seq as u64,
                    topic,
                    name,
                    data,
                    ..Default::default()
                })
                .collect())
        });
        r.unwrap_or_else(|e| {
            tracing::warn!(
                target: crate::telemetry::facade::TARGET_STORE_PG,
                "event replay failed: {e}"
            );
            Vec::new()
        })
    }
}
