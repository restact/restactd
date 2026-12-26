//! A delete that commits between a subscription event's deletion check and its cross-node claim (PostgreSQL).
//!
//! The test holds the subscription's cursor row, which the claim locks before it reads the log, so the claim waits
//! behind the delete the test commits from the holding transaction. A claim that reads the log only after it
//! holds the cursor rows sees that delete once the lock frees.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::await_holding_lock)]

use std::sync::{Arc, Mutex};

use axum::body::Body;
use axum::http::{Method, Request, StatusCode};
use serde_json::{json, Value};
use tower::ServiceExt;

use crate::app_state::AppState;
use crate::policy::{Policy, Subject};
use crate::registrations::RegState;
use crate::wasm_exec::{NativeVerbSpec, VerbKind, WasmtimeExecutor};

const TARGET: &str = "claimrace/tick:act";

struct Node {
    st: Arc<AppState>,
    inputs: Arc<Mutex<Vec<Value>>>,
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
    let inputs: Arc<Mutex<Vec<Value>>> = Default::default();
    let sink = inputs.clone();
    exec.register_native_verb(
        TARGET,
        NativeVerbSpec::new(
            VerbKind::Action,
            Policy {
                owner: "claimrace".to_string(),
                read: vec![Subject::Public],
                execute: vec![Subject::Public],
                write: vec![Subject::Owner],
            },
        ),
        Arc::new(move |ctx| {
            sink.lock().unwrap().push(serde_json::from_slice(ctx.input()).unwrap_or(Value::Null));
            Ok(Vec::new())
        }),
    );
    let bus = exec.event_bus();
    bus.set_transport(pg.event_transport.clone());
    let st = crate::tests::http_tests::mk_state(Arc::new(exec), None, Default::default());
    let mut st = Arc::try_unwrap(st).unwrap_or_else(|_| panic!("state already shared"));
    st.store = pg.store.clone();
    st.coordinator = pg.coordinator.clone();
    st.event_bus = bus;
    st.regs = Arc::new(RegState::new(pg.store.clone(), true, 10, 32, 32, 0));
    st.regs.test_clear();
    Node { st: Arc::new(st), inputs, pg }
}

