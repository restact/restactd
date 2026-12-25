//! A policy write re-validates the stored code, so it can meet a refusal of that code. It answers as a deploy of
//! the same edge or import does, not as a store fault: a `503` tells the client to retry a write that cannot
//! succeed. A real store fault stays `503`.
//!
//! The JavaScript cells need the JS runner and skip with a note without it. The process-isolation twin is in
//! `scripts/verb-contract-test.sh`.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::sync::Arc;

use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use serde_json::{json, Value};
use tower::ServiceExt;

use crate::app_state::AppState;
use crate::http_verb::HttpVerbsConfig;
use crate::store::{MemStore, Store};
use crate::tests::fault_store_tests::FaultStore;
use crate::tests::grants_tests::{backends, token, uniq, SECRET};
use crate::tests::require_artifact::{missing, Artifact};
use crate::tests::sec_principal_tests::{build, Cfg};

const RUNNER_REL: &str = "../examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm";
const STORE_DETAIL: &str = "the durable store refused the write (see server log)";
const POLICY: &str = r#"{"execute":["public"]}"#;
const JS_SRC: &str = "function invoke(i){ return 'answer'; }";
const HTTP_SRC: &str = "function handle(i){ return {status: 200, body: 'answer'}; }";

struct R {
    status: StatusCode,
    retry_after: bool,
    text: String,
    json: Value,
}

async fn send(st: &Arc<AppState>, method: &str, uri: &str, ct: &str, body: &[u8]) -> R {
    let req = Request::builder()
        .method(method)
        .uri(uri)
        .header(header::HOST, "localhost")
        .header(header::CONTENT_TYPE, ct)
        .header(header::AUTHORIZATION, format!("Bearer {}", token("alice")))
        .body(Body::from(body.to_vec()))
        .expect("request");
    let resp = crate::build_router(st.clone(), Vec::new()).oneshot(req).await.expect("response");
    let status = resp.status();
    let retry_after = resp.headers().contains_key(header::RETRY_AFTER);
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.expect("body");
    let text = String::from_utf8_lossy(&bytes).to_string();
    let json = serde_json::from_str(&text).unwrap_or(Value::Null);
    R { status, retry_after, text, json }
}

fn runner() -> Option<String> {
    let p = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(RUNNER_REL);
    if p.exists() {
        return Some(p.to_string_lossy().into_owned());
    }
    missing(Artifact::Js, RUNNER_REL);
    None
}

/// A host over `store` with the JavaScript tier and the HTTP-handler switch on.
fn open(store: Arc<dyn Store>, js: &str) -> Arc<AppState> {
    let st = build(store, Cfg::default());
    crate::bootstrap::bootstrap_js_runner(&st, js);
    let mut st = Arc::try_unwrap(st).unwrap_or_else(|_| panic!("state already shared"));
    st.http_verbs = Some(HttpVerbsConfig::for_test(&[], &[], false));
    let st = Arc::new(st);
    crate::discovery::refresh_advertised_features(&st);
    st
}

async fn deploy_js(st: &Arc<AppState>, route: &str, kind: &str, extra: &str, src: &str) -> R {
    let q = format!("verb={route}&kind={kind}&lang=text/javascript&exec=public&wall_ms=30000{extra}");
    send(st, "POST", &format!("/act/modules?{q}"), "text/javascript", src.as_bytes()).await
}

async fn deploy_wasm(st: &Arc<AppState>, route: &str, kind: &str, extra: &str) -> R {
    let code = crate::tests::link_at_deploy_tests::verb_component("");
    let q = format!("verb={route}&kind={kind}&exec=public{extra}");
    send(st, "POST", &format!("/act/modules?{q}"), "application/wasm", &code).await
}

async fn put_policy(st: &Arc<AppState>, route: &str) -> R {
    send(st, "PUT", &format!("/act/{route}/policy"), "application/json", POLICY.as_bytes()).await
}

