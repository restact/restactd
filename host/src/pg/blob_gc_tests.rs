//! #722 on PostgreSQL: the store cells shared with Mem and Fs, the trigger and migration cells, the
//! cross-node race and the deadlock cells. Gated on `RESTACT_DATABASE_URL` like the other PG cells. The CI
//! database is shared and the tests run in parallel, so every cell derives its bytes and paths from a
//! unique tag; the one cell that resets the store runs in a scratch database of its own.

use crate::store::{Attrs, Store};
use crate::tests::blob_gc_tests::sc;
use sqlx::{Executor, Row};
use std::sync::Arc;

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

fn tag(kind: &str) -> String {
    format!(
        "{kind}{}x{}",
        std::process::id(),
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0)
    )
}

/// One node: a store on its own pool over the database at `url`, drawing from the test's scope.
fn node(url: &str, cap: Option<u64>) -> Arc<dyn Store> {
    let backend = super::test_support::backend(url).expect("connect postgres");
    Arc::new(super::store::PgStore::from_backend_with_object_cap(backend, cap))
}

async fn raw(url: &str) -> sqlx::PgConnection {
    super::test_support::raw_connect(url).await.expect("connect")
}

/// Up front, for a test of `nodes` nodes plus its raw connections.
fn scope(nodes: u32) -> super::test_support::Scope {
    super::test_support::scope_for(nodes, super::test_support::MAX_EXTRA_LOCKERS)
}

/// Whether `sha` has a row in `blobs`.
async fn stored(conn: &mut sqlx::PgConnection, sha: &str) -> bool {
    sqlx::query_scalar::<_, i64>("SELECT count(*) FROM blobs WHERE sha256 = $1")
        .bind(sha)
        .fetch_one(conn)
        .await
        .unwrap()
        > 0
}

macro_rules! shared_cells {
    ($($name:ident => $scenario:ident($kind:literal)),* $(,)?) => {$(
        #[tokio::test(flavor = "multi_thread")]
        async fn $name() {
            let Some(url) = url(stringify!($name)) else { return };
            let _scope = scope(2);
            sc::$scenario(&|cap| node(&url, cap), &tag($kind));
        }
    )*};
}

shared_cells! {
    pg_u1_overwrite_reclaims_the_old_blob => u1_overwrite_reclaims("u1"),
    pg_u2_delete_reclaims_the_blob => u2_delete_reclaims("u2"),
    pg_u3_dedup_keeps_a_shared_blob_until_its_last_reference => u3_dedup("u3"),
    pg_u4_code_blobs_are_never_reclaimed => u4_code_is_never_reclaimed("u4"),
    pg_u5_a_pin_protects_an_unreferenced_blob_until_released => u5_a_pin_protects("u5"),
    pg_u6_a_row_naming_an_absent_blob_is_refused_and_counts_nothing => u6_rule_c_refuses_an_absent_blob("u6"),
    pg_u7_noop_diffs_move_no_reference_and_a_strip_reclaims => u7_noop_diffs_and_strip("u7"),
    pg_u8_batches_net_their_references_and_a_refused_batch_changes_none => u8_batch("u8"),
    pg_u9_release_is_idempotent_and_a_scope_release_clears_every_tree => u9_release_is_idempotent_and_scope_wide("u9"),
}

/// `url` with its database replaced by `db`.
fn url_with_db(url: &str, db: &str) -> String {
    let (head, query) = match url.split_once('?') {
        Some((h, q)) => (h, Some(q)),
        None => (url, None),
    };
    let base = head.rsplit_once('/').expect("a database url names a database").0;
    match query {
        Some(q) => format!("{base}/{db}?{q}"),
        None => format!("{base}/{db}"),
    }
}

/// U14: `wipe_all` clears the reference counts and the pins, and empties `blob_refs` and `blob_pins`.
/// A reset truncates every table, so this cell runs in a scratch database and cannot race the others.
#[tokio::test(flavor = "multi_thread")]
async fn pg_u14_wipe_all_clears_reference_counts_and_pins() {
    let Some(base) = url("pg_u14_wipe_all_clears_reference_counts_and_pins") else { return };
    let _scope = scope(3);
    let mut admin = raw(&base).await;
    let db =
        crate::pg::test_support::create_scratch_database(&mut admin, "u14_").await.expect("create scratch database");
    let scratch = url_with_db(&base, &db);
    let outcome = async {
        let t = tag("u14");
        sc::u14_wipe_clears_meta_and_pins(&|cap| node(&scratch, cap), &t);

        // The tables themselves are empty after a reset.
        let s = node(&scratch, None);
        let (h1, h2) = (sc::blob(&t, "x1"), sc::blob(&t, "x2"));
        sc::commit(&*s, &sc::p(&t, "w"), &h1, &sc::pin(&t, "t1"));
        s.put_data_blob(&h2.sha, &h2.bytes, &sc::pin(&t, "t2")).unwrap();
        s.wipe_all().unwrap();
        let mut conn = raw(&scratch).await;
        let refs: i64 = sqlx::query_scalar("SELECT count(*) FROM blob_refs")
            .fetch_one(&mut conn)
            .await
            .map_err(|e| format!("reading blob_refs: {e}"))?;
        let pins: i64 = sqlx::query_scalar("SELECT count(*) FROM blob_pins")
            .fetch_one(&mut conn)
            .await
            .map_err(|e| format!("reading blob_pins: {e}"))?;
        Ok::<_, String>((refs, pins))
    }
    .await;
    let _ = admin.execute(sqlx::raw_sql(sqlx::AssertSqlSafe(format!("DROP DATABASE {db} WITH (FORCE)")))).await;
    let (refs, pins) = outcome.expect("the scratch database run");
    assert_eq!((refs, pins), (0, 0), "wipe_all must empty blob_refs and blob_pins");
}

