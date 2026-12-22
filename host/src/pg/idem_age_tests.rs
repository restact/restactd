//! ADR-0050: a pending idempotency row has no lease, so its age says whether a live request can still hold
//! it. Ages are made by editing rows, never by waiting. Needs `RESTACT_DATABASE_URL` (it skips without one
//! unless `RESTACT_TEST_REQUIRE_PG` is set).
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::collections::hash_map::RandomState;
use std::hash::{BuildHasher, Hasher};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant};

use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use tower::ServiceExt;

use super::test_support;
use super::webhook_replay_tests::with_scratch;
use crate::app_state::AppState;

/// The HS256 key of this run, made at run time.
static SECRET: LazyLock<Vec<u8>> =
    LazyLock::new(|| RandomState::new().build_hasher().finish().to_string().into_bytes());
const ROUTE: &str = "pgage:run";

/// One node over `url`, with a native action that counts its runs and parks while `hold` is set.
struct Node {
    st: Arc<AppState>,
    runs: Arc<AtomicUsize>,
    hold: Arc<AtomicBool>,
    db: sqlx::PgConnection,
}

#[derive(Debug)]
struct Answer {
    status: StatusCode,
    retry_after: Option<String>,
    body: String,
}

impl Answer {
    fn code(&self) -> String {
        let v: serde_json::Value = serde_json::from_str(&self.body).unwrap_or_default();
        v["restact_code"].as_str().unwrap_or_default().to_string()
    }
}

async fn send(st: Arc<AppState>, key: String) -> Answer {
    let t = crate::auth::mint_hs256(&serde_json::json!({"sub": "alice", "exp": 9_999_999_999u64}), &SECRET);
    let req = Request::builder()
        .method("POST")
        .uri(format!("/act/{ROUTE}"))
        .header(header::HOST, "localhost")
        .header(header::AUTHORIZATION, format!("Bearer {t}"))
        .header("idempotency-key", key)
        .body(Body::empty())
        .unwrap();
    let resp = crate::build_router(st, Vec::new()).oneshot(req).await.unwrap();
    let status = resp.status();
    let retry_after = resp.headers().get(header::RETRY_AFTER).map(|v| v.to_str().unwrap().to_string());
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    Answer { status, retry_after, body: String::from_utf8_lossy(&bytes).to_string() }
}

/// The row key the claim derives for alice's call of `ROUTE` with `key`.
fn row_key(key: &str) -> String {
    crate::store::sha256_hex(format!("alice\u{0}{ROUTE}\u{0}{key}").as_bytes())
}

impl Node {
    async fn new(url: &str, vars: &[(&str, &str)]) -> Self {
        let pg = test_support::connect_with_env(url, vars).expect("connect postgres");
        let exec = crate::wasm_exec::WasmtimeExecutor::new(Arc::new(crate::store::MemStore::new())).expect("executor");
        let runs = Arc::new(AtomicUsize::new(0));
        let hold = Arc::new(AtomicBool::new(false));
        let (c, h) = (runs.clone(), hold.clone());
        let spec = crate::wasm_exec::NativeVerbSpec::new(
            crate::wasm_exec::VerbKind::Action,
            crate::policy::Policy::default_for("anonymous"),
        );
        let handler: crate::wasm_exec::NativeHandler = Arc::new(move |_| {
            let n = c.fetch_add(1, Ordering::SeqCst);
            let cap = Instant::now() + Duration::from_secs(30);
            while h.load(Ordering::SeqCst) && Instant::now() < cap {
                std::thread::sleep(Duration::from_millis(10));
            }
            Ok(format!("run-{n}").into_bytes())
        });
        exec.register_native_verb(ROUTE, spec, handler);
        let mut st = crate::tests::http_tests::mk_state(Arc::new(exec), Some(SECRET.to_vec()), Default::default());
        Arc::get_mut(&mut st).expect("sole owner").shared = pg.shared.clone();
        let db = test_support::raw_connect(url).await.expect("inspect connection");
        Node { st, runs, hold, db }
    }

    /// A pending row `age` seconds old on the database's clock: what a stopped node, a failed commit or
    /// release, or a claim whose reply was lost leaves behind.
    async fn strand(&mut self, key: &str, age: i64) {
        sqlx::query(
            "INSERT INTO idempotency (ck, state, owner, created_at) \
             VALUES ($1, 'pending', 'alice', extract(epoch FROM now())::bigint - $2)",
        )
        .bind(row_key(key))
        .bind(age)
        .execute(&mut self.db)
        .await
        .expect("strand a row");
    }

    async fn age(&mut self, key: &str, secs: i64) {
        let done = sqlx::query("UPDATE idempotency SET created_at = created_at - $2 WHERE ck = $1")
            .bind(row_key(key))
            .bind(secs)
            .execute(&mut self.db)
            .await
            .expect("age the row");
        assert_eq!(done.rows_affected(), 1, "the row to age exists");
    }

    /// One leader tick as a node at the default bound runs it, with `retention` seconds of retention.
    async fn prune(&mut self, retention: i64) {
        let live = super::shared::idem_live_secs(95, crate::wasm_exec::DEFAULT_REQUEST_TIMEOUT_MS) as i64;
        crate::pg::prune_tick(&mut self.db, crate::store::now_unix() as i64 - retention, live).await;
    }

    async fn state(&mut self, key: &str) -> Option<String> {
        sqlx::query_scalar("SELECT state FROM idempotency WHERE ck = $1")
            .bind(row_key(key))
            .fetch_optional(&mut self.db)
            .await
            .expect("read the row")
    }

    async fn call(&self, key: &str) -> Answer {
        send(self.st.clone(), key.to_string()).await
    }

    fn runs(&self) -> usize {
        self.runs.load(Ordering::SeqCst)
    }
}

