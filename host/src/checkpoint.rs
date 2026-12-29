//! Durable checkpoints (`POST /admin/checkpoint` + `@host/checkpoint` events,
//! ADR-0048).
//!
//! Semantics: a best-effort point-in-time copy of the durable store into
//! `<checkpoint-dir>/checkpoint-<ts>-<seq>` — a crash-stop image (each store
//! file is internally atomic, there is no global lock), exactly LambdaMOO
//! fork-and-dump's consistency. The world OBSERVES its own durability through
//! the host-reserved `@host/checkpoint` topic: `checkpoint-started` then
//! `checkpoint-finished{ok}` — the `$checkpoint_started`/`$checkpoint_finished`
//! analogue. Guests can never publish on `@host/…` (the addressable-path rule
//! rejects `@` segments), so the announcements are unspoofable; subscriptions
//! and SSE carve the namespace in, consume-only.
//!
//! Deny-by-default: without `RESTACT_ADMIN_CHECKPOINT` the route (OPTIONS
//! included) answers 404. Interval checkpoints
//! (`RESTACT_CHECKPOINT_INTERVAL_SECS`) are operator config and run even when
//! the HTTP endpoint is off; the `admin-checkpoint` discovery token is
//! advertised when either is configured.

use std::sync::Arc;

use axum::extract::State;
use axum::http::{HeaderMap, Method, StatusCode};
use axum::response::Response;

use crate::app_state::AppState;
use crate::http_util::{json_response, problem};
use crate::store::now_unix;
use crate::{authenticate_in_span, deny_anonymous_mutation};

const ROUTE: &str = "/admin/checkpoint";

/// The host-reserved lifecycle topic checkpoints announce on (ADR-0048).
pub(crate) const HOST_CHECKPOINT_TOPIC: &str = "@host/checkpoint";

/// How many `checkpoint-*` snapshots `prune_old` retains (newest first);
/// `RESTACT_CHECKPOINT_KEEP` overrides (0 → keep everything).
const DEFAULT_KEEP: usize = 8;

/// Route-level off-gate: off -> 404 for every method, so a stray verb never reveals the route.
pub(crate) async fn off_gate(
    State(state): State<Arc<AppState>>,
    req: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response {
    if state.checkpoint_policy.is_none() {
        return not_configured();
    }
    next.run(req).await
}

fn not_configured() -> Response {
    crate::http_util::not_found_response(ROUTE)
}

/// Is the interval loop configured (`RESTACT_CHECKPOINT_INTERVAL_SECS` > 0)?
/// Discovery advertises `admin-checkpoint` when the endpoint OR the loop is on:
/// either way the world can usefully subscribe to `@host/checkpoint`.
pub(crate) fn checkpoint_interval_configured() -> bool {
    std::env::var("RESTACT_CHECKPOINT_INTERVAL_SECS")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .map(|n| n > 0)
        .unwrap_or(false)
}

#[derive(Debug)]
pub(crate) struct SnapshotInfo {
    pub(crate) name: String,
    pub(crate) duration_ms: u128,
}

/// Interval checkpoints (`RESTACT_CHECKPOINT_INTERVAL_SECS`, the `$dump_interval`
/// analogue): a fixed-period loop over `run_checkpoint`. 0/unset → no loop.
/// Floored at 30s (the "less than 60 → 3600" LambdaMOO rule, scaled down — a
/// sub-second interval would be an accidental I/O storm). Runs even when the
/// HTTP endpoint is unconfigured: the interval is operator config, not a
/// caller-reachable mutation.
pub(crate) fn spawn_checkpoint_loop(state: Arc<AppState>, stop: tokio::sync::watch::Receiver<bool>) {
    let secs: u64 =
        std::env::var("RESTACT_CHECKPOINT_INTERVAL_SECS").ok().and_then(|v| v.trim().parse().ok()).unwrap_or(0);
    if secs == 0 {
        return;
    }
    let secs = secs.max(30);
    println!("interval checkpoints: every {secs}s");
    tokio::spawn(interval_loop(std::time::Duration::from_secs(secs), stop, move || {
        let state = state.clone();
        async move {
            // Failures are already announced on @host/checkpoint; keep looping. A tick that finds
            // another admin operation running is skipped (ADR-0125 D5).
            if let Err(CheckpointError::Busy(op)) = run_checkpoint(&state, "interval").await {
                tracing::warn!(
                    target: crate::telemetry::facade::TARGET_BOOT,
                    "interval checkpoint skipped: a {op} is in progress"
                );
            }
        }
    }));
}

/// The loop body: run `run` every `period` until `stop` is set (or its sender is gone). The signal
/// is checked again after each tick fires, so no tick starts a checkpoint once shutdown began; a
/// checkpoint already running is not interrupted (ADR-0125 D5).
pub(crate) async fn interval_loop<F, Fut>(
    period: std::time::Duration,
    mut stop: tokio::sync::watch::Receiver<bool>,
    mut run: F,
) where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = ()>,
{
    // The first tick is one period away, not immediate.
    let mut tick = tokio::time::interval_at(tokio::time::Instant::now() + period, period);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        if *stop.borrow() {
            return;
        }
        tokio::select! {
            biased;
            _ = stop.changed() => {}
            _ = tick.tick() => {}
        }
        if *stop.borrow() || stop.has_changed().is_err() {
            return;
        }
        run().await;
    }
}