/// U15: the migration that creates `blob_refs` seeds it from the rows and the deployments already present.
/// It runs, in a scratch schema, over the schema every earlier migration builds: rows naming H1 twice, a
/// deployment naming H2 with a history entry H3, and an unnamed H4.
#[tokio::test(flavor = "multi_thread")]
async fn pg_u15_migration_backfills_refs_and_code_from_existing_rows() {
    let Some(url) = url("pg_u15_migration_backfills_refs_and_code_from_existing_rows") else { return };
    let _scope = scope(1);
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/pg/migrations");
    let mut files: Vec<(u32, std::path::PathBuf)> = std::fs::read_dir(&dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.extension().is_some_and(|x| x == "sql"))
        .map(|p| {
            let n = p.file_name().unwrap().to_str().unwrap().split('_').next().unwrap().parse::<u32>().unwrap();
            (n, p)
        })
        .collect();
    files.sort();
    let target = files
        .iter()
        .find(|(n, _)| *n == 14)
        .map(|(_, p)| std::fs::read_to_string(p).unwrap())
        .expect("migration 0014_blob_refs.sql exists");
    let earlier: Vec<String> =
        files.iter().filter(|(n, _)| *n < 14).map(|(_, p)| std::fs::read_to_string(p).unwrap()).collect();

    let t = tag("u15");
    let (h1, h2, h3, h4) = (sc::blob(&t, "h1"), sc::blob(&t, "h2"), sc::blob(&t, "h3"), sc::blob(&t, "h4"));
    let schema = format!("u15_{}", t.to_lowercase());
    let mut conn = raw(&url).await;
    conn.execute(sqlx::raw_sql(sqlx::AssertSqlSafe(format!("CREATE SCHEMA {schema}; SET search_path TO {schema};"))))
        .await
        .unwrap();
    let outcome = async {
        for (i, sql) in earlier.iter().enumerate() {
            conn.execute(sqlx::raw_sql(sqlx::AssertSqlSafe(sql.clone())))
                .await
                .map_err(|e| format!("earlier migration #{i}: {e}"))?;
        }
        let seed = format!(
            "INSERT INTO blobs (sha256, bytes) VALUES
               ('{h1}', 'a'), ('{h2}', 'b'), ('{h3}', 'c'), ('{h4}', 'd');
             INSERT INTO object_attrs (object_path, attrs) VALUES
               ('{t}/a', '{{\"$blob\":\"{h1}\",\"$blob-size\":1}}'),
               ('{t}/b', '{{\"$blob\":\"{h1}\",\"$blob-size\":1}}'),
               ('{t}/c', '{{\"k\":\"v\"}}');
             INSERT INTO deployments (route, record) VALUES
               ('{t}:verb', '{{\"route\":\"{t}:verb\",\"kind\":\"action\",\"sha256\":\"{h2}\",\"fuel\":1,
                 \"memory_bytes\":1,\"wall_clock_ms\":1,
                 \"history\":[{{\"sha256\":\"{h3}\",\"kind\":\"action\",\"superseded_at_unix\":1}}]}}');",
            h1 = h1.sha,
            h2 = h2.sha,
            h3 = h3.sha,
            h4 = h4.sha,
        );
        conn.execute(sqlx::raw_sql(sqlx::AssertSqlSafe(seed))).await.map_err(|e| format!("seeding: {e}"))?;
        conn.execute(sqlx::raw_sql(sqlx::AssertSqlSafe(target.clone())))
            .await
            .map_err(|e| format!("the 0014 migration: {e}"))?;
        let rows = sqlx::query("SELECT sha256, refs, code FROM blob_refs ORDER BY sha256")
            .fetch_all(&mut conn)
            .await
            .map_err(|e| format!("reading blob_refs: {e}"))?;
        let got: Vec<(String, i64, bool)> = rows.iter().map(|r| (r.get(0), r.get(1), r.get(2))).collect();
        Ok::<_, String>(got)
    }
    .await;
    let _ = conn.execute(sqlx::raw_sql(sqlx::AssertSqlSafe(format!("DROP SCHEMA {schema} CASCADE")))).await;
    let got = outcome.expect("migration run");
    let find = |b: &sc::Blob| got.iter().find(|(s, _, _)| *s == b.sha).cloned();
    assert_eq!(find(&h1).map(|(_, n, _)| n), Some(2), "H1 is named by two rows: {got:?}");
    assert_eq!(find(&h2).map(|(_, _, c)| c), Some(true), "H2 is a deployment's blob: code: {got:?}");
    assert_eq!(find(&h3).map(|(_, _, c)| c), Some(true), "H3 is a history entry's blob: code: {got:?}");
    assert_eq!(find(&h4), None, "H4 is named by nothing and gets no row: {got:?}");
}

/// U16: the reference diff runs in the database, for a writer that never touches Rust. A raw `UPDATE`
/// (an old node) moves the reference and reclaims the old blob; a row naming an absent blob raises `RB722`.
#[tokio::test(flavor = "multi_thread")]
async fn pg_u16_trigger_moves_references_for_raw_sql_writers() {
    let Some(url) = url("pg_u16_trigger_moves_references_for_raw_sql_writers") else { return };
    let _scope = scope(1);
    let t = tag("u16");
    let s = node(&url, None);
    let (h1, h2, absent) = (sc::blob(&t, "h1"), sc::blob(&t, "h2"), sc::blob(&t, "absent"));
    let (p, q, r) = (sc::p(&t, "p"), sc::p(&t, "q"), sc::p(&t, "r"));
    sc::commit(&*s, &p, &h1, &sc::pin(&t, "t1"));
    sc::commit(&*s, &q, &h2, &sc::pin(&t, "t1"));
    sc::release(&*s, &t, Some("t1"));
    let mut conn = raw(&url).await;
    assert!(stored(&mut conn, &h1.sha).await, "setup: H1 is stored");

    // An old node moves p from H1 to H2 with plain SQL.
    sqlx::query(
        "UPDATE object_attrs SET attrs = jsonb_set(attrs, '{$blob}', to_jsonb($2::text)) WHERE object_path = $1",
    )
    .bind(&p)
    .bind(&h2.sha)
    .execute(&mut conn)
    .await
    .unwrap();
    assert!(!stored(&mut conn, &h1.sha).await, "the trigger reclaimed H1 when its last reference moved");
    let refs: i64 = sqlx::query_scalar("SELECT refs FROM blob_refs WHERE sha256 = $1")
        .bind(&h2.sha)
        .fetch_one(&mut conn)
        .await
        .expect("blob_refs has a row for H2");
    assert_eq!(refs, 2, "p and q now name H2");

    // A row naming bytes that are not stored is refused by the database.
    let e =
        sqlx::query("INSERT INTO object_attrs (object_path, attrs) VALUES ($1, jsonb_build_object('$blob', $2::text))")
            .bind(&r)
            .bind(&absent.sha)
            .execute(&mut conn)
            .await
            .expect_err("a raw insert naming an absent blob must raise");
    let code = e.as_database_error().and_then(|d| d.code().map(|c| c.to_string()));
    assert_eq!(code.as_deref(), Some("RB722"), "the trigger's error code: {e}");

    // Deleting both rows with plain SQL reclaims H2.
    sqlx::query("DELETE FROM object_attrs WHERE object_path = ANY($1)")
        .bind(vec![p.clone(), q.clone()])
        .execute(&mut conn)
        .await
        .unwrap();
    assert!(!stored(&mut conn, &h2.sha).await, "a raw DELETE of the last reference reclaims the blob");
}

/// R4: two nodes on separate pools, in concurrent loops. Afterwards no row names an absent blob and each
/// blob's `refs` equals a recount of the rows.
#[tokio::test(flavor = "multi_thread")]
async fn pg_r4_two_nodes_never_dangle_a_reference_and_keep_exact_counts() {
    let Some(url) = url("pg_r4_two_nodes_never_dangle_a_reference_and_keep_exact_counts") else { return };
    let _scope = scope(2);
    let t = tag("r4");
    let (a, b) = (node(&url, None), node(&url, None));
    let end = sc::r2_stress(vec![a.clone(), b], 4, 200, &t, None);

    let mut conn = raw(&url).await;
    let dangling: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM object_attrs a WHERE a.object_path LIKE $1
           AND jsonb_typeof(a.attrs->'$blob') = 'string'
           AND NOT EXISTS (SELECT 1 FROM blobs b WHERE b.sha256 = a.attrs->>'$blob')",
    )
    .bind(format!("{t}/%"))
    .fetch_one(&mut conn)
    .await
    .unwrap();
    assert_eq!(dangling, 0, "a row names a blob that is not stored");
    for blob in &end.blobs {
        let rows: i64 = sqlx::query_scalar("SELECT count(*) FROM object_attrs WHERE attrs->>'$blob' = $1")
            .bind(&blob.sha)
            .fetch_one(&mut conn)
            .await
            .unwrap();
        let refs: Option<i64> = sqlx::query_scalar("SELECT refs FROM blob_refs WHERE sha256 = $1")
            .bind(&blob.sha)
            .fetch_optional(&mut conn)
            .await
            .expect("blob_refs exists");
        assert_eq!(refs.unwrap_or(0), rows, "blob_refs.refs for {} must equal a recount of the rows", blob.sha);
    }
    sc::stress_cleanup(&*a, &end);
}

