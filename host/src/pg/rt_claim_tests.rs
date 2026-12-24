//! restactd#1796 on PostgreSQL: a keyed claim that waits on a row lock must not park a runtime worker.
//!
//! The runtime has ONE worker. A second connection holds the claim's idempotency row in an open
//! transaction, so the claim's `INSERT ... ON CONFLICT DO NOTHING` waits on it. While it waits,
//! unrelated requests must still be served by that one worker. Gated on `RESTACT_DATABASE_URL`
//! like the other PG cells (SKIPs without it; panics under `RESTACT_TEST_REQUIRE_PG`).
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use tower::ServiceExt;

use crate::app_state::AppState;

const SECRET: &[u8] = b"pg-rt-claim-secret";
const ROUTE: &str = "pgrt:run";
/// The deadline for an unrelated request while a claim waits on a row lock.
const PROBE: Duration = Duration::from_secs(2);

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

fn request(method: &str, uri: &str, key: Option<&str>, authed: bool) -> Request<Body> {
    let mut b = Request::builder().method(method).uri(uri).header(header::HOST, "localhost");
    if authed {
        let t = crate::auth::mint_hs256(&serde_json::json!({"sub": "alice", "exp": 9_999_999_999u64}), SECRET);
        b = b.header(header::AUTHORIZATION, format!("Bearer {t}"));
    }
    if let Some(k) = key {
        b = b.header("idempotency-key", k);
    }
    b.body(Body::empty()).unwrap()
}

async fn send(st: Arc<AppState>, req: Request<Body>) -> (StatusCode, String) {
    let resp = crate::build_router(st, Vec::new()).oneshot(req).await.unwrap();
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    (status, String::from_utf8_lossy(&bytes).to_string())
}

/// The idempotency row key for alice's call of `ROUTE` with `key`, as the claim derives it.
fn row_key(key: &str) -> String {
    crate::store::sha256_hex(format!("alice\u{0}{ROUTE}\u{0}{key}").as_bytes())
}

