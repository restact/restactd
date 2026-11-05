//! restact_code consolidation, R1: `host-error`, `store-error`, `budget-internal-error` and
//! `too-large` collapse into `internal`, `unavailable` and `object-too-large`, and the two
//! missing-issuer refusals become `501 unsupported-feature`.
//!
//! Written before the change. The status of a fault is the contract: a store or backend fault is
//! 503 `unavailable`, a host fault is 500 `internal`, a standing gap in what the server was
//! configured to do is 501. The old spellings are not kept as aliases, so a code the table no
//! longer names falls back to the plain 422 a verb's own code gets.

use std::sync::Arc;

use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use serde_json::{json, Value};
use tower::ServiceExt;

use crate::app_state::AppState;
use crate::fault_store_tests::FaultStore;
use crate::grants_exchange_tests::{xchg, HookStore, ACCESS_TYPE};
use crate::grants_tests::{backends, call, state_on, token};
use crate::store::{Store, MemStore};
use crate::wasm_exec::{NativeHandler, NativeVerbSpec, VerbKind, WasmtimeExecutor};
use crate::InvocationError;

struct Wire {
    status: StatusCode,
    ctype: String,
    text: String,
    json: Value,
}

impl Wire {
    fn code(&self) -> String {
        self.json["restact_code"].as_str().unwrap_or("").to_string()
    }
}

async fn send(st: &Arc<AppState>, req: Request<Body>) -> Wire {
    let resp = crate::build_router(st.clone(), Vec::new()).oneshot(req).await.expect("response");
    let status = resp.status();
    let ctype = resp.headers().get(header::CONTENT_TYPE).and_then(|v| v.to_str().ok()).unwrap_or("").to_string();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.expect("body");
    let text = String::from_utf8_lossy(&bytes).to_string();
    let json = serde_json::from_str(&text).unwrap_or(Value::Null);
    Wire { status, ctype, text, json }
}

fn deploy_req(route: &str) -> Request<Body> {
    Request::builder()
        .method("POST")
        .uri(format!("/v1/modules?verb={route}"))
        .header(header::CONTENT_TYPE, "application/wasm")
        .body(Body::from(crate::link_at_deploy_tests::verb_component("")))
        .expect("request")
}

fn faulty_state(store: Arc<dyn Store>) -> Arc<AppState> {
    let exec = WasmtimeExecutor::new(store).expect("executor");
    crate::http_tests::mk_state(Arc::new(exec), None, Default::default())
}

// ---- the table ---------------------------------------------------------------------------