type Batch = Vec<(String, Attrs)>;

fn is_deadlock(e: &std::io::Error) -> bool {
    let m = e.to_string().to_lowercase();
    m.contains("40p01") || m.contains("deadlock")
}

/// R5: two batches that swap two blobs across the same two paths in opposite object order, 500 rounds. The
/// pre-lock in sha order means neither is ever chosen as a deadlock victim.
#[tokio::test(flavor = "multi_thread")]
async fn pg_r5_batches_swapping_two_blobs_in_opposite_order_never_deadlock() {
    let Some(url) = url("pg_r5_batches_swapping_two_blobs_in_opposite_order_never_deadlock") else { return };
    let _scope = scope(2);
    let t = tag("r5");
    let (a, b) = (node(&url, None), node(&url, None));
    let (h1, h2) = (sc::blob(&t, "h1"), sc::blob(&t, "h2"));
    let (p, q) = (sc::p(&t, "p"), sc::p(&t, "q"));
    for h in [&h1, &h2] {
        a.put_data_blob(&h.sha, &h.bytes, &sc::pin(&t, "hold")).unwrap();
    }
    a.put_attrs_batch(&[(p.clone(), sc::row(&h1)), (q.clone(), sc::row(&h2))]).unwrap();
    for round in 0..500 {
        let (b1, b2): (Batch, Batch) = if round % 2 == 0 {
            (
                vec![(p.clone(), sc::row(&h1)), (q.clone(), sc::row(&h2))],
                vec![(q.clone(), sc::row(&h1)), (p.clone(), sc::row(&h2))],
            )
        } else {
            (
                vec![(q.clone(), sc::row(&h1)), (p.clone(), sc::row(&h2))],
                vec![(p.clone(), sc::row(&h1)), (q.clone(), sc::row(&h2))],
            )
        };
        let (a2, b2s) = (a.clone(), b.clone());
        let t1 = std::thread::spawn(move || a2.put_attrs_batch(&b1));
        let t2 = std::thread::spawn(move || b2s.put_attrs_batch(&b2));
        for (who, r) in [("first", t1.join().unwrap()), ("second", t2.join().unwrap())] {
            if let Err(e) = r {
                assert!(!is_deadlock(&e), "round {round}: the {who} batch was a deadlock victim: {e}");
                panic!("round {round}: the {who} batch failed: {e}");
            }
        }
    }
    sc::assert_closed(&*a, &[p.clone(), q.clone()], "after the swaps");
    a.delete_attrs(&p).unwrap();
    a.delete_attrs(&q).unwrap();
    a.release_blob_pins(&sc::scope(&t), None).unwrap();
    sc::assert_gone(&*a, &h1, "control: with no reference and no pin H1 is reclaimed");
    sc::assert_gone(&*a, &h2, "control: with no reference and no pin H2 is reclaimed");
}