#[test]
fn pg_rt_a_claim_waiting_on_a_row_lock_leaves_the_runtime_serving() {
    let Some(url) = url("pg_rt_a_claim_waiting_on_a_row_lock_leaves_the_runtime_serving") else { return };
    let _scope = crate::pg::test_support::scope_for(1, 2);
    let pg = crate::pg::test_support::connect(&url).expect("connect postgres");

    let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(1).enable_all().build().expect("runtime");
    let aux = tokio::runtime::Builder::new_current_thread().enable_all().build().expect("aux runtime");
    let _enter = rt.enter();

    let exec = crate::wasm_exec::WasmtimeExecutor::new(Arc::new(crate::store::MemStore::new())).expect("executor");
    let runs = Arc::new(AtomicUsize::new(0));
    let c = runs.clone();
    let spec = crate::wasm_exec::NativeVerbSpec::new(
        crate::wasm_exec::VerbKind::Action,
        crate::policy::Policy::default_for("anonymous"),
    );
    let h: crate::wasm_exec::NativeHandler =
        Arc::new(move |_| Ok(format!("run-{}", c.fetch_add(1, Ordering::SeqCst)).into_bytes()));
    exec.register_native_verb(ROUTE, spec, h);
    let mut st = crate::tests::http_tests::mk_state(Arc::new(exec), Some(SECRET.to_vec()), Default::default());
    Arc::get_mut(&mut st).expect("sole owner").shared = pg.shared.clone();

    let tag = format!(
        "{}x{}",
        std::process::id(),
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0)
    );
    let mut monitor = aux.block_on(crate::pg::test_support::raw_connect(&url)).expect("monitor connection");
    let mut locker = aux.block_on(crate::pg::test_support::raw_connect(&url)).expect("locker connection");

    // Control: the row key this test locks is the one the claim writes, so the lock below is not a guess.
    let ctl = format!("ctl-{tag}");
    let (s, b) = rt.block_on(send(st.clone(), request("POST", &format!("/act/{ROUTE}"), Some(&ctl), true)));
    assert_eq!((s, b.as_str()), (StatusCode::OK, "run-0"), "control keyed call: {b}");
    let rows: i64 = aux
        .block_on(
            sqlx::query_scalar("SELECT count(*) FROM idempotency WHERE ck = $1")
                .bind(row_key(&ctl))
                .fetch_one(&mut monitor),
        )
        .expect("count control row");
    assert_eq!(rows, 1, "the claim's row key is sha256 of principal, route and key");

    // Another transaction holds the same key's row, uncommitted.
    let key = format!("lock-{tag}");
    aux.block_on(async {
        sqlx::query("BEGIN").execute(&mut locker).await.expect("begin");
        sqlx::query("INSERT INTO idempotency (ck, state, owner, created_at) VALUES ($1, 'pending', 'alice', $2)")
            .bind(row_key(&key))
            .bind(crate::store::now_unix() as i64)
            .execute(&mut locker)
            .await
            .expect("hold the row");
    });
    let locker_pid: i32 =
        aux.block_on(sqlx::query_scalar("SELECT pg_backend_pid()").fetch_one(&mut locker)).expect("locker pid");
    let rollback = |locker: &mut sqlx::PgConnection| {
        aux.block_on(sqlx::query("ROLLBACK").execute(locker)).expect("release the held row");
    };

    let (post_tx, post_rx) = mpsc::channel();
    {
        let st = st.clone();
        let uri = format!("/act/{ROUTE}");
        let key = key.clone();
        rt.spawn(async move {
            let _ = post_tx.send(send(st, request("POST", &uri, Some(&key), true)).await);
        });
    }

    // The deterministic "reached" signal: a backend waits on the locker's transaction.
    let start = Instant::now();
    loop {
        let waiting: i64 = aux
            .block_on(
                sqlx::query_scalar("SELECT count(DISTINCT l.pid) FROM pg_locks l WHERE NOT l.granted AND $1 = ANY(pg_blocking_pids(l.pid))")
                    .bind(locker_pid)
                    .fetch_one(&mut monitor),
            )
            .expect("poll pg_locks");
        if waiting > 0 {
            break;
        }
        if start.elapsed() > Duration::from_secs(10) {
            rollback(&mut locker);
            panic!("the keyed claim never waited on the held row");
        }
        std::thread::sleep(Duration::from_millis(20));
    }

    // Unrelated requests, on the runtime's one worker, while the claim waits. Plain std waits here: the
    // worker may be the thread that is stuck, and it also drives the runtime's timers.
    let probe = |req: Request<Body>| {
        let (tx, rx) = mpsc::channel();
        let st = st.clone();
        rt.spawn(async move {
            let _ = tx.send(send(st, req).await);
        });
        rx.recv_timeout(PROBE)
    };
    let health = probe(request("GET", "/healthz", None, false));
    let data = probe(request("GET", "/act/pgrt/obj", None, true));
    rollback(&mut locker);

    let (hs, _) = health
        .unwrap_or_else(|_| panic!("GET /healthz did not answer within {PROBE:?} while a claim waited on a row lock"));
    assert_eq!(hs, StatusCode::OK);
    let (ds, db) = data.unwrap_or_else(|_| {
        panic!("a data-plane GET did not answer within {PROBE:?} while a claim waited on a row lock")
    });
    assert!(ds.as_u16() < 500, "the data-plane GET failed: {ds} {db}");

    let (s, b) = post_rx
        .recv_timeout(Duration::from_secs(10))
        .expect("the keyed POST never answered after the row was released");
    assert_eq!((s, b.as_str()), (StatusCode::OK, "run-1"), "the keyed call answers once the lock is gone: {b}");
    drop(_enter);
    rt.shutdown_timeout(Duration::from_secs(5));
}

