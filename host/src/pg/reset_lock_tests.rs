//! The operator reset against every writer of the object, deployment and blob tables: its `TRUNCATE` takes
//! the tables in an order no writer contradicts, so the two never deadlock. Gated on
//! `RESTACT_DATABASE_URL`; each test resets the whole store, so each has a scratch database.

use super::test_support::{connect_with_env, raw_connect, reserve, scope, scratch_database, DropScratch};
use super::test_support::{MAX_EXTRA_LOCKERS, PATIENT_LIMITS, POOLS_WEIGHT};
use crate::store::{sha256_hex, DeploymentRecord};
use crate::tests::blob_gc_tests::sc;
use sqlx::Connection;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

fn url(what: &str) -> Option<String> {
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

/// A scratch database where a deadlock is reported after 20 ms, not the default second.
async fn scratch(base: &str, prefix: &str, drop_unit: super::test_support::Budget) -> (String, DropScratch) {
    let (url, guard) = scratch_database(base, prefix, drop_unit).await;
    let mut c = raw_connect(&url).await.expect("scratch connection");
    sqlx::query(
        "DO $$ BEGIN EXECUTE format('ALTER DATABASE %I SET deadlock_timeout = ''20ms''', current_database()); END $$",
    )
    .execute(&mut c)
    .await
    .expect("deadlock_timeout");
    c.close().await.expect("close");
    (url, guard)
}

fn deployment(route: &str, sha: &str) -> DeploymentRecord {
    serde_json::from_value(serde_json::json!({
        "route": route, "kind": "action", "sha256": sha, "fuel": 1,
        "memory_bytes": 2, "wall_clock_ms": 3, "owner": "anonymous",
    }))
    .expect("record")
}

/// One writer: its statements in the order the code runs them.
struct Writer {
    name: &'static str,
    steps: &'static [&'static str],
}

/// The table locks of each writer in `store.rs` and of the triggers of migration 0014. A trigger runs inside its
/// statement, so `LOCK TABLE` stands for the lock the statement holds when the trigger starts. `'seed'` is a
/// blob stored before each case.
const WRITERS: &[Writer] = &[
    Writer {
        name: "put_blob",
        steps: &[
            "INSERT INTO blob_refs (sha256, code) VALUES ('a', true)",
            "INSERT INTO blobs (sha256, bytes) VALUES ('a', 'x')",
        ],
    },
    Writer {
        name: "put_data_blob",
        steps: &[
            "INSERT INTO blob_refs (sha256) VALUES ('b')",
            "INSERT INTO blob_pins (sha256, scope, tree, pinned_at) VALUES ('b', 's', 't', 0)",
            "INSERT INTO blobs (sha256, bytes) VALUES ('b', 'x')",
        ],
    },
    Writer {
        name: "write_rows, a row that names a blob",
        steps: &[
            "SELECT 1 FROM object_attrs WHERE object_path = 'o/1' FOR UPDATE",
            "INSERT INTO object_counts (owner, n, bytes) VALUES ('alice', 1, 1)",
            "INSERT INTO blob_refs (sha256) VALUES ('seed') ON CONFLICT (sha256) DO UPDATE SET refs = blob_refs.refs",
            "INSERT INTO object_attrs (object_path, attrs) VALUES ('o/1', '{\"$blob\": \"seed\"}')",
        ],
    },
    Writer {
        name: "delete_attrs, its trigger",
        steps: &[
            "LOCK TABLE object_attrs, object_counts IN ROW EXCLUSIVE MODE",
            "DELETE FROM object_attrs WHERE object_path = 'seeded/row'",
        ],
    },
    Writer {
        name: "put_deployment, its trigger",
        steps: &[
            "LOCK TABLE deployments IN ROW EXCLUSIVE MODE",
            "INSERT INTO deployments (route, record) VALUES ('o:v', '{\"sha256\": \"seed\"}')",
        ],
    },
    Writer {
        name: "release_blob_pins and the pin prune",
        steps: &[
            "SELECT 1 FROM blob_refs WHERE sha256 = 'seed' FOR UPDATE",
            "DELETE FROM blob_pins WHERE sha256 = 'seed'",
            "DELETE FROM blobs WHERE sha256 = 'seed'",
        ],
    },
    Writer {
        name: "recount_owner_objects",
        steps: &["LOCK TABLE object_attrs IN ACCESS SHARE MODE", "LOCK TABLE object_counts IN EXCLUSIVE MODE"],
    },
    Writer {
        name: "recount_blob_refs",
        steps: &[
            "LOCK TABLE object_attrs IN SHARE ROW EXCLUSIVE MODE",
            "LOCK TABLE deployments IN SHARE ROW EXCLUSIVE MODE",
            "UPDATE blob_refs SET refs = 0 WHERE sha256 = 'none'",
        ],
    },
];