async fn policy_of(st: &Arc<AppState>, route: &str) -> Value {
    let r = send(st, "GET", &format!("/act/{route}/policy"), "application/json", b"").await;
    assert_eq!(r.status, StatusCode::OK, "GET policy {route}: {}", r.text);
    r.json
}

#[derive(Clone, Copy, Debug)]
enum Caller {
    WasmFunction,
    JsFunction,
    HttpAction,
    HttpFunction,
}

impl Caller {
    async fn deploy(self, st: &Arc<AppState>, route: &str, callee: &str) -> R {
        let calls = format!("&calls={callee}");
        match self {
            Caller::WasmFunction => deploy_wasm(st, route, "function", &calls).await,
            Caller::JsFunction => deploy_js(st, route, "function", &calls, JS_SRC).await,
            Caller::HttpAction => deploy_js(st, route, "action", &format!("&http=true{calls}"), HTTP_SRC).await,
            Caller::HttpFunction => deploy_js(st, route, "function", &format!("&http=true{calls}"), HTTP_SRC).await,
        }
    }
}

/// Deploys a caller of a function, then makes the callee an action. Returns both routes and the answer a deploy
/// with that edge now gets.
async fn stale_edge(st: &Arc<AppState>, caller: Caller) -> (String, String, R) {
    let ns = uniq("pw").replace('-', "");
    let (route, callee) = (format!("{ns}:caller"), format!("{ns}:callee"));
    let r = deploy_js(st, &callee, "function", "", JS_SRC).await;
    assert_eq!(r.status, StatusCode::CREATED, "{}", r.text);
    let r = caller.deploy(st, &route, &callee).await;
    assert_eq!(r.status, StatusCode::CREATED, "{caller:?}: {}", r.text);
    let r = put_policy(st, &route).await;
    assert_eq!(r.status, StatusCode::NO_CONTENT, "{caller:?}: the write succeeds over a sound edge: {}", r.text);
    let r = deploy_js(st, &callee, "action", "", JS_SRC).await;
    assert_eq!(r.status, StatusCode::CREATED, "{}", r.text);
    let as_deploy = caller.deploy(st, &format!("{ns}:other"), &callee).await;
    assert_eq!(as_deploy.status, StatusCode::BAD_REQUEST, "{}", as_deploy.text);
    assert_eq!(as_deploy.json["restact_code"], "invalid-call-graph", "{}", as_deploy.text);
    (route, callee, as_deploy)
}

