//! `PgStore`: the `Store` trait over PostgreSQL (ADR-0050).
//!
//! Every method bridges to the dedicated runtime via `PgBackend::block`. Records
//! are stored as `jsonb` of their existing serde forms, so a `DeploymentRecord` /
//! `RegistrationRecord` round-trips identically to the FsStore manifests (the
//! backward-compat the serde derives provide is preserved). Result ordering matches
//! the other stores (`ORDER BY` the key) so the rebuilt registry is deterministic.

use std::collections::BTreeMap;
use std::io;
use std::path::Path;
use std::sync::Arc;

use crate::store::{
    page_from_sorted, sha256_hex, Cursor, DeploymentRecord, Query, QueryRow, RegistrationRecord,
    Store,
};

use super::{to_io, PgBackend};

/// ADR-0100 ruling 9 (2026-09-24, m-1/review-B6-c7b.md): `deployments()`/
/// `deployment()` deserialize a stored `jsonb` row via `serde_json::from_value`.
/// A `Category::Data` error (`invalid type`/`invalid value`/`missing field`)
/// Displays the offending scalar VERBATIM -- reachable via row corruption or the
/// schema drift a rolling upgrade produces (a newer node widens a `String`
/// field, an older node reads the row) -- and the record's strings are all
/// DEPLOYER-chosen: `route`, `owner`, the policy subjects, `allowed_calls`,
/// `imports`. That error reaches `restact.wasm`, a HOST target the exporter
/// does not exclude (`facade.rs`'s `TARGET_WASM` doc). `from_value` has no
/// line/column (it parses an already-decoded `Value`, not raw bytes), so the
/// substitute names no position, only the shape -- mirroring `secrets.rs`'s
/// `FileSecretsBackend::read_map` S-1 pattern. Every OTHER category (there are
/// none reachable from `from_value` today, but this stays defensive) keeps
/// `to_io`'s ordinary `Display` -- this substitution is for `Category::Data`
/// only, and never touches an actual `sqlx` query-execution error (the
/// `.map_err(to_io)` calls around the `SELECT`s above are untouched).
fn map_deployment_row_err(e: serde_json::Error) -> io::Error {
    if e.classify() == serde_json::error::Category::Data {
        io::Error::other("invalid deployments record (schema mismatch)")
    } else {
        to_io(e)
    }
}

/// Escape LIKE metacharacters (`\`, `%`, `_`) in a path prefix and append `%`, so a
/// `Query.prefix` is matched as a literal prefix (Postgres' default `\` escape).
fn like_prefix(prefix: &str) -> String {
    let mut s = String::with_capacity(prefix.len() + 2);
    for c in prefix.chars() {
        if c == '\\' || c == '%' || c == '_' {
            s.push('\\');
        }
        s.push(c);
    }
    s.push('%');
    s
}

/// Durable, shareable storage backed by PostgreSQL. Implements the same `Store`
/// trait as `FsStore`/`MemStore`, so every existing call site works unchanged; a
/// multi-node deployment points all nodes at one database.
pub struct PgStore {
    backend: Arc<PgBackend>,
}

impl PgStore {
    /// Build over an already-connected backend, so the store + coordinator share one
    /// runtime + pool (the `pg::connect` path).
    pub(crate) fn from_backend(backend: Arc<PgBackend>) -> Self {
        Self { backend }
    }
}

impl Store for PgStore {
    fn put_blob(&self, sha256: &str, bytes: &[u8]) -> io::Result<()> {
        let pool = self.backend.pool();
        let sha = sha256.to_string();
        let bytes = bytes.to_vec();
        self.backend.block(async move {
            // Content-addressed: write-once. Identical bytes already present → no-op.
            sqlx::query(
                "INSERT INTO blobs (sha256, bytes) VALUES ($1, $2) ON CONFLICT (sha256) DO NOTHING",
            )
            .bind(&sha)
            .bind(&bytes)
            .execute(&pool)
            .await
            .map_err(to_io)?;
            Ok(())
        })
    }