/// A reset that starts while a writer is between two of its statements waits for it, and both complete.
/// Kills: `blobs` before `blob_refs` in the `TRUNCATE`; the blob tables before `object_attrs` or
/// `deployments`; `deployments` before `object_attrs`; `object_counts` before `object_attrs`.
#[tokio::test(flavor = "multi_thread")]
async fn pg_reset_waits_for_a_writer_between_its_statements() {
    let Some(base) = url("pg_reset_waits_for_a_writer_between_its_statements") else { return };
    // The two connections of the scratch set-up, the writer, the probe, and the drop.
    let mut budget = reserve(POOLS_WEIGHT + 5);
    let drop_unit = budget.split(1);
    let _scope = scope(budget);
    let (url, _drop) = scratch(&base, "rstw", drop_unit).await;
    let pg = connect_with_env(&url, PATIENT_LIMITS).expect("connect scratch database");
    let mut writer = raw_connect(&url).await.expect("writer connection");
    let mut probe = raw_connect(&url).await.expect("probe connection");
    let mut failed = Vec::new();
    for w in WRITERS {
        for seed in [
            "INSERT INTO blob_refs (sha256) VALUES ('seed')",
            "INSERT INTO blobs (sha256, bytes) VALUES ('seed', 'x')",
            "INSERT INTO object_attrs (object_path, attrs) VALUES ('seeded/row', '{\"$blob\": \"seed\"}')",
        ] {
            sqlx::query(seed).execute(&mut probe).await.expect("seed");
        }
        let mut tx = writer.begin().await.expect("begin");
        sqlx::query(w.steps[0]).execute(&mut *tx).await.expect("first step");
        let store = pg.store.clone();
        let reset = tokio::task::spawn_blocking(move || store.wipe_all());
        let began = std::time::Instant::now();
        loop {
            let waiting: i64 = sqlx::query_scalar(
                "SELECT count(*) FROM pg_stat_activity WHERE datname = current_database() \
                 AND wait_event_type = 'Lock' AND query LIKE 'TRUNCATE%'",
            )
            .fetch_one(&mut probe)
            .await
            .expect("probe");
            if waiting == 1 {
                break;
            }
            assert!(!reset.is_finished(), "{}: the reset did not wait for the writer", w.name);
            assert!(began.elapsed() < Duration::from_secs(60), "{}: the reset never reached its TRUNCATE", w.name);
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        let mut wrote = Ok(());
        for step in &w.steps[1..] {
            wrote = sqlx::query(*step).execute(&mut *tx).await.map(|_| ()).map_err(|e| format!("{step}: {e}"));
            if wrote.is_err() {
                break;
            }
        }
        match wrote {
            Ok(()) => tx.commit().await.expect("commit"),
            Err(e) => {
                failed.push(format!("{}: the writer failed: {e}", w.name));
                tx.rollback().await.expect("rollback");
            }
        }
        if let Err(e) = reset.await.expect("reset task") {
            failed.push(format!("{}: the reset failed: {e}", w.name));
        }
        // A failed reset leaves its rows; the next case starts from an empty store.
        pg.store.wipe_all().expect("reset between cases");
    }
    assert!(failed.is_empty(), "a reset and a writer waited on each other:\n{}", failed.join("\n"));
}

/// The store's own delete statement, already prepared, and a reset at the same time both complete. Kills: `object_counts` as the statement's top-level table.
#[tokio::test(flavor = "multi_thread")]
async fn pg_reset_and_a_prepared_delete_both_complete() {
    let Some(base) = url("pg_reset_and_a_prepared_delete_both_complete") else { return };
    // The two connections of the scratch set-up, the holder, the deleter, the probe, and the drop.
    let mut budget = reserve(POOLS_WEIGHT + 6);
    let drop_unit = budget.split(1);
    let _scope = scope(budget);
    let (url, _drop) = scratch(&base, "rstd", drop_unit).await;
    let pg = connect_with_env(&url, PATIENT_LIMITS).expect("connect scratch database");
    let mut holder = raw_connect(&url).await.expect("holder connection");
    let mut deleter = raw_connect(&url).await.expect("deleter connection");
    let mut probe = raw_connect(&url).await.expect("probe connection");
    let sql = super::store::delete_attrs_sql("");
    // The first execution prepares the statement; the later ones reach the server's cached plan.
    for n in 0..8 {
        sqlx::query(sqlx::AssertSqlSafe(sql.clone()))
            .bind(format!("none/{n}"))
            .execute(&mut deleter)
            .await
            .expect("prepare");
    }
    let mut tx = holder.begin().await.expect("begin");
    sqlx::query("LOCK TABLE object_attrs IN ROW EXCLUSIVE MODE").execute(&mut *tx).await.expect("hold");
    let store = pg.store.clone();
    let reset = tokio::task::spawn_blocking(move || store.wipe_all());
    lock_waiter(&mut probe, "TRUNCATE%").await;
    let delete = tokio::spawn(async move {
        sqlx::query(sqlx::AssertSqlSafe(sql)).bind("o/1").execute(&mut deleter).await.map(|_| ())
    });
    lock_waiter(&mut probe, "WITH gone%").await;
    tx.commit().await.expect("release");
    let (reset, delete) = (reset.await.expect("reset task"), delete.await.expect("delete task"));
    assert!(reset.is_ok() && delete.is_ok(), "reset: {reset:?}, delete: {delete:?}");
}

/// Wait until one statement like `query` waits for a lock.
async fn lock_waiter(probe: &mut sqlx::PgConnection, query: &str) {
    let began = std::time::Instant::now();
    loop {
        let waiting: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM pg_stat_activity WHERE datname = current_database() \
             AND wait_event_type = 'Lock' AND query LIKE $1",
        )
        .bind(query)
        .fetch_one(&mut *probe)
        .await
        .expect("probe");
        if waiting == 1 {
            return;
        }
        assert!(began.elapsed() < Duration::from_secs(60), "no statement like {query} waits for a lock");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

/// Resets racing the store's own writes, not a copy of their statements: every reset completes and no write
/// reports a deadlock. A row whose blob a reset took away is refused, which is right, so only a deadlock counts.
#[tokio::test(flavor = "multi_thread")]
async fn pg_reset_races_blob_and_object_writes_without_deadlock() {
    const ROUNDS: usize = 30;
    let Some(base) = url("pg_reset_races_blob_and_object_writes_without_deadlock") else { return };
    let mut budget = reserve(POOLS_WEIGHT + MAX_EXTRA_LOCKERS);
    let drop_unit = budget.split(1);
    let _scope = scope(budget);
    let (url, _drop) = scratch(&base, "rstr", drop_unit).await;
    let pg = connect_with_env(&url, PATIENT_LIMITS).expect("connect scratch database");
    let stop = Arc::new(AtomicBool::new(false));
    // One counter for each operation, in the order of `results` below.
    let wrote: Arc<[AtomicUsize; 6]> = Arc::default();
    let writers: Vec<_> = (0..4)
        .map(|t| {
            let (s, stop, wrote) = (pg.store.clone(), stop.clone(), wrote.clone());
            std::thread::spawn(move || {
                let mut deadlocks = Vec::new();
                let (tag, path, route) = (format!("rst{t}"), format!("rst/{t}"), format!("rst/{t}:v"));
                for n in 0usize.. {
                    if stop.load(Ordering::SeqCst) {
                        break;
                    }
                    let b = sc::blob(&tag, &n.to_string());
                    let code = format!("code {t} {n}").into_bytes();
                    let sha = sha256_hex(&code);
                    let results = [
                        ("put_data_blob", Some(s.put_data_blob(&b.sha, &b.bytes, &sc::pin(&tag, "t")))),
                        ("put_attrs", Some(s.put_attrs(&path, &sc::owned_row(&b, "alice")))),
                        ("put_blob", Some(s.put_blob(&sha, &code))),
                        ("put_deployment", Some(s.put_deployment(&deployment(&route, &sha)))),
                        ("release_blob_pins", Some(s.release_blob_pins(&sc::scope(&tag), None).map(|_| ()))),
                        ("delete_attrs", (n % 3 == 0).then(|| s.delete_attrs(&path))),
                    ];
                    for (i, (what, r)) in results.into_iter().enumerate() {
                        let Some(r) = r else { continue };
                        match r {
                            Ok(()) => _ = wrote[i].fetch_add(1, Ordering::SeqCst),
                            Err(e) if e.to_string().contains("deadlock") => deadlocks.push(format!("{what}: {e}")),
                            Err(_) => {}
                        }
                    }
                }
                deadlocks
            })
        })
        .collect();
    let store = pg.store.clone();
    let mut failed: Vec<String> = tokio::task::spawn_blocking(move || {
        (0..ROUNDS)
            .filter_map(|r| {
                std::thread::sleep(Duration::from_millis(20));
                store.wipe_all().err().map(|e| format!("reset {r}: {e}"))
            })
            .collect()
    })
    .await
    .expect("resets");
    stop.store(true, Ordering::SeqCst);
    for w in writers {
        failed.extend(w.join().expect("writer"));
    }
    assert!(failed.is_empty(), "a reset and a write waited on each other:\n{}", failed.join("\n"));
    assert!(wrote.iter().all(|n| n.load(Ordering::SeqCst) > 0), "control: every operation ran: {wrote:?}");
}
