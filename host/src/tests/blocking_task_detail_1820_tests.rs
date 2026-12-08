//! A blocking task that dies (a panic inside the store call a handler hops to) must not hand its
//! failure text to the client: the problem detail is fixed, the status and code are the handler's own
//! `500 internal`, and the failure goes to a tracing event. One cell per handler family. The panic
//! message carries a marker, so a response that formats the `JoinError` into its detail names it.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use serde_json::{json, Value};
use tower::ServiceExt;

use crate::app_state::AppState;
use crate::tests::fault_store_tests::FaultStore;
use crate::tests::read_limiter_tests::built;

const SECRET: &[u8] = b"read-limiter-secret";
const PROTOCOL: &str = "2025-11-25";
/// What the injected panic says; `JoinError`'s Display carries both of these.
const LEAKS: &[&str] = &["INJECTED-PANIC-SECRET", "panicked", "JoinError"];

fn mint(sub: &str) -> String {
    crate::auth::mint_hs256(&json!({"sub": sub, "exp": 9_999_999_999u64}), SECRET)
}

/// An open host (or an HS256 one) over the fault store, with `doc`, `acl` and a deployed `gate:run`.
fn host(authed: bool) -> (Arc<AppState>, Arc<FaultStore>) {
    let (st, store) = built(authed, 64, None, Duration::from_millis(50));
    // The management plane and the registrations read their own store handles; point them at the fault store.
    let mut inner = Arc::try_unwrap(st).unwrap_or_else(|_| panic!("state already shared"));
    inner.store = store.clone();
    inner.regs = Arc::new(crate::registrations::RegState::new(store.clone(), true, 10, 32, 32, 1000));
    (Arc::new(inner), store)
}

struct Out {
    status: StatusCode,
    body: String,
}

async fn send(st: &Arc<AppState>, method: &str, uri: &str, who: Option<&str>, ctype: Option<&str>, body: &str) -> Out {
    let mut b = Request::builder().method(method).uri(uri).header(header::HOST, "localhost");
    if let Some(w) = who {
        b = b.header(header::AUTHORIZATION, format!("Bearer {}", mint(w)));
    }
    if let Some(c) = ctype {
        b = b.header(header::CONTENT_TYPE, c);
    }
    let resp = crate::build_router(st.clone(), Vec::new()).oneshot(b.body(Body::from(body.to_string())).unwrap()).await.unwrap();
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    Out { status, body: String::from_utf8_lossy(&bytes).to_string() }
}

/// The failed task answers `500 internal` with a detail that names no failure text, and the fault fired.
fn assert_fixed(what: &str, o: &Out, store: &FaultStore) {
    assert!(store.injected() >= 1, "{what}: the injected panic never fired, so this proves nothing");
    assert_eq!(o.status, StatusCode::INTERNAL_SERVER_ERROR, "{what}: status changed: {}", o.body);
    let v: Value = serde_json::from_str(&o.body).unwrap_or(Value::Null);
    assert_eq!(v["restact_code"], "internal", "{what}: code changed: {}", o.body);
    for leak in LEAKS {
        assert!(!o.body.contains(leak), "{what}: the failed task's text ({leak}) reached the client: {}", o.body);
    }
    assert!(v["detail"].as_str().is_some_and(|d| !d.is_empty()), "{what}: the problem keeps a detail: {}", o.body);
}

// ---- discovery and openapi -------------------------------------------------------------------

#[tokio::test(flavor = "current_thread")]
async fn discovery_task_failure_carries_no_failure_text() {
    let (st, store) = host(false);
    store.panic_on_faults();
    store.fail_get_attrs("acl");
    let o = send(&st, "GET", "/.well-known/restact", None, None, "").await;
    assert_fixed("discovery", &o, &store);
}

#[tokio::test(flavor = "current_thread")]
async fn openapi_task_failure_carries_no_failure_text() {
    let (st, store) = host(false);
    store.panic_on_faults();
    store.fail_get_attrs("acl");
    let o = send(&st, "GET", "/openapi.json", None, None, "").await;
    assert_fixed("openapi", &o, &store);
}

// ---- dispatch and the data plane -------------------------------------------------------------

#[tokio::test(flavor = "current_thread")]
async fn object_listing_task_failure_carries_no_failure_text() {
    let (st, store) = host(false);
    store.panic_on_faults();
    store.fail_query();
    let o = send(&st, "GET", "/v1", None, None, "").await;
    assert_fixed("GET /v1", &o, &store);
}

#[tokio::test(flavor = "current_thread")]
async fn meta_task_failure_carries_no_failure_text() {
    let (st, store) = host(false);
    store.panic_on_faults();
    store.fail_get_attrs("doc");
    let o = send(&st, "GET", "/v1/doc?meta=policy", None, None, "").await;
    assert_fixed("?meta", &o, &store);
}