/// `internal` is 500, `unavailable` is 503, the object cap is 413, and the names the merge
/// retires are not reserved: a verb that returns one gets the plain 422 of a code of its own.
#[test]
fn retired_internal_names_fall_back_to_the_plain_422() {
    let s = |c: &str| crate::http_util::restact_status_for(c);
    assert_eq!(s("internal"), StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(s("unavailable"), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(s("object-too-large"), StatusCode::PAYLOAD_TOO_LARGE);
    for retired in ["store-error", "host-error", "budget-internal-error", "too-large"] {
        assert_eq!(
            s(retired),
            StatusCode::UNPROCESSABLE_ENTITY,
            "`{retired}` is retired; a verb returning it must get the plain 422 of an unreserved code"
        );
    }
}

// ---- deploy-plane store faults -------------------------------------------------------------

/// A deploy whose store write faults answers 503 `unavailable`, the answer the data plane
/// already gives a store fault, on every store.
#[tokio::test]
async fn a_deploy_whose_store_faults_is_503_unavailable() {
    for b in backends() {
        let fs = FaultStore::new(b.store.clone());
        let st = faulty_state(fs.clone());
        fs.fail_put_deployment();
        let w = send(&st, deploy_req("thing:poke")).await;
        assert!(fs.injected() >= 1, "[{}] the injected store fault never fired", b.name);
        assert_eq!(w.status, StatusCode::SERVICE_UNAVAILABLE, "[{}] {}", b.name, w.text);
        assert_eq!(w.code(), "unavailable", "[{}] {}", b.name, w.text);
        assert!(w.ctype.starts_with("application/problem+json"), "[{}] {}", b.name, w.ctype);
        assert!(!w.text.contains("injected put_deployment failure"), "[{}] the store's own text stays out of the body: {}", b.name, w.text);
    }
}

/// The same fault on a policy update of a verb that is already deployed.
#[tokio::test]
async fn a_policy_update_whose_store_faults_is_503_unavailable() {
    for b in backends() {
        let fs = FaultStore::new(b.store.clone());
        let st = faulty_state(fs.clone());
        let w = send(&st, deploy_req("thing:poke")).await;
        assert_eq!(w.status, StatusCode::CREATED, "[{}] control: the deploy lands first: {}", b.name, w.text);
        fs.fail_put_deployment();
        let put = Request::builder()
            .method("PUT")
            .uri("/v1/thing:poke/policy")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(r#"{"write":["owner"]}"#))
            .expect("request");
        let w = send(&st, put).await;
        assert!(fs.injected() >= 1, "[{}] the injected store fault never fired", b.name);
        assert_eq!(w.status, StatusCode::SERVICE_UNAVAILABLE, "[{}] {}", b.name, w.text);
        assert_eq!(w.code(), "unavailable", "[{}] {}", b.name, w.text);
    }
}

// ---- the grant store ---------------------------------------------------------------------------

/// A grant store that cannot answer is a store fault: 503 `unavailable`, no longer 500
/// `host-error`. The text of the fault stays out of the body.
#[tokio::test(flavor = "multi_thread")]
async fn a_grant_store_fault_is_503_unavailable() {
    for b in backends() {
        let hs = HookStore::new(b.store.clone());
        let st = state_on(hs.clone());
        hs.fail.store(true, std::sync::atomic::Ordering::SeqCst);
        let r = call(&st, "POST", "/v1/tokens/grants", Some(&token("alice")), Some(json!({"actor": "bob"}))).await;
        assert_eq!(r.status, StatusCode::SERVICE_UNAVAILABLE, "[{}] {}", b.name, r.text);
        assert_eq!(r.json["restact_code"], "unavailable", "[{}] {}", b.name, r.text);
        assert!(!r.text.contains("injected store failure"), "[{}] {}", b.name, r.text);
    }
}

// ---- a missing issuer is a standing gap, not a transient one -----------------------------------

/// With no HS256 issuer the token exchange cannot mint. That does not clear on a retry, so it is
/// 501 `unsupported-feature` and not 503.
#[tokio::test(flavor = "multi_thread")]
async fn the_exchange_without_an_issuer_is_501_unsupported_feature() {
    let b = backends().into_iter().next().expect("a backend");
    let st = state_on(b.store.clone());
    let mut st = Arc::try_unwrap(st).unwrap_or_else(|_| panic!("state already shared"));
    st.jwt_secret = None;
    let st = Arc::new(st);
    let r = xchg(&st, "no-such-grant", "any-actor-token", ACCESS_TYPE).await;
    assert_eq!(r.status, StatusCode::NOT_IMPLEMENTED, "{}", r.text);
    assert_eq!(r.json["restact_code"], "unsupported-feature", "{}", r.text);
}

/// The same for the sub-token mint, reached through a trusted identity header.
#[tokio::test]
async fn the_sub_token_mint_without_an_issuer_is_501_unsupported_feature() {
    let exec = WasmtimeExecutor::new(Arc::new(MemStore::new())).expect("executor");
    let trusted = crate::auth::TrustedHeaders { subject_header: Some("X-Forwarded-User".into()), ..Default::default() };
    let st = crate::http_tests::mk_state(Arc::new(exec), None, trusted);
    let req = Request::builder()
        .method("POST")
        .uri("/v1/tokens/sub")
        .header("X-Forwarded-User", "alice")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(r#"{"prefix":"ws/1"}"#))
        .expect("request");
    let w = send(&st, req).await;
    assert_eq!(w.status, StatusCode::NOT_IMPLEMENTED, "{}", w.text);
    assert_eq!(w.code(), "unsupported-feature", "{}", w.text);
}

// ---- a host fault a verb passes on -----------------------------------------------------------------

fn open_policy() -> crate::policy::Policy {
    use crate::policy::{Policy, Subject};
    Policy { owner: "alice".into(), read: vec![Subject::Public], execute: vec![Subject::Public], write: vec![Subject::Owner] }
}

/// A native verb faults with the host's own code and a calling verb returns the error it got.
/// The caller's caller sees a 500 `internal`, not the 422 an unreserved code gets.
#[tokio::test]
async fn a_native_verbs_fault_passed_on_by_its_caller_is_500_internal() {
    let exec = WasmtimeExecutor::new(Arc::new(MemStore::new())).expect("executor");
    let fault: NativeHandler = Arc::new(|_| Err(InvocationError { code: "internal".into(), message: "native fault".into() }));
    let mut callee = NativeVerbSpec::new(VerbKind::Action, open_policy());
    callee.granted_compose = false;
    exec.register_native_verb("r1nv:fault", callee, fault);
    let pass_on: NativeHandler = Arc::new(|ctx| ctx.compose("r1nv:fault", Vec::new()));
    let mut caller = NativeVerbSpec::new(VerbKind::Action, open_policy());
    caller.granted_compose = true;
    caller.allowed_calls = ["r1nv:fault".to_string()].into_iter().collect();
    exec.register_native_verb("r1nv:caller", caller, pass_on);
    let st = crate::http_tests::mk_state(Arc::new(exec), None, Default::default());
    let req = Request::builder().method("POST").uri("/v1/r1nv:caller").body(Body::empty()).expect("request");
    let w = send(&st, req).await;
    assert_eq!(w.status, StatusCode::INTERNAL_SERVER_ERROR, "{}", w.text);
    assert_eq!(w.code(), "internal", "{}", w.text);
}

// ---- the llm budget plane ----------------------------------------------------------------------------
// (`budget_err` is private to llm.rs, so those cases are unit tests there.)
