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
use tracing_subscriber::layer::SubscriberExt as _;

use crate::app_state::AppState;
use crate::telemetry::test_capture::CaptureLayer;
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
    let resp = crate::build_router(st.clone(), Vec::new())
        .oneshot(b.body(Body::from(body.to_string())).unwrap())
        .await
        .unwrap();
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    Out { status, body: String::from_utf8_lossy(&bytes).to_string() }
}

/// The failed task answers `500 internal` with a detail that names no failure text, and the fault fired.
fn assert_fixed(what: &str, o: &Out, store: &FaultStore, detail: &str) {
    assert!(store.injected() >= 1, "{what}: the injected panic never fired, so this proves nothing");
    assert_eq!(o.status, StatusCode::INTERNAL_SERVER_ERROR, "{what}: status changed: {}", o.body);
    let v: Value = serde_json::from_str(&o.body).unwrap_or(Value::Null);
    assert_eq!(v["restact_code"], "internal", "{what}: code changed: {}", o.body);
    for leak in LEAKS {
        assert!(!o.body.contains(leak), "{what}: the failed task's text ({leak}) reached the client: {}", o.body);
    }
    assert_eq!(v["detail"], detail, "{what}: the detail is the site's own fixed text: {}", o.body);
}

// ---- discovery and openapi -------------------------------------------------------------------

async fn discovery_task_failure_carries_no_failure_text() {
    let (st, store) = host(false);
    store.panic_on_faults();
    store.fail_get_attrs("acl");
    let o = send(&st, "GET", "/.well-known/restact", None, None, "").await;
    assert_fixed("discovery", &o, &store, "the discovery task failed");
}

async fn openapi_task_failure_carries_no_failure_text() {
    let (st, store) = host(false);
    store.panic_on_faults();
    store.fail_get_attrs("acl");
    let o = send(&st, "GET", "/openapi.json", None, None, "").await;
    assert_fixed("openapi", &o, &store, "the openapi task failed");
}

// ---- dispatch and the data plane -------------------------------------------------------------

async fn object_listing_task_failure_carries_no_failure_text() {
    let (st, store) = host(false);
    store.panic_on_faults();
    store.fail_query();
    let o = send(&st, "GET", "/act", None, None, "").await;
    assert_fixed("GET /act", &o, &store, "the object-listing task failed");
}

async fn meta_task_failure_carries_no_failure_text() {
    let (st, store) = host(false);
    store.panic_on_faults();
    store.fail_get_attrs("doc");
    let o = send(&st, "GET", "/act/doc?meta=policy", None, None, "").await;
    assert_fixed("?meta", &o, &store, "the meta task failed");
}

/// The log keeps the path the caller sent, written so that a reader sees every character of it.
async fn a_failed_task_event_shows_an_unseen_character_of_the_path() {
    let (st, store) = host(false);
    store.panic_on_faults();
    store.fail_get_attrs("do\u{202e}c");
    let logs = CaptureLayer::new();
    let guard = tracing::subscriber::set_default(tracing_subscriber::registry().with(logs.clone()));
    let o = send(&st, "GET", "/act/do%E2%80%AEc?meta=policy", None, None, "").await;
    drop(guard);
    assert_fixed("?meta", &o, &store, "the meta task failed");
    let events = logs.events();
    let event = events
        .iter()
        .find(|e| e.fields.get("message").is_some_and(|m| m.starts_with("meta task failed")))
        .unwrap_or_else(|| panic!("no event for the failed task: {events:?}"));
    assert_eq!(event.fields.get("route").map(String::as_str), Some("do\\u{202e}c"));
}