async fn refused_edge_cells(caller: Caller) {
    let Some(js) = runner() else { return };
    for backend in backends() {
        let cell = format!("{caller:?} on {}", backend.name);
        let st = open(backend.store.clone(), &js);
        let (route, callee, as_deploy) = stale_edge(&st, caller).await;
        let before = policy_of(&st, &route).await;

        let body = json!({"execute": ["sub:carol"]}).to_string();
        let r = send(&st, "PUT", &format!("/act/{route}/policy"), "application/json", body.as_bytes()).await;
        assert_eq!(r.status, StatusCode::BAD_REQUEST, "{cell}: {}", r.text);
        assert_eq!(r.json["restact_code"], "invalid-call-graph", "{cell}: {}", r.text);
        assert_eq!(r.json["detail"], as_deploy.json["detail"], "{cell}: the deploy's own words");
        assert!(r.json["detail"].as_str().is_some_and(|d| d.contains(&callee)), "{cell}: {}", r.text);
        assert!(!r.retry_after, "{cell}: a retry cannot succeed");
        assert_eq!(policy_of(&st, &route).await, before, "{cell}: nothing was written");
        if !matches!(caller, Caller::WasmFunction) {
            let method = if matches!(caller, Caller::HttpAction) { "POST" } else { "GET" };
            let r = send(&st, method, &format!("/act/{route}"), "application/json", b"").await;
            assert_eq!(r.status, StatusCode::OK, "{cell}: the verb still answers: {}", r.text);
        }

        let r = deploy_js(&st, &callee, "function", "", JS_SRC).await;
        assert_eq!(r.status, StatusCode::CREATED, "{}", r.text);
        let r = put_policy(&st, &route).await;
        assert_eq!(r.status, StatusCode::NO_CONTENT, "{cell}: the edge is sound again: {}", r.text);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_wasm_function_whose_callee_became_an_action_gets_400_on_a_policy_write() {
    refused_edge_cells(Caller::WasmFunction).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_script_function_whose_callee_became_an_action_gets_400_on_a_policy_write() {
    refused_edge_cells(Caller::JsFunction).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn an_http_action_whose_callee_became_an_action_gets_400_on_a_policy_write() {
    refused_edge_cells(Caller::HttpAction).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn an_http_function_whose_callee_became_an_action_gets_400_on_a_policy_write() {
    refused_edge_cells(Caller::HttpFunction).await;
}

/// Guard: the props write re-validates no code, so a stale edge does not refuse it.
#[tokio::test(flavor = "multi_thread")]
async fn a_props_write_over_a_stale_edge_is_not_refused() {
    let Some(js) = runner() else { return };
    let st = open(Arc::new(MemStore::new()), &js);
    let (route, _, _) = stale_edge(&st, Caller::JsFunction).await;
    let body = json!({"dataProperties": [{"name": "k"}]}).to_string();
    let r = send(&st, "PUT", &format!("/act/{route}/props"), "application/json", body.as_bytes()).await;
    assert_eq!(r.status, StatusCode::NO_CONTENT, "{}", r.text);
}

/// Guard: the store refusing the write is still the generic `503`.
#[tokio::test(flavor = "multi_thread")]
async fn a_store_fault_on_a_policy_write_stays_503() {
    let Some(js) = runner() else { return };
    for backend in backends() {
        for caller in [Caller::WasmFunction, Caller::JsFunction] {
            let cell = format!("{caller:?} on {}", backend.name);
            let store = FaultStore::new(backend.store.clone());
            let st = open(store.clone(), &js);
            let ns = uniq("pw").replace('-', "");
            let route = format!("{ns}:caller");
            assert_eq!(deploy_js(&st, &format!("{ns}:callee"), "function", "", JS_SRC).await.status, 201);
            assert_eq!(caller.deploy(&st, &route, &format!("{ns}:callee")).await.status, 201);
            store.fail_put_deployment();
            let r = put_policy(&st, &route).await;
            assert_eq!(r.status, StatusCode::SERVICE_UNAVAILABLE, "{cell}: {}", r.text);
            assert_eq!(r.json["restact_code"], "unavailable", "{cell}: {}", r.text);
            assert_eq!(r.json["detail"], STORE_DETAIL, "{cell}");
            store.heal();
            assert_eq!(put_policy(&st, &route).await.status, 204, "{cell}: healed");
        }
    }
}

/// A host over `store` that offers the `llm` connector.
fn open_with_llm(store: Arc<dyn Store>) -> Arc<AppState> {
    let mut exec = crate::wasm_exec::WasmtimeExecutor::new(store).expect("executor");
    let egress = crate::egress::decide_egress_boot(
        Some("api.example.com:443"),
        Some("ws/{ws}/connectors"),
        false,
        true,
        Default::default(),
    );
    let crate::egress::EgressBoot::On { config, .. } = egress else { panic!("egress did not configure: {egress:?}") };
    exec.set_egress_config(config);
    crate::tests::http_tests::mk_state(Arc::new(exec), Some(SECRET.to_vec()), Default::default())
}

/// A stored record that a deploy rule of this host refuses for another reason than its calls or its host: the
/// answer is still the deploy's.
#[tokio::test]
async fn a_policy_write_on_a_function_that_imports_llm_answers_as_its_deploy_does() {
    let code = crate::tests::link_at_deploy_tests::verb_component(r#"(import "rest-act:plugin/llm@0.1.0" (instance))"#);
    let store: Arc<dyn Store> = Arc::new(MemStore::new());
    let q = "/act/modules?verb=fl:a&kind=action&llm=deny";
    let r = send(&open_with_llm(store.clone()), "POST", q, "application/wasm", &code).await;
    assert_eq!(r.status, StatusCode::CREATED, "{}", r.text);
    let mut rec = store.deployments().expect("records").pop().expect("one record");
    rec.kind = crate::wasm_exec::VerbKind::Function;
    store.put_deployment(&rec).expect("write the record");

    let st = open_with_llm(store);
    let q = "/act/modules?verb=fl:b&kind=function&llm=deny";
    let as_deploy = send(&st, "POST", q, "application/wasm", &code).await;
    assert_eq!(as_deploy.json["restact_code"], "forbidden-side-effect", "{}", as_deploy.text);
    let r = put_policy(&st, "fl:a").await;
    assert_eq!((r.status, &r.json["detail"]), (as_deploy.status, &as_deploy.json["detail"]), "{}", r.text);
    assert_eq!(r.json["restact_code"], "forbidden-side-effect", "{}", r.text);
    assert!(!r.retry_after, "{}", r.text);
}

/// The host no longer offers an import the stored code has (the llm connector was withdrawn, or the HTTP handlers
/// were switched off): a policy write answers as a deploy of that code does there.
#[tokio::test(flavor = "multi_thread")]
async fn a_policy_write_on_code_whose_llm_connector_was_withdrawn_answers_as_its_deploy_does() {
    let Some(js) = runner() else { return };
    let code = crate::tests::link_at_deploy_tests::verb_component(r#"(import "rest-act:plugin/llm@0.1.0" (instance))"#);
    let store: Arc<dyn Store> = Arc::new(MemStore::new());
    let with = open_with_llm(store.clone());
    let q = "/act/modules?verb=lw:a&kind=action&llm=deny";
    let r = send(&with, "POST", q, "application/wasm", &code).await;
    assert_eq!(r.status, StatusCode::CREATED, "{}", r.text);

    let without = open(store, &js);
    assert_eq!(put_policy(&with, "lw:a").await.status, 204, "the write succeeds where the connector is");
    let as_deploy = send(&without, "POST", "/act/modules?verb=lw:b&kind=action", "application/wasm", &code).await;
    assert_eq!(as_deploy.json["restact_code"], "disallowed-import", "{}", as_deploy.text);
    let r = put_policy(&without, "lw:a").await;
    assert_eq!((r.status, &r.json["restact_code"]), (as_deploy.status, &as_deploy.json["restact_code"]), "{}", r.text);
    assert!(!r.retry_after, "{}", r.text);
}

/// The same for the HTTP handlers switched off under a component that imports them.
#[tokio::test]
async fn a_policy_write_on_code_whose_http_handlers_were_switched_off_answers_as_its_deploy_does() {
    let Some(js) = runner() else { return };
    let code =
        crate::tests::link_at_deploy_tests::verb_component(r#"(import "rest-act:plugin/request@0.1.0" (instance))"#);
    let store: Arc<dyn Store> = Arc::new(MemStore::new());
    let on = open(store.clone(), &js);
    let q = "/act/modules?verb=hw:a&kind=action&http=true";
    let r = send(&on, "POST", q, "application/wasm", &code).await;
    assert_eq!(r.status, StatusCode::CREATED, "{}", r.text);
    assert_eq!(put_policy(&on, "hw:a").await.status, 204, "the write succeeds with the handlers on");

    let off = build(store, Cfg::default());
    let as_deploy = send(&off, "POST", "/act/modules?verb=hw:b&kind=action", "application/wasm", &code).await;
    assert_eq!(as_deploy.json["restact_code"], "disallowed-import", "{}", as_deploy.text);
    let r = put_policy(&off, "hw:a").await;
    assert_eq!((r.status, &r.json["restact_code"]), (as_deploy.status, &as_deploy.json["restact_code"]), "{}", r.text);
    assert!(!r.retry_after, "{}", r.text);
}
