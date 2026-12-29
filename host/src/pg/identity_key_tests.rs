//! The identity key, its id and `holds_data` on PostgreSQL (ADR-0173 D3). `host_keys` and the object tables are
//! database-wide, so every cell runs in a scratch database of its own. They need `RESTACT_DATABASE_URL`
//! (a skip without one unless `RESTACT_TEST_REQUIRE_PG` is set).

use std::sync::Arc;

use sqlx::Executor;

use crate::identity::IdentityMode::{Pairwise, Real};
use crate::identity::{key_id, resolve_boot_key};
use crate::store::{Attrs, Store};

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

pub(crate) fn node(url: &str) -> Arc<dyn Store> {
    let backend = super::test_support::backend(url).expect("connect postgres");
    Arc::new(super::store::PgStore::from_backend_with_object_cap(backend, None))
}

/// Run `body` against a store over a fresh scratch database, dropping it afterwards.
pub(crate) async fn with_scratch(what: &str, body: impl FnOnce(String)) {
    let Some(base) = url(what) else { return };
    let _scope = super::test_support::scope_for(3, super::test_support::MAX_EXTRA_LOCKERS);
    let mut admin = super::test_support::raw_connect(&base).await.expect("admin connection");
    let db = super::test_support::create_scratch_database(&mut admin, "idk").await.expect("create scratch database");
    let scratch = url_with_db(&base, &db);
    let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| body(scratch)));
    let _ = admin.execute(sqlx::raw_sql(sqlx::AssertSqlSafe(format!("DROP DATABASE {db} WITH (FORCE)")))).await;
    if let Err(p) = r {
        std::panic::resume_unwind(p);
    }
}

/// Take the `identity_mode` table away, as a database an upgrade has not migrated yet lacks it.
pub(crate) fn drop_identity_mode_table(url: &str) {
    let url = url.to_string();
    tokio::task::block_in_place(|| {
        tokio::runtime::Handle::current().block_on(async move {
            let mut c = super::test_support::raw_connect(&url).await.expect("scratch connection");
            c.execute(sqlx::raw_sql("DROP TABLE identity_mode")).await.expect("drop identity_mode");
        })
    });
}

fn attrs() -> Attrs {
    let mut a = Attrs::new();
    a.insert("k".to_string(), serde_json::Value::from("v".to_string()));
    a
}

const KA: [u8; 32] = [0xA1; 32];
const KB: [u8; 32] = [0xB2; 32];