async fn data_plane_task_failure_carries_no_failure_text() {
    let (st, store) = host(true);
    store.panic_on_faults();
    store.fail_get_attrs("doc");
    let o = send(&st, "PUT", "/act/doc", Some("alice"), Some("application/json"), r#"{"k":"w"}"#).await;
    assert_fixed("data-plane PUT", &o, &store, "the data-plane task failed");
}

async fn management_task_failure_carries_no_failure_text() {
    let (st, store) = host(true);
    store.panic_on_faults();
    store.fail_deployments();
    let o = send(&st, "PUT", "/act/gate:run/policy", Some("alice"), Some("application/json"), r#"{"read":["public"]}"#)
        .await;
    assert_fixed("management property write", &o, &store, "the management task failed");
}

// ---- management deploy -----------------------------------------------------------------------

async fn deploy_task_failure_carries_no_failure_text() {
    let (st, store) = host(true);
    store.panic_on_faults();
    store.fail_put_deployment();
    let wasm = crate::tests::link_at_deploy_tests::verb_component("");
    let resp = crate::build_router(st.clone(), Vec::new())
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/act/modules?verb=newobj:run&kind=action")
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
    let body =
        json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": name, "arguments": arguments}});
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

fn assert_tool_failed_without_text(
    what: &str,
    store: &FaultStore,
    (status, body): &(StatusCode, String),
    detail: &str,
) {
    assert!(store.injected() >= 1, "{what}: the injected panic never fired, so this proves nothing");
    for leak in LEAKS {
        assert!(!body.contains(leak), "{what}: the failed task's text ({leak}) reached the client: {status} {body}");
    }
    assert!(body.contains(detail), "{what}: the tool answer names the site's fixed text {detail:?}: {status} {body}");
    let v: Value = serde_json::from_str(body).unwrap_or(Value::Null);
    assert!(
        !v["error"].is_null() || v["result"]["isError"] == true || !status.is_success(),
        "{what}: a failed task must still read as a failure: {status} {body}"
    );
}

async fn mcp_list_verbs_task_failure_carries_no_failure_text() {
    let (st, store) = host(false);
    store.panic_on_faults();
    store.fail_get_attrs("acl");
    let r = mcp_tool(&st, "list_verbs", json!({})).await;
    assert_tool_failed_without_text("list_verbs", &store, &r, "the verb-listing task failed");
}

async fn mcp_list_objects_task_failure_carries_no_failure_text() {
    let (st, store) = host(false);
    store.panic_on_faults();
    store.fail_query();
    let r = mcp_tool(&st, "list_objects", json!({})).await;
    assert_tool_failed_without_text("list_objects", &store, &r, "the object-listing task failed");
}

async fn mcp_get_object_task_failure_carries_no_failure_text() {
    let (st, store) = host(false);
    store.panic_on_faults();
    store.fail_get_attrs("doc");
    let r = mcp_tool(&st, "get_object", json!({"path": "doc"})).await;
    assert_tool_failed_without_text("get_object", &store, &r, "the data-plane task failed");
}

// ---- event streams ---------------------------------------------------------------------------

async fn subscribe(st: &Arc<AppState>) -> Out {
    let req = Request::builder()
        .method("GET")
        .uri("/act/doc")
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

async fn sse_subscribe_gate_task_failure_carries_no_failure_text() {
    let (st, store) = host(false);
    store.panic_on_faults();
    store.fail_get_attrs("doc");
    let o = subscribe(&st).await;
    assert_fixed("subscribe gate", &o, &store, "the subscribe gate task failed");
}

/// The floor hop's own read is the second read of `doc`; the first (the open gate) passes, and the
/// fixed text names the floor, so a fault that landed on the gate would fail the detail check.
async fn sse_subscribe_floor_task_failure_carries_no_failure_text() {
    let (st, store) = host(false);
    store.panic_on_faults();
    store.fail_get_attrs_nth("doc", 2);
    let o = subscribe(&st).await;
    assert_fixed("subscribe floor", &o, &store, "the subscribe floor task failed");
}

/// The bus hops (`subscribe_live`, `subscribe_subtree_live`) no store fault reaches; the bus carries its own one-shot panic.
fn assert_bus_fixed(what: &str, o: &Out, bus: &crate::events::EventBus, detail: &str) {
    assert_eq!(bus.injected_subscribe_panics(), 1, "{what}: the injected panic never fired, so this proves nothing");
    assert_eq!(o.status, StatusCode::INTERNAL_SERVER_ERROR, "{what}: status changed: {}", o.body);
    let v: Value = serde_json::from_str(&o.body).unwrap_or(Value::Null);
    assert_eq!(v["restact_code"], "internal", "{what}: code changed: {}", o.body);
    for leak in LEAKS {
        assert!(!o.body.contains(leak), "{what}: the failed task's text ({leak}) reached the client: {}", o.body);
    }
    assert_eq!(v["detail"], detail, "{what}: the detail is the site's own fixed text: {}", o.body);
}

async fn sse_subscribe_hop_task_failure_carries_no_failure_text() {
    let (st, _store) = host(false);
    st.event_bus.panic_next_subscribe_live();
    let o = subscribe(&st).await;
    assert_bus_fixed("subscribe_live", &o, &st.event_bus, "the subscribe task failed");
}

async fn sse_subtree_hop_task_failure_carries_no_failure_text() {
    let (st, _store) = host(false);
    st.event_bus.panic_next_subscribe_subtree_live();
    let req = Request::builder()
        .method("GET")
        .uri("/act/doc?scope=subtree")
        .header(header::HOST, "localhost")
        .header(header::ACCEPT, "text/event-stream")
        .body(Body::empty())
        .unwrap();
    let resp = crate::build_router(st.clone(), Vec::new()).oneshot(req).await.unwrap();
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    let o = Out { status, body: String::from_utf8_lossy(&bytes).to_string() };
    assert_bus_fixed("subscribe_subtree_live", &o, &st.event_bus, "the subtree subscribe task failed");
}

// ---- admin -----------------------------------------------------------------------------------

async fn admin_reset_task_failure_carries_no_failure_text() {
    let (st, store) = host(true);
    let mut inner = Arc::try_unwrap(st).unwrap_or_else(|_| panic!("state already shared"));
    inner.reset_policy = Some(crate::policy::parse_subjects(&["sub:ops".to_string()]));
    let st = Arc::new(inner);
    store.panic_on_faults();
    store.fail_wipe();
    let o = send(&st, "POST", "/admin/reset", Some("ops"), None, "").await;
    assert_fixed("admin reset", &o, &store, "the reset task failed");
}

/// A store error in the wipe (not a panic) names nothing either.
async fn admin_reset_store_error_carries_no_failure_text() {
    let (st, store) = host(true);
    let mut inner = Arc::try_unwrap(st).unwrap_or_else(|_| panic!("state already shared"));
    inner.reset_policy = Some(crate::policy::parse_subjects(&["sub:ops".to_string()]));
    let st = Arc::new(inner);
    store.fail_wipe();
    let o = send(&st, "POST", "/admin/reset", Some("ops"), None, "").await;
    assert_fixed("admin reset store error", &o, &store, "the reset could not be completed");
    assert!(!o.body.contains("injected wipe failure"), "the store's error text reached the client: {}", o.body);
}

/// `admin_reown` audits a panic in the move and resumes it, so the hop's `JoinError` carries the store's panic text.
async fn admin_reown_task_failure_carries_no_failure_text() {
    let (st, store) = host(true);
    let mut inner = Arc::try_unwrap(st).unwrap_or_else(|_| panic!("state already shared"));
    inner.reown_policy = Some(crate::policy::parse_subjects(&["sub:ops".to_string()]));
    let st = Arc::new(inner);
    let made = send(&st, "PUT", "/act/doc", Some("alice"), Some("application/json"), r#"{"k":"v"}"#).await;
    assert!(made.status.is_success(), "setup: {} {}", made.status, made.body);
    store.panic_on_faults();
    store.fail_put_attrs("doc");
    let o = send(
        &st,
        "POST",
        "/admin/reown",
        Some("ops"),
        Some("application/json"),
        r#"{"from":"alice","to":"bob","path":"doc"}"#,
    )
    .await;
    assert_fixed("admin reown", &o, &store, "the reown task failed");
}

// ---- registrations ---------------------------------------------------------------------------

async fn registration_create_task_failure_carries_no_failure_text() {
    let (st, store) = host(true);
    store.panic_on_faults();
    store.fail_create_registration();
    let o = send(
        &st,
        "POST",
        "/act/schedules",
        Some("alice"),
        Some("application/json"),
        &json!({"target": "gate:run", "intervalSeconds": 10}).to_string(),
    )
    .await;
    assert!(store.injected() >= 1, "the injected panic never fired: {} {}", o.status, o.body);
    for leak in LEAKS {
        assert!(
            !o.body.contains(leak),
            "registration create: the failed task's text ({leak}) reached the client: {} {}",
            o.status,
            o.body
        );
    }
    assert!(o.status.is_server_error(), "registration create keeps its server-error status: {} {}", o.status, o.body);
}

async fn registration_delete_task_failure_carries_no_failure_text() {
    let (st, store) = host(true);
    let made = send(
        &st,
        "POST",
        "/act/schedules",
        Some("alice"),
        Some("application/json"),
        &json!({"target": "gate:run", "intervalSeconds": 10}).to_string(),
    )
    .await;
    assert_eq!(made.status, StatusCode::CREATED, "setup: {}", made.body);
    let id = serde_json::from_str::<Value>(&made.body).unwrap()["id"]
        .as_str()
        .expect("the created schedule's id")
        .to_string();
    store.panic_on_faults();
    store.fail_delete_registration();
    let o = send(&st, "DELETE", &format!("/act/schedules/{id}"), Some("alice"), None, "").await;
    assert!(store.injected() >= 1, "the injected panic never fired: {} {}", o.status, o.body);
    for leak in LEAKS {
        assert!(
            !o.body.contains(leak),
            "registration delete: the failed task's text ({leak}) reached the client: {} {}",
            o.status,
            o.body
        );
    }
    assert!(o.status.is_server_error(), "registration delete keeps its server-error status: {} {}", o.status, o.body);
}

// ---- edge authentication ---------------------------------------------------------------------

/// A key source whose lookup panics: the verifier's blocking hop dies.
struct PanickingJwks(Arc<std::sync::atomic::AtomicUsize>);

impl crate::oidc::JwksProvider for PanickingJwks {
    fn jwk_for_kid(&self, _kid: &str, _now: u64) -> Result<Option<jsonwebtoken::jwk::Jwk>, crate::oidc::JwksError> {
        self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        panic!("INJECTED-PANIC-SECRET jwks lookup");
    }
    fn cached_jwk_for_kid(&self, _kid: &str, _now: u64) -> Option<jsonwebtoken::jwk::Jwk> {
        self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        panic!("INJECTED-PANIC-SECRET jwks lookup");
    }
}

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
        roles_claim: None,
        groups_claim: None,
    };
    let fired = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    inner.oidc = Some(Arc::new(crate::oidc::OidcVerifier::new(&cfg, Arc::new(PanickingJwks(fired.clone())))));
    let st = Arc::new(inner);
    let req = Request::builder()
        .method("GET")
        .uri("/act/doc")
        .header(header::HOST, "localhost")
        .header(header::AUTHORIZATION, format!("Bearer {}", crate::oidc::TEST_RS256_TOKEN))
        .body(Body::empty())
        .unwrap();
    let resp = crate::build_router(st, Vec::new()).oneshot(req).await.unwrap();
    let status = resp.status();
    let body = String::from_utf8_lossy(&axum::body::to_bytes(resp.into_body(), usize::MAX).await.unwrap()).to_string();
    assert!(
        fired.load(std::sync::atomic::Ordering::SeqCst) >= 1,
        "the injected panic never fired, so this proves nothing: {status} {body}"
    );
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "the OIDC hop fails closed as 500: {body}");
    let v: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
    assert_eq!(v["restact_code"], "internal", "code changed: {body}");
    assert_eq!(v["detail"], "the auth task failed", "the detail is the site's own fixed text: {body}");
    for leak in LEAKS {
        assert!(!body.contains(leak), "oidc hop: the failed task's text ({leak}) reached the client: {body}");
    }
}

/// The delegated path reads the grant on a blocking task; a token with the delegated shape reaches it
/// before any grant is looked up, so the fault needs no stored grant.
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
        .uri("/act/doc")
        .header(header::HOST, "localhost")
        .header(header::AUTHORIZATION, format!("Bearer {tok}"))
        .body(Body::empty())
        .unwrap();
    let resp = crate::grants::test_router(&st).oneshot(req).await.unwrap();
    let o = Out {
        status: resp.status(),
        body: String::from_utf8_lossy(&axum::body::to_bytes(resp.into_body(), usize::MAX).await.unwrap()).to_string(),
    };
    assert_fixed("delegated grant read", &o, &store, "the auth task failed");
}

// ---- checkpoint ------------------------------------------------------------------------------

/// A host with the checkpoint route on, writing under a throwaway directory.
fn checkpoint_host() -> (Arc<AppState>, Arc<FaultStore>, std::path::PathBuf) {
    let (st, store) = host(true);
    let mut inner = Arc::try_unwrap(st).unwrap_or_else(|_| panic!("state already shared"));
    inner.checkpoint_policy = Some(crate::policy::parse_subjects(&["sub:ops".to_string()]));
    let dir = std::env::temp_dir().join(format!(
        "restact-1820-checkpoint-{}",
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos())
    ));
    inner.checkpoint_dir = dir.clone();
    (Arc::new(inner), store, dir)
}