    fn get_blob(&self, sha256: &str) -> io::Result<Option<Vec<u8>>> {
        let pool = self.backend.pool();
        let key = sha256.to_string();
        self.backend.block(async move {
            let row: Option<Vec<u8>> =
                sqlx::query_scalar("SELECT bytes FROM blobs WHERE sha256 = $1")
                    .bind(&key)
                    .fetch_optional(&pool)
                    .await
                    .map_err(to_io)?;
            // MIN-1: re-verify the content address on read — the blob is the
            // untrusted-code TCB; a mismatch is corruption/tampering. Identical to
            // FsStore's check.
            if let Some(ref b) = row {
                let actual = sha256_hex(b);
                if actual != key {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!(
                            "blob {key} failed content-address verification (db hash {actual})"
                        ),
                    ));
                }
            }
            Ok(row)
        })
    }

    fn put_deployment(&self, rec: &DeploymentRecord) -> io::Result<()> {
        let pool = self.backend.pool();
        let route = rec.route.clone();
        let record = serde_json::to_value(rec).map_err(to_io)?;
        self.backend.block(async move {
            sqlx::query(
                "INSERT INTO deployments (route, record) VALUES ($1, $2) \
                 ON CONFLICT (route) DO UPDATE SET record = EXCLUDED.record",
            )
            .bind(&route)
            .bind(&record)
            .execute(&pool)
            .await
            .map_err(to_io)?;
            Ok(())
        })
    }

    fn deployments(&self) -> io::Result<Vec<DeploymentRecord>> {
        let pool = self.backend.pool();
        self.backend.block(async move {
            // Sorted by route: a deterministic rebuild order (matches FsStore/MemStore).
            let rows: Vec<serde_json::Value> =
                sqlx::query_scalar("SELECT record FROM deployments ORDER BY route")
                    .fetch_all(&pool)
                    .await
                    .map_err(to_io)?;
            let mut out = Vec::with_capacity(rows.len());
            for v in rows {
                out.push(serde_json::from_value(v).map_err(map_deployment_row_err)?);
            }
            Ok(out)
        })
    }

    fn deployment(&self, route: &str) -> io::Result<Option<DeploymentRecord>> {
        // Indexed point lookup on the PK (review P-H1): the per-route cross-node reload
        // fetches one row instead of scanning + deserializing the whole table per node.
        let pool = self.backend.pool();
        let route = route.to_string();
        self.backend.block(async move {
            let row: Option<serde_json::Value> =
                sqlx::query_scalar("SELECT record FROM deployments WHERE route = $1")
                    .bind(&route)
                    .fetch_optional(&pool)
                    .await
                    .map_err(to_io)?;
            match row {
                Some(v) => Ok(Some(serde_json::from_value(v).map_err(map_deployment_row_err)?)),
                None => Ok(None),
            }
        })
    }

    fn delete_deployment(&self, route: &str) -> io::Result<()> {
        let pool = self.backend.pool();
        let route = route.to_string();
        self.backend.block(async move {
            sqlx::query("DELETE FROM deployments WHERE route = $1")
                .bind(&route)
                .execute(&pool)
                .await
                .map_err(to_io)?;
            Ok(())
        })
    }

    fn label(&self) -> &'static str {
        "postgresql (durable, shared)"
    }

    fn backend_tag(&self) -> &'static str {
        "pg"
    }

    fn ping(&self) -> io::Result<()> {
        let pool = self.backend.pool();
        self.backend.block(async move {
            sqlx::query("SELECT 1").execute(&pool).await.map_err(to_io)?;
            Ok(())
        })
    }

    fn get_attrs(&self, object_path: &str) -> io::Result<BTreeMap<String, String>> {
        let pool = self.backend.pool();
        let key = object_path.to_string();
        self.backend.block(async move {
            let row: Option<serde_json::Value> =
                sqlx::query_scalar("SELECT attrs FROM object_attrs WHERE object_path = $1")
                    .bind(&key)
                    .fetch_optional(&pool)
                    .await
                    .map_err(to_io)?;
            match row {
                // B-3 (review-B6-c7b-sec.md, orchestrator ruling 9,
                // 2026-09-24): a stored object's attrs are CALLER-chosen
                // content; a `Category::Data` shape mismatch must not echo
                // it. Routed through the same fixed, position-free mapper
                // `deployments()`/`deployment()` already use (n-4: it names
                // no line/column, unlike the JWKS/OpenBao position-only
                // siblings).
                Some(v) => serde_json::from_value(v).map_err(map_deployment_row_err),
                None => Ok(BTreeMap::new()),
            }
        })
    }

    fn put_attrs(&self, object_path: &str, attrs: &BTreeMap<String, String>) -> io::Result<()> {
        let pool = self.backend.pool();
        let key = object_path.to_string();
        let value = serde_json::to_value(attrs).map_err(to_io)?;
        self.backend.block(async move {
            sqlx::query(
                "INSERT INTO object_attrs (object_path, attrs) VALUES ($1, $2) \
                 ON CONFLICT (object_path) DO UPDATE SET attrs = EXCLUDED.attrs",
            )
            .bind(&key)
            .bind(&value)
            .execute(&pool)
            .await
            .map_err(to_io)?;
            Ok(())
        })
    }

    /// The whole write set commits in ONE transaction (review C1): all-or-nothing on a
    /// crash, and a reader on another node sees either the pre- or post-commit state of
    /// the entire set, never a torn subset. The caller (`persist_atomic`) holds every
    /// key's cross-node advisory lock across this call, so two writers of the same set
    /// still can't interleave — this adds the atomicity/isolation the per-key autocommit
    /// path lacked.
    fn put_attrs_batch(&self, writes: &[(String, BTreeMap<String, String>)]) -> io::Result<()> {
        if writes.is_empty() {
            return Ok(());
        }
        // Pre-serialize: the spawned future must be `'static` (the cross-runtime bridge).
        let rows: Vec<(String, serde_json::Value)> = writes
            .iter()
            .map(|(k, a)| serde_json::to_value(a).map(|v| (k.clone(), v)).map_err(to_io))
            .collect::<io::Result<_>>()?;
        let pool = self.backend.pool();
        self.backend.block(async move {
            let mut tx = pool.begin().await.map_err(to_io)?;
            for (key, value) in &rows {
                sqlx::query(
                    "INSERT INTO object_attrs (object_path, attrs) VALUES ($1, $2) \
                     ON CONFLICT (object_path) DO UPDATE SET attrs = EXCLUDED.attrs",
                )
                .bind(key)
                .bind(value)
                .execute(&mut *tx)
                .await
                .map_err(to_io)?;
            }
            tx.commit().await.map_err(to_io)?;
            Ok(())
        })
    }

    fn delete_attrs(&self, object_path: &str) -> io::Result<()> {
        let pool = self.backend.pool();
        let key = object_path.to_string();
        self.backend.block(async move {
            sqlx::query("DELETE FROM object_attrs WHERE object_path = $1")
                .bind(&key)
                .execute(&pool)
                .await
                .map_err(to_io)?;
            Ok(())
        })
    }

    fn list_objects(&self) -> io::Result<Vec<String>> {
        let pool = self.backend.pool();
        self.backend.block(async move {
            // The path IS the key, so no separate index table is needed; sorted.
            let rows: Vec<String> =
                sqlx::query_scalar("SELECT object_path FROM object_attrs ORDER BY object_path")
                    .fetch_all(&pool)
                    .await
                    .map_err(to_io)?;
            Ok(rows)
        })
    }

    /// Indexed SQL query (the Collections query primitive): the prefix scope, equality
    /// predicate, ordering, and keyset cursor all push down to Postgres; we fetch one
    /// row beyond `limit` to detect a further page, then `page_from_sorted` trims +
    /// emits the cursor — identical semantics to the in-memory `finish_query`. (For an
    /// empty `order_by` the order value IS the path, so the keyset reduces to
    /// `object_path </> $cursor`.)
    fn query(&self, q: &Query) -> io::Result<(Vec<QueryRow>, Option<Cursor>)> {
        let pool = self.backend.pool();
        let q = q.clone();
        self.backend.block(async move {
            // Build the SQL with positional binds (string binds first, the i64 LIMIT
            // last). `idx` tracks the next placeholder number, kept in lock-step with
            // the `binds` push order.
            let mut binds: Vec<String> = vec![like_prefix(&q.prefix)]; // $1
            let mut idx = 1usize;
            let order_expr = match &q.order_by {
                Some(col) => {
                    idx += 1;
                    binds.push(col.clone());
                    format!("coalesce(attrs->>${idx}, '')")
                }
                None => "object_path".to_string(),
            };
            let mut sql =
                String::from("SELECT object_path, attrs FROM object_attrs WHERE object_path LIKE $1");
            if let Some((k, v)) = &q.predicate {
                idx += 1;
                binds.push(k.clone());
                let kp = format!("${idx}");
                idx += 1;
                binds.push(v.clone());
                let vp = format!("${idx}");
                sql.push_str(&format!(" AND attrs->>{kp} = {vp}"));
            }
            let cmp = if q.descending { "<" } else { ">" };
            if let Some(cur) = &q.cursor {
                if q.order_by.is_some() {
                    idx += 1;
                    binds.push(cur.order_value.clone());
                    let cv = format!("${idx}");
                    idx += 1;
                    binds.push(cur.path.clone());
                    let cp = format!("${idx}");
                    sql.push_str(&format!(" AND ({order_expr}, object_path) {cmp} ({cv}, {cp})"));
                } else {
                    idx += 1;
                    binds.push(cur.path.clone());
                    let cp = format!("${idx}");
                    sql.push_str(&format!(" AND object_path {cmp} {cp}"));
                }
            }
            let dir = if q.descending { "DESC" } else { "ASC" };
            sql.push_str(&format!(" ORDER BY {order_expr} {dir}, object_path {dir}"));
            if q.limit > 0 {
                idx += 1;
                sql.push_str(&format!(" LIMIT ${idx}"));
            }

            // sqlx 0.9 requires literal SQL unless the caller asserts it audited the
            // string (`SqlSafeStr`). Audit, for the whole builder above: the only
            // pieces ever concatenated into `sql` are (a) `$n` placeholder names
            // built from the `idx` COUNTER, never from input, (b) the constant
            // tokens `ASC`/`DESC` and `<`/`>` chosen by the boolean `q.descending`,
            // and (c) `order_expr`, which is either the literal `object_path` or
            // `coalesce(attrs->>$n, '')` — again a counter-built placeholder. EVERY
            // caller-supplied value (the path prefix, the predicate key AND value,
            // both cursor components, the limit) reaches Postgres through
            // `query.bind(..)`, never through the string. No caller-controlled byte
            // is interpolated, so there is nothing here to escape.
            let mut query =
                sqlx::query_as::<_, (String, serde_json::Value)>(sqlx::AssertSqlSafe(sql));
            for b in &binds {
                query = query.bind(b.clone());
            }
            if q.limit > 0 {
                // Fetch one beyond the page so a continuation cursor is emitted iff more remain.
                query = query.bind((q.limit as i64) + 1);
            }
            let raw: Vec<(String, serde_json::Value)> =
                query.fetch_all(&pool).await.map_err(to_io)?;
            let rows: Vec<QueryRow> = raw
                .into_iter()
                .map(|(path, v)| {
                    // B-3 (review-B6-c7b-sec.md, orchestrator ruling 9,
                    // 2026-09-24): an arbitrary object's attrs page --
                    // CALLER-chosen content, same mapper as `get_attrs`.
                    serde_json::from_value(v)
                        .map(|attrs| QueryRow { path, attrs })
                        .map_err(map_deployment_row_err)
                })
                .collect::<io::Result<_>>()?;
            Ok(page_from_sorted(rows, &q))
        })
    }

    fn put_registration(&self, rec: &RegistrationRecord) -> io::Result<()> {
        let pool = self.backend.pool();
        let id = rec.id.clone();
        let kind = rec.kind.clone();
        // Denormalized for the schedule single-fire claim; widened to i64 (unix
        // seconds / intervals are small positive values).
        let interval = rec.interval_seconds.map(|i| i as i64);
        let last_fired = rec.last_fired_unix as i64;
        let record = serde_json::to_value(rec).map_err(to_io)?;
        self.backend.block(async move {
            sqlx::query(
                "INSERT INTO registrations (id, record, kind, interval_seconds, last_fired_unix) \
                 VALUES ($1, $2, $3, $4, $5) \
                 ON CONFLICT (id) DO UPDATE SET \
                   record = EXCLUDED.record, kind = EXCLUDED.kind, \
                   interval_seconds = EXCLUDED.interval_seconds, \
                   last_fired_unix = EXCLUDED.last_fired_unix",
            )
            .bind(&id)
            .bind(&record)
            .bind(&kind)
            .bind(interval)
            .bind(last_fired)
            .execute(&pool)
            .await
            .map_err(to_io)?;
            Ok(())
        })
    }

    fn registrations(&self) -> io::Result<Vec<RegistrationRecord>> {
        let pool = self.backend.pool();
        self.backend.block(async move {
            // Read the denormalized `last_fired_unix` column alongside the jsonb and let
            // it OVERRIDE the value embedded in the record: `claim_schedule` advances only
            // the column (review P-M6), so the column is authoritative on reload.
            let rows: Vec<(serde_json::Value, i64)> =
                sqlx::query_as("SELECT record, last_fired_unix FROM registrations ORDER BY id")
                    .fetch_all(&pool)
                    .await
                    .map_err(to_io)?;
            let mut out = Vec::with_capacity(rows.len());
            for (v, last_fired) in rows {
                // B-3/m-5 (review-B6-c7b-sec.md, orchestrator ruling 9,
                // 2026-09-24): a registration record holds REGISTRANT-chosen
                // `target`/`owner`/input; same fixed, position-free mapper
                // as the deployments reader (n-4: names no line/column).
                let mut rec: RegistrationRecord =
                    serde_json::from_value(v).map_err(map_deployment_row_err)?;
                rec.last_fired_unix = last_fired as u64;
                out.push(rec);
            }
            Ok(out)
        })
    }

    fn delete_registration(&self, id: &str) -> io::Result<()> {
        let pool = self.backend.pool();
        let id = id.to_string();
        self.backend.block(async move {
            sqlx::query("DELETE FROM registrations WHERE id = $1")
                .bind(&id)
                .execute(&pool)
                .await
                .map_err(to_io)?;
            Ok(())
        })
    }

    fn wipe_all(&self) -> io::Result<()> {
        let pool = self.backend.pool();
        self.backend.block(async move {
            // TRUNCATE every table. NOT `RESTART IDENTITY`: the event_log bigserial
            // (the SSE cursor seq) must SURVIVE a reset (ADR-0047 "seq survives"), so
            // sequences keep advancing across a wipe.
            sqlx::query(
                "TRUNCATE blobs, deployments, object_attrs, registrations, \
                 idempotency, operations, quota_usage, event_log, subscription_fires",
            )
            .execute(&pool)
            .await
            .map_err(to_io)?;
            Ok(())
        })
    }

    fn checkpoint(&self, _dest: &Path) -> io::Result<()> {
        // Postgres has its own point-in-time backup story (pg_dump, WAL archiving,
        // managed snapshots) that is far better than copying state through the host.
        // The file-copy checkpoint (ADR-0048) is an FsStore affordance; refuse here
        // rather than silently producing an empty/partial snapshot.
        Err(io::Error::other(
            "checkpoint is not supported for the postgresql backend; use the database's own \
             snapshot/backup tooling (pg_dump, WAL archiving, or a managed snapshot)",
        ))
    }

    fn supports_checkpoint(&self) -> bool {
        // Postgres has its own backup tooling (see `checkpoint`); the file-copy
        // checkpoint does not apply, so discovery must NOT advertise `admin-checkpoint`
        // on this backend (else the endpoint would 500 on a token a client trusted).
        false
    }
}

