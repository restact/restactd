//! `PgSharedState` + `PgQuotaStore`: the `SharedState` and `QuotaStore` traits over
//! PostgreSQL (ADR-0050) — cross-node idempotency single-flight, async operations,
//! and cumulative quota.
//!
//! The `SharedState` trait is infallible by design (it mirrors the in-memory
//! contract, which cannot fail). The PostgreSQL impl can hit a DB error; it degrades
//! gracefully — logged, then a SAFE default chosen per seam by its risk:
//! `idem_claim` fails **closed** (`InProgress` → the HTTP layer 409s and the client
//! retries; review SEC-H3 — a refusal beats letting a transient blip during a
//! double-submit run BOTH side-effecting actions), `op_create` fails closed
//! (`Saturated`), and reads (`op_get`/`op_list`) return empty. Quota
//! ([`PgQuotaStore`]) fails **open** — the cumulative circuit breaker opens on a DB
//! blip rather than blocking everyone (a soft cap, not a hard gate).

use std::io;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use crate::invoke::random_op_suffix;
use crate::quota::QuotaStore;
use crate::shared_state::{IdemOutcome, OpCreate, OperationView, SharedState, MAX_OPERATIONS};
use crate::store::sha256_hex;

use super::{to_io, PgBackend};

/// An `operations` row as selected for the observable view (done, result, error).
type OpRow = (bool, Option<Vec<u8>>, Option<serde_json::Value>);
/// The same, prefixed with the id (the listing query).
type OpListRow = (String, bool, Option<Vec<u8>>, Option<serde_json::Value>);

pub struct PgSharedState {
    backend: Arc<PgBackend>,
    /// Node-local monotonic prefix for operation ids; the random suffix makes the id
    /// globally unique across nodes even though the counter resets per process.
    op_counter: AtomicU64,
}