#[tokio::test(flavor = "current_thread")]
async fn data_plane_task_failure_carries_no_failure_text() {
    let (st, store) = host(true);
    store.panic_on_faults();
    store.fail_get_attrs("doc");
    let o = send(&st, "PUT", "/v1/doc", Some("alice"), Some("application/json"), r#"{"k":"w"}"#).await;
    assert_fixed("data-plane PUT", &o, &store);
}

#[tokio::test(flavor = "current_thread")]
async fn management_task_failure_carries_no_failure_text() {
    let (st, store) = host(true);
    store.panic_on_faults();
    store.fail_deployments();
    let o = send(&st, "PUT", "/v1/gate:run/policy", Some("alice"), Some("application/json"), r#"{"read":["public"]}"#).await;
    assert_fixed("management property write", &o, &store);
}

// ---- management deploy -----------------------------------------------------------------------

#[tokio::test(flavor = "current_thread")]
async fn deploy_task_failure_carries_no_failure_text() {
    let (st, store) = host(true);
    store.panic_on_faults();
    store.fail_put_deployment();
    let wasm = crate::tests::link_at_deploy_tests::verb_component("");
    let resp = crate::build_router(st.clone(), Vec::new())
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/modules?verb=newobj:run&kind=action")
                .header(header::HOST, "localhost")
                .header(header::AUTHORIZATION, format!("Bearer {}", mint("alice")))
                .header(header::CONTENT_TYPE, "application/wasm")
                .body(Body::from(wasm))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = resp.status();
    let body = String::from_utf8_lossy(&axum::body::to_bytes(resp.into_body(), usize::MAX).await.unwrap()).to_string();
    assert!(store.injected() >= 1, "the injected panic never fired: {status} {body}");
    for leak in LEAKS {
        assert!(!body.contains(leak), "deploy: the failed task's text ({leak}) reached the client: {status} {body}");
    }
    assert!(status.is_server_error(), "deploy keeps its server-error status: {status} {body}");
}

// ---- the MCP facet ---------------------------------------------------------------------------

async fn mcp_tool(st: &Arc<AppState>, name: &str, arguments: Value) -> (StatusCode, String) {
    let body = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": name, "arguments": arguments}});
    let req = Request::builder()
        .method("POST")
        .uri("/mcp")
        .header(header::HOST, "localhost")
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::ACCEPT, "application/json, text/event-stream")
        .header("mcp-protocol-version", PROTOCOL)
        .body(Body::from(serde_json::to_vec(&body).unwrap()))
        .unwrap();
    let resp = crate::build_router(st.clone(), Vec::new()).oneshot(req).await.unwrap();
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    (status, String::from_utf8_lossy(&bytes).to_string())
}

fn assert_tool_failed_without_text(what: &str, store: &FaultStore, (status, body): &(StatusCode, String)) {
    assert!(store.injected() >= 1, "{what}: the injected panic never fired, so this proves nothing");
    for leak in LEAKS {
        assert!(!body.contains(leak), "{what}: the failed task's text ({leak}) reached the client: {status} {body}");
    }
    let v: Value = serde_json::from_str(body).unwrap_or(Value::Null);
    assert!(
        !v["error"].is_null() || v["result"]["isError"] == true || !status.is_success(),
        "{what}: a failed task must still read as a failure: {status} {body}"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn mcp_list_verbs_task_failure_carries_no_failure_text() {
    let (st, store) = host(false);
    store.panic_on_faults();
    store.fail_get_attrs("acl");
    let r = mcp_tool(&st, "list_verbs", json!({})).await;
    assert_tool_failed_without_text("list_verbs", &store, &r);
}

#[tokio::test(flavor = "current_thread")]
async fn mcp_list_objects_task_failure_carries_no_failure_text() {
    let (st, store) = host(false);
    store.panic_on_faults();
    store.fail_query();
    let r = mcp_tool(&st, "list_objects", json!({})).await;
    assert_tool_failed_without_text("list_objects", &store, &r);
}

#[tokio::test(flavor = "current_thread")]
async fn mcp_get_object_task_failure_carries_no_failure_text() {
    let (st, store) = host(false);
    store.panic_on_faults();
    store.fail_get_attrs("doc");
    let r = mcp_tool(&st, "get_object", json!({"path": "doc"})).await;
    assert_tool_failed_without_text("get_object", &store, &r);
}

// ---- event streams ---------------------------------------------------------------------------

async fn subscribe(st: &Arc<AppState>) -> Out {
    let req = Request::builder()
        .method("GET")
        .uri("/v1/doc")
        .header(header::HOST, "localhost")
        .header(header::ACCEPT, "text/event-stream")
        .body(Body::empty())
        .unwrap();
    let resp = crate::build_router(st.clone(), Vec::new()).oneshot(req).await.unwrap();
    let status = resp.status();
    if status.is_success() {
        return Out { status, body: String::new() };
    }
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    Out { status, body: String::from_utf8_lossy(&bytes).to_string() }
}

#[tokio::test(flavor = "current_thread")]
async fn sse_subscribe_gate_task_failure_carries_no_failure_text() {
    let (st, store) = host(false);
    store.panic_on_faults();
    store.fail_get_attrs("doc");
    let o = subscribe(&st).await;
    assert_fixed("subscribe gate", &o, &store);
}

/// The floor read is the second gate read of the subscribe; the first passes.
#[tokio::test(flavor = "current_thread")]
async fn sse_subscribe_floor_task_failure_carries_no_failure_text() {
    let (st, store) = host(false);
    store.panic_on_faults();
    store.fail_get_attrs_nth("doc", 2);
    let o = subscribe(&st).await;
    assert_fixed("subscribe floor", &o, &store);
}

/// sse.rs hops the event bus's `subscribe_live` and `subscribe_subtree_live`, which no store fault
/// reaches. The implementer adds a test-only fault on `EventBus` (a one-shot panic in
/// `subscribe_live` and one in `subscribe_subtree_live`, counted so a test asserts it fired), then
/// replaces this body with one cell per hop that calls `assert_fixed`.
#[tokio::test(flavor = "current_thread")]
#[ignore = "no seam: the event bus has no panic injection; see the doc comment"]
async fn sse_bus_hop_task_failures_carry_no_failure_text() {
    panic!("needs EventBus::panic_next_subscribe_live / panic_next_subscribe_subtree_live (test-only)");
}

// ---- admin -----------------------------------------------------------------------------------

#[tokio::test(flavor = "current_thread")]
async fn admin_reset_task_failure_carries_no_failure_text() {
    let (st, store) = host(true);
    let mut inner = Arc::try_unwrap(st).unwrap_or_else(|_| panic!("state already shared"));
    inner.reset_policy = Some(crate::policy::parse_subjects(&["sub:ops".to_string()]));
    let st = Arc::new(inner);
    store.panic_on_faults();
    store.fail_wipe();
    let o = send(&st, "POST", "/admin/reset", Some("ops"), None, "").await;
    assert_fixed("admin reset", &o, &store);
}

/// `admin_reown` catches the worker's panic inside the task, so its hop fails only when the task is
/// cancelled, which no test can provoke without a seam. The implementer adds a test-only way to abort
/// the reown task (for example a gate the reown closure parks on, plus a handle to abort it) and
/// replaces this body with a cell that calls `assert_fixed` on the `/admin/reown` answer.
#[tokio::test(flavor = "current_thread")]
#[ignore = "no seam: the reown task catches panics itself; see the doc comment"]
async fn admin_reown_task_failure_carries_no_failure_text() {
    panic!("needs a test-only abort of the reown blocking task");
}

// ---- registrations ---------------------------------------------------------------------------

#[tokio::test(flavor = "current_thread")]
async fn registration_create_task_failure_carries_no_failure_text() {
    let (st, store) = host(true);
    store.panic_on_faults();
    store.fail_create_registration();
    let o = send(&st, "POST", "/v1/schedules", Some("alice"), Some("application/json"), &json!({"target": "gate:run", "intervalSeconds": 10}).to_string()).await;
    assert!(store.injected() >= 1, "the injected panic never fired: {} {}", o.status, o.body);
    for leak in LEAKS {
        assert!(!o.body.contains(leak), "registration create: the failed task's text ({leak}) reached the client: {} {}", o.status, o.body);
    }
    assert!(o.status.is_server_error(), "registration create keeps its server-error status: {} {}", o.status, o.body);
}

#[tokio::test(flavor = "current_thread")]
async fn registration_delete_task_failure_carries_no_failure_text() {
    let (st, store) = host(true);
    let made = send(&st, "POST", "/v1/schedules", Some("alice"), Some("application/json"), &json!({"target": "gate:run", "intervalSeconds": 10}).to_string()).await;
    assert_eq!(made.status, StatusCode::CREATED, "setup: {}", made.body);
    let id = serde_json::from_str::<Value>(&made.body).unwrap()["id"].as_str().expect("the created schedule's id").to_string();
    store.panic_on_faults();
    store.fail_delete_registration();
    let o = send(&st, "DELETE", &format!("/v1/schedules/{id}"), Some("alice"), None, "").await;
    assert!(store.injected() >= 1, "the injected panic never fired: {} {}", o.status, o.body);
    for leak in LEAKS {
        assert!(!o.body.contains(leak), "registration delete: the failed task's text ({leak}) reached the client: {} {}", o.status, o.body);
    }
    assert!(o.status.is_server_error(), "registration delete keeps its server-error status: {} {}", o.status, o.body);
}

// ---- edge authentication ---------------------------------------------------------------------

/// edge_auth.rs hops the OIDC verifier (`verify_cached`) and the delegated grant lookup
/// (`store.grant`). The grant lookup is reachable once `FaultStore` gains a `grant` fault that trips
/// like the others and a test mints a delegated token over a live grant (see delegation_edge_tests.rs);
/// the OIDC hop needs a verifier whose key lookup panics. The implementer adds both seams and replaces
/// this body with a cell per hop that calls `assert_fixed` on the `401`-or-`500` answer.
#[tokio::test(flavor = "current_thread")]
#[ignore = "no seam: FaultStore wraps no grant fault and no OIDC verifier panics; see the doc comment"]
async fn edge_auth_task_failure_carries_no_failure_text() {
    panic!("needs FaultStore::grant fault and an OIDC verifier that panics in verify_cached");
}
