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

/// The bus hops (`subscribe_live`, `subscribe_subtree_live`) no store fault reaches; the bus carries its own one-shot panic.
fn assert_bus_fixed(what: &str, o: &Out, bus: &crate::events::EventBus) {
    assert_eq!(bus.injected_subscribe_panics(), 1, "{what}: the injected panic never fired, so this proves nothing");
    assert_eq!(o.status, StatusCode::INTERNAL_SERVER_ERROR, "{what}: status changed: {}", o.body);
    let v: Value = serde_json::from_str(&o.body).unwrap_or(Value::Null);
    assert_eq!(v["restact_code"], "internal", "{what}: code changed: {}", o.body);
    for leak in LEAKS {
        assert!(!o.body.contains(leak), "{what}: the failed task's text ({leak}) reached the client: {}", o.body);
    }
    assert!(v["detail"].as_str().is_some_and(|d| !d.is_empty()), "{what}: the problem keeps a detail: {}", o.body);
}

#[tokio::test(flavor = "current_thread")]
async fn sse_subscribe_hop_task_failure_carries_no_failure_text() {
    let (st, _store) = host(false);
    st.event_bus.panic_next_subscribe_live();
    let o = subscribe(&st).await;
    assert_bus_fixed("subscribe_live", &o, &st.event_bus);
}

#[tokio::test(flavor = "current_thread")]
async fn sse_subtree_hop_task_failure_carries_no_failure_text() {
    let (st, _store) = host(false);
    st.event_bus.panic_next_subscribe_subtree_live();
    let req = Request::builder()
        .method("GET")
        .uri("/v1/doc?scope=subtree")
        .header(header::HOST, "localhost")
        .header(header::ACCEPT, "text/event-stream")
        .body(Body::empty())
        .unwrap();
    let resp = crate::build_router(st.clone(), Vec::new()).oneshot(req).await.unwrap();
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    let o = Out { status, body: String::from_utf8_lossy(&bytes).to_string() };
    assert_bus_fixed("subscribe_subtree_live", &o, &st.event_bus);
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

/// `admin_reown` audits a panic in the move and resumes it, so the hop's `JoinError` carries the store's panic text.
#[tokio::test(flavor = "current_thread")]
async fn admin_reown_task_failure_carries_no_failure_text() {
    let (st, store) = host(true);
    let mut inner = Arc::try_unwrap(st).unwrap_or_else(|_| panic!("state already shared"));
    inner.reown_policy = Some(crate::policy::parse_subjects(&["sub:ops".to_string()]));
    let st = Arc::new(inner);
    let made = send(&st, "PUT", "/v1/doc", Some("alice"), Some("application/json"), r#"{"k":"v"}"#).await;
    assert!(made.status.is_success(), "setup: {} {}", made.status, made.body);
    store.panic_on_faults();
    store.fail_put_attrs("doc");
    let o = send(&st, "POST", "/admin/reown", Some("ops"), Some("application/json"), r#"{"from":"alice","to":"bob","path":"doc"}"#).await;
    assert_fixed("admin reown", &o, &store);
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

/// A key source whose lookup panics: the verifier's blocking hop dies.
struct PanickingJwks;

impl crate::oidc::JwksProvider for PanickingJwks {
    fn jwk_for_kid(&self, _kid: &str, _now: u64) -> Result<Option<jsonwebtoken::jwk::Jwk>, crate::oidc::JwksError> {
        panic!("INJECTED-PANIC-SECRET jwks lookup");
    }
    fn cached_jwk_for_kid(&self, _kid: &str, _now: u64) -> Option<jsonwebtoken::jwk::Jwk> {
        panic!("INJECTED-PANIC-SECRET jwks lookup");
    }
}

#[tokio::test(flavor = "current_thread")]
async fn edge_auth_oidc_task_failure_carries_no_failure_text() {
    let (st, _store) = host(true);
    let mut inner = Arc::try_unwrap(st).unwrap_or_else(|_| panic!("state already shared"));
    let cfg = crate::oidc::OidcConfig {
        issuer: "https://issuer.test/".into(),
        jwks_url: "https://issuer.test/jwks".into(),
        audience: "restact-test".into(),
        header: crate::oidc::OidcConfig::default_header(),
        subject_claim: crate::oidc::OidcConfig::default_subject_claim(),
        ttl_secs: 300,
    };
    inner.oidc = Some(Arc::new(crate::oidc::OidcVerifier::new(&cfg, Arc::new(PanickingJwks))));
    let st = Arc::new(inner);
    let req = Request::builder()
        .method("GET")
        .uri("/v1/doc")
        .header(header::HOST, "localhost")
        .header(header::AUTHORIZATION, format!("Bearer {}", crate::oidc::TEST_RS256_TOKEN))
        .body(Body::empty())
        .unwrap();
    let resp = crate::build_router(st, Vec::new()).oneshot(req).await.unwrap();
    let status = resp.status();
    let body = String::from_utf8_lossy(&axum::body::to_bytes(resp.into_body(), usize::MAX).await.unwrap()).to_string();
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "the OIDC hop fails closed as 500: {body}");
    for leak in LEAKS {
        assert!(!body.contains(leak), "oidc hop: the failed task's text ({leak}) reached the client: {body}");
    }
}

/// The delegated path reads the grant on a blocking task; a token with the delegated shape reaches it
/// before any grant is looked up, so the fault needs no stored grant.
#[tokio::test(flavor = "current_thread")]
async fn edge_auth_delegated_grant_task_failure_carries_no_failure_text() {
    let (st, store) = host(true);
    store.panic_on_faults();
    store.fail_grant();
    let now = crate::store::now_unix();
    let tok = crate::auth::mint_hs256(
        &json!({"sub": "alice", "aud": crate::auth::DELEGATED_AUD, "act": {"sub": "bot"}, "grant": "g1", "iat": now, "exp": now + 600}),
        SECRET,
    );
    let req = Request::builder()
        .method("GET")
        .uri("/v1/doc")
        .header(header::HOST, "localhost")
        .header(header::AUTHORIZATION, format!("Bearer {tok}"))
        .body(Body::empty())
        .unwrap();
    let resp = crate::grants::test_router(&st).oneshot(req).await.unwrap();
    let o = Out { status: resp.status(), body: String::from_utf8_lossy(&axum::body::to_bytes(resp.into_body(), usize::MAX).await.unwrap()).to_string() };
    assert_fixed("delegated grant read", &o, &store);
}