/// An operation create waiting on another node's per-owner advisory lock leaves the one worker serving, and the
/// `respond-async` start still answers 202 and settles once the lock is gone.
#[test]
fn pg_rt_an_operation_create_waiting_on_the_owner_lock_leaves_the_runtime_serving() {
    let Some(url) = url("pg_rt_an_operation_create_waiting_on_the_owner_lock_leaves_the_runtime_serving") else {
        return;
    };
    let _scope = crate::pg::test_support::scope_for(1, 2);
    let pg = crate::pg::test_support::connect(&url).expect("connect postgres");

    let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(1).enable_all().build().expect("runtime");
    let aux = tokio::runtime::Builder::new_current_thread().enable_all().build().expect("aux runtime");
    let _enter = rt.enter();

    let exec = crate::wasm_exec::WasmtimeExecutor::new(Arc::new(crate::store::MemStore::new())).expect("executor");
    let spec = crate::wasm_exec::NativeVerbSpec::new(
        crate::wasm_exec::VerbKind::Action,
        crate::policy::Policy::default_for("anonymous"),
    );
    let h: crate::wasm_exec::NativeHandler = Arc::new(move |_| Ok(b"ran".to_vec()));
    exec.register_native_verb(ROUTE, spec, h);
    let mut st = crate::tests::http_tests::mk_state(Arc::new(exec), Some(SECRET.to_vec()), Default::default());
    Arc::get_mut(&mut st).expect("sole owner").shared = pg.shared.clone();

    let mut monitor = aux.block_on(crate::pg::test_support::raw_connect(&url)).expect("monitor connection");
    let mut locker = aux.block_on(crate::pg::test_support::raw_connect(&url)).expect("locker connection");

    // Another node's create holds alice's per-owner lock in an open transaction.
    aux.block_on(async {
        sqlx::query("BEGIN").execute(&mut locker).await.expect("begin");
        sqlx::query("SELECT pg_advisory_xact_lock($1, hashtext($2))")
            .bind(crate::pg::shared::OP_CREATE_LOCK_CLASS)
            .bind("alice")
            .execute(&mut locker)
            .await
            .expect("hold the owner's create lock");
    });
    let locker_pid: i32 =
        aux.block_on(sqlx::query_scalar("SELECT pg_backend_pid()").fetch_one(&mut locker)).expect("locker pid");
    let rollback = |locker: &mut sqlx::PgConnection| {
        aux.block_on(sqlx::query("ROLLBACK").execute(locker)).expect("release the owner lock");
    };

    let (post_tx, post_rx) = mpsc::channel();
    {
        let st = st.clone();
        let uri = format!("/act/{ROUTE}");
        rt.spawn(async move {
            let mut req = request("POST", &uri, None, true);
            req.headers_mut().insert("prefer", "respond-async".parse().unwrap());
            let _ = post_tx.send(send(st, req).await);
        });
    }

    let start = Instant::now();
    loop {
        let waiting: i64 = aux
            .block_on(
                sqlx::query_scalar("SELECT count(DISTINCT l.pid) FROM pg_locks l WHERE NOT l.granted AND $1 = ANY(pg_blocking_pids(l.pid))")
                    .bind(locker_pid)
                    .fetch_one(&mut monitor),
            )
            .expect("poll pg_locks");
        if waiting > 0 {
            break;
        }
        if start.elapsed() > Duration::from_secs(10) {
            rollback(&mut locker);
            panic!("the operation create never waited on the held owner lock");
        }
        std::thread::sleep(Duration::from_millis(20));
    }

    let probe = |req: Request<Body>| {
        let (tx, rx) = mpsc::channel();
        let st = st.clone();
        rt.spawn(async move {
            let _ = tx.send(send(st, req).await);
        });
        rx.recv_timeout(PROBE)
    };
    let health = probe(request("GET", "/healthz", None, false));
    let data = probe(request("GET", "/act/pgrt/obj", None, true));
    rollback(&mut locker);

    let (hs, _) = health.unwrap_or_else(|_| {
        panic!("GET /healthz did not answer within {PROBE:?} while an operation create waited on the owner lock")
    });
    assert_eq!(hs, StatusCode::OK);
    let (ds, db) = data.unwrap_or_else(|_| {
        panic!("a data-plane GET did not answer within {PROBE:?} while an operation create waited on the owner lock")
    });
    assert!(ds.as_u16() < 500, "the data-plane GET failed: {ds} {db}");

    let (s, b) =
        post_rx.recv_timeout(Duration::from_secs(10)).expect("the start never answered after the lock was released");
    assert_eq!(s, StatusCode::ACCEPTED, "the start answers 202 once the lock is gone: {b}");
    let v: serde_json::Value = serde_json::from_str(&b).expect("a 202 body is JSON");
    let name = v["name"].as_str().expect("the 202 body names its operation").to_string();
    let t = Instant::now();
    loop {
        let (s, b) = rt.block_on(send(st.clone(), request("GET", &format!("/{name}"), None, true)));
        if s == StatusCode::OK && b.contains("\"done\":true") {
            break;
        }
        assert!(t.elapsed() < Duration::from_secs(10), "the operation never settled: {s} {b}");
        std::thread::sleep(Duration::from_millis(20));
    }
    drop(_enter);
    rt.shutdown_timeout(Duration::from_secs(5));
}
