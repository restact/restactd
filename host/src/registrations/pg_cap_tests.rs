//! The per-owner registration cap holds across PostgreSQL nodes: each node counts only its own live
//! registry, so the database must check and reserve capacity in the create's own transaction.
//!
//! Every cell builds two nodes over one database (each its own `AppState` and live registry), seeds an
//! owner to a known count, and reads the owner's rows back from the store, so a node's stale registry
//! cannot hide an overshoot. Without a database URL the cells SKIP; under `RESTACT_TEST_REQUIRE_PG` they fail.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::await_holding_lock)]

use std::sync::Arc;

use axum::body::Body;
use axum::http::{header, HeaderMap, Method, Request, StatusCode};
use serde_json::{json, Value};
use tower::ServiceExt;

use crate::app_state::AppState;
use crate::policy::{Policy, Subject};
use crate::registrations::RegState;
use crate::store::RegistrationRecord;
use crate::wasm_exec::{NativeVerbSpec, VerbKind, WasmtimeExecutor};

const TARGET: &str = "pgcap/t:act";
const SECRET: &[u8] = b"pg-cap-tests-secret";
const CAP: usize = 2;
const KINDS: [&str; 2] = ["schedule", "subscription"];

struct Node {
    st: Arc<AppState>,
    pg: crate::pg::PgBackends,
}

fn node(url: &str) -> Node {
    let pg = crate::pg::test_support::connect(url).expect("connect a PostgreSQL test node");
    let exec = WasmtimeExecutor::with_backends(
        pg.store.clone(),
        pg.coordinator.clone(),
        Arc::new(crate::quota::Quotas::from_env()),
        crate::wasm_exec::StoreRole::Server,
    )
    .expect("executor");
    exec.register_native_verb(
        TARGET,
        NativeVerbSpec::new(
            VerbKind::Action,
            Policy {
                owner: "pgcap".to_string(),
                read: vec![Subject::Public],
                execute: vec![Subject::Public],
                write: vec![Subject::Owner],
            },
        ),
        Arc::new(|_ctx| Ok(Vec::new())),
    );
    let bus = exec.event_bus();
    bus.set_transport(pg.event_transport.clone());
    let st = crate::tests::http_tests::mk_state(Arc::new(exec), Some(SECRET.to_vec()), Default::default());
    let mut st = Arc::try_unwrap(st).unwrap_or_else(|_| panic!("state already shared"));
    st.store = pg.store.clone();
    st.coordinator = pg.coordinator.clone();
    st.event_bus = bus;
    st.regs = Arc::new(RegState::new(pg.store.clone(), true, 10, CAP, CAP, 0));
    st.regs.test_clear();
    Node { st: Arc::new(st), pg }
}