/// D1: a `delete_attrs` against a batch write over two paths that share one owner and one blob, 500
/// rounds. The lock order (rows, owner counts, blob refs) means neither is ever a deadlock victim.
#[tokio::test(flavor = "multi_thread")]
async fn pg_d1_delete_against_a_batch_write_on_one_owner_and_one_blob_never_deadlocks() {
    let Some(url) = url("pg_d1_delete_against_a_batch_write_on_one_owner_and_one_blob_never_deadlocks") else {
        return;
    };
    let _scope = scope(2);
    let t = tag("d1");
    let (a, b) = (node(&url, None), node(&url, None));
    let h = sc::blob(&t, "h");
    let owner = format!("{t}-alice");
    let (p, q) = (sc::p(&t, "p"), sc::p(&t, "q"));
    a.put_data_blob(&h.sha, &h.bytes, &sc::pin(&t, "hold")).unwrap();
    for round in 0..500 {
        a.put_attrs_batch(&[(p.clone(), sc::owned_row(&h, &owner)), (q.clone(), sc::owned_row(&h, &owner))]).unwrap();
        let mut stamped = sc::owned_row(&h, &owner);
        stamped.insert("round".to_string(), round.into());
        let writes = if round % 2 == 0 {
            vec![(p.clone(), stamped.clone()), (q.clone(), stamped)]
        } else {
            vec![(q.clone(), stamped.clone()), (p.clone(), stamped)]
        };
        let (a2, b2, victim) = (a.clone(), b.clone(), if round % 3 == 0 { p.clone() } else { q.clone() });
        let t1 = std::thread::spawn(move || a2.delete_attrs(&victim));
        let t2 = std::thread::spawn(move || b2.put_attrs_batch(&writes));
        for (who, r) in [("delete", t1.join().unwrap()), ("batch", t2.join().unwrap())] {
            if let Err(e) = r {
                assert!(!is_deadlock(&e), "round {round}: the {who} was a deadlock victim: {e}");
                panic!("round {round}: the {who} failed: {e}");
            }
        }
    }
    for path in [&p, &q] {
        a.delete_attrs(path).unwrap();
    }
    a.release_blob_pins(&sc::scope(&t), None).unwrap();
    sc::assert_gone(&*a, &h, "control: with no reference and no pin H is reclaimed");
}

