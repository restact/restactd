//! `PgSharedState` + `PgQuotaStore`: the `SharedState` and `QuotaStore` traits over
//! PostgreSQL (ADR-0050) — cross-node idempotency single-flight, async operations,
//! and cumulative quota.
//!
//! The `SharedState` trait mirrors the in-memory contract, which cannot fail, so every
//! seam but `op_list` is infallible. The PostgreSQL impl can hit a DB error; it logs it
//! and chooses a SAFE outcome per seam by its risk: `idem_claim` and the webhook
//! replay guard fail **closed** (`Unavailable` → `503` and the client retries — a
//! refusal beats letting a transient blip during a double-submit run BOTH
//! side-effecting actions; never `request-in-flight`, which attests a running
//! first request), `op_create` fails closed (`Saturated`), `op_get` returns
//! none, and `op_list` returns the error (the HTTP layer answers 503, since an empty
//! list would claim the caller has no operations). Quota ([`PgQuotaStore`]) fails
//! **open** — the cumulative circuit breaker opens on a DB blip rather than blocking
//! everyone (a soft cap, not a hard gate).

use std::collections::HashMap;
use std::io;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::failure::Failure;
use crate::invoke::random_op_suffix;
use crate::quota::QuotaStore;
use crate::shared_state::{IdemOutcome, OpCreate, OpError, OpOutcome, OperationView, SharedState, MAX_OPERATIONS};
use crate::store::sha256_hex;
use crate::sync::LockExt;
use crate::webhook_replay::{
    FullScope, HolderToken, NearFull, OwnerTag, ReplayConfig, ReplayFill, ReplayId, Retention, WebhookClaim,
    WebhookStart,
};

use super::{to_io, PgBackend};

/// `(done, result, error, failure)`.
type OpRow = (bool, Option<Vec<u8>>, Option<serde_json::Value>, Option<serde_json::Value>);
/// [`OpRow`] behind the operation's id.
type OpListRow = (String, bool, Option<Vec<u8>>, Option<serde_json::Value>, Option<serde_json::Value>);

/// A row written before the column, or holding something else, reads as an operation with no failure.
fn op_view(
    done: bool,
    result: Option<Vec<u8>>,
    error: Option<serde_json::Value>,
    failure: Option<serde_json::Value>,
) -> OperationView {
    OperationView { done, result, error, failure: failure.and_then(Failure::from_record).map(Box::new) }
}

/// The class key of `op_create`'s per-owner advisory lock (`pg_advisory_xact_lock(class,
/// hashtext(owner))`). The two-key space never overlaps the single-key locks the coordinator,
/// grants and the prune leader take.
pub(crate) const OP_CREATE_LOCK_CLASS: i32 = 0x6f70_6331;

pub struct PgSharedState {
    backend: Arc<PgBackend>,
    /// Node-local monotonic prefix for operation ids; the random suffix makes the id
    /// globally unique across nodes even though the counter resets per process.
    op_counter: AtomicU64,
    replay: ReplayState,
    idem_live_secs: u64,
}

/// This node's replay-guard configuration and its cached counts. The counts are refreshed from the
/// table at most every `count_refresh_secs`; claims this node made since are added on top.
struct ReplayState {
    cfg: ReplayConfig,
    counts: Mutex<ReplayCounts>,
}

#[derive(Default)]
struct ReplayCounts {
    host: Option<CachedCount>,
    owners: HashMap<OwnerTag, CachedCount>,
}

#[derive(Clone, Copy)]
struct CachedCount {
    at: Instant,
    /// The table's count at `at`.
    base: usize,
    /// Claims this node made since, less its releases.
    mine: usize,
}

impl CachedCount {
    fn total(&self) -> usize {
        self.base + self.mine
    }
}

/// Whole-second stamps and a step of the database clock.
const IDEM_AGE_MARGIN_SECS: u64 = 30;