fn assert_in_flight(a: &Answer) {
    assert_eq!((a.status, a.code().as_str()), (StatusCode::CONFLICT, "request-in-flight"), "{a:?}");
    assert_eq!(a.retry_after.as_deref(), Some("1"), "{a:?}");
}

/// The age verdict: the first run may still be going, so it never says the request was lost.
fn assert_unknown(a: &Answer) {
    assert_eq!((a.status, a.code().as_str()), (StatusCode::CONFLICT, "conflict"), "{a:?}");
    assert_eq!(a.retry_after, None, "{a:?}");
    assert!(a.body.contains("recorded no outcome; it may have run or may still be running"), "{a:?}");
    assert!(!a.body.contains("lost before"), "{a:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn pg_a_fresh_pending_row_is_request_in_flight() {
    with_scratch("pg_a_fresh_pending_row_is_request_in_flight", 1, |u| async move {
        let mut n = Node::new(&u, &[]).await;
        n.strand("k", 0).await;
        assert_in_flight(&n.call("k").await);
        assert_eq!(n.runs(), 0);
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn pg_a_pending_row_older_than_any_run_is_an_unknown_outcome() {
    with_scratch("pg_a_pending_row_older_than_any_run_is_an_unknown_outcome", 1, |u| async move {
        let mut n = Node::new(&u, &[]).await;
        n.strand("k", 600).await;
        assert_unknown(&n.call("k").await);
        assert_unknown(&n.call("k").await);
        assert_eq!(n.runs(), 0, "an aged row is never granted again");
        assert_eq!(n.state("k").await.as_deref(), Some("pending"), "the row stays until the prune");
    })
    .await;
}

/// 150 s is past the run's own lease and inside the lease plus the time a request may queue for a slot.
#[tokio::test(flavor = "multi_thread")]
async fn pg_a_slow_run_inside_the_bound_is_still_request_in_flight() {
    with_scratch("pg_a_slow_run_inside_the_bound_is_still_request_in_flight", 1, |u| async move {
        let mut n = Node::new(&u, &[]).await;
        n.hold.store(true, Ordering::SeqCst);
        let first = tokio::spawn(send(n.st.clone(), "k".to_string()));
        let cap = Instant::now() + Duration::from_secs(20);
        while n.runs() == 0 {
            assert!(Instant::now() < cap, "the first call never started");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        n.age("k", 150).await;
        assert_in_flight(&n.call("k").await);
        // Past the bound the repeat is told nothing can be known; the run still stores its result.
        n.age("k", 450).await;
        assert_unknown(&n.call("k").await);
        n.hold.store(false, Ordering::SeqCst);
        let first = first.await.expect("first call");
        assert_eq!((first.status, first.body.as_str()), (StatusCode::OK, "run-0"));
        let again = n.call("k").await;
        assert_eq!((again.status, again.body.as_str()), (StatusCode::OK, "run-0"), "{again:?}");
        assert_eq!(n.runs(), 1);
    })
    .await;
}

/// Retention shorter than a run: the row of a key a request can still hold stays, so a repeat cannot run it.
#[tokio::test(flavor = "multi_thread")]
async fn pg_a_prune_keeps_a_pending_row_past_retention_inside_the_bound() {
    with_scratch("pg_a_prune_keeps_a_pending_row_past_retention_inside_the_bound", 1, |u| async move {
        let mut n = Node::new(&u, &[]).await;
        n.strand("k", 150).await;
        n.prune(100).await;
        assert_eq!(n.state("k").await.as_deref(), Some("pending"));
        assert_in_flight(&n.call("k").await);
        assert_eq!(n.runs(), 0);
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn pg_a_prune_drops_a_pending_row_only_past_both_retention_and_the_bound() {
    with_scratch("pg_a_prune_drops_a_pending_row_only_past_both", 1, |u| async move {
        let mut n = Node::new(&u, &[]).await;
        n.strand("aged", 600).await;
        n.prune(3600).await;
        assert_eq!(n.state("aged").await.as_deref(), Some("pending"), "inside retention");
        n.prune(100).await;
        assert_eq!(n.state("aged").await, None);
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn pg_a_prune_drops_a_done_row_past_retention() {
    with_scratch("pg_a_prune_drops_a_done_row_past_retention", 1, |u| async move {
        let mut n = Node::new(&u, &[]).await;
        assert_eq!(n.call("k").await.status, StatusCode::OK);
        n.age("k", 150).await;
        assert_eq!(n.state("k").await.as_deref(), Some("done"));
        n.prune(100).await;
        assert_eq!(n.state("k").await, None);
    })
    .await;
}

#[test]
fn pg_a_bound_is_lease_plus_queue_wait_plus_margin() {
    use super::shared::idem_live_secs;
    assert_eq!(idem_live_secs(95, 60_000), 185);
    assert_eq!(idem_live_secs(95, 0), 185);
    assert_eq!(idem_live_secs(95, 600_001), 726);
}

/// The queue's share of the bound is the node's request timeout; with the timeout off it is the default's.
#[tokio::test(flavor = "multi_thread")]
async fn pg_a_changed_request_timeout_moves_the_bound() {
    with_scratch("pg_a_changed_request_timeout_moves_the_bound", 2, |u| async move {
        let mut long = Node::new(&u, &[("RESTACT_REQUEST_TIMEOUT_MS", "600000")]).await;
        long.strand("long", 600).await;
        assert_in_flight(&long.call("long").await);
        let mut off = Node::new(&u, &[("RESTACT_REQUEST_TIMEOUT_MS", "0")]).await;
        off.strand("near", 150).await;
        assert_in_flight(&off.call("near").await);
        off.strand("far", 600).await;
        assert_unknown(&off.call("far").await);
    })
    .await;
}