/// R6: a pin whose holder died is expired by the leader's prune tick. The unreferenced blob is reclaimed
/// with it, and a late commit of a row naming it is refused (503 at the edge) rather than dangling.
#[tokio::test(flavor = "multi_thread")]
async fn pg_r6_an_expired_pin_lets_the_blob_go_and_the_late_commit_is_refused() {
    let Some(url) = url("pg_r6_an_expired_pin_lets_the_blob_go_and_the_late_commit_is_refused") else { return };
    let _scope = scope(1);
    let t = tag("r6");
    let s = node(&url, None);
    let h = sc::blob(&t, "h");
    let path = sc::p(&t, "p");
    s.put_data_blob(&h.sha, &h.bytes, &sc::pin(&t, "slow")).unwrap();
    sc::assert_kept(&*s, &h, "pinned and written");

    let mut conn = raw(&url).await;
    let aged = sqlx::query("UPDATE blob_pins SET pinned_at = 0 WHERE sha256 = $1")
        .bind(&h.sha)
        .execute(&mut conn)
        .await
        .expect("blob_pins exists");
    assert_eq!(aged.rows_affected(), 1, "the pin row is there to age");
    let cutoff = crate::store::now_unix() as i64 - 3600;
    crate::pg::prune_tick(&mut conn, cutoff, 0).await;
    assert!(!stored(&mut conn, &h.sha).await, "the prune tick expired the pin and reclaimed the blob");

    let e = s.put_attrs(&path, &sc::row(&h)).expect_err("the late commit must be refused");
    assert_eq!(e.kind(), std::io::ErrorKind::NotFound, "the blob-gone refusal: {e}");
    assert!(s.get_attrs(&path).unwrap().is_empty(), "the refused row was not written");
    sc::assert_closed(&*s, &[path], "I1 after the expiry");
}

// ---- a release or a prune ended mid-way, as a SIGKILL ends it --------------------------------

/// A store a worker would hold: its own pool, concrete so a test can arm a kill point on it.
fn worker_store(url: &str) -> Arc<super::store::PgStore> {
    let backend = super::test_support::backend(url).expect("connect postgres");
    Arc::new(super::store::PgStore::from_backend_with_object_cap(backend, None))
}

/// Terminate backend `pid` from `killer`, a connection that is not it, and record that it was.
/// The closures that call this run inside the store's runtime, so the kill runs on a thread of its own.
fn terminate(
    rt: tokio::runtime::Handle,
    mut killer: sqlx::PgConnection,
    pid: i32,
    killed: Arc<std::sync::atomic::AtomicBool>,
) {
    std::thread::spawn(move || {
        let ok: bool = rt
            .block_on(sqlx::query_scalar("SELECT pg_terminate_backend($1)").bind(pid).fetch_one(&mut killer))
            .expect("pg_terminate_backend");
        killed.store(ok, std::sync::atomic::Ordering::SeqCst);
    })
    .join()
    .unwrap();
}

/// The rows the three blob tables hold for `sha`: (`blobs`, `blob_refs`, `blob_pins`).
async fn rows_for(conn: &mut sqlx::PgConnection, sha: &str) -> (i64, i64, i64) {
    let mut out = [0i64; 3];
    for (i, t) in ["blobs", "blob_refs", "blob_pins"].iter().enumerate() {
        out[i] = sqlx::query_scalar(sqlx::AssertSqlSafe(format!("SELECT count(*) FROM {t} WHERE sha256 = $1")))
            .bind(sha)
            .fetch_one(&mut *conn)
            .await
            .unwrap();
    }
    (out[0], out[1], out[2])
}