#[cfg(test)]
mod tests {
    use super::map_deployment_row_err;

    /// ADR-0100 ruling 9 (2026-09-24, m-1/review-B6-c7b.md): a `Category::Data`
    /// error never echoes the offending scalar. Exercised directly against the
    /// mapping function -- `serde_json`'s error classification doesn't depend
    /// on a live PostgreSQL connection, so a PG-gated live pin would prove no
    /// more than this unit test does (the review's own offered alternative).
    #[test]
    fn map_deployment_row_err_never_echoes_a_category_data_scalar() {
        #[derive(Debug, serde::Deserialize)]
        struct Probe {
            #[allow(dead_code)]
            n: u64,
        }
        let v = serde_json::json!({"n": "SENTINEL-DEPLOY-ROUTE"});
        let e = serde_json::from_value::<Probe>(v).expect_err("wrong type must fail to parse");
        assert_eq!(e.classify(), serde_json::error::Category::Data);
        let io_err = map_deployment_row_err(e);
        let text = io_err.to_string();
        assert!(!text.contains("SENTINEL-DEPLOY-ROUTE"), "{text:?}");
        assert_eq!(text, "invalid deployments record (schema mismatch)");
    }

    /// A category this mapping does NOT special-case stays on `to_io`'s
    /// ordinary `Display` (defensive -- `from_value` never actually produces
    /// Syntax/Eof, since it parses an already-decoded `Value`, not raw bytes).
    #[test]
    fn map_deployment_row_err_keeps_non_data_categories_as_is() {
        let e = serde_json::from_str::<serde_json::Value>("").expect_err("empty input");
        assert_eq!(e.classify(), serde_json::error::Category::Eof);
        let io_err = map_deployment_row_err(e);
        assert!(io_err.to_string().contains("EOF"), "{io_err}");
    }