/// What the finished event carried: every `checkpoint-finished` payload on the host topic's ring.
fn finished_events(st: &AppState) -> Vec<String> {
    let (replay, _rx) = st.event_bus.subscribe(crate::checkpoint::HOST_CHECKPOINT_TOPIC, 0);
    replay.into_iter().filter(|e| e.name == "checkpoint-finished").map(|e| e.data).collect()
}

async fn checkpoint_failure_names_nothing(panics: bool, detail: &str) {
    let (st, store, dir) = checkpoint_host();
    if panics {
        store.panic_on_faults();
    }
    store.fail_checkpoint();
    let o = send(&st, "POST", "/admin/checkpoint", Some("ops"), None, "").await;
    let events = finished_events(&st);
    std::fs::remove_dir_all(&dir).ok();
    assert!(store.injected() >= 1, "the injected fault never fired: {} {}", o.status, o.body);
    assert_eq!(o.status, StatusCode::INTERNAL_SERVER_ERROR, "status changed: {}", o.body);
    let v: Value = serde_json::from_str(&o.body).unwrap_or(Value::Null);
    assert_eq!(v["restact_code"], "internal", "code changed: {}", o.body);
    assert_eq!(v["detail"], format!("checkpoint failed: {detail}"), "the answer's detail is fixed: {}", o.body);
    assert_eq!(events.len(), 1, "one finished event: {events:?}");
    let ev: Value = serde_json::from_str(&events[0]).unwrap();
    assert_eq!(ev["ok"], false, "{events:?}");
    assert_eq!(ev["error"], detail, "the event's error is fixed: {events:?}");
    for leak in LEAKS.iter().chain(&["/secret/data-dir", "injected checkpoint failure"]) {
        assert!(
            !o.body.contains(leak) && !events[0].contains(leak),
            "checkpoint: the failure text ({leak}) reached a client: {} {events:?}",
            o.body
        );
    }
}