/// A worker's pinned, unreferenced blob whose tree release is killed at `point`, then the parent's
/// scope-wide release on its own handle. Returns the rows left for the blob.
async fn pg_killed_release_leaves(point: super::store::ReleaseKillPoint, kind: &str) -> Option<(i64, i64, i64)> {
    let url = url(kind)?;
    let _scope = scope(2);
    let t = tag(kind);
    let b = sc::blob(&t, "b");
    let (worker, parent) = (worker_store(&url), node(&url, None));
    let (killer, mut check) = (raw(&url).await, raw(&url).await);

    worker.put_data_blob(&b.sha, &b.bytes, &sc::pin(&t, "tree")).unwrap();
    assert_eq!(rows_for(&mut check, &b.sha).await, (1, 1, 1), "setup: stored, counted, pinned");

    let killed = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let (rt, flag) = (tokio::runtime::Handle::current(), killed.clone());
    worker.kill_next_release_at(point, Box::new(move |pid| terminate(rt, killer, pid, flag)));
    let ended = worker.release_blob_pins(&sc::scope(&t), Some("tree"));
    assert!(ended.is_err(), "the kill point {point:?} did not fire: the release ran to its end");
    assert!(killed.load(std::sync::atomic::Ordering::SeqCst), "the release's connection was not terminated");

    parent.release_blob_pins(&sc::scope(&t), None).unwrap();
    Some(rows_for(&mut check, &b.sha).await)
}

/// A release killed after its pin delete and before its reclaim must not strand the blob: the pin delete
/// rolls back with it, so the pin is still there for the parent's release to reclaim by.
#[tokio::test(flavor = "multi_thread")]
async fn pg_a_release_killed_after_its_pins_are_deleted_leaves_no_blob_after_the_parents_release() {
    let Some(left) = pg_killed_release_leaves(super::store::ReleaseKillPoint::AfterPinDelete, "k1pg").await else {
        return;
    };
    assert_eq!(left, (0, 0, 0), "rows left for the blob after the parent's release: (blobs, blob_refs, blob_pins)");
}

/// A kill before the pin deletion changes nothing, and the pin it leaves is the parent's to release.
#[tokio::test(flavor = "multi_thread")]
async fn pg_a_release_killed_before_its_pins_are_deleted_is_cleaned_up_by_the_parents_release() {
    let Some(left) = pg_killed_release_leaves(super::store::ReleaseKillPoint::BeforePinDelete, "k2pg").await else {
        return;
    };
    assert_eq!(left, (0, 0, 0), "rows left for the blob after the parent's release: (blobs, blob_refs, blob_pins)");
}

/// A kill after the reclaim and before the commit rolls both back and leaves the pin, so the parent's
/// release does the work.
#[tokio::test(flavor = "multi_thread")]
async fn pg_a_release_killed_after_its_reclaim_leaves_no_blob() {
    let Some(left) = pg_killed_release_leaves(super::store::ReleaseKillPoint::AfterReclaim, "k3pg").await else {
        return;
    };
    assert_eq!(left, (0, 0, 0), "rows left for the blob after the parent's release: (blobs, blob_refs, blob_pins)");
}

/// A leader killed after its prune deleted the expired pins and before it committed leaves the pin and
/// the blob both in place, and the next tick reclaims them with no scope release (a dead node's scope is
/// never released).
#[tokio::test(flavor = "multi_thread")]
async fn pg_a_prune_killed_after_deleting_expired_pins_leaves_no_blob() {
    let Some(url) = url("pg_a_prune_killed_after_deleting_expired_pins_leaves_no_blob") else { return };
    let _scope = scope_for_prune();
    let t = tag("k4pg");
    let b = sc::blob(&t, "b");
    let worker = worker_store(&url);
    let (killer, mut pruner, mut check, mut next) =
        (raw(&url).await, raw(&url).await, raw(&url).await, raw(&url).await);

    worker.put_data_blob(&b.sha, &b.bytes, &sc::pin(&t, "tree")).unwrap();
    // Stamped 30 minutes old and pruned at 15: the R6 cell's cutoff (an hour) cannot reach it, and fresh
    // pins of other cells are not expired. Another cell's expiry of this pin would fail the check below.
    let (stamp, cutoff) = (crate::store::now_unix() as i64 - 1800, crate::store::now_unix() as i64 - 900);
    sqlx::query("UPDATE blob_pins SET pinned_at = $2 WHERE sha256 = $1")
        .bind(&b.sha)
        .bind(stamp)
        .execute(&mut check)
        .await
        .unwrap();
    assert_eq!(rows_for(&mut check, &b.sha).await, (1, 1, 1), "setup: stored, counted, pinned");

    let pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()").fetch_one(&mut pruner).await.unwrap();
    let killed = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let (rt, flag) = (tokio::runtime::Handle::current(), killed.clone());
    *super::PRUNE_KILL.lock().unwrap() = Some((pid, Box::new(move || terminate(rt, killer, pid, flag))));
    super::prune_tick(&mut pruner, cutoff, 0).await;
    assert!(killed.load(std::sync::atomic::Ordering::SeqCst), "the prune's connection was not terminated");

    assert_eq!(
        rows_for(&mut check, &b.sha).await,
        (1, 1, 1),
        "the killed tick committed neither the pin delete nor the reclaim: (blobs, blob_refs, blob_pins)"
    );

    super::prune_tick(&mut next, cutoff, 0).await;
    assert_eq!(
        rows_for(&mut check, &b.sha).await,
        (0, 0, 0),
        "rows left for the blob after the next tick, with no scope release: (blobs, blob_refs, blob_pins)"
    );
}