    /// B-3/m-5 (review-B6-c7b-sec.md, orchestrator ruling 9): the mapper is
    /// `Category::Data`-safe for EVERY JSON shape a stored row can go wrong
    /// in, not just a wrong-typed string -- a numeric, bool, null, array or
    /// nested-object value, and a missing field entirely, must all collapse
    /// to the same fixed, position-free message.
    #[test]
    fn map_deployment_row_err_never_echoes_any_category_data_json_value_type() {
        #[derive(Debug, serde::Deserialize)]
        struct Probe {
            #[allow(dead_code)]
            n: u64,
        }
        let cases: &[(&str, serde_json::Value)] = &[
            ("string", serde_json::json!({"n": "SENTINEL-STRING"})),
            ("float", serde_json::json!({"n": 3.25})),
            ("bool", serde_json::json!({"n": true})),
            ("null", serde_json::json!({"n": null})),
            ("array", serde_json::json!({"n": ["SENTINEL-ARRAY"]})),
            ("nested object", serde_json::json!({"n": {"k": "SENTINEL-OBJECT"}})),
            ("missing field", serde_json::json!({})),
        ];
        for (label, v) in cases {
            let e = serde_json::from_value::<Probe>(v.clone())
                .err()
                .unwrap_or_else(|| panic!("{label}: must fail to parse"));
            assert_eq!(
                e.classify(),
                serde_json::error::Category::Data,
                "{label}: wrong error category"
            );
            let io_err = map_deployment_row_err(e);
            assert_eq!(
                io_err.to_string(),
                "invalid deployments record (schema mismatch)",
                "{label}: must collapse to the fixed, position-free message"
            );
        }
    }