#[tokio::test(flavor = "multi_thread")]
async fn pg_identity_key_is_insert_if_absent_replaceable_and_kept_by_the_reset() {
    with_scratch("pg_identity_key_is_insert_if_absent_replaceable_and_kept_by_the_reset", |u| {
        let s = node(&u);
        assert!(s.load_identity_key().unwrap().is_none(), "a load creates nothing");
        assert_eq!(*s.put_identity_key(&KA, false).unwrap(), KA);
        assert_eq!(*s.put_identity_key(&KB, false).unwrap(), KA, "the stored key wins");
        assert_eq!(*node(&u).load_identity_key().unwrap().expect("present"), KA, "another node sees it");
        assert_eq!(*s.put_identity_key(&KB, true).unwrap(), KB, "replace upserts");
        assert_eq!(*node(&u).load_identity_key().unwrap().expect("present"), KB);

        s.put_identity_key_id(&key_id(&KB)).unwrap();
        s.wipe_all().unwrap();
        assert_eq!(*s.load_identity_key().unwrap().expect("kept"), KB, "the reset keeps the key");
        assert_eq!(s.identity_key_id().unwrap(), Some(key_id(&KB)), "and its id");
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn pg_identity_key_id_round_trips_across_nodes() {
    with_scratch("pg_identity_key_id_round_trips_across_nodes", |u| {
        let s = node(&u);
        assert!(s.identity_key_id().unwrap().is_none());
        s.put_identity_key_id(&key_id(&KA)).unwrap();
        assert_eq!(node(&u).identity_key_id().unwrap(), Some(key_id(&KA)));
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn pg_identity_key_holds_data_is_false_when_empty_and_true_for_an_object_a_deployment_or_a_shared_row() {
    with_scratch(
        "pg_identity_key_holds_data_is_false_when_empty_and_true_for_an_object_a_deployment_or_a_shared_row",
        |u| {
            let s = node(&u);
            assert!(!s.holds_data().unwrap(), "an empty database holds no data");
            s.put_attrs("things/1", &attrs()).unwrap();
            assert!(s.holds_data().unwrap(), "one object is data");
            s.wipe_all().unwrap();
            assert!(!s.holds_data().unwrap(), "control: a reset empties it again");

            // PG refuses a deployment whose code blob is not stored; sha256(b"x").
            let sha = "2d711642b726b04401627ca9fbac32f5c8530fb1903cc4db02258717921a4881";
            s.put_blob(sha, b"x").unwrap();
            let dep = serde_json::from_value(serde_json::json!({
                "route": "things/{id}:go", "kind": "action", "sha256": sha,
                "fuel": 1, "memory_bytes": 1, "wall_clock_ms": 1
            }))
            .unwrap();
            s.put_deployment(&dep).unwrap();
            assert!(s.holds_data().unwrap(), "one deployment is data");
            s.wipe_all().unwrap();

            s.put_attrs("@shared/counters/{id}", &attrs()).unwrap();
            assert!(s.holds_data().unwrap(), "one @shared row is data");
        },
    )
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn pg_identity_mode_round_trips_upserts_across_nodes_and_is_kept_by_the_reset() {
    with_scratch("pg_identity_mode_round_trips_upserts_across_nodes_and_is_kept_by_the_reset", |u| {
        let s = node(&u);
        assert!(s.identity_mode().unwrap().is_none());
        s.put_identity_mode(Pairwise).unwrap();
        assert_eq!(node(&u).identity_mode().unwrap(), Some(Pairwise), "another node sees it");
        s.put_identity_mode(Real).unwrap();
        assert_eq!(node(&u).identity_mode().unwrap(), Some(Real), "a second put replaces the first");
        s.wipe_all().unwrap();
        assert_eq!(s.identity_mode().unwrap(), Some(Real), "the reset keeps the mode");
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn pg_boot_refuses_a_mode_flip_over_data_and_flips_freely_over_an_empty_database() {
    with_scratch("pg_boot_refuses_a_mode_flip_over_data_and_flips_freely_over_an_empty_database", |u| {
        let fresh = [0xC3u8; 32];
        let s = node(&u);
        s.put_identity_mode(Pairwise).unwrap();
        resolve_boot_key(s.as_ref(), true, &fresh).unwrap_or_else(|e| panic!("an empty database flips freely: {e}"));
        assert_eq!(s.identity_mode().unwrap(), Some(Real), "the configured mode is recorded");

        s.put_attrs("things/1", &attrs()).unwrap();
        let e = resolve_boot_key(s.as_ref(), false, &fresh).err().expect("a flip over data must refuse");
        assert!(e.contains("pairwise") && e.contains("real"), "names both modes: {e}");
        assert!(
            e.contains("RESTACT_IDENTITY_DISCLOSE_REAL") && e.contains("identity-key mode"),
            "names the variable and the command: {e}"
        );
        assert_eq!(s.identity_mode().unwrap(), Some(Real), "a refusal leaves the mode");
        resolve_boot_key(s.as_ref(), true, &fresh).unwrap_or_else(|e| panic!("the matching mode runs: {e}"));
    })
    .await;
}

/// Boot over objects that cannot be read: the refusal names the objects, not the identity key.
#[tokio::test(flavor = "multi_thread")]
async fn pg_boot_reports_unreadable_objects_as_the_stores_fault() {
    with_scratch("pg_boot_reports_unreadable_objects_as_the_stores_fault", |u| {
        let s = node(&u);
        let url = u.clone();
        tokio::task::block_in_place(|| {
            tokio::runtime::Handle::current().block_on(async move {
                let mut c = super::test_support::raw_connect(&url).await.expect("scratch connection");
                c.execute(sqlx::raw_sql("DROP TABLE object_attrs CASCADE")).await.expect("drop object_attrs");
            })
        });
        let e = resolve_boot_key(s.as_ref(), false, &[0xC3u8; 32]).err().expect("unreadable objects refuse");
        assert!(e.starts_with("refusing to boot: could not read the objects from the store: "), "{e}");
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn pg_boot_with_data_and_no_recorded_mode_writes_the_configured_mode() {
    with_scratch("pg_boot_with_data_and_no_recorded_mode_writes_the_configured_mode", |u| {
        let s = node(&u);
        s.put_attrs("things/1", &attrs()).unwrap();
        s.put_identity_key(&KA, false).unwrap();
        s.put_identity_key_id(&key_id(&KA)).unwrap();
        resolve_boot_key(s.as_ref(), false, &[0xC3u8; 32])
            .unwrap_or_else(|e| panic!("a database from before the mode runs: {e}"));
        assert_eq!(s.identity_mode().unwrap(), Some(Pairwise), "the mode is learned");
        let e = resolve_boot_key(node(&u).as_ref(), true, &[0xC3u8; 32])
            .err()
            .expect("the other setting refuses over data");
        assert!(e.contains("identity-key mode"), "{e}");
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn pg_claim_identity_mode_is_insert_if_absent_and_the_loser_reads_the_winners_mode() {
    with_scratch("pg_claim_identity_mode_is_insert_if_absent_and_the_loser_reads_the_winners_mode", |u| {
        let (a, b) = (node(&u), node(&u));
        assert_eq!(a.claim_identity_mode(Pairwise).unwrap(), Pairwise, "the first claim records");
        assert_eq!(b.claim_identity_mode(Real).unwrap(), Pairwise, "the second gets the winner's mode back");
        assert_eq!(b.identity_mode().unwrap(), Some(Pairwise), "and does not overwrite it");
    })
    .await;
}

/// A claim must wait on a concurrent uncommitted insert and then yield to it. A read-then-write claim reads no
/// record while that row is invisible and overwrites the winner once it commits.
#[tokio::test(flavor = "multi_thread")]
async fn pg_claim_identity_mode_waits_for_a_concurrent_uncommitted_claim_and_yields_to_it() {
    with_scratch("pg_claim_identity_mode_waits_for_a_concurrent_uncommitted_claim_and_yields_to_it", |u| {
        use std::time::Duration;
        let (a, b) = (node(&u), node(&u));
        let run = |f: std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + '_>>| {
            tokio::task::block_in_place(|| tokio::runtime::Handle::current().block_on(f))
        };
        let mut raw = tokio::task::block_in_place(|| {
            tokio::runtime::Handle::current().block_on(super::test_support::raw_connect(&u)).expect("raw connection")
        });
        run(Box::pin(async {
            raw.execute("BEGIN").await.expect("begin");
            raw.execute("INSERT INTO identity_mode (id, mode) VALUES (1, 'real')").await.expect("uncommitted claim");
        }));

        let (tx, rx) = std::sync::mpsc::channel();
        let claimer = b.clone();
        std::thread::spawn(move || {
            let _ = tx.send(claimer.claim_identity_mode(Pairwise));
        });
        std::thread::sleep(Duration::from_millis(300));
        run(Box::pin(async {
            raw.execute("COMMIT").await.expect("commit");
        }));

        let won = rx.recv_timeout(Duration::from_secs(30)).expect("the claim returns once the other commits").unwrap();
        assert_eq!(won, Real, "the claim yields to the row that committed first");
        assert_eq!(a.identity_mode().unwrap(), Some(Real), "and does not overwrite it");
    })
    .await;
}