impl PgSharedState {
    pub(crate) fn new(backend: Arc<PgBackend>) -> Self {
        Self { backend, op_counter: AtomicU64::new(0) }
    }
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
    fn idem_claim(&self, ck: &str) -> IdemOutcome {
        let pool = self.backend.pool();
        let ck_s = ck_key(ck);
        let owner = ck_owner(ck).to_string();
        let now = crate::store::now_unix() as i64;
        let outcome: io::Result<IdemOutcome> = self.backend.block(async move {
            // ONE round-trip claim-or-read (review 4A-M4): the CTE atomically
            // INSERTs … ON CONFLICT DO NOTHING; the outer SELECT reports whether we won
            // (`inserted`) and the row's current state either way, so a conflict (the
            // contended double-submit path) costs one statement, not two.
            let row: Option<(bool, String, Option<Vec<u8>>)> = sqlx::query_as(
                "WITH ins AS ( \
                     INSERT INTO idempotency (ck, state, owner, created_at) \
                     VALUES ($1, 'pending', $2, $3) ON CONFLICT (ck) DO NOTHING RETURNING 1 \
                 ) \
                 SELECT EXISTS (SELECT 1 FROM ins) AS inserted, i.state, i.result \
                 FROM idempotency i WHERE i.ck = $1",
            )
            .bind(&ck_s)
            .bind(&owner)
            .bind(now)
            .fetch_optional(&pool)
            .await
            .map_err(to_io)?;
            Ok(match row {
                Some((true, _, _)) => IdemOutcome::Claimed,
                Some((false, state, result)) if state == "done" => {
                    IdemOutcome::Replay(result.unwrap_or_default())
                }
                Some((false, _, _)) => IdemOutcome::InProgress,
                // The row vanished (a racing release in the same instant) — fresh claim.
                None => IdemOutcome::Claimed,
            })
        });
        outcome.unwrap_or_else(|e| {
            // Fail CLOSED (review SEC-H3): a DB error must NOT silently grant the claim —
            // on a transient blip during a double-submit that would let BOTH side-effecting
            // actions run. Return InProgress → the HTTP layer 409s and the client retries,
            // matching the fail-closed posture `claim_subscription_fire` takes for the same
            // duplicate-side-effect risk (a refusal beats a double-execute).
            tracing::error!(
                target: crate::telemetry::facade::TARGET_STORE_PG,
                "{} claim_failed fail_closed=true err={e}",
                crate::telemetry::facade::LOG_PG_IDEMPOTENCY
            );
            IdemOutcome::InProgress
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

    fn op_create(&self, owner: &str) -> OpCreate {
        let id = format!("op-{}-{}", self.op_counter.fetch_add(1, Ordering::Relaxed), random_op_suffix());
        let pool = self.backend.pool();
        let owner_s = owner.to_string();
        let id_s = id.clone();
        let now = crate::store::now_unix() as i64;
        let r: io::Result<bool> = self.backend.block(async move {
            // Bound the in-flight set PER TENANT, atomically (review SEC-H4/P-H3): the
            // count + insert are ONE statement (no TOCTOU overshoot), and the count is
            // scoped to `owner` so one tenant flooding async ops cannot deny them to
            // every OTHER tenant cluster-wide (the `operations_inflight` partial index
            // keeps the per-owner count cheap). The table is otherwise pruned by a
            // background job (ADR-0050). `rows_affected() == 0` → at the cap → Saturated.
            let inserted = sqlx::query(
                "INSERT INTO operations (id, owner, created_at) \
                 SELECT $1, $2, $3 \
                 WHERE (SELECT count(*) FROM operations WHERE owner = $2 AND NOT done) < $4",
            )
            .bind(&id_s)
            .bind(&owner_s)
            .bind(now)
            .bind(MAX_OPERATIONS as i64)
            .execute(&pool)
            .await
            .map_err(to_io)?
            .rows_affected();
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
            let row: Option<OpRow> = sqlx::query_as(
                "SELECT done, result, error FROM operations WHERE id = $1 AND owner = $2",
            )
            .bind(&id_s)
            .bind(&owner_s)
            .fetch_optional(&pool)
            .await
            .map_err(to_io)?;
            Ok(row.map(|(done, result, error)| OperationView { done, result, error }))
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

    fn op_settle(&self, id: &str, outcome: Result<Vec<u8>, serde_json::Value>) {
        let pool = self.backend.pool();
        let id_s = id.to_string();
        let (result, error) = match outcome {
            Ok(bytes) => (Some(bytes), None),
            Err(problem) => (None, Some(problem)),
        };
        let r = self.backend.block(async move {
            // `AND NOT cancelled`: a cross-node cancel that arrived while the op ran
            // wins — the late result is discarded (matches the in-process contract).
            sqlx::query(
                "UPDATE operations SET done = true, result = $2, error = $3 \
                 WHERE id = $1 AND NOT cancelled",
            )
            .bind(&id_s)
            .bind(&result)
            .bind(&error)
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
                 RETURNING done, result, error",
            )
            .bind(&id_s)
            .bind(&owner_s)
            .bind(&err)
            .fetch_optional(&pool)
            .await
            .map_err(to_io)?;
            if let Some((done, result, error)) = updated {
                return Ok(Some(OperationView { done, result, error }));
            }
            // No row updated: either already done (return it as-is) or not owned/absent.
            let existing: Option<OpRow> = sqlx::query_as(
                "SELECT done, result, error FROM operations WHERE id = $1 AND owner = $2",
            )
            .bind(&id_s)
            .bind(&owner_s)
            .fetch_optional(&pool)
            .await
            .map_err(to_io)?;
            Ok(existing.map(|(done, result, error)| OperationView { done, result, error }))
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

    fn op_list(&self, owner: &str) -> Vec<(String, OperationView)> {
        let pool = self.backend.pool();
        let owner_s = owner.to_string();
        let r: io::Result<Vec<(String, OperationView)>> = self.backend.block(async move {
            // Oldest-first (insertion order ≈ created_at, id as the tiebreaker). Bounded
            // by MAX_OPERATIONS so a busy tenant's `GET /operations` stays in line with
            // the in-process ≤1024 — settled rows linger between prune ticks, so without
            // a LIMIT the list (and its scan + serialize cost) could grow far past it.
            let rows: Vec<OpListRow> =
                sqlx::query_as(
                    "SELECT id, done, result, error FROM operations \
                     WHERE owner = $1 ORDER BY created_at, id LIMIT $2",
                )
                .bind(&owner_s)
                .bind(MAX_OPERATIONS as i64)
                .fetch_all(&pool)
                .await
                .map_err(to_io)?;
            Ok(rows
                .into_iter()
                .map(|(id, done, result, error)| (id, OperationView { done, result, error }))
                .collect())
        });
        r.unwrap_or_else(|e| {
            tracing::warn!(
                target: crate::telemetry::facade::TARGET_STORE_PG,
                "warning: async-op list failed: {e}"
            );
            Vec::new()
        })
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
}

/// Cross-node cumulative quota over PostgreSQL (ADR-0050).
pub struct PgQuotaStore {
    backend: Arc<PgBackend>,
    /// Accounting window (`RESTACT_QUOTA_WINDOW_SECS`, ADR-0057; unset/`0` → lifetime).
    /// Expiry is judged by the DB clock (`now() - window_start`), not a node's, so
    /// every node agrees on the rollover. Parsed by the ONE shared reader in
    /// `quota.rs` (bounded ≤ 100 years, so the `as i64` cast can't wrap and the
    /// interval math can't overflow) so this backend and the in-process tally can
    /// never disagree on the window.
    window_secs: Option<i64>,
}

impl PgQuotaStore {
    pub(crate) fn new(backend: Arc<PgBackend>) -> Self {
        let window_secs =
            crate::quota::window_secs_from_env().ok().flatten().map(|s| s as i64);
        Self { backend, window_secs }
    }
}

impl QuotaStore for PgQuotaStore {
    fn usage(&self, tenant: &str) -> (u64, u64) {
        let pool = self.backend.pool();
        let tenant_s = tenant.to_string();
        let window = self.window_secs;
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

    fn usage_many(&self, tenants: &[String]) -> std::collections::HashMap<String, (u64, u64)> {
        let pool = self.backend.pool();
        let tenants_v = tenants.to_vec();
        let window = self.window_secs;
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

    fn debit(&self, tenant: &str, fuel: u64) {
        let pool = self.backend.pool();
        let tenant_s = tenant.to_string();
        let fuel_i = fuel as i64;
        let window = self.window_secs;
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

    fn window_remaining_secs(&self, tenant: &str) -> Option<u64> {
        // Advisory Retry-After for an already-refused caller (cold path, one
        // round-trip). Judged by the same DB clock as the rollover itself.
        let window = self.window_secs?;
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
        let pg = {
            let _g = crate::pg::tests::ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            std::env::set_var("RESTACT_PG_ALLOW_PLAINTEXT", "1");
            crate::pg::connect(&url).expect("connect postgres")
        };
        crate::shared_state::tests::assert_cancelled_error_shape(pg.shared.as_ref());
    }
}