    /// B-3/m-5: `map_deployment_row_err` is proved safe for every JSON type
    /// above, but it is USED at only two of the five `serde_json::from_value`
    /// call sites in this file (`deployments()`/`deployment()`, `:150`/
    /// `:169`) -- `get_attrs` (`:215`, object attrs), the `query` row mapper
    /// (`:382`, arbitrary object attrs pages) and the registrations reader
    /// (`:432`, `RegistrationRecord`: registrant-chosen `target`/`owner`/
    /// input) still call the naked, echoing `.map_err(to_io)`. No PostgreSQL
    /// instance exists on this box to drive these live, so this raw-
    /// source-text structural scan is the bar B-3's fix must clear: every
    /// `serde_json::from_value` call in this file's PRODUCTION code (the
    /// `#[cfg(test)] mod tests` block below this line is excluded, since its
    /// own probe calls are test fixtures, not stored-row sites) must have
    /// `map_deployment_row_err` somewhere in its own statement -- proving
    /// each of the three open sites is routed through it (or an eventual
    /// shared/renamed form covering the same `Category::Data` cases proved
    /// above). A revert of ANY of the five sites to a naked `to_io` is
    /// caught the same way (m-5's own named residual: reverting `:150` or
    /// `:169` must go RED here too, not just leave `map_deployment_row_err`'s
    /// own direct-call unit tests passing).
    #[test]
    fn every_serde_json_from_value_call_site_in_this_file_routes_through_the_shared_mapper() {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/pg/store.rs");
        let full_src = std::fs::read_to_string(&path)
            .unwrap_or_else(|e| panic!("read {}: {e}", path.display()));
        // Strip the `#[cfg(test)] mod tests { ... }` block (this very
        // module) before scanning -- the P-1 undriven-source-scan / c1
        // `count_production_eprintln` precedent for "production code only".
        let mut production = String::with_capacity(full_src.len());
        let lines: Vec<&str> = full_src.lines().collect();
        let mut in_test_mod = false;
        for (i, line) in lines.iter().enumerate() {
            if in_test_mod {
                if line == &"}" {
                    in_test_mod = false;
                }
                continue;
            }
            let next_is_mod_tests =
                lines.get(i + 1).is_some_and(|n| n.trim_start() == "mod tests {");
            if line.trim() == "#[cfg(test)]" && next_is_mod_tests {
                in_test_mod = true;
                continue;
            }
            production.push_str(line);
            production.push('\n');
        }
        let mut unmapped = Vec::new();
        for (idx, _) in production.match_indices("serde_json::from_value(") {
            let window_end = (idx + 400).min(production.len());
            let window = &production[idx..window_end];
            // Cut at the statement-ending `;` so a LATER unrelated call
            // never contaminates this one's own chain (the query-rows
            // closure wraps the call in `.map(...)` before `.map_err(...)`,
            // so the window must be generous enough to reach past that).
            let stmt = window.split(';').next().unwrap_or(window);
            if !stmt.contains("map_deployment_row_err") {
                let line_no = production[..idx].matches('\n').count() + 1;
                unmapped.push(format!("line {line_no}: {stmt:?}"));
            }
        }
        assert!(
            unmapped.is_empty(),
            "B-3: every `serde_json::from_value` call in pg/store.rs must route its \
             `Category::Data` case through `map_deployment_row_err` (or its eventual \
             shared/renamed form) -- unmapped call site(s):\n{}",
            unmapped.join("\n")
        );
    }
}