fn token(sub: &str) -> String {
    use base64::engine::general_purpose::URL_SAFE_NO_PAD;
    use base64::Engine;
    use hmac::{Hmac, KeyInit, Mac};
    use sha2::Sha256;
    let exp = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs() + 3600;
    let h = URL_SAFE_NO_PAD.encode(r#"{"alg":"HS256","typ":"JWT"}"#);
    let p = URL_SAFE_NO_PAD.encode(format!(r#"{{"sub":"{sub}","exp":{exp}}}"#));
    let mut mac = <Hmac<Sha256>>::new_from_slice(SECRET).unwrap();
    mac.update(format!("{h}.{p}").as_bytes());
    format!("{h}.{p}.{}", URL_SAFE_NO_PAD.encode(mac.finalize().into_bytes()))
}

fn noun(kind: &str) -> &'static str {
    if kind == "schedule" {
        "schedules"
    } else {
        "subscriptions"
    }
}

fn body(kind: &str) -> Value {
    if kind == "schedule" {
        json!({ "target": TARGET, "intervalSeconds": 60 })
    } else {
        json!({ "target": TARGET, "topic": "@host/pgcap" })
    }
}

async fn send(
    st: &Arc<AppState>,
    method: Method,
    uri: &str,
    owner: &str,
    payload: &str,
) -> (StatusCode, HeaderMap, Value) {
    let req = Request::builder()
        .method(method)
        .uri(uri)
        .header("host", "localhost")
        .header("content-type", "application/json")
        .header(header::AUTHORIZATION, format!("Bearer {}", token(owner)))
        .body(Body::from(payload.to_string()))
        .unwrap();
    let resp = crate::build_router(st.clone(), Vec::new()).oneshot(req).await.unwrap();
    let (parts, b) = resp.into_parts();
    let bytes = axum::body::to_bytes(b, usize::MAX).await.unwrap();
    (parts.status, parts.headers, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
}

async fn create(st: &Arc<AppState>, owner: &str, kind: &str) -> (StatusCode, HeaderMap, Value) {
    send(st, Method::POST, &format!("/act/{}", noun(kind)), owner, &body(kind).to_string()).await
}

/// The refusal an owner at its cap has always had: 429, the registered `quota` code, no `Retry-After`.
fn assert_quota_refusal(r: &(StatusCode, HeaderMap, Value), kind: &str) {
    let (s, h, v) = r;
    assert_eq!(*s, StatusCode::TOO_MANY_REQUESTS, "{kind}: {v}");
    assert_eq!(v["restact_code"], "quota", "{kind}: {v}");
    assert!(
        h.get(header::RETRY_AFTER).is_none(),
        "{kind}: a per-owner cap carries no Retry-After, got {:?}",
        h.get(header::RETRY_AFTER)
    );
    assert_eq!(
        v["detail"],
        format!("the per-owner cap of {CAP} {} is reached; delete one first", noun(kind)),
        "{kind}: {v}"
    );
}

/// Rows of `kind` the database holds for `owner`, read through a node's store.
fn rows(n: &Node, owner: &str, kind: &str) -> usize {
    n.pg.store.registrations().unwrap().iter().filter(|r| r.owner == owner && r.kind == kind).count()
}

/// Writes a record behind both nodes' backs and loads it into each live registry, as a reload would.
fn seed(nodes: &[&Node], owner: &str, kind: &str, tag: &str) -> String {
    // Per owner, so cells running at once on one database never overwrite each other's seeded rows.
    let id = format!("t1797-{owner}-{tag}");
    let rec = RegistrationRecord {
        target_owner: None,
        id: id.clone(),
        kind: kind.to_string(),
        owner: owner.to_string(),
        target: TARGET.to_string(),
        interval_seconds: (kind == "schedule").then_some(60),
        topic: (kind == "subscription").then(|| "@host/pgcap".to_string()),
        event: None,
        created_at_unix: 1,
        last_fired_unix: 1,
        grant: None,
        outcome: Default::default(),
    };
    nodes[0].pg.store.put_registration(&rec).unwrap();
    for n in nodes {
        n.st.regs.test_insert(rec.clone());
    }
    id
}

fn cleanup(n: &Node, owner: &str) {
    for r in n.pg.store.registrations().unwrap().into_iter().filter(|r| r.owner == owner) {
        let _ = n.pg.store.delete_registration(&r.id);
    }
}

fn unique(tag: &str) -> String {
    let n = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
    format!("pgcap{tag}{}x{n}", std::process::id())
}

/// Two nodes on the one database, or `None` (SKIP) with no URL configured.
fn two_nodes() -> Option<(Node, Node, std::sync::RwLockReadGuard<'static, ()>, crate::pg::test_support::Scope)> {
    let Some(url) = std::env::var("RESTACT_DATABASE_URL").ok().filter(|u| !u.is_empty()) else {
        assert!(
            std::env::var("RESTACT_TEST_REQUIRE_PG").is_err(),
            "RESTACT_TEST_REQUIRE_PG is set but RESTACT_DATABASE_URL is not"
        );
        return None;
    };
    let shared = crate::tests::grants_tests::PG_SHARED.read().unwrap_or_else(|e| e.into_inner());
    let scope = crate::pg::test_support::scope_for(2, 0);
    Some((node(&url), node(&url), shared, scope))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn pg_reg_cap_stale_peer_cannot_exceed_the_cap() {
    let Some((a, b, _shared, _scope)) = two_nodes() else { return };
    for kind in KINDS {
        let owner = unique(kind);
        seed(&[&a, &b], &owner, kind, "0");
        let first = create(&a.st, &owner, kind).await;
        assert_eq!(first.0, StatusCode::CREATED, "setup: node A's create fits under the cap ({kind}): {}", first.2);
        // Node B was not told of A's create (no reload): its registry still shows cap minus one.
        assert_eq!(
            b.st.regs.snapshot().values().filter(|r| r.owner == owner && r.kind == kind).count(),
            CAP - 1,
            "setup: B's registry is stale"
        );
        let second = create(&b.st, &owner, kind).await;
        let held = rows(&a, &owner, kind);
        cleanup(&a, &owner);
        assert_quota_refusal(&second, kind);
        assert_eq!(held, CAP, "{kind}: the database holds exactly the cap");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn pg_reg_cap_concurrent_creates_on_two_nodes_admit_exactly_one() {
    let Some((a, b, _shared, _scope)) = two_nodes() else { return };
    for kind in KINDS {
        for round in 0..8 {
            let owner = unique(&format!("{kind}r{round}"));
            seed(&[&a, &b], &owner, kind, "0");
            let (sa, sb, o1, o2) = (a.st.clone(), b.st.clone(), owner.clone(), owner.clone());
            let ta = tokio::spawn(async move { create(&sa, &o1, kind).await });
            let tb = tokio::spawn(async move { create(&sb, &o2, kind).await });
            let (ra, rb) = (ta.await.unwrap(), tb.await.unwrap());
            let held = rows(&a, &owner, kind);
            cleanup(&a, &owner);
            let created = [&ra, &rb].iter().filter(|r| r.0 == StatusCode::CREATED).count();
            assert_eq!(created, 1, "{kind} round {round}: exactly one create is admitted: {} / {}", ra.2, rb.2);
            assert_quota_refusal(if ra.0 == StatusCode::CREATED { &rb } else { &ra }, kind);
            assert_eq!(held, CAP, "{kind} round {round}: the database holds exactly the cap");
        }
    }
}

/// Positive control: the cap is per owner and per kind, so neither a full schedule count nor another
/// owner's rows refuse these.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn pg_reg_cap_kinds_and_owners_are_separate_scopes() {
    let Some((a, b, _shared, _scope)) = two_nodes() else { return };
    let (full, other) = (unique("full"), unique("other"));
    seed(&[&a, &b], &full, "schedule", "0");
    seed(&[&a, &b], &full, "schedule", "1");
    for (n, label) in [(&a, "A"), (&b, "B")] {
        let r = create(&n.st, &full, "subscription").await;
        assert_eq!(r.0, StatusCode::CREATED, "node {label}: a full schedule count leaves subscriptions open: {}", r.2);
        let r = create(&n.st, &other, "schedule").await;
        assert_eq!(r.0, StatusCode::CREATED, "node {label}: another owner's schedule count is its own: {}", r.2);
    }
    let held = (rows(&a, &full, "schedule"), rows(&a, &full, "subscription"), rows(&a, &other, "schedule"));
    cleanup(&a, &full);
    cleanup(&a, &other);
    assert_eq!(held, (CAP, 2, 2), "schedules unchanged, one subscription per node, one schedule per node");
}

/// A delete frees a slot: the node that saw it can create again and the database never passes the cap.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn pg_reg_cap_a_delete_frees_capacity() {
    let Some((a, b, _shared, _scope)) = two_nodes() else { return };
    for kind in KINDS {
        let owner = unique(kind);
        seed(&[&a, &b], &owner, kind, "0");
        let made = create(&a.st, &owner, kind).await;
        assert_eq!(made.0, StatusCode::CREATED, "setup: {kind} reaches the cap: {}", made.2);
        let id = made.2["id"].as_str().unwrap().to_string();
        let full = create(&a.st, &owner, kind).await;
        let (s, _, v) = send(&a.st, Method::DELETE, &format!("/act/{}/{id}", noun(kind)), &owner, "").await;
        assert!(s.is_success(), "setup: the delete answers {s}: {v}");
        let after = create(&a.st, &owner, kind).await;
        let held = rows(&b, &owner, kind);
        cleanup(&a, &owner);
        assert_quota_refusal(&full, kind);
        assert_eq!(after.0, StatusCode::CREATED, "{kind}: the node that saw the delete can create: {}", after.2);
        assert_eq!(held, CAP, "{kind}: the database total is the cap, never more");
    }
}

/// The create waits on a peer's held owner lock, then counts the row the peer committed and is refused.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn pg_reg_cap_a_create_waits_on_a_held_owner_lock_and_counts_after_it() {
    let Some(url) = std::env::var("RESTACT_DATABASE_URL").ok().filter(|u| !u.is_empty()) else {
        assert!(
            std::env::var("RESTACT_TEST_REQUIRE_PG").is_err(),
            "RESTACT_TEST_REQUIRE_PG is set but RESTACT_DATABASE_URL is not"
        );
        return;
    };
    let _shared = crate::tests::grants_tests::PG_SHARED.read().unwrap_or_else(|e| e.into_inner());
    let _scope = crate::pg::test_support::scope_for(2, 1);
    let (a, b) = (node(&url), node(&url));
    let mut holder = crate::pg::test_support::raw_connect(&url).await.expect("holder connection");
    for kind in KINDS {
        let owner = unique(kind);
        seed(&[&a, &b], &owner, kind, "0");
        sqlx::query("BEGIN").execute(&mut holder).await.expect("begin");
        sqlx::query("SELECT pg_advisory_xact_lock($1, hashtext($2 || ':' || $3))")
            .bind(0x7265_6763_i32)
            .bind(kind)
            .bind(&owner)
            .execute(&mut holder)
            .await
            .expect("hold the owner's create lock");

        let (sb, ob) = (b.st.clone(), owner.clone());
        let create_b = tokio::spawn(async move { create(&sb, &ob, kind).await });
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        loop {
            let waiting: i64 = sqlx::query_scalar(
                "SELECT count(*) FROM pg_locks WHERE NOT granted AND locktype = 'advisory' AND pg_backend_pid() = ANY(pg_blocking_pids(pid))",
            )
            .fetch_one(&mut holder)
            .await
            .expect("probe");
            if waiting > 0 {
                break;
            }
            assert!(std::time::Instant::now() < deadline, "{kind}: the create never waited on the owner's lock");
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        assert!(!create_b.is_finished(), "{kind}: the create answered while the owner's lock was held");

        // The holder's row fills the cap, as a peer's create that committed first would.
        let rec = json!({
            "id": format!("t1797-held-{owner}"), "kind": kind, "owner": owner, "target": TARGET,
            "created_at_unix": 1, "last_fired_unix": 1,
        });
        sqlx::query("INSERT INTO registrations (id, record, kind, interval_seconds, last_fired_unix) VALUES ($1, $2, $3, NULL, 1)")
            .bind(format!("t1797-held-{owner}"))
            .bind(&rec)
            .bind(kind)
            .execute(&mut holder)
            .await
            .expect("the peer's row");
        sqlx::query("COMMIT").execute(&mut holder).await.expect("commit");

        let refused = tokio::time::timeout(std::time::Duration::from_secs(30), create_b)
            .await
            .expect("the create finishes")
            .expect("task");
        let held = rows(&a, &owner, kind);
        cleanup(&a, &owner);
        assert_quota_refusal(&refused, kind);
        assert_eq!(held, CAP, "{kind}: the database holds exactly the cap");
    }
}

/// Another node's create holds the owner's advisory lock, so this node's create waits inside the store.
/// The schedule loop and unrelated requests must not wait with it, and the create must still land and
/// leave the cap intact once the lock frees.
#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn pg_reg_snapshot_loops_and_requests_run_while_a_create_waits_on_the_owner_lock() {
    const PROBE: std::time::Duration = std::time::Duration::from_secs(3);
    const FALLBACK: std::time::Duration = std::time::Duration::from_secs(4);
    let Some(url) = std::env::var("RESTACT_DATABASE_URL").ok().filter(|u| !u.is_empty()) else {
        assert!(
            std::env::var("RESTACT_TEST_REQUIRE_PG").is_err(),
            "RESTACT_TEST_REQUIRE_PG is set but RESTACT_DATABASE_URL is not"
        );
        return;
    };
    let _shared = crate::tests::grants_tests::PG_SHARED.read().unwrap_or_else(|e| e.into_inner());
    let _scope = crate::pg::test_support::scope_for(1, 1);
    let a = node(&url);
    let mut holder = crate::pg::test_support::raw_connect(&url).await.expect("holder connection");
    let owner = unique("snap");

    // One schedule first, so the parked create is the one that reaches the cap.
    let first = create(&a.st, &owner, "schedule").await;
    assert_eq!(first.0, StatusCode::CREATED, "setup: the first schedule fits: {}", first.2);

    // The holder stands in for another node's create: the same lock class and key expression as
    // `create_registration` in pg/store.rs (REG_CREATE_LOCK_CLASS), held in an open transaction.
    sqlx::query("BEGIN").execute(&mut holder).await.expect("begin");
    sqlx::query("SELECT pg_advisory_xact_lock($1, hashtext($2 || ':' || $3))")
        .bind(0x7265_6763_i32)
        .bind("schedule")
        .bind(&owner)
        .execute(&mut holder)
        .await
        .expect("hold the owner's create lock");
    let holder_pid: i32 =
        sqlx::query_scalar("SELECT pg_backend_pid()").fetch_one(&mut holder).await.expect("holder pid");

    let (sa, oa) = (a.st.clone(), owner.clone());
    let create_a = tokio::spawn(async move { create(&sa, &oa, "schedule").await });
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    loop {
        let waiting: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM pg_locks WHERE NOT granted AND locktype = 'advisory' AND pg_backend_pid() = ANY(pg_blocking_pids(pid))",
        )
        .fetch_one(&mut holder)
        .await
        .expect("probe");
        if waiting > 0 {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the create never waited on the owner's lock (the intercept did not fire)"
        );
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }

    // A reader parked behind the waiting create stops the one runtime worker, and with it every timer, so
    // a thread ends the hold after FALLBACK instead of letting a red run hang. It uses its own connection
    // (the failure path only) and kills the holder's backend, which frees the lock.
    let (cancel, cancelled) = std::sync::mpsc::channel::<()>();
    let fallback = {
        let url = url.clone();
        std::thread::spawn(move || {
            if cancelled.recv_timeout(FALLBACK) != Err(std::sync::mpsc::RecvTimeoutError::Timeout) {
                return false;
            }
            let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().expect("fallback runtime");
            rt.block_on(async {
                let mut c = crate::pg::test_support::raw_connect(&url).await.expect("fallback connection");
                sqlx::query("SELECT pg_terminate_backend($1)")
                    .bind(holder_pid)
                    .execute(&mut c)
                    .await
                    .expect("terminate the holder");
            });
            true
        })
    };

    let sa = a.st.clone();
    let (swept, sweep_took) = timed(async move { super::fire_due_schedules(&sa, 0).await as i64 }).await;
    let (sa, ow) = (a.st.clone(), owner.clone());
    let (health, health_took) =
        timed(async move { send(&sa, Method::GET, "/healthz", &ow, "").await.0.as_u16() as i64 }).await;
    let still_waiting = !create_a.is_finished();

    let _ = cancel.send(());
    let fell_back = fallback.join().expect("fallback thread");
    if !fell_back {
        sqlx::query("ROLLBACK").execute(&mut holder).await.expect("release the owner's lock");
    }
    let created = tokio::time::timeout(std::time::Duration::from_secs(30), create_a)
        .await
        .expect("the create finishes after the lock frees")
        .expect("task");
    let over = create(&a.st, &owner, "schedule").await;
    let held = rows(&a, &owner, "schedule");
    cleanup(&a, &owner);

    assert!(sweep_took < PROBE, "the schedule sweep took {sweep_took:?} while a create waited on the owner's advisory lock (it waited for the create's store write)");
    assert!(
        health_took < PROBE,
        "GET /healthz took {health_took:?} while a create waited on the owner's advisory lock"
    );
    assert!(
        !fell_back && still_waiting,
        "the create was not waiting when the probes finished (fell back: {fell_back})"
    );
    assert_eq!(swept, 0, "nothing was due");
    assert_eq!(health, 200, "/healthz answers 200");
    assert_eq!(created.0, StatusCode::CREATED, "the create lands once the lock frees: {}", created.2);
    assert_quota_refusal(&over, "schedule");
    assert_eq!(held, CAP, "the database holds exactly the cap");
}

/// Runs `fut` as its own task and reports how long it took.
async fn timed<T: Send + 'static>(
    fut: impl std::future::Future<Output = T> + Send + 'static,
) -> (T, std::time::Duration) {
    let t = std::time::Instant::now();
    let out = tokio::spawn(fut).await.expect("probe task");
    (out, t.elapsed())
}