/// One worker node plus the four raw connections the prune cell holds.
fn scope_for_prune() -> super::test_support::Scope {
    super::test_support::scope_for(1, super::test_support::MAX_EXTRA_LOCKERS)
}

#[tokio::test(flavor = "multi_thread")]
async fn pg_release_keeps_what_is_held_and_frees_what_is_not() {
    let Some(url) = url("pg_release_keeps_what_is_held_and_frees_what_is_not") else { return };
    let _scope = scope(1);
    crate::tests::blob_gc_tests::release_guards(&|cap| node(&url, cap), &tag("gpg"));
}

/// The row version of the stored bytes: it changes whenever the row is written.
async fn row_version(conn: &mut sqlx::PgConnection, sha: &str) -> String {
    sqlx::query_scalar("SELECT xmin::text FROM blobs WHERE sha256 = $1").bind(sha).fetch_one(conn).await.unwrap()
}

async fn set_stored_bytes(conn: &mut sqlx::PgConnection, sha: &str, bytes: &[u8]) {
    let done = sqlx::query("UPDATE blobs SET bytes = $2 WHERE sha256 = $1")
        .bind(sha)
        .bind(bytes)
        .execute(conn)
        .await
        .expect("damage the row");
    assert_eq!(done.rows_affected(), 1, "the row is there to damage");
}

fn reads_as(s: &dyn Store, sha: &str, want: &[u8]) -> bool {
    matches!(s.get_blob_bounded(sha, 1 << 20), Ok(crate::store::BlobRead::Found(b)) if b == want)
}