#[cfg(test)]
thread_local! {
    /// Loses this thread's next webhook claim reply after the statement has committed.
    pub(crate) static LOSE_CLAIM_REPLY: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// The oldest a pending claim can be while a live request still holds it: its wait for a wasm permit, which
/// the request timeout bounds, then its run, bounded as a webhook lease is. With the timeout off the default
/// stands in, so a longer wait reads as an unknown outcome, which never runs anything twice (ADR-0050).
pub(crate) fn idem_live_secs(lease_secs: u64, request_timeout_ms: u64) -> u64 {
    let wait_ms =
        if request_timeout_ms == 0 { crate::wasm_exec::DEFAULT_REQUEST_TIMEOUT_MS } else { request_timeout_ms };
    lease_secs.saturating_add(wait_ms.div_ceil(1000)).saturating_add(IDEM_AGE_MARGIN_SECS)
}

/// Owners tracked in the count cache before it is dropped and refilled.
const MAX_CACHED_OWNERS: usize = 4096;

impl PgSharedState {
    /// Best effort: on a failure the row lapses. No row is the usual case, so it is not a lost claim.
    fn drop_unanswered_claim(&self, id: &ReplayId, token: &HolderToken) {
        let (pool, id_b, holder_b) = (self.backend.pool(), id.to_vec(), token.as_bytes().to_vec());
        let r = self.backend.block(async move {
            sqlx::query("DELETE FROM webhook_replay WHERE id = $1 AND holder = $2 AND state = 'pending'")
                .bind(id_b)
                .bind(holder_b)
                .execute(&pool)
                .await
                .map(|_| ())
                .map_err(to_io)
        });
        if let Err(e) = r {
            self.replay_error("release", &e);
        }
    }

    #[cfg(test)]
    pub(crate) fn new(backend: Arc<PgBackend>) -> Self {
        use crate::webhook_replay::{ReplayCaps, DEFAULT_HOST_CAP};
        let caps = ReplayCaps { host: DEFAULT_HOST_CAP, per_owner: Some(DEFAULT_HOST_CAP / 4) };
        Self::with_replay(backend, ReplayConfig { caps, lease_secs: 95, count_refresh_secs: 10 })
    }

    /// A node with its own caps, lease and count refresh, for the replay guard.
    pub(crate) fn with_replay(backend: Arc<PgBackend>, cfg: ReplayConfig) -> Self {
        Self {
            backend,
            op_counter: AtomicU64::new(0),
            idem_live_secs: idem_live_secs(cfg.lease_secs, crate::wasm_exec::DEFAULT_REQUEST_TIMEOUT_MS),
            replay: ReplayState { cfg, counts: Mutex::new(ReplayCounts::default()) },
        }
    }

    /// This node's request timeout, which bounds how long a claim holder waits to run.
    pub(crate) fn with_request_timeout(mut self, request_timeout_ms: u64) -> Self {
        self.idem_live_secs = idem_live_secs(self.replay.cfg.lease_secs, request_timeout_ms);
        self
    }

    fn replay_error(&self, op: &str, e: &io::Error) {
        tracing::error!(target: crate::telemetry::facade::TARGET_STORE_PG, "webhook replay guard {op} failed err={e}");
    }

    /// The table's count of live identities (accepted and unexpired, or pending), for the host (`owner` `None`) or one owner.
    fn count_now(&self, owner: Option<OwnerTag>) -> io::Result<usize> {
        let pool = self.backend.pool();
        let n: i64 = self.backend.block(async move {
            let q = match owner {
                None => sqlx::query_scalar("SELECT count(*) FROM webhook_replay WHERE (state = 'pending' OR retain_until >= extract(epoch FROM now())::bigint)"),
                Some(o) => sqlx::query_scalar(
                    "SELECT count(*) FROM webhook_replay WHERE owner = $1 AND (state = 'pending' OR retain_until >= extract(epoch FROM now())::bigint)",
                )
                .bind(o.to_vec()),
            };
            q.fetch_one(&pool).await.map_err(to_io)
        })?;
        Ok(n.max(0) as usize)
    }

    /// The cached count for the host or `owner`, re-read when older than the refresh interval.
    fn cached_count(&self, owner: Option<OwnerTag>) -> io::Result<usize> {
        let ttl = Duration::from_secs(self.replay.cfg.count_refresh_secs);
        {
            let c = self.replay.counts.lock_safe();
            let hit = match owner {
                None => c.host,
                Some(o) => c.owners.get(&o).copied(),
            };
            if let Some(h) = hit.filter(|h| h.at.elapsed() < ttl) {
                return Ok(h.total());
            }
        }
        let base = self.count_now(owner)?;
        let fresh = CachedCount { at: Instant::now(), base, mine: 0 };
        let mut c = self.replay.counts.lock_safe();
        match owner {
            None => c.host = Some(fresh),
            Some(o) => {
                if c.owners.len() >= MAX_CACHED_OWNERS {
                    c.owners.clear();
                }
                c.owners.insert(o, fresh);
            }
        }
        Ok(base)
    }

    /// Add `delta` (+1 for a claim, -1 for a release) to this node's tally beside the cached counts.
    fn bump_counts(&self, owner: &OwnerTag, claimed: bool) {
        let mut c = self.replay.counts.lock_safe();
        let step = |n: &mut CachedCount| n.mine = if claimed { n.mine + 1 } else { n.mine.saturating_sub(1) };
        if let Some(h) = c.host.as_mut() {
            step(h);
        }
        if let Some(o) = c.owners.get_mut(owner) {
            step(o);
        }
    }
}

/// The claim statement. `$1` id, `$2` owner, `$3` holder, `$4` retain-until (or NULL), `$5` retain-for
/// seconds, `$6` lease seconds, `$7` whether a cap forbids a new identity. It inserts, or takes over a row
/// that expired or whose claim lapsed, and reports what the table held.
const CLAIM_SQL: &str = "\
    WITH t AS (SELECT extract(epoch FROM now())::bigint AS secs), \
    ins AS ( \
        INSERT INTO webhook_replay (id, owner, holder, state, retain_until, retain_for, claimed_at, lapse_at) \
        SELECT $1, $2, $3, 'pending', COALESCE($4::bigint, t.secs + $5::bigint), CASE WHEN $4::bigint IS NULL THEN $5::bigint END, t.secs, \
               now() + make_interval(secs => $6::bigint::float8) \
        FROM t WHERE NOT $7 \
        ON CONFLICT (id) DO UPDATE SET owner = EXCLUDED.owner, holder = EXCLUDED.holder, state = 'pending', \
            retain_until = EXCLUDED.retain_until, retain_for = EXCLUDED.retain_for, claimed_at = EXCLUDED.claimed_at, lapse_at = EXCLUDED.lapse_at \
        WHERE (webhook_replay.state = 'accepted' AND webhook_replay.retain_until < (SELECT secs FROM t)) \
           OR (webhook_replay.state = 'pending' AND COALESCE(webhook_replay.lapse_at < now(), false)) \
        RETURNING 1 \
    ) \
    SELECT EXISTS (SELECT 1 FROM ins), \
           (SELECT w.state FROM webhook_replay w WHERE w.id = $1 \
             AND ((w.state = 'accepted' AND w.retain_until >= (SELECT secs FROM t)) \
               OR (w.state = 'pending' AND NOT COALESCE(w.lapse_at < now(), false))))";

/// What a claim found: it won, an identity is live in this state, or nothing is there to claim.
enum ClaimRow {
    Won,
    Live(String),
    Absent,
}

/// The owner column of an idempotency row, derived from the ck ("principal\0route\0
/// key") — informational; the ck itself is the dedup scope.
fn ck_owner(ck: &str) -> &str {
    ck.split('\u{0}').next().unwrap_or(ck)
}

/// The NUL-free storage key for an idempotency row. PostgreSQL `text` cannot hold the
/// NUL bytes in the ck ("principal\0route\0key"), so the row is keyed by a content
/// hash (the ck is an opaque dedup key, so the hash is an equivalent identity). One
/// place so `idem_claim`/`idem_commit`/`idem_release` can't drift (review M-E).
fn ck_key(ck: &str) -> String {
    sha256_hex(ck.as_bytes())
}

impl SharedState for PgSharedState {
    fn claim_capacity(&self) -> usize {
        self.backend.pool().options().get_max_connections().max(1) as usize
    }

    fn idem_claim(&self, ck: &str) -> IdemOutcome {
        let pool = self.backend.pool();
        let ck_s = ck_key(ck);
        let owner = ck_owner(ck).to_string();
        let live = self.idem_live_secs.min(i64::MAX as u64) as i64;
        let outcome: io::Result<IdemOutcome> = self.backend.block(async move {
            // Only a proven insert grants the claim. `inserted` is read from the CTE, which is the only
            // place that sees this statement's own insert; the row subqueries run on the statement's
            // snapshot, so they miss both that insert and a conflicting one another node committed after
            // the snapshot was taken (the insert found it at its conflict check and did nothing). A missed row therefore
            // is not an absent one: it is read again in a new statement, which takes a fresh snapshot.
            // The stamp and the age are both the database's time, so no node's clock enters.
            for _ in 0..3 {
                let (inserted, state, result, age): (bool, Option<String>, Option<Vec<u8>>, Option<i64>) =
                    sqlx::query_as(
                        "WITH ins AS ( \
                             INSERT INTO idempotency (ck, state, owner, created_at) \
                             VALUES ($1, 'pending', $2, extract(epoch FROM now())::bigint) \
                             ON CONFLICT (ck) DO NOTHING RETURNING 1 \
                         ) \
                         SELECT EXISTS (SELECT 1 FROM ins), \
                                (SELECT i.state FROM idempotency i WHERE i.ck = $1), \
                                (SELECT i.result FROM idempotency i WHERE i.ck = $1), \
                                (SELECT extract(epoch FROM now())::bigint - i.created_at FROM idempotency i WHERE i.ck = $1)",
                    )
                    .bind(&ck_s)
                    .bind(&owner)
                    .fetch_one(&pool)
                    .await
                    .map_err(to_io)?;
                if inserted {
                    return Ok(IdemOutcome::Claimed);
                }
                let seen = match (state, age) {
                    (Some(state), Some(age)) => Some((state, result, age)),
                    _ => sqlx::query_as::<_, (String, Option<Vec<u8>>, i64)>(
                        "SELECT state, result, extract(epoch FROM now())::bigint - created_at \
                         FROM idempotency WHERE ck = $1",
                    )
                    .bind(&ck_s)
                    .fetch_optional(&pool)
                    .await
                    .map_err(to_io)?,
                };
                match seen {
                    Some((state, result, _)) if state == "done" => {
                        return Ok(IdemOutcome::Replay(result.unwrap_or_default()))
                    }
                    // Too old for a live holder: the row is left, so the key is not granted again.
                    Some((_, _, age)) if age > live => return Ok(IdemOutcome::Unknown),
                    Some(_) => return Ok(IdemOutcome::InProgress),
                    // A release or the prune removed the row between the two statements; claim again.
                    None => {}
                }
            }
            Ok(IdemOutcome::Unavailable)
        });
        outcome.unwrap_or_else(|e| {
            // Fail CLOSED: a grant on a database blip during a double-submit would let both side-effecting
            // actions run (ADR-0050).
            tracing::error!(
                target: crate::telemetry::facade::TARGET_STORE_PG,
                "{} claim_failed fail_closed=true err={e}",
                crate::telemetry::facade::LOG_PG_IDEMPOTENCY
            );
            IdemOutcome::Unavailable
        })
    }

    fn idem_commit(&self, ck: &str, result: Vec<u8>) {
        let pool = self.backend.pool();
        let ck_s = ck_key(ck);
        let q = ck_s.clone();
        let r = self.backend.block(async move {
            sqlx::query("UPDATE idempotency SET state = 'done', result = $2 WHERE ck = $1")
                .bind(&q)
                .bind(&result)
                .execute(&pool)
                .await
                .map_err(to_io)?;
            Ok(())
        });
        if let Err(e) = r {
            // Log the hash, not the raw ck (it embeds the principal + client key; SEC-L1).
            tracing::error!(
                target: crate::telemetry::facade::TARGET_STORE_PG,
                "{} commit_failed ck={ck_s} err={e}",
                crate::telemetry::facade::LOG_PG_IDEMPOTENCY
            );
        }
    }

    fn idem_release(&self, ck: &str) {
        let pool = self.backend.pool();
        let ck_s = ck_key(ck);
        let q = ck_s.clone();
        let r = self.backend.block(async move {
            // Only a still-pending claim (a Done result a racing path committed stays).
            sqlx::query("DELETE FROM idempotency WHERE ck = $1 AND state = 'pending'")
                .bind(&q)
                .execute(&pool)
                .await
                .map_err(to_io)?;
            Ok(())
        });
        if let Err(e) = r {
            tracing::error!(
                target: crate::telemetry::facade::TARGET_STORE_PG,
                "{} release_failed ck={ck_s} err={e}",
                crate::telemetry::facade::LOG_PG_IDEMPOTENCY
            );
        }
    }

    fn idem_forget(&self, ck: &str, result: &[u8]) {
        let pool = self.backend.pool();
        let ck_s = ck_key(ck);
        let (q, result) = (ck_s.clone(), result.to_vec());
        let r = self.backend.block(async move {
            sqlx::query("DELETE FROM idempotency WHERE ck = $1 AND state = 'done' AND result = $2")
                .bind(&q)
                .bind(&result)
                .execute(&pool)
                .await
                .map_err(to_io)?;
            Ok(())
        });
        if let Err(e) = r {
            tracing::error!(
                target: crate::telemetry::facade::TARGET_STORE_PG,
                "{} forget_failed ck={ck_s} err={e}",
                crate::telemetry::facade::LOG_PG_IDEMPOTENCY
            );
        }
    }

    fn op_create(&self, owner: &str) -> OpCreate {
        let id = format!("op-{}-{}", self.op_counter.fetch_add(1, Ordering::Relaxed), random_op_suffix());
        let pool = self.backend.pool();
        let owner_s = owner.to_string();
        let id_s = id.clone();
        let now = crate::store::now_unix() as i64;
        let r: io::Result<bool> = self.backend.block(async move {
            // One owner's creates run one at a time across nodes: the transaction takes a
            // per-owner advisory lock (the two-key space under OP_CREATE_LOCK_CLASS, apart
            // from the single-key locks the coordinator, grants and prune take) before the
            // statement below starts, so its snapshot sees every earlier create for that
            // owner. Without it, READ COMMITTED creators racing at the bound each count
            // the same rows and all insert.
            //
            // The insert is refused (no row) once `owner` holds MAX_OPERATIONS in-flight
            // operations (the `operations_inflight` partial index keeps that count cheap),
            // so a tenant flooding async ops cannot deny them to any other tenant. An
            // accepted insert also deletes the owner's SETTLED operations beyond the newest
            // MAX_OPERATIONS (`created_at DESC, id DESC`), the way the in-process table
            // evicts its oldest settled entry; an in-flight row is never deleted. An owner
            // therefore holds at most 2 * MAX_OPERATIONS rows: settling converts a row
            // without adding one, and only an accepted create adds one.
            //
            // The eviction ranks the owner's settled rows without locking them (holders do not
            // change the rank), then locks only the rows past the newest MAX_OPERATIONS, with
            // SKIP LOCKED so it never waits on, or deadlocks with, the leader's retention prune,
            // which deletes overlapping settled rows. A target the prune holds is skipped: the
            // prune deletes it when it commits; if the prune rolls back, the owner's next accepted
            // create or the next prune tick removes it.
            // In that window an owner can hold more than 2 * MAX_OPERATIONS rows, and `op_list`
            // answers an error (see its backstop) rather than a short list.
            let mut tx = pool.begin().await.map_err(to_io)?;
            sqlx::query("SELECT pg_advisory_xact_lock($1, hashtext($2))")
                .bind(OP_CREATE_LOCK_CLASS)
                .bind(&owner_s)
                .execute(&mut *tx)
                .await
                .map_err(to_io)?;
            let inserted = sqlx::query(
                "WITH ins AS ( \
                   INSERT INTO operations (id, owner, created_at) \
                   SELECT $1, $2, $3 \
                   WHERE (SELECT count(*) FROM operations WHERE owner = $2 AND NOT done) < $4 \
                   RETURNING id), \
                 ev AS ( \
                   DELETE FROM operations WHERE owner = $2 AND done AND EXISTS (SELECT 1 FROM ins) \
                   AND id IN (SELECT id FROM operations WHERE id IN \
                              (SELECT id FROM operations WHERE owner = $2 AND done \
                               ORDER BY created_at DESC, id DESC OFFSET $4) \
                              FOR UPDATE SKIP LOCKED) \
                   RETURNING 1) \
                 SELECT id FROM ins",
            )
            .bind(&id_s)
            .bind(&owner_s)
            .bind(now)
            .bind(MAX_OPERATIONS as i64)
            .fetch_all(&mut *tx)
            .await
            .map_err(to_io)?
            .len();
            tx.commit().await.map_err(to_io)?;
            Ok(inserted == 1)
        });
        match r {
            Ok(true) => OpCreate::Created(id),
            Ok(false) => OpCreate::Saturated,
            Err(e) => {
                tracing::warn!(
                    target: crate::telemetry::facade::TARGET_STORE_PG,
                    "warning: async-op create failed ({e})"
                );
                OpCreate::Saturated
            }
        }
    }

    fn op_get(&self, id: &str, owner: &str) -> Option<OperationView> {
        let pool = self.backend.pool();
        let id_s = id.to_string();
        let owner_s = owner.to_string();
        let r: io::Result<Option<OperationView>> = self.backend.block(async move {
            let row: Option<OpRow> =
                sqlx::query_as("SELECT done, result, error, failure FROM operations WHERE id = $1 AND owner = $2")
                    .bind(&id_s)
                    .bind(&owner_s)
                    .fetch_optional(&pool)
                    .await
                    .map_err(to_io)?;
            Ok(row.map(|(done, result, error, failure)| op_view(done, result, error, failure)))
        });
        r.unwrap_or_else(|e| {
            // ADR-0100 D10: `id` is a caller-chosen
            // operation id.
            let id = crate::egress::escape_field(id);
            tracing::warn!(
                target: crate::telemetry::facade::TARGET_STORE_PG,
                "warning: async-op get failed for '{id}': {e}"
            );
            None
        })
    }

    fn op_settle(&self, id: &str, outcome: OpOutcome) {
        let pool = self.backend.pool();
        let id_s = id.to_string();
        let (result, error, failure) = match outcome {
            Ok(bytes) => (Some(bytes), None, None),
            Err(OpError { problem, failure }) => (None, Some(problem), failure.and_then(|f| f.to_record())),
        };
        let r = self.backend.block(async move {
            // `AND NOT cancelled`: a cross-node cancel that arrived while the op ran
            // wins — the late result is discarded (matches the in-process contract).
            sqlx::query(
                "UPDATE operations SET done = true, result = $2, error = $3, failure = $4 \
                 WHERE id = $1 AND NOT cancelled",
            )
            .bind(&id_s)
            .bind(&result)
            .bind(&error)
            .bind(&failure)
            .execute(&pool)
            .await
            .map_err(to_io)?;
            Ok(())
        });
        if let Err(e) = r {
            tracing::warn!(
                target: crate::telemetry::facade::TARGET_STORE_PG,
                "warning: async-op settle failed for '{id}': {e}"
            );
        }
    }

    fn op_cancel(&self, id: &str, owner: &str) -> Option<OperationView> {
        let pool = self.backend.pool();
        let id_s = id.to_string();
        let owner_s = owner.to_string();
        let err = crate::http_util::problem_value(
            axum::http::StatusCode::OK,
            "cancelled",
            "operation cancellation requested".into(),
            id,
        );
        let r: io::Result<Option<OperationView>> = self.backend.block(async move {
            // Cancel a not-yet-done op (owner-scoped), returning the post-cancel view.
            let updated: Option<OpRow> = sqlx::query_as(
                "UPDATE operations SET cancelled = true, done = true, error = $3 \
                 WHERE id = $1 AND owner = $2 AND NOT done \
                 RETURNING done, result, error, failure",
            )
            .bind(&id_s)
            .bind(&owner_s)
            .bind(&err)
            .fetch_optional(&pool)
            .await
            .map_err(to_io)?;
            if let Some((done, result, error, failure)) = updated {
                return Ok(Some(op_view(done, result, error, failure)));
            }
            // No row updated: either already done (return it as-is) or not owned/absent.
            let existing: Option<OpRow> =
                sqlx::query_as("SELECT done, result, error, failure FROM operations WHERE id = $1 AND owner = $2")
                    .bind(&id_s)
                    .bind(&owner_s)
                    .fetch_optional(&pool)
                    .await
                    .map_err(to_io)?;
            Ok(existing.map(|(done, result, error, failure)| op_view(done, result, error, failure)))
        });
        r.unwrap_or_else(|e| {
            // ADR-0100 D10: `id` is a caller-chosen
            // operation id.
            let id = crate::egress::escape_field(id);
            tracing::warn!(
                target: crate::telemetry::facade::TARGET_STORE_PG,
                "warning: async-op cancel failed for '{id}': {e}"
            );
            None
        })
    }

    fn op_list(&self, owner: &str) -> io::Result<Vec<(String, OperationView)>> {
        let pool = self.backend.pool();
        let owner_s = owner.to_string();
        let r: io::Result<Vec<(String, OperationView)>> = self.backend.block(async move {
            // Oldest-first (`created_at`, then id). `op_create` keeps an owner at most
            // 2 * MAX_OPERATIONS rows (at most MAX_OPERATIONS in flight), so the list is
            // complete. The LIMIT is only a backstop one row past that ceiling: hitting
            // it is an error, never a silently short list. The ceiling can be passed
            // briefly: an eviction skips rows the retention prune holds (all older than the
            // retention and settled), and they remain visible until the prune commits, or
            // until the next create after a rolled-back prune. The list then errors until then.
            let cap = 2 * MAX_OPERATIONS;
            let rows: Vec<OpListRow> = sqlx::query_as(
                "SELECT id, done, result, error, failure FROM operations \
                 WHERE owner = $1 ORDER BY created_at, id LIMIT $2",
            )
            .bind(&owner_s)
            .bind(cap as i64 + 1)
            .fetch_all(&pool)
            .await
            .map_err(to_io)?;
            if rows.len() > cap {
                return Err(io::Error::other(format!("owner holds more than {cap} operations")));
            }
            Ok(rows
                .into_iter()
                .map(|(id, done, result, error, failure)| (id, op_view(done, result, error, failure)))
                .collect())
        });
        if let Err(e) = &r {
            tracing::warn!(
                target: crate::telemetry::facade::TARGET_STORE_PG,
                "warning: async-op list failed: {e}"
            );
        }
        r
    }

    fn reset(&self) {
        // The op counter deliberately survives (id uniqueness across reset).
        let pool = self.backend.pool();
        let r = self.backend.block(async move {
            sqlx::query("TRUNCATE idempotency, operations").execute(&pool).await.map_err(to_io)?;
            Ok(())
        });
        if let Err(e) = r {
            tracing::warn!(
                target: crate::telemetry::facade::TARGET_STORE_PG,
                "warning: shared-state reset failed: {e}"
            );
        }
    }

    // The replay guard fails closed: a database error answers `Unavailable` (a 503 the sender retries), never a claim.
    fn webhook_claim(&self, id: &ReplayId, owner: &OwnerTag, retention: Retention) -> WebhookClaim {
        let Some(token) = HolderToken::random() else {
            tracing::error!(target: crate::telemetry::facade::TARGET_STORE_PG, "webhook replay guard: the system random source failed; refusing the claim");
            return WebhookClaim::Unavailable;
        };
        let caps = self.replay.cfg.caps;
        let counts = self.cached_count(None).and_then(|h| match caps.per_owner {
            Some(_) => self.cached_count(Some(*owner)).map(|o| (h, o)),
            None => Ok((h, 0)),
        });
        let (host_n, owner_n) = match counts {
            Ok(c) => c,
            Err(e) => {
                self.replay_error("count", &e);
                return WebhookClaim::Unavailable;
            }
        };
        let host_full = host_n >= caps.host;
        let owner_full = caps.per_owner.is_some_and(|c| owner_n >= c);
        let (until, for_secs) = match retention {
            Retention::Until(t) => (Some(t.min(i64::MAX as u64) as i64), 0i64),
            Retention::For(s) => (None, s.min(i64::MAX as u64 / 2) as i64),
        };
        for _ in 0..3 {
            let (pool, id_b, owner_b, holder_b) =
                (self.backend.pool(), id.to_vec(), owner.to_vec(), token.as_bytes().to_vec());
            let lease = self.replay.cfg.lease_secs.min(i64::MAX as u64 / 2) as i64;
            let full = host_full || owner_full;
            let row: io::Result<ClaimRow> = self.backend.block(async move {
                let (won, live): (bool, Option<String>) = sqlx::query_as(CLAIM_SQL)
                    .bind(id_b)
                    .bind(owner_b)
                    .bind(holder_b)
                    .bind(until)
                    .bind(for_secs)
                    .bind(lease)
                    .bind(full)
                    .fetch_one(&pool)
                    .await
                    .map_err(to_io)?;
                Ok(match (won, live) {
                    (true, _) => ClaimRow::Won,
                    (false, Some(state)) => ClaimRow::Live(state),
                    (false, None) => ClaimRow::Absent,
                })
            });
            #[cfg(test)]
            let row = if LOSE_CLAIM_REPLY.take() { Err(io::Error::other("test: claim reply lost")) } else { row };
            match row {
                Ok(ClaimRow::Won) => {
                    self.bump_counts(owner, true);
                    if let Some(cap) = caps.per_owner {
                        let after = owner_n + 1;
                        if after.saturating_mul(5) >= cap.saturating_mul(4)
                            && owner_n.saturating_mul(5) < cap.saturating_mul(4)
                        {
                            crate::webhook_replay::audit_near_full(&NearFull { owner: *owner, count: after, cap });
                        }
                    }
                    return WebhookClaim::Claimed(token);
                }
                Ok(ClaimRow::Live(state)) if state == "accepted" => return WebhookClaim::Accepted,
                Ok(ClaimRow::Live(_)) => return WebhookClaim::InFlight,
                Ok(ClaimRow::Absent) if full => {
                    return WebhookClaim::Full(if owner_full { FullScope::Owner } else { FullScope::Host });
                }
                // The row went between the insert and the read (a prune or a release); claim again.
                Ok(ClaimRow::Absent) => {}
                Err(e) => {
                    self.replay_error("claim", &e);
                    // The insert may have committed with its reply lost; our fresh token names no one else's row.
                    self.drop_unanswered_claim(id, &token);
                    return WebhookClaim::Unavailable;
                }
            }
        }
        WebhookClaim::Unavailable
    }

    fn webhook_start(&self, id: &ReplayId, token: &HolderToken) -> WebhookStart {
        let (pool, id_b, holder_b) = (self.backend.pool(), id.to_vec(), token.as_bytes().to_vec());
        let lease = self.replay.cfg.lease_secs.min(i64::MAX as u64 / 2) as i64;
        let r: io::Result<WebhookStart> = self.backend.block(async move {
            let done = sqlx::query(
                "UPDATE webhook_replay SET lapse_at = now() + make_interval(secs => $3::bigint::float8) \
                 WHERE id = $1 AND holder = $2 AND state = 'pending'",
            )
            .bind(&id_b)
            .bind(&holder_b)
            .bind(lease)
            .execute(&pool)
            .await
            .map_err(to_io)?;
            if done.rows_affected() > 0 {
                return Ok(WebhookStart::Run);
            }
            // The claim was lost; answer as a claim would now.
            let state: Option<String> = sqlx::query_scalar(
                "SELECT state FROM webhook_replay WHERE id = $1 AND (state = 'pending' OR retain_until >= extract(epoch FROM now())::bigint)",
            )
            .bind(&id_b)
            .fetch_optional(&pool)
            .await
            .map_err(to_io)?;
            Ok(match state.as_deref() {
                Some("accepted") => WebhookStart::Accepted,
                // Pending under another holder, or our own restamp would have matched it.
                Some(_) => WebhookStart::InFlight,
                None => WebhookStart::Unavailable,
            })
        });
        r.unwrap_or_else(|e| {
            self.replay_error("start", &e);
            WebhookStart::Unavailable
        })
    }

    fn webhook_accept(&self, id: &ReplayId, token: &HolderToken) -> bool {
        let (pool, id_b, holder_b) = (self.backend.pool(), id.to_vec(), token.as_bytes().to_vec());
        let r = self.backend.block(async move {
            sqlx::query(
                "UPDATE webhook_replay SET state = 'accepted', lapse_at = NULL, \
                 retain_until = CASE WHEN retain_for IS NULL THEN retain_until \
                                     ELSE extract(epoch FROM now())::bigint + retain_for END \
                 WHERE id = $1 AND holder = $2 AND state = 'pending'",
            )
            .bind(id_b)
            .bind(holder_b)
            .execute(&pool)
            .await
            .map(|d| d.rows_affected() > 0)
            .map_err(to_io)
        });
        match r {
            Ok(true) => true,
            Ok(false) => {
                crate::webhook_replay::audit_claim_lost("accept");
                false
            }
            Err(e) => {
                self.replay_error("accept", &e);
                false
            }
        }
    }

    fn webhook_release(&self, id: &ReplayId, token: &HolderToken) -> bool {
        let (pool, id_b, holder_b) = (self.backend.pool(), id.to_vec(), token.as_bytes().to_vec());
        let r = self.backend.block(async move {
            sqlx::query(
                "DELETE FROM webhook_replay WHERE id = $1 AND holder = $2 AND state = 'pending' RETURNING owner",
            )
            .bind(id_b)
            .bind(holder_b)
            .fetch_optional(&pool)
            .await
            .map_err(to_io)
        });
        match r {
            Ok(Some(row)) => {
                use sqlx::Row;
                if let Some(owner) = row.try_get::<Vec<u8>, _>(0).ok().and_then(|o| OwnerTag::try_from(o).ok()) {
                    self.bump_counts(&owner, false);
                }
                true
            }
            Ok(None) => {
                crate::webhook_replay::audit_claim_lost("release");
                false
            }
            Err(e) => {
                self.replay_error("release", &e);
                false
            }
        }
    }

    fn webhook_replay_fill(&self, owner: &OwnerTag) -> ReplayFill {
        let cfg = self.replay.cfg.caps;
        let read = |o: Option<OwnerTag>| {
            self.count_now(o).unwrap_or_else(|e| {
                self.replay_error("fill", &e);
                0
            })
        };
        ReplayFill {
            owner_count: read(Some(*owner)),
            owner_cap: cfg.per_owner,
            host_count: read(None),
            host_cap: cfg.host,
        }
    }
}

/// Cross-node cumulative quota over PostgreSQL (ADR-0050). The accounting window arrives with each call
/// (ADR-0057, ADR-0161 D20), already bounded to 100 years by `quota.rs`'s one reader, so the `as i64`
/// cast can't wrap and the interval math can't overflow; expiry is judged by the DB clock
/// (`now() - window_start`), so every node agrees on the rollover.
pub struct PgQuotaStore {
    backend: Arc<PgBackend>,
}

impl PgQuotaStore {
    pub(crate) fn new(backend: Arc<PgBackend>) -> Self {
        Self { backend }
    }
}

impl QuotaStore for PgQuotaStore {
    fn usage(&self, tenant: &str, window_secs: Option<u64>) -> (u64, u64) {
        let pool = self.backend.pool();
        let tenant_s = tenant.to_string();
        let window = window_secs.map(|s| s as i64);
        let r: io::Result<(u64, u64)> = self.backend.block(async move {
            // An expired window reads as zero (the row simply doesn't match); the
            // next debit does the actual reset — lazy, like the in-process tally.
            let row: Option<(i64, i64)> = sqlx::query_as(
                "SELECT fuel, calls FROM quota_usage WHERE tenant = $1 \
                 AND ($2::bigint IS NULL \
                      OR now() - window_start < make_interval(secs => $2::double precision))",
            )
            .bind(&tenant_s)
            .bind(window)
            .fetch_optional(&pool)
            .await
            .map_err(to_io)?;
            Ok(row.map(|(f, c)| (f.max(0) as u64, c.max(0) as u64)).unwrap_or((0, 0)))
        });
        r.unwrap_or_else(|e| {
            // Fail open: a DB blip opens the breaker rather than blocking everyone. A
            // structured, greppable marker so an operator can alert on degraded quota
            // enforcement (review 4B-M2): a sustained stream means the soft cap is off.
            // ADR-0100 D10: `tenant` is a caller-
            // chosen principal label.
            let tenant = crate::egress::escape_field(tenant);
            tracing::warn!(
                target: crate::telemetry::facade::TARGET_STORE_PG,
                "{} read_failed fail_open=true tenant={tenant} err={e}",
                crate::telemetry::facade::LOG_PG_QUOTA
            );
            (0, 0)
        })
    }

    fn usage_many(
        &self,
        tenants: &[String],
        window_secs: Option<u64>,
    ) -> std::collections::HashMap<String, (u64, u64)> {
        let pool = self.backend.pool();
        let tenants_v = tenants.to_vec();
        let window = window_secs.map(|s| s as i64);
        let r: io::Result<std::collections::HashMap<String, (u64, u64)>> = self.backend.block(async move {
            // The same expiry rule as `usage`, for every tenant at once.
            let rows: Vec<(String, i64, i64)> = sqlx::query_as(
                "SELECT tenant, fuel, calls FROM quota_usage WHERE tenant = ANY($1) \
                 AND ($2::bigint IS NULL \
                      OR now() - window_start < make_interval(secs => $2::double precision))",
            )
            .bind(&tenants_v)
            .bind(window)
            .fetch_all(&pool)
            .await
            .map_err(to_io)?;
            Ok(rows.into_iter().map(|(t, f, c)| (t, (f.max(0) as u64, c.max(0) as u64))).collect())
        });
        r.unwrap_or_else(|e| {
            // Fail open, like `usage`: the same greppable marker, one line for the whole batch.
            let n = tenants.len();
            tracing::warn!(
                target: crate::telemetry::facade::TARGET_STORE_PG,
                "{} read_failed fail_open=true n={n} err={e}",
                crate::telemetry::facade::LOG_PG_QUOTA
            );
            std::collections::HashMap::new()
        })
    }

    fn debit(&self, tenant: &str, fuel: u64, window_secs: Option<u64>) {
        let pool = self.backend.pool();
        let tenant_s = tenant.to_string();
        let fuel_i = fuel as i64;
        let window = window_secs.map(|s| s as i64);
        let r = self.backend.block(async move {
            // Atomic cumulative upsert: one round-trip, cluster-wide. With a window
            // configured, a debit landing after the window elapsed restarts the tally
            // and restamps window_start (the lazy rollover, ADR-0057).
            sqlx::query(
                "INSERT INTO quota_usage (tenant, fuel, calls, window_start) \
                 VALUES ($1, $2, 1, now()) \
                 ON CONFLICT (tenant) DO UPDATE SET \
                 fuel = CASE WHEN $3::bigint IS NOT NULL \
                                  AND now() - quota_usage.window_start \
                                      >= make_interval(secs => $3::double precision) \
                             THEN EXCLUDED.fuel \
                             ELSE quota_usage.fuel + EXCLUDED.fuel END, \
                 calls = CASE WHEN $3::bigint IS NOT NULL \
                                   AND now() - quota_usage.window_start \
                                       >= make_interval(secs => $3::double precision) \
                              THEN 1 \
                              ELSE quota_usage.calls + 1 END, \
                 window_start = CASE WHEN $3::bigint IS NOT NULL \
                                          AND now() - quota_usage.window_start \
                                              >= make_interval(secs => $3::double precision) \
                                     THEN now() \
                                     ELSE quota_usage.window_start END",
            )
            .bind(&tenant_s)
            .bind(fuel_i)
            .bind(window)
            .execute(&pool)
            .await
            .map_err(to_io)?;
            Ok(())
        });
        if let Err(e) = r {
            // ADR-0100 D10: `tenant` is a caller-
            // chosen principal label.
            let tenant = crate::egress::escape_field(tenant);
            tracing::warn!(
                target: crate::telemetry::facade::TARGET_STORE_PG,
                "warning: quota debit failed for '{tenant}': {e}"
            );
        }
    }

    fn window_remaining_secs(&self, tenant: &str, window_secs: Option<u64>) -> Option<u64> {
        // Advisory Retry-After for an already-refused caller (cold path, one
        // round-trip). Judged by the same DB clock as the rollover itself.
        let window = window_secs? as i64;
        let pool = self.backend.pool();
        let tenant_s = tenant.to_string();
        let r: io::Result<Option<i64>> = self.backend.block(async move {
            let row: Option<(i64,)> = sqlx::query_as(
                "SELECT GREATEST(1, $2 - CAST(EXTRACT(EPOCH FROM (now() - window_start)) \
                 AS bigint)) FROM quota_usage WHERE tenant = $1",
            )
            .bind(&tenant_s)
            .bind(window)
            .fetch_optional(&pool)
            .await
            .map_err(to_io)?;
            Ok(row.map(|(s,)| s))
        });
        // Advisory only — on a DB blip the 429 just goes out without a rollover hint.
        r.ok().flatten().map(|s| s.max(1) as u64)
    }

    fn reset(&self) {
        let pool = self.backend.pool();
        let r = self.backend.block(async move {
            sqlx::query("TRUNCATE quota_usage").execute(&pool).await.map_err(to_io)?;
            Ok(())
        });
        if let Err(e) = r {
            tracing::warn!(
                target: crate::telemetry::facade::TARGET_STORE_PG,
                "warning: quota reset failed: {e}"
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// #1025: a cancelled running operation's `error` on PostgreSQL is the same full
    /// problem value the in-memory backend stores. Needs `RESTACT_DATABASE_URL`
    /// (skips without it unless `RESTACT_TEST_REQUIRE_PG` is set).
    #[tokio::test(flavor = "multi_thread")]
    async fn pg_cancelled_operation_error_is_the_full_problem_value() {
        let Some(url) = std::env::var("RESTACT_DATABASE_URL").ok().filter(|s| !s.is_empty()) else {
            assert!(
                std::env::var("RESTACT_TEST_REQUIRE_PG").is_err(),
                "RESTACT_TEST_REQUIRE_PG is set but RESTACT_DATABASE_URL is not"
            );
            eprintln!("SKIP pg_cancelled_operation_error_is_the_full_problem_value: RESTACT_DATABASE_URL unset");
            return;
        };
        let pg = crate::pg::test_support::connect(&url).expect("connect postgres");
        crate::shared_state::tests::assert_cancelled_error_shape(pg.shared.as_ref());
    }

    /// The scratch connection the `op_list` tests drive directly: a `PgSharedState` over its
    /// own backend (migrated, no prune loop), so a test can also reach the pool.
    fn op_backend(url: &str) -> Arc<PgBackend> {
        crate::pg::test_support::backend(url).expect("connect postgres")
    }

    fn with_lockers() -> crate::pg::test_support::Scope {
        crate::pg::test_support::scope_for(1, crate::pg::test_support::MAX_EXTRA_LOCKERS)
    }

    fn op_url(what: &str) -> Option<String> {
        let url = std::env::var("RESTACT_DATABASE_URL").ok().filter(|s| !s.is_empty());
        if url.is_none() {
            assert!(
                std::env::var("RESTACT_TEST_REQUIRE_PG").is_err(),
                "RESTACT_TEST_REQUIRE_PG is set but RESTACT_DATABASE_URL is not"
            );
            eprintln!("SKIP {what}: RESTACT_DATABASE_URL unset");
        }
        url
    }

    fn new_op(s: &PgSharedState, owner: &str) -> String {
        match s.op_create(owner) {
            OpCreate::Created(id) => id,
            OpCreate::Saturated => panic!("op_create({owner}) saturated"),
        }
    }

    /// An operation that never ran takes back exactly the `202` its start stored (ADR-0166).
    #[tokio::test(flavor = "multi_thread")]
    async fn pg_idem_forget_takes_back_only_the_outcome_it_names() {
        let Some(url) = op_url("pg_idem_forget_takes_back_only_the_outcome_it_names") else { return };
        let s = PgSharedState::new(op_backend(&url));
        let ck = format!("forget-{}\0r\0k", random_op_suffix());
        assert!(matches!(s.idem_claim(&ck), IdemOutcome::Claimed));
        s.idem_forget(&ck, b"one");
        assert!(matches!(s.idem_claim(&ck), IdemOutcome::InProgress), "a pending claim is left");
        s.idem_commit(&ck, b"one".to_vec());
        s.idem_forget(&ck, b"two");
        assert!(matches!(s.idem_claim(&ck), IdemOutcome::Replay(_)), "another outcome is left");
        s.idem_forget(&ck, b"one");
        assert!(matches!(s.idem_claim(&ck), IdemOutcome::Claimed), "the key is new again");
        s.idem_release(&ck);
    }

    /// #1097: a store failure while listing is an `Err` (the handler answers 503), not an
    /// empty list that reads as "the caller has no operations".
    #[tokio::test(flavor = "multi_thread")]
    async fn pg_op_list_store_error_is_err() {
        let Some(url) = op_url("pg_op_list_store_error_is_err") else { return };
        let backend = op_backend(&url);
        let s = PgSharedState::new(backend.clone());
        let owner = format!("oplist-err-{}", random_op_suffix());
        let _ = new_op(&s, &owner);
        assert_eq!(s.op_list(&owner).expect("a healthy store lists").len(), 1);

        let pool = backend.pool();
        backend
            .block(async move {
                pool.close().await;
                Ok(())
            })
            .expect("close the pool");
        assert!(s.op_list(&owner).is_err(), "a closed pool must surface as Err, not an empty list");
    }

    /// #1097: one owner's retained operations are bounded at `MAX_OPERATIONS` settled, the
    /// way the in-process table is: the newest survive, an in-flight operation is never
    /// evicted, an evicted id answers `None`, and another owner is untouched.
    #[tokio::test(flavor = "multi_thread")]
    async fn pg_op_list_keeps_the_newest_and_evicts_only_settled() {
        let Some(url) = op_url("pg_op_list_keeps_the_newest_and_evicts_only_settled") else { return };
        let backend = op_backend(&url);
        let s = PgSharedState::new(backend.clone());
        let tag = random_op_suffix();
        let owner = format!("oplist-bound-{tag}");
        let other = format!("oplist-other-{tag}");

        // `created_at` has one-second resolution and ids tie-break lexically, so pin each
        // row's age explicitly: row i is i seconds newer than row 0, all in the past.
        let base = crate::store::now_unix() as i64 - 100_000;
        let age = |id: &str, i: usize| {
            let pool = backend.pool();
            let id = id.to_string();
            backend
                .block(async move {
                    sqlx::query("UPDATE operations SET created_at = $2 WHERE id = $1")
                        .bind(&id)
                        .bind(base + i as i64)
                        .execute(&pool)
                        .await
                        .map_err(to_io)?;
                    Ok(())
                })
                .expect("pin created_at");
        };

        // The other owner: one settled, one in-flight.
        let other_done = new_op(&s, &other);
        s.op_settle(&other_done, Ok(b"theirs".to_vec()));
        let other_live = new_op(&s, &other);

        // MAX_OPERATIONS operations; the 3 oldest stay in flight, the rest settle.
        const IN_FLIGHT_OLDEST: usize = 3;
        const EXTRA: usize = 10;
        let mut ids: Vec<String> = Vec::new();
        for i in 0..MAX_OPERATIONS {
            let id = new_op(&s, &owner);
            age(&id, i);
            if i >= IN_FLIGHT_OLDEST {
                s.op_settle(&id, Ok(format!("r{i}").into_bytes()));
            }
            ids.push(id);
        }
        // EXTRA more: each settles except the last, which stays the newest in-flight row.
        for j in 0..EXTRA {
            let i = MAX_OPERATIONS + j;
            let id = new_op(&s, &owner);
            age(&id, i);
            if j + 1 < EXTRA {
                s.op_settle(&id, Ok(format!("r{i}").into_bytes()));
            }
            ids.push(id);
        }
        let newest = ids.last().unwrap().clone();

        let listed = s.op_list(&owner).expect("list");
        let listed_ids: Vec<&str> = listed.iter().map(|(id, _)| id.as_str()).collect();
        let settled = listed.iter().filter(|(_, v)| v.done).count();
        assert!(settled <= MAX_OPERATIONS, "{settled} settled operations retained, bound is {MAX_OPERATIONS}");
        assert!(listed_ids.contains(&newest.as_str()), "the newest operation must be listed");
        for id in &ids[..IN_FLIGHT_OLDEST] {
            assert!(listed_ids.contains(&id.as_str()), "in-flight {id} must never be evicted");
            assert!(s.op_get(id, &owner).is_some_and(|v| !v.done), "in-flight {id} still answers");
        }
        // Everything created is either listed or gone, and gone means evicted-settled only.
        let evicted: Vec<&String> = ids.iter().filter(|id| !listed_ids.contains(&id.as_str())).collect();
        assert_eq!(evicted.len(), ids.len() - listed.len());
        assert!(!evicted.is_empty(), "{} operations created but none evicted", ids.len());
        // Exactly the newest MAX_OPERATIONS settled rows survive: the evicted ones are the
        // OLDEST settled ids, and no more were dropped than the bound requires.
        assert_eq!(settled, MAX_OPERATIONS, "eviction keeps the newest {MAX_OPERATIONS} settled, no fewer");
        let oldest_settled: Vec<&String> = ids[IN_FLIGHT_OLDEST..IN_FLIGHT_OLDEST + evicted.len()].iter().collect();
        assert_eq!(evicted, oldest_settled, "the oldest settled operations are evicted first");
        for id in evicted {
            assert!(s.op_get(id, &owner).is_none(), "evicted {id} must answer None (404)");
        }
        // Oldest-first, as the in-process table lists.
        let order: Vec<usize> = listed_ids.iter().map(|l| ids.iter().position(|i| i == l).unwrap()).collect();
        assert!(order.windows(2).all(|w| w[0] < w[1]), "list is oldest-first: {order:?}");

        // The other owner's rows are untouched.
        let theirs = s.op_list(&other).expect("list other");
        assert_eq!(theirs.len(), 2, "another owner's operations are not evicted");
        assert!(s.op_get(&other_done, &other).is_some_and(|v| v.done));
        assert!(s.op_get(&other_live, &other).is_some_and(|v| !v.done));
    }

    /// Insert `n` rows for `owner` straight into the table (ids `<prefix><i>`, `created_at`
    /// `base + i`), so a test can stand an owner at a bound without running each create.
    fn seed_ops(backend: &Arc<PgBackend>, owner: &str, prefix: &str, n: usize, done: bool, base: i64) {
        let pool = backend.pool();
        let (owner, prefix) = (owner.to_string(), prefix.to_string());
        backend
            .block(async move {
                sqlx::query(
                    "INSERT INTO operations (id, owner, done, created_at) \
                     SELECT $1 || i, $2, $3, $4 + i FROM generate_series(1::bigint, $5) AS i",
                )
                .bind(&prefix)
                .bind(&owner)
                .bind(done)
                .bind(base)
                .bind(n as i64)
                .execute(&pool)
                .await
                .map_err(to_io)?;
                Ok(())
            })
            .expect("seed operations");
    }

    /// #1097: the listing's LIMIT is a backstop one row past the most an owner can hold
    /// (`2 * MAX_OPERATIONS`): that many list in full, and one more is an `Err`, never a
    /// silently short list.
    #[tokio::test(flavor = "multi_thread")]
    async fn pg_op_list_past_the_backstop_is_err() {
        let Some(url) = op_url("pg_op_list_past_the_backstop_is_err") else { return };
        let backend = op_backend(&url);
        let s = PgSharedState::new(backend.clone());
        let tag = random_op_suffix();
        let owner = format!("oplist-cap-{tag}");
        let base = crate::store::now_unix() as i64 - 100_000;
        let max = MAX_OPERATIONS as i64;
        seed_ops(&backend, &owner, &format!("cap-{tag}-s-"), MAX_OPERATIONS, true, base);
        seed_ops(&backend, &owner, &format!("cap-{tag}-f-"), MAX_OPERATIONS, false, base + max);
        let full = s.op_list(&owner).expect("2 * MAX_OPERATIONS operations list in full");
        assert_eq!(full.len(), 2 * MAX_OPERATIONS);
        seed_ops(&backend, &owner, &format!("cap-{tag}-x-"), 1, true, base + 2 * max);
        assert!(s.op_list(&owner).is_err(), "a list past the backstop must be Err, not cut short");
    }

    /// #1097: creators racing at an owner's in-flight bound cannot overshoot it, so the owner
    /// never holds more than `2 * MAX_OPERATIONS` operations and its listing stays complete.
    #[tokio::test(flavor = "multi_thread")]
    async fn pg_op_create_racing_creators_cannot_overshoot() {
        let Some(url) = op_url("pg_op_create_racing_creators_cannot_overshoot") else { return };
        let backend = op_backend(&url);
        let s = PgSharedState::new(backend.clone());
        const RACERS: usize = 8;
        let max = MAX_OPERATIONS as i64;
        for round in 0..5 {
            let tag = random_op_suffix();
            let owner = format!("oplist-race-{tag}");
            let base = crate::store::now_unix() as i64 - 100_000;
            // MAX_OPERATIONS settled and one short of MAX_OPERATIONS in flight.
            seed_ops(&backend, &owner, &format!("race-{tag}-s-"), MAX_OPERATIONS, true, base);
            seed_ops(&backend, &owner, &format!("race-{tag}-f-"), MAX_OPERATIONS - 1, false, base + max);
            let barrier = std::sync::Barrier::new(RACERS);
            let created = std::thread::scope(|sc| {
                let racers: Vec<_> = (0..RACERS)
                    .map(|_| {
                        sc.spawn(|| {
                            barrier.wait();
                            matches!(s.op_create(&owner), OpCreate::Created(_))
                        })
                    })
                    .collect();
                racers.into_iter().map(|h| h.join().expect("racer")).filter(|c| *c).count()
            });
            assert_eq!(created, 1, "round {round}: {created} racing creates admitted past the in-flight bound");
            let listed = s.op_list(&owner).expect("an owner at the bound lists in full");
            assert_eq!(listed.len(), 2 * MAX_OPERATIONS, "round {round}");
            assert_eq!(listed.iter().filter(|(_, v)| !v.done).count(), MAX_OPERATIONS, "round {round}");
        }
    }

    // ---- #1110 / #1111: the isolation pin, and eviction and prune never waiting on each other ----------

    /// Create a scratch database (optionally with `ALTER DATABASE .. SET <alter>`), hand `body` its URL, and
    /// drop it afterwards. The shared database and the role are never altered, since other tests use them.
    async fn with_scratch<F, Fut>(what: &str, alter: Option<&str>, body: F)
    where
        F: FnOnce(String) -> Fut,
        Fut: std::future::Future<Output = ()>,
    {
        let Some(url) = op_url(what) else { return };
        let _lockers = with_lockers();
        let (base, query) =
            url.split_once('?').map(|(a, b)| (a.to_string(), format!("?{b}"))).unwrap_or((url.clone(), String::new()));
        let slash = base.rfind('/').expect("database url has a database name");
        let mut admin = crate::pg::test_support::raw_connect(&url).await.expect("admin connection");
        let name = crate::pg::test_support::create_scratch_database(&mut admin, "pglk")
            .await
            .expect("create scratch database");
        let scratch_url = format!("{}/{name}{query}", &base[..slash]);
        if let Some(a) = alter {
            sqlx::query(sqlx::AssertSqlSafe(format!("ALTER DATABASE {name} SET {a}")))
                .execute(&mut admin)
                .await
                .expect("alter scratch database");
        }
        body(scratch_url).await;
        let _ = sqlx::query(sqlx::AssertSqlSafe(format!("DROP DATABASE IF EXISTS {name} WITH (FORCE)")))
            .execute(&mut admin)
            .await;
    }

    async fn count_ids(c: &mut sqlx::PgConnection, ids: &[String]) -> i64 {
        sqlx::query_scalar("SELECT count(*) FROM operations WHERE id = ANY($1)")
            .bind(ids)
            .fetch_one(c)
            .await
            .expect("count rows")
    }

    /// #1110: the host pins READ COMMITTED on every connection it opens, whatever the database's
    /// `default_transaction_isolation` says. The advisory-lock bounds (`op_create`'s cap and eviction, the
    /// grants paths) depend on a transaction that waited on a lock seeing what committed while it waited.
    /// Kills: a connect path that leaves the server default, so a REPEATABLE READ database takes its snapshot
    /// before the lock wait.
    #[tokio::test(flavor = "multi_thread")]
    async fn pg_connections_pin_read_committed_on_a_repeatable_read_database() {
        with_scratch(
            "pg_connections_pin_read_committed_on_a_repeatable_read_database",
            Some("default_transaction_isolation = 'repeatable read'"),
            |url| async move {
                let backend = op_backend(&url);
                let pool = backend.pool();
                let level: String = backend
                    .block(async move {
                        let mut tx = pool.begin().await.map_err(to_io)?;
                        let l: String = sqlx::query_scalar("SHOW transaction_isolation")
                            .fetch_one(&mut *tx)
                            .await
                            .map_err(to_io)?;
                        tx.rollback().await.map_err(to_io)?;
                        Ok(l)
                    })
                    .expect("read the isolation level");
                assert_eq!(level, "read committed", "the host's connections must not inherit the database default");
            },
        )
        .await;
    }

    /// #1111: an eviction whose targets include rows another transaction holds (the retention prune
    /// mid-flight) does not wait for it, and the create succeeds.
    /// Kills: an eviction that blocks on the prune's row locks (a 503 to a caller who did nothing wrong).
    #[tokio::test(flavor = "multi_thread")]
    async fn pg_op_create_eviction_does_not_wait_on_locked_rows() {
        use sqlx::Connection as _;
        let Some(url) = op_url("pg_op_create_eviction_does_not_wait_on_locked_rows") else { return };
        let _lockers = with_lockers();
        let backend = op_backend(&url);
        let s = Arc::new(PgSharedState::new(backend.clone()));
        let tag = random_op_suffix();
        let owner = format!("evict-lock-{tag}");
        let prefix = format!("evl-{tag}-");
        let base = crate::store::now_unix() as i64 - 100_000;
        const EXTRA: usize = 5;
        // MAX_OPERATIONS + EXTRA settled rows: the EXTRA oldest (ids `<prefix>1..=EXTRA`) are the targets.
        seed_ops(&backend, &owner, &prefix, MAX_OPERATIONS + EXTRA, true, base);
        let id = |i: usize| format!("{prefix}{i}");
        let locked: Vec<String> = vec![id(1), id(2)];
        let unlocked: Vec<String> = (3..=EXTRA).map(id).collect();

        // The prune, mid-flight: another connection holds the two oldest rows.
        let mut other = crate::pg::test_support::raw_connect(&url).await.expect("locker connection");
        let mut held = other.begin().await.expect("begin");
        let got: Vec<String> = sqlx::query_scalar("SELECT id FROM operations WHERE id = ANY($1) FOR UPDATE")
            .bind(&locked)
            .fetch_all(&mut *held)
            .await
            .expect("lock the rows");
        assert_eq!(got.len(), locked.len(), "the fixture must hold both rows");

        let mut creator = {
            let (s, owner) = (s.clone(), owner.clone());
            tokio::task::spawn_blocking(move || s.op_create(&owner))
        };
        let waited = tokio::time::timeout(std::time::Duration::from_secs(2), &mut creator).await;
        // Release the held transaction before any assertion, so a failure cannot hang the suite.
        held.rollback().await.expect("release the held rows");
        let timed_out = waited.is_err();
        let created = match waited {
            Ok(r) => r.expect("creator thread"),
            Err(_) => creator.await.expect("creator thread"),
        };
        assert!(!timed_out, "op_create waited more than 2s on rows another transaction holds");
        assert!(matches!(created, OpCreate::Created(_)), "op_create must succeed, not answer Saturated");
        let mut c = crate::pg::test_support::raw_connect(&url).await.expect("connect");
        assert_eq!(count_ids(&mut c, &unlocked).await, 0, "the unlocked targets are evicted");
    }

    /// #1111: the eviction locks only the rows it deletes. The newest settled row is held by another
    /// transaction during the create; it is not a target, so every one of the 5 targets is deleted and the
    /// owner is left with exactly MAX_OPERATIONS settled rows (a held row is still ranked, not skipped).
    /// Kills: an eviction that locks the rows its OFFSET passes over, which skips the held newest row in
    /// the rank, so a sixth row stays (MAX_OPERATIONS + 1 left), and that takes row locks on every settled row.
    #[tokio::test(flavor = "multi_thread")]
    async fn pg_op_create_eviction_ranks_held_rows_and_locks_only_targets() {
        use sqlx::Connection as _;
        let Some(url) = op_url("pg_op_create_eviction_ranks_held_rows_and_locks_only_targets") else { return };
        let _lockers = with_lockers();
        let backend = op_backend(&url);
        let s = Arc::new(PgSharedState::new(backend.clone()));
        let tag = random_op_suffix();
        let owner = format!("evict-rank-{tag}");
        let prefix = format!("evr-{tag}-");
        let base = crate::store::now_unix() as i64 - 100_000;
        const EXTRA: usize = 5;
        seed_ops(&backend, &owner, &prefix, MAX_OPERATIONS + EXTRA, true, base);
        let newest = format!("{prefix}{}", MAX_OPERATIONS + EXTRA);

        let mut other = crate::pg::test_support::raw_connect(&url).await.expect("locker connection");
        let mut held = other.begin().await.expect("begin");
        let got: Vec<String> = sqlx::query_scalar("SELECT id FROM operations WHERE id = $1 FOR UPDATE")
            .bind(&newest)
            .fetch_all(&mut *held)
            .await
            .expect("lock the newest row");
        assert_eq!(got.len(), 1, "the fixture must hold the newest row");

        let mut creator = {
            let (s, owner) = (s.clone(), owner.clone());
            tokio::task::spawn_blocking(move || s.op_create(&owner))
        };
        let waited = tokio::time::timeout(std::time::Duration::from_secs(5), &mut creator).await;
        held.rollback().await.expect("release the held row");
        let timed_out = waited.is_err();
        let created = match waited {
            Ok(r) => r.expect("creator thread"),
            Err(_) => creator.await.expect("creator thread"),
        };
        assert!(!timed_out, "op_create waited on a row it does not delete");
        assert!(matches!(created, OpCreate::Created(_)), "op_create must succeed");
        let mut c = crate::pg::test_support::raw_connect(&url).await.expect("connect");
        let targets: Vec<String> = (1..=EXTRA).map(|i| format!("{prefix}{i}")).collect();
        assert_eq!(count_ids(&mut c, &targets).await, 0, "every unheld row past the newest MAX_OPERATIONS is evicted");
        let settled: i64 = sqlx::query_scalar("SELECT count(*) FROM operations WHERE owner = $1 AND done")
            .bind(&owner)
            .fetch_one(&mut c)
            .await
            .expect("count settled");
        assert_eq!(settled, MAX_OPERATIONS as i64, "exactly the newest MAX_OPERATIONS settled rows remain");
    }

    /// #1111: the retention prune does not wait on rows another transaction holds (an eviction
    /// mid-flight), and still deletes the old settled rows it can take.
    /// Kills: a prune that blocks on an eviction's row locks (or deadlocks with it).
    #[tokio::test(flavor = "multi_thread")]
    async fn pg_prune_does_not_wait_on_locked_rows() {
        use sqlx::Connection as _;
        with_scratch("pg_prune_does_not_wait_on_locked_rows", None, |url| async move {
            let backend = op_backend(&url);
            let tag = random_op_suffix();
            let owner = format!("prune-lock-{tag}");
            let old = format!("pol-{tag}-");
            let now = crate::store::now_unix() as i64;
            // Six old settled rows (the prune's), one old in-flight row, one recent settled row.
            seed_ops(&backend, &owner, &old, 6, true, 100);
            seed_ops(&backend, &owner, &format!("pof-{tag}-"), 1, false, 100);
            seed_ops(&backend, &owner, &format!("por-{tag}-"), 1, true, now);
            let id = |i: usize| format!("{old}{i}");
            let locked: Vec<String> = vec![id(1), id(2)];
            let free: Vec<String> = (3..=6).map(id).collect();
            let keep = vec![format!("pof-{tag}-1"), format!("por-{tag}-1")];

            let mut other = crate::pg::test_support::raw_connect(&url).await.expect("locker connection");
            let mut held = other.begin().await.expect("begin");
            let got: Vec<String> = sqlx::query_scalar("SELECT id FROM operations WHERE id = ANY($1) FOR UPDATE")
                .bind(&locked)
                .fetch_all(&mut *held)
                .await
                .expect("lock the rows");
            assert_eq!(got.len(), locked.len(), "the fixture must hold both rows");

            let mut pc = crate::pg::test_support::raw_connect(&url).await.expect("prune connection");
            let mut prune = tokio::spawn(async move { crate::pg::prune_tick(&mut pc, now - 1_000, 0).await });
            let waited = tokio::time::timeout(std::time::Duration::from_secs(2), &mut prune).await;
            held.rollback().await.expect("release the held rows");
            let timed_out = waited.is_err();
            if timed_out {
                prune.await.expect("prune task");
            }
            assert!(!timed_out, "prune_tick waited more than 2s on rows another transaction holds");
            let mut c = crate::pg::test_support::raw_connect(&url).await.expect("connect");
            assert_eq!(count_ids(&mut c, &free).await, 0, "the old settled rows that were free are deleted");
            assert_eq!(count_ids(&mut c, &keep).await, 2, "an in-flight row and a recent row survive");
        })
        .await;
    }

    /// Seeds `table` with `seed`, logs the size of every DELETE statement against it (a statement-level
    /// trigger over the transition table), runs one `prune_tick` on that same connection, and returns the
    /// logged sizes plus the surviving keys from `keys`.
    /// Deterministic because it counts statements and rows, never time, so load cannot move it.
    async fn prune_logging_statements(
        url: &str,
        table: &str,
        seed: &'static str,
        keys: &'static str,
    ) -> (Vec<i64>, Vec<String>) {
        let mut c = crate::pg::test_support::raw_connect(url).await.expect("connect");
        sqlx::query("CREATE TABLE delete_log (n bigint NOT NULL)").execute(&mut c).await.expect("log table");
        sqlx::query(
            "CREATE FUNCTION log_delete() RETURNS trigger LANGUAGE plpgsql AS \
             $$ BEGIN INSERT INTO delete_log SELECT count(*) FROM gone; RETURN NULL; END $$",
        )
        .execute(&mut c)
        .await
        .expect("create trigger function");
        let trig: &'static str = if table == "operations" {
            "CREATE TRIGGER log_delete AFTER DELETE ON operations REFERENCING OLD TABLE AS gone \
             FOR EACH STATEMENT EXECUTE FUNCTION log_delete()"
        } else {
            "CREATE TRIGGER log_delete AFTER DELETE ON idempotency REFERENCING OLD TABLE AS gone \
             FOR EACH STATEMENT EXECUTE FUNCTION log_delete()"
        };
        sqlx::query(trig).execute(&mut c).await.expect("create trigger");
        let now = crate::store::now_unix() as i64;
        sqlx::query(seed).bind(now).execute(&mut c).await.expect("seed");
        crate::pg::prune_tick(&mut c, now - 1_000, 0).await;
        let sizes: Vec<i64> = sqlx::query_scalar("SELECT n FROM delete_log").fetch_all(&mut c).await.expect("read log");
        let mut left: Vec<String> = sqlx::query_scalar(keys).fetch_all(&mut c).await.expect("survivors");
        left.sort();
        (sizes, left)
    }

    /// #1154: the operations prune is a series of bounded statements, so a big backlog is never one long
    /// DELETE. In-flight and recent rows survive.
    /// Kills: a single unbounded DELETE (one statement of 3000 rows).
    #[tokio::test(flavor = "multi_thread")]
    async fn pg_prune_operations_deletes_in_bounded_batches() {
        with_scratch("pg_prune_operations_deletes_in_bounded_batches", None, |url| async move {
            drop(op_backend(&url));
            // 3000 old settled rows, one old in-flight row, one recent settled row.
            let (sizes, left) = prune_logging_statements(
                &url,
                "operations",
                "INSERT INTO operations (id, owner, done, created_at) \
                 SELECT 'old-' || i, 'o', true, 100 + i FROM generate_series(1::bigint, 3000) AS i \
                 UNION ALL SELECT 'inflight', 'o', false, 100 \
                 UNION ALL SELECT 'recent', 'o', true, $1",
                "SELECT id FROM operations",
            )
            .await;
            let max = sizes.iter().copied().max().unwrap_or(0);
            assert!(max <= crate::pg::PRUNE_BATCH, "a prune statement deleted {max} rows: {sizes:?}");
            assert!(sizes.len() >= 3, "3000 rows need at least 3 statements, saw {sizes:?}");
            assert_eq!(sizes.iter().sum::<i64>(), 3000, "the whole backlog drains: {sizes:?}");
            assert_eq!(left, ["inflight", "recent"], "only the in-flight and the recent row survive");
        })
        .await;
    }

    /// #1154: the idempotency prune is bounded the same way (its key column is `ck`, not `id`).
    /// Kills: a single unbounded DELETE on the idempotency table.
    #[tokio::test(flavor = "multi_thread")]
    async fn pg_prune_idempotency_deletes_in_bounded_batches() {
        with_scratch("pg_prune_idempotency_deletes_in_bounded_batches", None, |url| async move {
            drop(op_backend(&url));
            let (sizes, left) = prune_logging_statements(
                &url,
                "idempotency",
                "INSERT INTO idempotency (ck, state, owner, created_at) \
                 SELECT 'old-' || i, 'done', 'o', 100 + i FROM generate_series(1::bigint, 3000) AS i \
                 UNION ALL SELECT 'recent', 'done', 'o', $1",
                "SELECT ck FROM idempotency",
            )
            .await;
            let max = sizes.iter().copied().max().unwrap_or(0);
            assert!(max <= crate::pg::PRUNE_BATCH, "a prune statement deleted {max} rows: {sizes:?}");
            assert!(sizes.len() >= 3, "3000 rows need at least 3 statements, saw {sizes:?}");
            assert_eq!(sizes.iter().sum::<i64>(), 3000, "the whole backlog drains: {sizes:?}");
            assert_eq!(left, ["recent"], "only the recent key survives");
        })
        .await;
    }

    // ---- an idempotency claim that waits on another node's uncommitted row ----------------------------

    /// How the other node's transaction ends while this node's claim waits on its row.
    #[derive(Clone, Copy)]
    enum OtherNode {
        CommitPending,
        CommitDone,
        Rollback,
    }

    fn idem_shape(o: &IdemOutcome) -> String {
        match o {
            IdemOutcome::Claimed => "Claimed".into(),
            IdemOutcome::Replay(b) => format!("Replay({})", String::from_utf8_lossy(b)),
            IdemOutcome::InProgress => "InProgress".into(),
            IdemOutcome::Unavailable => "Unavailable".into(),
            IdemOutcome::Unknown => "Unknown".into(),
            IdemOutcome::Saturated => "Saturated".into(),
            IdemOutcome::PrincipalSaturated => "PrincipalSaturated".into(),
        }
    }

    /// A backend is blocked by `conn`'s own transaction. `pg_locks` and `pg_blocking_pids` are live, unlike
    /// `pg_stat_activity`, which a transaction reads once and then reuses.
    const BLOCKED_BY_THIS_CONNECTION: &str =
        "SELECT count(*) FROM pg_locks WHERE NOT granted AND pg_backend_pid() = ANY (pg_blocking_pids(pid))";

    /// Poll `sql` (a single count) on `conn` until it is above zero; fail, not hang, after 20 s or when the claim
    /// thread ends first.
    async fn wait_until(conn: &mut sqlx::PgConnection, sql: &str, what: &str, claim_finished: impl Fn() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            let n: i64 = sqlx::query_scalar(sqlx::AssertSqlSafe(sql.to_string()))
                .fetch_one(&mut *conn)
                .await
                .expect("wait poll");
            if n > 0 {
                return;
            }
            assert!(Instant::now() < deadline && !claim_finished(), "timed out or the claim ended before {what}");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// Another node inserts the key and holds its transaction open; this node's claim blocks on that tuple (seen
    /// as a blocked lock request, not a sleep); the other node then ends its transaction as `how`.
    /// Returns the claim's outcome and the state of the stored row afterwards.
    async fn claim_against_open_row(url: &str, ck: &str, how: OtherNode) -> (String, Option<String>) {
        // Connecting the backend first migrates the scratch database; the claim runs on it too.
        let claimer = PgSharedState::new(op_backend(url));
        let mut other = crate::pg::test_support::raw_connect(url).await.expect("other node connection");
        let key = ck_key(ck);
        sqlx::query("BEGIN").execute(&mut other).await.expect("begin");
        let (state, result): (&str, Option<&[u8]>) = match how {
            OtherNode::CommitDone => ("done", Some(b"first-result")),
            _ => ("pending", None),
        };
        sqlx::query("INSERT INTO idempotency (ck, state, result, owner, created_at) VALUES ($1, $2, $3, 'alice', $4)")
            .bind(&key)
            .bind(state)
            .bind(result)
            .bind(crate::store::now_unix() as i64)
            .execute(&mut other)
            .await
            .expect("other node insert");

        let ck_owned = ck.to_string();
        let handle = std::thread::spawn(move || claimer.idem_claim(&ck_owned));

        wait_until(&mut other, BLOCKED_BY_THIS_CONNECTION, "the claim to wait on the other node's row", || {
            handle.is_finished()
        })
        .await;

        let end = if matches!(how, OtherNode::Rollback) { "ROLLBACK" } else { "COMMIT" };
        sqlx::query(end).execute(&mut other).await.expect("end other transaction");
        let outcome = tokio::task::spawn_blocking(move || handle.join().expect("claim thread")).await.expect("join");
        let stored: Option<String> = sqlx::query_scalar("SELECT state FROM idempotency WHERE ck = $1")
            .bind(&key)
            .fetch_optional(&mut other)
            .await
            .expect("read row");
        (idem_shape(&outcome), stored)
    }

    /// Another node committed `pending` for the key while this claim waited on it: the key is in flight
    /// elsewhere, so this claim must refuse (the HTTP layer answers 409), never grant a second execution.
    /// Kills: reading the conflicting row with the statement's old snapshot and mapping "no row" to a claim.
    #[tokio::test(flavor = "multi_thread")]
    async fn pg_idem_claim_waiting_on_a_committed_pending_row_is_in_progress() {
        with_scratch("pg_idem_claim_waiting_on_a_committed_pending_row_is_in_progress", None, |url| async move {
            let (got, stored) =
                claim_against_open_row(&url, "alice\0POST /act/c/x:inc\0k-pending", OtherNode::CommitPending).await;
            assert_eq!(got, "InProgress", "a second node must not be granted the claim");
            assert_eq!(stored.as_deref(), Some("pending"));
        })
        .await;
    }

    /// Another node committed `done` with its result while this claim waited: replay that result.
    /// Kills: the same stale read, which would re-run the action instead.
    #[tokio::test(flavor = "multi_thread")]
    async fn pg_idem_claim_waiting_on_a_committed_done_row_replays_its_result() {
        with_scratch("pg_idem_claim_waiting_on_a_committed_done_row_replays_its_result", None, |url| async move {
            let (got, stored) =
                claim_against_open_row(&url, "alice\0POST /act/c/x:inc\0k-done", OtherNode::CommitDone).await;
            assert_eq!(got, "Replay(first-result)");
            assert_eq!(stored.as_deref(), Some("done"));
        })
        .await;
    }

    /// Positive control: the other node rolled back, so this claim's own insert proceeds and wins.
    /// Kills: a fix that refuses whenever it had to wait.
    #[tokio::test(flavor = "multi_thread")]
    async fn pg_idem_claim_waiting_on_a_rolled_back_row_is_claimed() {
        with_scratch("pg_idem_claim_waiting_on_a_rolled_back_row_is_claimed", None, |url| async move {
            let (got, stored) =
                claim_against_open_row(&url, "alice\0POST /act/c/x:inc\0k-rollback", OtherNode::Rollback).await;
            assert_eq!(got, "Claimed");
            assert_eq!(stored.as_deref(), Some("pending"), "the claim's own row exists");
        })
        .await;
    }

    /// A claim the database cannot answer is still refused, but not as in progress: nothing shows that another
    /// request is running.
    #[tokio::test(flavor = "multi_thread")]
    async fn pg_idem_claim_on_a_database_error_is_neither_granted_nor_in_progress() {
        with_scratch("pg_idem_claim_on_a_database_error", None, |url| async move {
            let claimer = PgSharedState::new(op_backend(&url));
            let mut admin = crate::pg::test_support::raw_connect(&url).await.expect("admin connection");
            sqlx::query("ALTER TABLE idempotency RENAME TO idempotency_away")
                .execute(&mut admin)
                .await
                .expect("break the claim table");
            let got =
                tokio::task::spawn_blocking(move || idem_shape(&claimer.idem_claim("alice\0POST /act/c/x:inc\0k")))
                    .await
                    .expect("join");
            assert!(got != "Claimed" && !got.starts_with("Replay"), "the claim fails closed: {got}");
            assert_ne!(got, "InProgress", "a database error attests nothing about a first request");
        })
        .await;
    }

    /// The ordinary path over two nodes sharing one database: claim, refuse while pending, replay once done.
    #[tokio::test(flavor = "multi_thread")]
    async fn pg_idem_claim_two_nodes_claim_refuse_then_replay() {
        with_scratch("pg_idem_claim_two_nodes_claim_refuse_then_replay", None, |url| async move {
            // Two states over one backend: the scratch scope reserves one backend's connections.
            let backend = op_backend(&url);
            let (a, b) = (PgSharedState::new(backend.clone()), PgSharedState::new(backend));
            let ck = "alice\0POST /act/c/x:inc\0k-seq";
            let outcomes = tokio::task::spawn_blocking(move || {
                let r1 = idem_shape(&a.idem_claim(ck));
                let r2 = idem_shape(&b.idem_claim(ck));
                a.idem_commit(ck, b"result-1".to_vec());
                let r3 = idem_shape(&b.idem_claim(ck));
                (r1, r2, r3)
            })
            .await
            .expect("join");
            assert_eq!(outcomes, ("Claimed".into(), "InProgress".into(), "Replay(result-1)".into()));
        })
        .await;
    }

    /// Another node's row commits while this claim waits on it, then is deleted (a release or the prune) before the
    /// claim reads it again: the claim retries and is granted only with its own row.
    /// Kills: granting the claim when the fresh read finds no row, and giving up after one attempt.
    #[tokio::test(flavor = "multi_thread")]
    async fn pg_idem_claim_whose_conflicting_row_vanishes_is_claimed_with_its_own_row() {
        with_scratch(
            "pg_idem_claim_whose_conflicting_row_vanishes_is_claimed_with_its_own_row",
            None,
            |url| async move {
                let claimer = PgSharedState::new(op_backend(&url));
                let mut other = crate::pg::test_support::raw_connect(&url).await.expect("other node connection");
                let mut deleter = crate::pg::test_support::raw_connect(&url).await.expect("deleter connection");
                let ck = "alice\0POST /act/c/x:inc\0k-vanish";
                let key = ck_key(ck);
                sqlx::query("BEGIN").execute(&mut other).await.expect("begin");
                sqlx::query(
                    "INSERT INTO idempotency (ck, state, owner, created_at) VALUES ($1, 'pending', 'alice', $2)",
                )
                .bind(&key)
                .bind(crate::store::now_unix() as i64)
                .execute(&mut other)
                .await
                .expect("other node insert");
                let handle = std::thread::spawn(move || claimer.idem_claim(ck));
                wait_until(&mut other, BLOCKED_BY_THIS_CONNECTION, "the claim to wait on the other node's row", || {
                    handle.is_finished()
                })
                .await;

                // Queued now, the lock is granted when the claim's first statement ends; the claim's fresh read then
                // waits behind it until the row is gone.
                let locker = tokio::spawn(async move {
                    sqlx::query("BEGIN").execute(&mut deleter).await.expect("begin");
                    sqlx::query("LOCK TABLE idempotency IN ACCESS EXCLUSIVE MODE")
                        .execute(&mut deleter)
                        .await
                        .expect("lock");
                    deleter
                });
                wait_until(
                    &mut other,
                    "SELECT count(*) FROM pg_locks WHERE NOT granted AND locktype = 'relation' \
                 AND mode = 'AccessExclusiveLock' AND relation = 'idempotency'::regclass",
                    "the table lock to queue",
                    || handle.is_finished(),
                )
                .await;
                sqlx::query("COMMIT").execute(&mut other).await.expect("commit other node");
                let mut deleter = locker.await.expect("lock granted");
                sqlx::query("DELETE FROM idempotency WHERE ck = $1")
                    .bind(&key)
                    .execute(&mut deleter)
                    .await
                    .expect("delete");
                sqlx::query("COMMIT").execute(&mut deleter).await.expect("commit delete");

                let outcome =
                    tokio::task::spawn_blocking(move || handle.join().expect("claim thread")).await.expect("join");
                assert_eq!(idem_shape(&outcome), "Claimed");
                let stored: Option<String> = sqlx::query_scalar("SELECT state FROM idempotency WHERE ck = $1")
                    .bind(&key)
                    .fetch_optional(&mut other)
                    .await
                    .expect("read row");
                assert_eq!(stored.as_deref(), Some("pending"), "the grant came with the claim's own row");
            },
        )
        .await;
    }
}