async fn http(st: &Arc<AppState>, method: Method, uri: &str, body: &str) -> (StatusCode, Value) {
    let req = Request::builder()
        .method(method)
        .uri(uri)
        .header("host", "localhost")
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
        .unwrap();
    let resp = crate::build_router(st.clone(), Vec::new()).oneshot(req).await.unwrap();
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    (status, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
}

/// Delivers an event published before the delete while the claim waits on the held cursor row; with
/// `commit_delete` the holding transaction commits an `onDelete` of the topic first. Returns the number of
/// deliveries and the target's recorded inputs, or `None` with no database configured.
async fn deliver_behind_a_held_cursor(commit_delete: bool) -> Option<(usize, usize)> {
    let Some(url) = std::env::var("RESTACT_DATABASE_URL").ok().filter(|u| !u.is_empty()) else {
        assert!(
            std::env::var("RESTACT_TEST_REQUIRE_PG").is_err(),
            "RESTACT_TEST_REQUIRE_PG is set but RESTACT_DATABASE_URL is not"
        );
        return None;
    };
    let _shared = crate::tests::grants_tests::PG_SHARED.read().unwrap_or_else(|e| e.into_inner());
    let _scope = crate::pg::test_support::scope_for(1, 1);
    let n = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
    // A host topic has no backing object, so no read gate stands between the event and the claim.
    let topic = format!("@host/claimrace{}x{n}", std::process::id());
    let fx = node(&url);
    let (s, b) = http(
        &fx.st,
        Method::POST,
        "/act/subscriptions",
        &json!({"target": TARGET, "topic": topic, "event": "onChange"}).to_string(),
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{b}");
    let id = b["id"].as_str().unwrap().to_string();
    let earlier = crate::events::EventTransport::publish(&*fx.pg.event_transport, &topic, "onChange", "{}", None);
    assert!(earlier > 0, "setup: the event is in the log above the subscription's cursor");

    let mut holder = crate::pg::test_support::raw_connect(&url).await.expect("holder connection");
    sqlx::query("BEGIN").execute(&mut holder).await.expect("begin");
    let held: Option<String> =
        sqlx::query_scalar("SELECT sub_id FROM subscription_cursors WHERE sub_id = $1 FOR UPDATE")
            .bind(&id)
            .fetch_optional(&mut holder)
            .await
            .expect("lock the cursor");
    assert!(held.is_some(), "setup: the subscription has a cursor row to hold");

    let ev = crate::events::Event {
        seq: earlier,
        topic: topic.clone(),
        name: "onChange".into(),
        data: "{}".into(),
        ..Default::default()
    };
    let st = fx.st.clone();
    let delivery = tokio::spawn(async move { crate::registrations::deliver_event(&st, &ev).await });
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    loop {
        let waiting: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM pg_locks WHERE NOT granted AND pg_backend_pid() = ANY(pg_blocking_pids(pid))",
        )
        .fetch_one(&mut holder)
        .await
        .expect("probe");
        if waiting > 0 {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the claim never waited on the cursor row (the intercept did not fire)"
        );
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    if commit_delete {
        sqlx::query("SELECT restact_event_append($1, 'onDelete', '{}', 0, 70, sha256(convert_to($1, 'UTF8')), 1073741824, 100000, '[]')")
            .bind(&topic)
            .execute(&mut holder)
            .await
            .expect("the delete commits behind the claim's check");
    }
    sqlx::query("COMMIT").execute(&mut holder).await.expect("commit");
    let delivered = tokio::time::timeout(std::time::Duration::from_secs(30), delivery)
        .await
        .expect("the delivery finishes")
        .expect("task");
    fx.st.regs.firings_idle().await;
    let ran = fx.inputs.lock().unwrap().len();
    // Leave the shared database as found.
    let _ = http(&fx.st, Method::DELETE, &format!("/act/subscriptions/{id}"), "").await;
    Some((delivered, ran))
}

/// The check said "not deleted" and a delete then committed before the claim: the event belongs to the deleted
/// incarnation and must be decided without delivery.
#[tokio::test(flavor = "multi_thread")]
async fn an_event_is_not_delivered_when_a_delete_commits_between_the_check_and_the_claim() {
    let Some((delivered, ran)) = deliver_behind_a_held_cursor(true).await else { return };
    assert_eq!(delivered, 0, "the claim delivered an event from before the delete");
    assert_eq!(ran, 0, "the target ran for an event from before the delete");
}

/// Control: the same held claim with no delete behind it delivers once.
#[tokio::test(flavor = "multi_thread")]
async fn a_delayed_claim_with_no_delete_delivers_once() {
    let Some((delivered, ran)) = deliver_behind_a_held_cursor(false).await else { return };
    assert_eq!((delivered, ran), (1, 1));
}

/// A subscription event that the shared log's deletion term refuses is logged `reason=pre-delete` once across
/// the cluster, by the node whose claim advanced the cursor, and is delivered by neither node. The delete is
/// appended behind both buses, so only the shared-log term can decide it.
#[tokio::test(flavor = "multi_thread")]
async fn a_pre_delete_skip_is_logged_once_across_two_nodes() {
    use tracing_subscriber::layer::SubscriberExt as _;
    let Some(url) = std::env::var("RESTACT_DATABASE_URL").ok().filter(|u| !u.is_empty()) else {
        assert!(
            std::env::var("RESTACT_TEST_REQUIRE_PG").is_err(),
            "RESTACT_TEST_REQUIRE_PG is set but RESTACT_DATABASE_URL is not"
        );
        return;
    };
    let _shared = crate::tests::grants_tests::PG_SHARED.read().unwrap_or_else(|e| e.into_inner());
    let _scope = crate::pg::test_support::scope_for(2, 1);
    let n = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
    let topic = format!("@host/predel{}x{n}", std::process::id());
    let (a, b) = (node(&url), node(&url));
    let (s, body) = http(
        &a.st,
        Method::POST,
        "/act/subscriptions",
        &json!({"target": TARGET, "topic": topic, "event": "onChange"}).to_string(),
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{body}");
    let id = body["id"].as_str().unwrap().to_string();
    let rec = a.st.regs.snapshot().get(&id).cloned().expect("node A holds the registration");
    b.st.regs.test_insert((*rec).clone());

    let earlier = crate::events::EventTransport::publish(&*a.pg.event_transport, &topic, "onChange", "{}", None);
    let mut c = crate::pg::test_support::raw_connect(&url).await.expect("connection");
    sqlx::query("SELECT restact_event_append($1, 'onDelete', '{}', 0, 70, sha256(convert_to($1, 'UTF8')), 1073741824, 100000, '[]')")
        .bind(&topic)
        .execute(&mut c)
        .await
        .expect("the delete lands in the shared log, behind both buses");
    assert!(
        a.st.event_bus.deleted_after_in_log(&topic, earlier) && b.st.event_bus.deleted_after_in_log(&topic, earlier),
        "setup: both nodes see the delete after the event in the shared log"
    );
    assert!(
        a.st.event_bus
            .live_floor_refusal(&crate::events::Event { seq: earlier, topic: topic.clone(), ..Default::default() }, 0)
            .is_none(),
        "setup: node A's bus has not seen the delete"
    );

    let layer = crate::telemetry::test_capture::CaptureLayer::new();
    let _g = tracing::subscriber::set_default(tracing_subscriber::registry().with(layer.clone()));
    tracing::callsite::rebuild_interest_cache();
    let ev = crate::events::Event {
        seq: earlier,
        topic: topic.clone(),
        name: "onChange".into(),
        data: "{}".into(),
        ..Default::default()
    };
    let delivered =
        crate::registrations::deliver_event(&a.st, &ev).await + crate::registrations::deliver_event(&b.st, &ev).await;
    a.st.regs.firings_idle().await;
    b.st.regs.firings_idle().await;
    let lines: Vec<String> = layer
        .events()
        .iter()
        .filter_map(|e| e.fields.get("message").cloned())
        .filter(|m| m.contains("delivery skipped by the read gate"))
        .collect();
    let _ = http(&a.st, Method::DELETE, &format!("/act/subscriptions/{id}"), "").await;
    assert_eq!(delivered, 0, "an event from before the delete is delivered by neither node");
    assert_eq!(a.inputs.lock().unwrap().len() + b.inputs.lock().unwrap().len(), 0, "the target never ran");
    assert_eq!(lines.len(), 1, "exactly one node logs the skip: {lines:?}");
    assert!(lines[0].contains("reason=pre-delete") && lines[0].contains(&format!("seq={earlier}")), "{lines:?}");
}