/// Damaged forms of `bytes`, by name.
fn damaged_forms(bytes: &[u8]) -> [(&'static str, Vec<u8>); 3] {
    let mut same = bytes.to_vec();
    same[0] ^= 1;
    [
        ("same length", same),
        ("shorter", bytes[..bytes.len() - 1].to_vec()),
        ("longer", [bytes, b"trailing".as_slice()].concat()),
    ]
}

/// A second upload of the same bytes replaces a damaged row, and leaves a sound one unwritten.
#[tokio::test(flavor = "multi_thread")]
async fn pg_the_same_bytes_repair_a_damaged_data_blob() {
    let Some(url) = url("pg_the_same_bytes_repair_a_damaged_data_blob") else { return };
    let _scope = scope(1);
    let t = tag("repair");
    let s = node(&url, None);
    let mut conn = raw(&url).await;
    let mut failed = Vec::new();
    for i in 0..3 {
        let h = sc::blob(&t, &format!("h{i}"));
        s.put_data_blob(&h.sha, &h.bytes, &sc::pin(&t, "first")).unwrap();
        let version = row_version(&mut conn, &h.sha).await;
        s.put_data_blob(&h.sha, &h.bytes, &sc::pin(&t, "sound")).unwrap();
        assert_eq!(row_version(&mut conn, &h.sha).await, version, "the sound row was rewritten");

        let (shape, damaged) = damaged_forms(&h.bytes)[i].clone();
        set_stored_bytes(&mut conn, &h.sha, &damaged).await;
        assert!(s.get_blob_bounded(&h.sha, 1 << 20).is_err(), "{shape}: setup: the row still reads");
        s.put_data_blob(&h.sha, &h.bytes, &sc::pin(&t, "second")).unwrap();
        if !reads_as(&*s, &h.sha, &h.bytes) {
            failed.push(shape);
        }
    }
    s.release_blob_pins(&sc::scope(&t), None).unwrap();
    assert!(failed.is_empty(), "still damaged after the upload: {failed:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn pg_bytes_of_another_name_replace_no_data_blob() {
    let Some(url) = url("pg_bytes_of_another_name_replace_no_data_blob") else { return };
    let _scope = scope(1);
    let t = tag("othername");
    let s = node(&url, None);
    let mut conn = raw(&url).await;
    let h = sc::blob(&t, "h");
    let other = sc::blob(&t, "other");
    s.put_data_blob(&h.sha, &h.bytes, &sc::pin(&t, "first")).unwrap();
    // Refusing and ignoring are both fine; only what is stored counts.
    let _ = s.put_data_blob(&h.sha, &other.bytes, &sc::pin(&t, "second"));
    assert!(reads_as(&*s, &h.sha, &h.bytes), "other bytes replaced a sound row");
    for (shape, damaged) in damaged_forms(&h.bytes) {
        set_stored_bytes(&mut conn, &h.sha, &damaged).await;
        let version = row_version(&mut conn, &h.sha).await;
        let _ = s.put_data_blob(&h.sha, &other.bytes, &sc::pin(&t, "third"));
        assert_eq!(row_version(&mut conn, &h.sha).await, version, "{shape}: other bytes replaced a damaged row");
    }
    s.release_blob_pins(&sc::scope(&t), None).unwrap();
}

// ---- a write set of several rows --------------------------------------------------------------

/// A store whose statements are counted.
fn tapped(url: &str) -> (super::test_support::StatementTap, Arc<dyn Store>) {
    let tap = super::test_support::StatementTap::new(url);
    let s = node(&tap.url, None);
    (tap, s)
}

const UPSERT: &str = "INSERT INTO object_attrs";

#[tokio::test(flavor = "multi_thread")]
async fn pg_a_batch_writes_its_rows_in_one_statement() {
    let Some(url) = url("pg_a_batch_writes_its_rows_in_one_statement") else { return };
    let _scope = scope(1);
    let t = tag("onestatement");
    let (tap, s) = tapped(&url);
    let paths: Vec<String> = (0..6).map(|i| sc::p(&t, &format!("p{i}"))).collect();
    let row = |i: usize, round: i64| {
        let mut row = sc::plain();
        row.insert("n".to_string(), (i as i64 + round).into());
        row
    };
    for round in [0, 100] {
        let rows: Batch = paths.iter().enumerate().map(|(i, p)| (p.clone(), row(i, round))).collect();
        tap.take("");
        s.put_attrs_batch(&rows).unwrap();
        let sent = tap.take(UPSERT);
        assert_eq!(sent.len(), 1, "six rows took {sent:#?}");
        for (path, row) in &rows {
            assert_eq!(&s.get_attrs(path).unwrap(), row, "{path}");
        }
    }
    let (kept, gone) = paths.split_at(3);
    let rows: Batch = kept.iter().map(|p| (p.clone(), row(7, 0))).collect();
    tap.take("");
    s.put_delete_batch(&rows, gone).unwrap();
    assert_eq!(tap.take(UPSERT).len(), 1, "with deletions");
    assert!(gone.iter().all(|p| s.get_attrs(p).unwrap().is_empty()));
    assert!(rows.iter().all(|(p, row)| &s.get_attrs(p).unwrap() == row));
    sc::finish(&*s, &t, &paths);
}

/// A path written twice in one set ends as its last write, and the blob its first write named is given back.
#[tokio::test(flavor = "multi_thread")]
async fn pg_a_batch_that_repeats_a_path_applies_its_writes_in_order() {
    let Some(url) = url("pg_a_batch_that_repeats_a_path_applies_its_writes_in_order") else { return };
    let _scope = scope(1);
    let t = tag("repeats");
    let (tap, s) = tapped(&url);
    let (h1, h2) = (sc::blob(&t, "h1"), sc::blob(&t, "h2"));
    let (p, q, r) = (sc::p(&t, "p"), sc::p(&t, "q"), sc::p(&t, "r"));
    for h in [&h1, &h2] {
        s.put_data_blob(&h.sha, &h.bytes, &sc::pin(&t, "hold")).unwrap();
    }
    let rows =
        [(p.clone(), sc::row(&h1)), (q.clone(), sc::plain()), (p.clone(), sc::row(&h2)), (r.clone(), sc::plain())];
    tap.take("");
    s.put_attrs_batch(&rows).unwrap();
    assert_eq!(tap.take(UPSERT).len(), 2, "one statement up to the repeated path and one from it");
    assert_eq!(s.get_attrs(&p).unwrap(), sc::row(&h2));
    assert_eq!((s.get_attrs(&q).unwrap(), s.get_attrs(&r).unwrap()), (sc::plain(), sc::plain()));
    s.release_blob_pins(&sc::scope(&t), None).unwrap();
    sc::assert_gone(&*s, &h1, "no row names it");
    sc::assert_kept(&*s, &h2, "the last write names it");
    sc::finish(&*s, &t, &[p, q, r]);
}

#[tokio::test(flavor = "multi_thread")]
async fn pg_a_batch_that_names_an_absent_blob_is_refused_whole() {
    let Some(url) = url("pg_a_batch_that_names_an_absent_blob_is_refused_whole") else { return };
    let _scope = scope(1);
    let t = tag("absentblob");
    let s = node(&url, None);
    let absent = sc::blob(&t, "never stored");
    let paths = [sc::p(&t, "p"), sc::p(&t, "q"), sc::p(&t, "r")];
    let rows = [(paths[0].clone(), sc::plain()), (paths[1].clone(), sc::row(&absent)), (paths[2].clone(), sc::plain())];
    let e = s.put_attrs_batch(&rows).expect_err("a row names a blob that is not stored");
    assert!(crate::store::is_blob_gone_fault(&e) && e.to_string().contains(&absent.sha), "{e}");
    assert!(paths.iter().all(|p| s.get_attrs(p).unwrap().is_empty()), "a row of the refused set was written");
}