async fn checkpoint_task_failure_carries_no_failure_text() {
    checkpoint_failure_names_nothing(true, "the checkpoint copy task failed").await;
}

async fn checkpoint_store_error_carries_no_failure_text() {
    checkpoint_failure_names_nothing(false, "the snapshot could not be written").await;
}

#[tokio::test(flavor = "current_thread")]
async fn core_http_endpoints_task_failure_carries_no_failure_text() {
    crate::tests::test_support::run_async_cases!(
        discovery_task_failure_carries_no_failure_text,
        openapi_task_failure_carries_no_failure_text,
        object_listing_task_failure_carries_no_failure_text,
        meta_task_failure_carries_no_failure_text,
        a_failed_task_event_shows_an_unseen_character_of_the_path,
        data_plane_task_failure_carries_no_failure_text,
        management_task_failure_carries_no_failure_text,
        deploy_task_failure_carries_no_failure_text,
    );
}

#[tokio::test(flavor = "current_thread")]
async fn mcp_and_sse_task_failure_carries_no_failure_text() {
    crate::tests::test_support::run_async_cases!(
        mcp_list_verbs_task_failure_carries_no_failure_text,
        mcp_list_objects_task_failure_carries_no_failure_text,
        mcp_get_object_task_failure_carries_no_failure_text,
        sse_subscribe_gate_task_failure_carries_no_failure_text,
        sse_subscribe_floor_task_failure_carries_no_failure_text,
        sse_subscribe_hop_task_failure_carries_no_failure_text,
        sse_subtree_hop_task_failure_carries_no_failure_text,
    );
}

#[tokio::test(flavor = "current_thread")]
async fn admin_and_registrations_task_failure_carries_no_failure_text() {
    crate::tests::test_support::run_async_cases!(
        admin_reset_task_failure_carries_no_failure_text,
        admin_reset_store_error_carries_no_failure_text,
        admin_reown_task_failure_carries_no_failure_text,
        registration_create_task_failure_carries_no_failure_text,
        registration_delete_task_failure_carries_no_failure_text,
    );
}

#[tokio::test(flavor = "current_thread")]
async fn edge_auth_and_checkpoint_task_failure_carries_no_failure_text() {
    crate::tests::test_support::run_async_cases!(
        edge_auth_oidc_task_failure_carries_no_failure_text,
        edge_auth_delegated_grant_task_failure_carries_no_failure_text,
        checkpoint_task_failure_carries_no_failure_text,
        checkpoint_store_error_carries_no_failure_text,
    );
}
