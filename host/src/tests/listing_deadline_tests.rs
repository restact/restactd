//! A listing's scan ends at the request's deadline, over `GET /act` and the `/mcp` tool: the answer is the request
//! timeout's, the store is left alone after it, and the read permit comes back. The router here has no timeout layer,
//! so the deadline reaches the handler only as the extension that layer sets.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use serde_json::{json, Value};
use tower::ServiceExt;

use crate::app_state::AppState;
use crate::compile_cache::sched::RequestDeadline;
use crate::store::{Attrs, Store};
use crate::tests::fault_store_tests::FaultStore;
use crate::tests::grants_tests::{backends, uniq};
use crate::wasm_exec::WasmtimeExecutor;

const ROWS: usize = 40;

struct Fx {
    st: Arc<AppState>,
    fault: Arc<FaultStore>,
    root: String,
}

/// `ROWS` rows, each under its own never-stored parent, so judging one reads that parent. `anonymous` owns them, so anyone reads them.
fn fx(store: Arc<dyn Store>) -> Fx {
    let fault = FaultStore::new(store);
    let dynamic: Arc<dyn Store> = fault.clone();
    let mut exec = WasmtimeExecutor::new(dynamic.clone()).expect("executor");
    exec.set_policy_inheritance(true);
    let st = crate::tests::http_tests::mk_state(Arc::new(exec), None, Default::default());
    let mut st = Arc::try_unwrap(st).unwrap_or_else(|_| panic!("state already shared"));
    st.mcp_enabled = true;
    st.store = dynamic.clone();
    let root: String = uniq("ld").chars().filter(char::is_ascii_alphanumeric).collect::<String>().to_lowercase();
    for i in 0..ROWS {
        let mut a = Attrs::new();
        a.insert("$owner".into(), json!("anonymous"));
        a.insert("v".into(), json!("x"));
        dynamic.put_attrs(&format!("{root}/g{i:02}/x"), &a).expect("seed");
    }
    Fx { st: Arc::new(st), fault, root }
}

/// The parents judged so far; the first one is held until `deadline` has passed.
fn hold_past(fx: &Fx, deadline: Instant) -> Arc<Mutex<usize>> {
    let reads = Arc::new(Mutex::new(0usize));
    let (count, fault, root) = (reads.clone(), Arc::downgrade(&fx.fault), format!("{}/g", fx.root));
    fx.fault.on_each_get_attrs(Some(Arc::new(move || {
        let Some(fault) = fault.upgrade() else { return };
        let Some(path) = fault.get_attrs_log().pop() else { return };
        if path.starts_with(&root) && !path.ends_with("/x") {
            let mut n = count.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            *n += 1;
            if *n == 1 {
                std::thread::sleep(deadline.saturating_duration_since(Instant::now()) + Duration::from_millis(50));
            }
        }
    })));
    reads
}

fn get_listing(root: &str) -> Request<Body> {
    Request::builder().uri(format!("/act?prefix={root}/&pageSize=100")).body(Body::empty()).expect("request")
}

fn mcp_listing(root: &str) -> Request<Body> {
    let call = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
        "params": {"name": "list_objects", "arguments": {"prefix": format!("{root}/"), "pageSize": 100}}});
    Request::builder()
        .method("POST")
        .uri("/mcp")
        .header(header::HOST, "localhost")
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::ACCEPT, "application/json, text/event-stream")
        .header("mcp-protocol-version", "2025-11-25")
        .body(Body::from(call.to_string()))
        .expect("request")
}

async fn send(st: &Arc<AppState>, request: Request<Body>) -> (StatusCode, String) {
    let resp = crate::grants::test_router(st).oneshot(request).await.expect("response");
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.expect("body");
    (status, String::from_utf8_lossy(&bytes).into_owned())
}

type Build = fn(&str) -> Request<Body>;

/// Run one listing whose deadline passes while its first parent is read; returns the answer and the parents read.
async fn past_deadline(fx: &Fx, build: Build) -> (StatusCode, String, usize) {
    let permits = fx.st.read_limiter.available();
    let deadline = Instant::now() + Duration::from_millis(500);
    let reads = hold_past(fx, deadline);
    let mut request = build(&fx.root);
    request.extensions_mut().insert(RequestDeadline(deadline));
    let (status, body) = send(&fx.st, request).await;
    fx.fault.on_each_get_attrs(None);
    let reads = *reads.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    assert!(reads >= 1, "no parent was read, so nothing was held: {status} {body}");
    assert_eq!(fx.st.read_limiter.available(), permits, "the read permit is back");
    (status, body, reads)
}

#[tokio::test(flavor = "multi_thread")]
async fn a_listing_stops_at_the_request_deadline() {
    for b in backends() {
        let fx = fx(b.store.clone());
        let (status, body, reads) = past_deadline(&fx, get_listing).await;
        assert_eq!(reads, 1, "{}: rows were judged after the deadline ({status})", b.name);
        assert_eq!(status, StatusCode::GATEWAY_TIMEOUT, "{}", b.name);
        let body: Value = serde_json::from_str(&body).expect("a problem");
        assert_eq!(
            (body["restact_code"].as_str(), body["detail"].as_str()),
            (Some("timeout"), Some("request exceeded the deadline")),
            "{}",
            b.name
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn the_mcp_listing_stops_at_the_request_deadline() {
    for b in backends() {
        let fx = fx(b.store.clone());
        let (status, body, reads) = past_deadline(&fx, mcp_listing).await;
        assert_eq!(reads, 1, "{}: rows were judged after the deadline ({status})", b.name);
        assert!(body.contains("request exceeded the deadline"), "{}: {status} {body}", b.name);
    }
}

/// With no deadline the same listings finish.
#[tokio::test(flavor = "multi_thread")]
async fn a_listing_with_no_deadline_finishes() {
    for b in backends() {
        let fx = fx(b.store.clone());
        for (what, build) in [("GET /act", get_listing as Build), ("/mcp", mcp_listing)] {
            let (status, body) = send(&fx.st, build(&fx.root)).await;
            assert_eq!(status, StatusCode::OK, "{} {what}: {body}", b.name);
            assert!(body.contains("g39/x"), "{} {what}: the last row is listed", b.name);
        }
    }
}