/// Why a checkpoint did not produce a snapshot.
#[derive(Debug)]
pub(crate) enum CheckpointError {
    /// Another admin operation (`checkpoint` or `reset`) holds the lock (ADR-0125 D5).
    Busy(&'static str),
    Failed(String),
}

/// Run one checkpoint: announce `checkpoint-started`, copy the store off the
/// reactor, stamp the snapshot with `CHECKPOINT.json`, prune old snapshots,
/// announce `checkpoint-finished{ok}` — failures are announced too (the world
/// hears a failed save, the `$checkpoint_finished(success)` contract).
///
/// It takes the admin-operation lock (ADR-0125 D5) or returns [`CheckpointError::Busy`], and the
/// copy runs in a detached task that owns the lock, so a caller that goes away leaves a complete,
/// announced snapshot behind.
pub(crate) async fn run_checkpoint(state: &Arc<AppState>, reason: &str) -> Result<SnapshotInfo, CheckpointError> {
    let guard = state.admin_lock.try_acquire("checkpoint").map_err(CheckpointError::Busy)?;
    let (st, why) = (state.clone(), reason.to_string());
    tokio::spawn(async move {
        let _guard = guard;
        checkpoint_locked(&st, &why).await
    })
    .await
    .map_err(|e| {
        CheckpointError::Failed(
            crate::http_util::task_failed!(crate::telemetry::facade::TARGET_MGMT, "checkpoint", e).to_string(),
        )
    })?
}

async fn checkpoint_locked(state: &Arc<AppState>, reason: &str) -> Result<SnapshotInfo, CheckpointError> {
    let started = now_unix();
    let t0 = std::time::Instant::now();
    state.event_bus.publish(
        HOST_CHECKPOINT_TOPIC,
        "checkpoint-started",
        &crate::events::with_host_publisher(serde_json::json!({ "at": started, "reason": reason })).to_string(),
    );
    let seq = state.checkpoint_seq.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    let name = format!("checkpoint-{started}-{seq}");
    let dest = state.checkpoint_dir.join(&name);
    let partial = state.checkpoint_dir.join(format!("{PARTIAL_PREFIX}{name}"));
    let exec = state.exec.clone();
    let (d2, p2, why) = (dest.clone(), partial.clone(), reason.to_string());
    // ADR-0125 D2: the copy goes into `.partial-<name>`, is stamped and flushed, and only then
    // takes its name, so a `checkpoint-*` directory is always whole.
    let res = tokio::task::spawn_blocking(move || -> std::io::Result<()> {
        let done = (|| {
            exec.checkpoint(&p2)?;
            write_stamp(&p2, started, &why)?;
            crate::store::sync_tree(&p2)?;
            std::fs::rename(&p2, &d2)?;
            crate::store::sync_dir(d2.parent().unwrap_or(std::path::Path::new(".")))
        })();
        if done.is_err() {
            let _ = std::fs::remove_dir_all(&p2);
        }
        done
    })
    .await
    .map_err(|e| {
        crate::http_util::task_failed!(crate::telemetry::facade::TARGET_MGMT, "checkpoint copy", e).to_string()
    })
    // The store's error can name a path; it goes to the log, and the event and the answer keep a fixed text. A backend
    // that has no checkpoint at all touched no file, so its own refusal says what to use instead. The kind alone does
    // not decide: a file error can be `Unsupported` too.
    .and_then(|r| {
        r.map_err(|e| {
            tracing::error!(target: crate::telemetry::facade::TARGET_MGMT, "checkpoint copy failed: {e}");
            if e.kind() == std::io::ErrorKind::Unsupported && !state.store.supports_checkpoint() {
                return e.to_string();
            }
            "the snapshot could not be written".to_string()
        })
    });
    let duration_ms = t0.elapsed().as_millis();
    match res {
        Ok(()) => {
            prune_old(&state.checkpoint_dir);
            state.event_bus.publish(
                HOST_CHECKPOINT_TOPIC,
                "checkpoint-finished",
                &crate::events::with_host_publisher(serde_json::json!({
                    "at": now_unix(), "ok": true,
                    "durationMs": duration_ms, "snapshot": name,
                }))
                .to_string(),
            );
            Ok(SnapshotInfo { name, duration_ms })
        }
        Err(e) => {
            state.event_bus.publish(
                HOST_CHECKPOINT_TOPIC,
                "checkpoint-finished",
                &crate::events::with_host_publisher(serde_json::json!({ "at": now_unix(), "ok": false, "error": e }))
                    .to_string(),
            );
            Err(CheckpointError::Failed(e))
        }
    }
}

/// The prefix of a snapshot still being written (ADR-0125 D2). `prune_old` only counts
/// `checkpoint-*`, so a cut-off copy never uses up the retention.
pub(crate) const PARTIAL_PREFIX: &str = ".partial-";

/// Remove the `.partial-*` directories a cut-off copy left in a checkpoint directory. Only the
/// caller that knows no copy is running may call it (the offline command, which holds the data
/// directory lock, and boot, before the first checkpoint). Best-effort.
pub(crate) fn remove_stale_partials(dir: &std::path::Path) {
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    for e in entries.flatten() {
        let real_dir = e.file_type().map(|t| t.is_dir()).unwrap_or(false);
        if real_dir && e.file_name().to_string_lossy().starts_with(PARTIAL_PREFIX) {
            let _ = std::fs::remove_dir_all(e.path());
        }
    }
}

/// Stamp a snapshot with `CHECKPOINT.json`: when it was taken and why (`manual`, `interval`,
/// `offline`, `live`). The stamp is replaced, never written through a link.
pub(crate) fn write_stamp(dest: &std::path::Path, created_at: u64, reason: &str) -> std::io::Result<()> {
    crate::store::write_atomic(
        &dest.join("CHECKPOINT.json"),
        serde_json::json!({
            "format": "restact-checkpoint/1",
            "createdAt": created_at,
            "reason": reason,
        })
        .to_string()
        .as_bytes(),
    )
}

/// Delete the oldest `checkpoint-*` directories beyond the retention cap.
/// Best-effort: a prune failure never fails the checkpoint that triggered it.
/// Lexicographic sort works because the names embed the unix timestamp first
/// (same-second snapshots are ordered by the monotonic seq suffix).
pub(crate) fn prune_old(dir: &std::path::Path) {
    let keep = std::env::var("RESTACT_CHECKPOINT_KEEP")
        .ok()
        .and_then(|v| v.trim().parse::<usize>().ok())
        .unwrap_or(DEFAULT_KEEP);
    if keep == 0 {
        return; // 0 → unbounded retention
    }
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    let mut snaps: Vec<std::path::PathBuf> = entries
        .filter_map(|e| e.ok())
        .filter(|e| {
            e.file_name().to_string_lossy().starts_with("checkpoint-")
                && e.file_type().map(|t| t.is_dir()).unwrap_or(false)
        })
        .map(|e| e.path())
        .collect();
    snaps.sort();
    if snaps.len() > keep {
        for old in &snaps[..snaps.len() - keep] {
            let _ = std::fs::remove_dir_all(old);
        }
    }
}

pub(crate) async fn admin_checkpoint(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    // Gate first (404 when off — deny-by-default, nothing to probe), then
    // authenticate, then the M3 anonymous-mutation rule, then the matcher —
    // the admin_reset flow exactly (ADR-0047).
    let Some(policy) = state.checkpoint_policy.clone() else {
        return not_configured();
    };
    let (principal, deleg) = match authenticate_in_span(&state, &headers).await {
        Ok(p) => p,
        Err(resp) => return resp,
    };
    // ADR-0092 D4: admin operations are never permitted for a sub-token.
    if let Some(resp) = crate::sub_tokens::deny_unscoped(&principal, ROUTE) {
        return resp;
    }
    // ADR-0109 D7: host administration is not an application outcome, so it is
    // refused under delegation, whatever the grant.
    if let Some(resp) = crate::delegation::deny_surface(&deleg, ROUTE) {
        return resp;
    }
    if let Some(deny) = deny_anonymous_mutation(&state, &principal, &Method::POST) {
        return deny;
    }
    // No resource context: `owner`/`prop:` were rejected at startup, so the
    // empty owner argument can never admit anyone.
    if !policy.iter().any(|s| s.matches(&principal, "")) {
        return problem(
            StatusCode::FORBIDDEN,
            "forbidden",
            "caller matches no RESTACT_ADMIN_CHECKPOINT subject".into(),
            ROUTE,
        );
    }
    match run_checkpoint(&state, "manual").await {
        Ok(i) => json_response(
            StatusCode::OK,
            serde_json::json!({
                "checkpoint": true, "snapshot": i.name,
                "durationMs": i.duration_ms as u64,
            }),
        ),
        // checkpoint-finished{ok:false} was already published — the world hears
        // failures too.
        Err(CheckpointError::Busy(op)) => {
            problem(StatusCode::CONFLICT, "conflict", format!("a {op} is in progress; retry when it finishes"), ROUTE)
        }
        Err(CheckpointError::Failed(e)) => {
            problem(StatusCode::INTERNAL_SERVER_ERROR, "internal", format!("checkpoint failed: {e}"), ROUTE)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    /// ADR-0125 D5: once the stop signal is set, no tick starts another checkpoint.
    #[tokio::test]
    async fn interval_loop_starts_no_tick_after_the_stop_signal() {
        let (tx, rx) = tokio::sync::watch::channel(false);
        let ticks = Arc::new(AtomicUsize::new(0));
        let t2 = ticks.clone();
        let task = tokio::spawn(interval_loop(Duration::from_millis(20), rx, move || {
            let t = t2.clone();
            async move {
                t.fetch_add(1, Ordering::SeqCst);
            }
        }));
        tokio::time::sleep(Duration::from_millis(150)).await;
        assert!(ticks.load(Ordering::SeqCst) >= 2, "the loop should be ticking before the signal");
        tx.send(true).unwrap();
        tokio::time::timeout(Duration::from_secs(2), task).await.expect("the loop ends on the signal").unwrap();
        let at_stop = ticks.load(Ordering::SeqCst);
        tokio::time::sleep(Duration::from_millis(150)).await;
        assert_eq!(ticks.load(Ordering::SeqCst), at_stop, "a tick started after the stop signal");
    }

    /// A tick that came due while a checkpoint was running does not start another once the signal
    /// was set during that run.
    #[tokio::test]
    async fn interval_loop_does_not_run_a_due_tick_after_a_signal_set_mid_run() {
        let (tx, rx) = tokio::sync::watch::channel(false);
        let tx = Arc::new(tx);
        let ticks = Arc::new(AtomicUsize::new(0));
        let t2 = ticks.clone();
        tokio::time::timeout(
            Duration::from_secs(5),
            interval_loop(Duration::from_millis(10), rx, move || {
                let t = t2.clone();
                let tx = tx.clone();
                async move {
                    t.fetch_add(1, Ordering::SeqCst);
                    // Longer than the period, so the next tick is already due when this returns.
                    tokio::time::sleep(Duration::from_millis(60)).await;
                    tx.send(true).unwrap();
                }
            }),
        )
        .await
        .expect("the loop ends on the signal");
        assert_eq!(ticks.load(Ordering::SeqCst), 1, "a due tick ran after the stop signal");
    }

    /// A signal that is already set when the loop starts runs no checkpoint at all.
    #[tokio::test]
    async fn interval_loop_with_the_signal_already_set_never_ticks() {
        let (_tx, rx) = tokio::sync::watch::channel(true);
        let ticks = Arc::new(AtomicUsize::new(0));
        let t2 = ticks.clone();
        interval_loop(Duration::from_millis(10), rx, move || {
            let t = t2.clone();
            async move {
                t.fetch_add(1, Ordering::SeqCst);
            }
        })
        .await;
        assert_eq!(ticks.load(Ordering::SeqCst), 0);
    }
}
