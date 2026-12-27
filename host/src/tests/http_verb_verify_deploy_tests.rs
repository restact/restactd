//! Webhook verification at deployment (ADR-0161 D22, D5's deploy response, D9's CAS refusal and
//! D4's verify-gated exception):
//!
//! - the record invariants, checked on every write of the record;
//! - the secret checks, in the draft's order, with the texts a deployer acts on;
//! - owner-only set, keep and clear, and the kept gate on a replacement;
//! - the refusal that clears the gate of a verb that runs as its owner;
//! - the `llm` and `object-cas` refusals, and the deploy response's `warnings` and `http`;
//! - the parameter-list detail that names the missing feature.
//!
//! Every behaviour test loops the store backends. Records are read as JSON, so a test pins what
//! ADR-0161 D4 names (`http.verify`, its scheme and `accepted_by`) and not the Rust shape.

use std::collections::HashMap;
use std::io;
use std::sync::{Arc, Mutex};

use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use serde_json::{json, Value};
use tower::ServiceExt;
use zeroize::Zeroizing;

use crate::app_state::AppState;
use crate::http_verb::HttpVerbsConfig;
use crate::secrets::{SecretMeta, SecretsBackend};
use crate::store::Store;
use crate::tests::fault_store_tests::FaultStore;
use crate::tests::grants_tests::{backends, token, uniq, SECRET};
use crate::tests::test_support::put_secret;

const MOUNT: &str = "ws/{ws}/secrets/{name}";
const NOT_BOUND_PREFIX: &str = "secret-not-bound";
const LLM_DETAIL: &str = "a verify-gated verb cannot be granted llm in this version; write a work item and drain it from a schedule (see the webhook guide)";
const F5_DETAIL: &str = "verify=none removes the signature check from a verb that runs as its owner, so anyone could run it as the owner; add runs_as=owner to confirm that, or runs_as=caller to run it as each caller";
const TOO_SHORT: &str = "the secret is shorter than the 16 bytes webhook verification needs; generate a longer one at the sender (GitHub accepts any length; `openssl rand -hex 32` gives 64 characters) and write it to the reference again";
const ANON_STORAGE: &str = "this receiver's writes count against the shared anonymous storage";
const NOT_SUPPORTED: &str = "not supported by this server";
const GOOD_VALUE: &str = "0123456789abcdef0123456789abcdef";

// ---- a secrets backend that stores what the mount writes -----------------------------------

#[derive(Default)]
struct MemSecrets(Mutex<HashMap<String, Vec<u8>>>);

impl SecretsBackend for MemSecrets {
    fn put(&self, key: &str, value: &[u8]) -> io::Result<SecretMeta> {
        self.0.lock().unwrap().insert(key.to_string(), value.to_vec());
        Ok(SecretMeta { version: 1, created_at_unix: 1_700_000_000, updated_at_unix: 1_700_000_000 })
    }
    fn meta(&self, key: &str) -> io::Result<Option<SecretMeta>> {
        let has = self.0.lock().unwrap().contains_key(key);
        Ok(has.then_some(SecretMeta { version: 1, created_at_unix: 1_700_000_000, updated_at_unix: 1_700_000_000 }))
    }
    fn delete(&self, key: &str) -> io::Result<()> {
        self.0.lock().unwrap().remove(key);
        Ok(())
    }
    fn resolve(&self, key: &str, _version: &str) -> io::Result<Option<Zeroizing<Vec<u8>>>> {
        Ok(self.0.lock().unwrap().get(key).map(|v| Zeroizing::new(v.clone())))
    }
    fn ping(&self) -> io::Result<()> {
        Ok(())
    }
    fn label(&self) -> &'static str {
        "mem (verify deploy tests)"
    }
}

// ---- hosts and requests ---------------------------------------------------------------------

const CEILING: [&str; 4] = ["x-a", "x-b", "x-github-event", "x-hub-signature-256"];

/// A host over `store` with HTTP verbs `http` (and webhook verification when `webhooks`), a
/// secrets mount over an in-memory backend and mediated egress, so a component may import `llm`.
fn host_with(store: Arc<dyn Store>, http: Option<HttpVerbsConfig>, auth: bool) -> Arc<AppState> {
    host_on(store, http, auth, On::InProcess)
}

/// Where a host runs its verbs, and whether an upload compiles in a child under the scheduler, as on a booted host.
#[derive(Clone, Copy)]
enum On {
    InProcess,
    CompileChild,
    Isolated,
}

/// As [`host_with`], on `on`. Nothing is invoked, so no worker binary is set.
fn host_on(store: Arc<dyn Store>, http: Option<HttpVerbsConfig>, auth: bool, on: On) -> Arc<AppState> {
    let cfg = match crate::egress::decide_egress_boot(
        Some("api.example.com:443"),
        Some("ws/{ws}/connectors"),
        false,
        true,
        Default::default(),
    ) {
        crate::egress::EgressBoot::On { config, .. } => config,
        other => panic!("expected the feature to configure, got {other:?}"),
    };
    let mut exec = crate::wasm_exec::WasmtimeExecutor::new(store.clone()).expect("executor");
    exec.set_egress_config(cfg.clone());
    let backend: Arc<dyn SecretsBackend> = Arc::new(MemSecrets::default());
    exec.set_secrets_mount_pattern(Some(MOUNT.to_string()));
    exec.set_secrets_backend(backend.clone());
    if let On::CompileChild = on {
        let bin = crate::tests::delegation_stamp_tests::host_binary().expect("restactd binary");
        let child = crate::compile_child::ChildConfig::new(bin).memory_mb(512).cpu_seconds(60);
        exec.set_compile_mode(crate::compile_child::CompileMode::Child(child));
        exec.set_compile_scheduler(crate::compile_cache::sched::Scheduler::new(2, 60));
    }
    let exec: Arc<dyn crate::executors::Executor> = if let On::Isolated = on {
        let mut pe = crate::process_exec::ProcessExecutor::new(exec, None).expect("process executor");
        pe.set_confinement(None);
        Arc::new(pe)
    } else {
        Arc::new(exec)
    };
    let st = crate::tests::http_tests::mk_state(exec, auth.then(|| SECRET.to_vec()), Default::default());
    let mut st = Arc::try_unwrap(st).unwrap_or_else(|_| panic!("state already shared"));
    st.store = store;
    st.egress = Some(cfg);
    st.secrets_mount = Some(MOUNT.to_string());
    st.secrets_backend = Some(backend);
    st.http_verbs = http;
    let st = Arc::new(st);
    crate::discovery::refresh_advertised_features(&st);
    st
}

fn host(store: Arc<dyn Store>, webhooks: bool) -> Arc<AppState> {
    host_with(store, Some(HttpVerbsConfig::for_test(&CEILING, &[], webhooks)), true)
}

struct R {
    status: StatusCode,
    retry_after: Option<String>,
    text: String,
    json: Value,
}

impl R {
    fn code(&self) -> &str {
        self.json["restact_code"].as_str().unwrap_or("")
    }
    fn detail(&self) -> &str {
        self.json["detail"].as_str().unwrap_or("")
    }
    fn warnings(&self) -> Vec<String> {
        self.json["warnings"]
            .as_array()
            .map(|a| a.iter().filter_map(|w| w.as_str().map(String::from)).collect())
            .unwrap_or_default()
    }
}

async fn send(st: &Arc<AppState>, method: &str, uri: &str, tok: Option<&str>, ct: &str, body: Vec<u8>) -> R {
    let mut b =
        Request::builder().method(method).uri(uri).header(header::HOST, "localhost").header(header::CONTENT_TYPE, ct);
    if let Some(t) = tok {
        b = b.header(header::AUTHORIZATION, format!("Bearer {t}"));
    }
    let resp = crate::build_router(st.clone(), Vec::new())
        .oneshot(b.body(Body::from(body)).expect("request"))
        .await
        .expect("response");
    let status = resp.status();
    let retry_after = resp.headers().get(header::RETRY_AFTER).and_then(|v| v.to_str().ok()).map(String::from);
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.expect("body");
    let text = String::from_utf8_lossy(&bytes).to_string();
    let json = serde_json::from_str(&text).unwrap_or(Value::Null);
    R { status, retry_after, text, json }
}

fn code_a() -> Vec<u8> {
    crate::tests::link_at_deploy_tests::verb_component("")
}

fn code_b() -> Vec<u8> {
    crate::tests::link_at_deploy_tests::verb_component("(core module)")
}

/// A component that imports `iface` (an empty instance), as the llm/object fixtures elsewhere do.
fn importing(iface: &str) -> Vec<u8> {
    crate::tests::link_at_deploy_tests::verb_component(&format!(r#"(import "{iface}" (instance))"#))
}

async fn deploy_code(st: &Arc<AppState>, who: &str, query: &str, code: Vec<u8>) -> R {
    send(st, "POST", &format!("/act/modules?{query}"), Some(&token(who)), "application/wasm", code).await
}

async fn deploy(st: &Arc<AppState>, who: &str, query: &str) -> R {
    deploy_code(st, who, query, code_a()).await
}

fn record_json(st: &Arc<AppState>, route: &str) -> Option<Value> {
    st.store
        .deployments()
        .expect("deployments")
        .into_iter()
        .find(|r| r.route == route)
        .map(|r| serde_json::to_value(r).expect("record"))
}

/// The record's `http.verify`, when the verb is verify-gated.
fn verify_of(st: &Arc<AppState>, route: &str) -> Option<Value> {
    record_json(st, route).and_then(|r| r["http"]["verify"].as_object().map(|o| Value::Object(o.clone())))
}

fn requires_of(st: &Arc<AppState>, route: &str) -> Vec<String> {
    record_json(st, route)
        .map(|r| {
            r["requires"]
                .as_array()
                .map(|a| a.iter().filter_map(|v| v.as_str().map(String::from)).collect())
                .unwrap_or_default()
        })
        .unwrap_or_default()
}

fn route(tag: &str) -> String {
    format!("{}:{tag}", uniq("t20"))
}

fn entry(route: &str, owner: &str) -> String {
    format!(r#"{{"route":"{route}","owner":"{owner}"}}"#)
}

/// A secret reference under the mount, written by `who`. `verifiers` is the member's text as stored.
async fn put_ref(st: &Arc<AppState>, who: Option<&str>, value: &str, verifiers: Option<&str>) -> String {
    let path = format!("ws/1/secrets/{}", uniq("k"));
    let tok = who.map(token);
    if let Some(v) = verifiers {
        let body = json!({ "verifiers": v }).to_string().into_bytes();
        let r = send(st, "PUT", &format!("/act/{path}"), tok.as_deref(), "application/json", body).await;
        assert!(r.status.is_success(), "setup: the reference is written: {} {}", r.status, r.text);
    }
    let (status, text) = put_secret(st, tok.as_deref(), &path, value).await;
    assert!(status.is_success(), "setup: the value is written: {status} {text}");
    path
}

/// A reference bound to `route` and `owner` with a key long enough to verify with.
async fn bound_ref(st: &Arc<AppState>, who: &str, route: &str) -> String {
    put_ref(st, Some(who), GOOD_VALUE, Some(&format!("[{}]", entry(route, who)))).await
}

/// The query of a verify-gated deploy: every invariant met.
fn gated_q(route: &str, reference: &str, extra: &str) -> String {
    format!("verb={route}&kind=action&exec=public&http=true&request_headers=x-github-event&verify=github&verify_secret={reference}{extra}")
}

async fn gated(st: &Arc<AppState>, who: &str, route: &str, extra: &str) -> (R, String) {
    let reference = bound_ref(st, who, route).await;
    let r = deploy(st, who, &gated_q(route, &reference, extra)).await;
    (r, reference)
}

async fn gated_ok(st: &Arc<AppState>, who: &str, route: &str, extra: &str) -> String {
    let (r, reference) = gated(st, who, route, extra).await;
    assert_eq!(r.status, StatusCode::CREATED, "setup: a valid verify deploy: {}", r.text);
    reference
}

#[track_caller]
fn assert_invalid(r: &R, ctx: &str) {
    assert_eq!(r.status, StatusCode::BAD_REQUEST, "{ctx}: want 400, got {} {}", r.status, r.text);
    assert_eq!(r.code(), "invalid-input", "{ctx}: {}", r.text);
}

/// A secret check's refusal: a client error carrying the rule's own code.
#[track_caller]
fn assert_secret_refusal(r: &R, code: &str, ctx: &str) {
    assert!(r.status.is_client_error(), "{ctx}: want a 4xx, got {} {}", r.status, r.text);
    assert_eq!(r.code(), code, "{ctx}: {}", r.text);
}

async fn grant_write(st: &Arc<AppState>, owner: &str, route: &str, to: &str) {
    let got =
        send(st, "GET", &format!("/act/{route}/policy"), Some(&token(owner)), "application/json", Vec::new()).await;
    assert_eq!(got.status, StatusCode::OK, "{}", got.text);
    let mut p = got.json.clone();
    if let Some(w) = p["write"].as_str() {
        p["write"] = json!([w]);
    }
    p["write"].as_array_mut().expect("write list").push(Value::String(format!("sub:{to}")));
    let r = send(
        st,
        "PUT",
        &format!("/act/{route}/policy"),
        Some(&token(owner)),
        "application/json",
        p.to_string().into_bytes(),
    )
    .await;
    assert_eq!(r.status, StatusCode::NO_CONTENT, "setup: write granted: {}", r.text);
}

// ---- a valid deployment ----------------------------------------------------------------------

async fn a_verify_deploy_records_the_gate_the_stamps_and_the_acceptor() {
    for be in backends() {
        let st = host(be.store.clone(), true);
        let r = route("ok");
        let reference = gated_ok(&st, "alice", &r, "").await;
        let v = verify_of(&st, &r).unwrap_or_else(|| panic!("[{}] the record holds http.verify", be.name));
        assert_eq!(v["scheme"], "github", "[{}] {v}", be.name);
        assert_eq!(v["accepted_by"], "alice", "[{}] the deployment that set verify is recorded: {v}", be.name);
        assert!(v.to_string().contains(&reference), "[{}] the reference path is kept: {v}", be.name);
        let req = requires_of(&st, &r);
        assert!(
            req.iter().any(|t| t == "verb-http-handler") && req.iter().any(|t| t == "webhook-verification"),
            "[{}] stamped: {req:?}",
            be.name
        );
        // A verify-gated verb holds no llm unless its code imports it and the deployment grants it.
        assert!(!st.exec.verb_info(&r).expect("deployed").granted_llm, "[{}]", be.name);
    }
}

async fn the_response_carries_warnings_always_and_the_effective_http() {
    for be in backends() {
        let st = host(be.store.clone(), true);
        // A plain deploy: `warnings` is present and empty, and no http declaration is reported.
        let plain = deploy(&st, "alice", &format!("verb={}&kind=function", route("plain"))).await;
        assert_eq!(plain.status, StatusCode::CREATED, "[{}] {}", be.name, plain.text);
        assert_eq!(plain.json["warnings"], json!([]), "[{}] present and empty: {}", be.name, plain.text);
        assert!(plain.json.get("http").is_none_or(Value::is_null), "[{}] not an HTTP verb: {}", be.name, plain.text);

        let r = route("eff");
        let (g, _) = gated(&st, "alice", &r, "").await;
        assert_eq!(g.status, StatusCode::CREATED, "[{}] {}", be.name, g.text);
        assert_eq!(g.json["warnings"], json!([]), "[{}] a clean verify deploy warns of nothing: {}", be.name, g.text);
        let http = g.json["http"].to_string();
        assert!(http.contains("x-github-event"), "[{}] the declared header names: {http}", be.name);
        assert!(http.contains("github"), "[{}] the verify scheme: {http}", be.name);

        // An HTTP verb without verify reports its declaration too.
        let h = deploy(&st, "alice", &format!("verb={}&kind=function&http=true&request_headers=x-a", route("h"))).await;
        assert_eq!(h.status, StatusCode::CREATED, "[{}] {}", be.name, h.text);
        assert!(h.json["http"].to_string().contains("x-a"), "[{}] {}", be.name, h.text);
        assert_eq!(h.json["warnings"], json!([]), "[{}] {}", be.name, h.text);
    }
}

async fn a_profile_deploy_that_removes_http_warns() {
    let st = host(Arc::new(crate::store::MemStore::new()), true);
    let r = route("rm");
    let h = deploy(&st, "alice", &format!("verb={r}&kind=function&http=true&request_headers=x-a")).await;
    assert_eq!(h.status, StatusCode::CREATED, "{}", h.text);
    let again = deploy(&st, "alice", &format!("verb={r}&kind=function")).await;
    assert_eq!(again.status, StatusCode::CREATED, "{}", again.text);
    assert!(again.warnings().iter().any(|w| w.contains("http")), "the removal warns: {}", again.text);
    // The control: a redeploy that keeps http does not.
    let r2 = route("rm2");
    deploy(&st, "alice", &format!("verb={r2}&kind=function&http=true")).await;
    let keep = deploy(&st, "alice", &format!("verb={r2}&kind=function&http=true")).await;
    assert!(keep.warnings().is_empty(), "{}", keep.text);
}

// ---- the record's invariants ------------------------------------------------------------------

async fn each_invariant_refuses_a_verify_deploy_and_deploys_nothing() {
    for be in backends() {
        let st = host(be.store.clone(), true);
        let control = route("ctl");
        gated_ok(&st, "alice", &control, "").await;

        // (label, route, query builder over the reference)
        let accessor = format!("{}:create", uniq("t20"));
        let hook = format!("{}:onCreate", uniq("t20"));
        let pattern = format!("{}/%7Bid%7D:recv", uniq("t20"));
        type QueryFor = Box<dyn Fn(&str, &str) -> String>;
        let cases: Vec<(&str, String, QueryFor)> = vec![
            (
                "no http=true",
                route("a"),
                Box::new(|r, k| format!("verb={r}&kind=action&exec=public&verify=github&verify_secret={k}")),
            ),
            (
                "no verify_secret",
                route("b"),
                Box::new(|r, _| format!("verb={r}&kind=action&exec=public&http=true&verify=github")),
            ),
            ("a function", route("c"), Box::new(|r, k| gated_q(r, k, "").replace("kind=action", "kind=function"))),
            ("a pattern route", pattern, Box::new(|r, k| gated_q(r, k, ""))),
            ("an accessor name", accessor, Box::new(|r, k| gated_q(r, k, ""))),
            ("a hook name", hook, Box::new(|r, k| gated_q(r, k, ""))),
            ("a redirect grant", route("d"), Box::new(|r, k| gated_q(r, k, "&redirects=same-origin"))),
        ];
        for (label, r, q) in cases {
            let reference = bound_ref(&st, "alice", &r).await;
            let resp = deploy(&st, "alice", &q(&r, &reference)).await;
            assert_invalid(&resp, &format!("[{}] {label}", be.name));
            assert!(
                record_json(&st, &r.replace("%7B", "{").replace("%7D", "}")).is_none(),
                "[{}] {label}: nothing was stored",
                be.name
            );
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_verify_deploy_carries_removes_refuses_cases() {
    crate::tests::test_support::run_async_cases!(
        a_verify_deploy_records_the_gate_the_stamps_and_the_acceptor,
        the_response_carries_warnings_always_and_the_effective_http,
        a_profile_deploy_that_removes_http_warns,
        each_invariant_refuses_a_verify_deploy_and_deploys_nothing,
    );
}

async fn a_verify_deploy_whose_execute_does_not_admit_anonymous_says_so() {
    for be in backends() {
        let st = host(be.store.clone(), true);
        let r = route("noexec");
        let reference = bound_ref(&st, "alice", &r).await;
        let q = gated_q(&r, &reference, "").replace("&exec=public", "");
        let resp = deploy(&st, "alice", &q).await;
        assert_invalid(&resp, &format!("[{}] owner-only execute", be.name));
        assert!(
            resp.detail().contains("a webhook sender calls anonymously; deploy with exec=public (the signature check is its authentication)"),
            "[{}] the draft's detail: {}",
            be.name,
            resp.text
        );
        assert!(record_json(&st, &r).is_none(), "[{}]", be.name);
    }
}

async fn an_anonymous_owner_may_not_verify() {
    let st =
        host_with(Arc::new(crate::store::MemStore::new()), Some(HttpVerbsConfig::for_test(&CEILING, &[], true)), false);
    let r = route("anon");
    // The control: with no authentication configured the deployment is open, and a plain HTTP
    // verb deploys as the anonymous owner.
    let ok = send(
        &st,
        "POST",
        &format!("/act/modules?verb={}&kind=action&http=true", route("anonctl")),
        None,
        "application/wasm",
        code_a(),
    )
    .await;
    assert_eq!(ok.status, StatusCode::CREATED, "control: {}", ok.text);
    let reference = put_ref(&st, None, GOOD_VALUE, Some(&format!("[{}]", entry(&r, "anonymous")))).await;
    let resp =
        send(&st, "POST", &format!("/act/modules?{}", gated_q(&r, &reference, "")), None, "application/wasm", code_a())
            .await;
    assert_invalid(&resp, "an anonymous owner");
    assert!(resp.detail().contains("anonymous"), "names the rule: {}", resp.text);
    assert!(record_json(&st, &r).is_none());
}

async fn a_policy_write_that_drops_public_execute_is_refused() {
    for be in backends() {
        let st = host(be.store.clone(), true);
        let r = route("pol");
        gated_ok(&st, "alice", &r, "").await;
        let tok = token("alice");
        let got = send(&st, "GET", &format!("/act/{r}/policy"), Some(&tok), "application/json", Vec::new()).await;
        assert_eq!(got.status, StatusCode::OK, "{}", got.text);

        // The control: a write that keeps public execute is accepted.
        let same = send(
            &st,
            "PUT",
            &format!("/act/{r}/policy"),
            Some(&tok),
            "application/json",
            got.json.to_string().into_bytes(),
        )
        .await;
        assert_eq!(same.status, StatusCode::NO_CONTENT, "[{}] control: {}", be.name, same.text);

        let mut tight = got.json.clone();
        tight["execute"] = json!(["owner"]);
        let resp = send(
            &st,
            "PUT",
            &format!("/act/{r}/policy"),
            Some(&tok),
            "application/json",
            tight.to_string().into_bytes(),
        )
        .await;
        assert_invalid(&resp, &format!("[{}] a policy that drops public execute", be.name));
        assert!(resp.detail().contains("exec=public"), "[{}] {}", be.name, resp.text);
        let after = send(&st, "GET", &format!("/act/{r}/policy"), Some(&tok), "application/json", Vec::new()).await;
        assert_eq!(after.json["execute"], got.json["execute"], "[{}] the stored policy is unchanged", be.name);
        assert!(verify_of(&st, &r).is_some(), "[{}] still gated", be.name);
    }
}

// ---- the secret checks, in order ----------------------------------------------------------------

async fn a_reference_outside_the_mount_is_secret_not_mount_before_anything_else() {
    for be in backends() {
        let st = host(be.store.clone(), true);
        let r = route("nm");
        // The reference does not exist either; the first rule that applies answers.
        let resp = deploy(&st, "alice", &gated_q(&r, "ws/1/pages/none", "")).await;
        assert_secret_refusal(&resp, "secret-not-mount", &format!("[{}] outside the mount", be.name));
        assert!(record_json(&st, &r).is_none(), "[{}]", be.name);
        // The control: the same deploy with a reference on the mount succeeds.
        gated_ok(&st, "alice", &route("nmok"), "").await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_verify_deploy_owner_write_cases() {
    crate::tests::test_support::run_async_cases!(
        a_verify_deploy_whose_execute_does_not_admit_anonymous_says_so,
        an_anonymous_owner_may_not_verify,
        a_policy_write_that_drops_public_execute_is_refused,
        a_reference_outside_the_mount_is_secret_not_mount_before_anything_else,
    );
}

async fn an_absent_or_unreadable_reference_is_secret_denied_alike_and_before_the_binding() {
    for be in backends() {
        let st = host(be.store.clone(), true);
        let r = route("den");
        // Alice's reference lists bob, but bob cannot read it.
        let theirs = put_ref(&st, Some("alice"), GOOD_VALUE, Some(&format!("[{}]", entry(&r, "bob")))).await;
        let unreadable = deploy(&st, "bob", &gated_q(&r, &theirs, "")).await;
        assert_secret_refusal(&unreadable, "secret-denied", &format!("[{}] unreadable though listed", be.name));
        // Nor may he use one that only `inherited` lets him read.
        let set = |path: &str, policy: &str| {
            let mut attrs = be.store.get_attrs(path).expect("read");
            attrs.insert("$owner".to_string(), "alice".into());
            attrs.insert("$policy".to_string(), policy.into());
            be.store.put_attrs(path, &attrs).expect("plant");
        };
        set("ws/1", r#"{"read":["sub:bob"],"inherit":["read"]}"#);
        set(&theirs, r#"{"read":["owner","inherited"]}"#);
        let bob = crate::Principal { subject: Some("bob".into()), ..Default::default() };
        assert!(
            st.exec.object_get_checked(&theirs, &bob).expect("read").is_some(),
            "[{}] control: he reads it",
            be.name
        );
        let only_reads = deploy(&st, "bob", &gated_q(&r, &theirs, "")).await;
        assert_eq!(only_reads.text, unreadable.text, "[{}] answered as if he could not read it", be.name);
        be.store.delete_attrs("ws/1").expect("clear");
        let missing_path = "ws/1/secrets/never-written";
        let missing = deploy(&st, "bob", &gated_q(&r, missing_path, "")).await;
        assert_secret_refusal(&missing, "secret-denied", &format!("[{}] absent", be.name));
        assert_eq!(unreadable.status, missing.status, "[{}] answered alike", be.name);
        assert_eq!(
            unreadable.detail().replace(&theirs, "<ref>"),
            missing.detail().replace(missing_path, "<ref>"),
            "[{}] the same words, so the deployer learns nothing about the reference",
            be.name
        );
        for d in [unreadable.detail(), missing.detail()] {
            assert!(
                !d.contains("verifiers") && !d.contains(NOT_BOUND_PREFIX),
                "[{}] says nothing of the binding: {d}",
                be.name
            );
        }
        assert!(record_json(&st, &r).is_none(), "[{}]", be.name);
        // The control: bob's own bound reference deploys.
        let own = route("denok");
        gated_ok(&st, "bob", &own, "").await;
    }
}

/// A store fault on the reference read is `503 unavailable`, not the refusal an absent one gets, and
/// nothing is stored.
async fn a_store_fault_reading_the_reference_is_unavailable_and_stores_nothing() {
    for be in backends() {
        let fault = FaultStore::new(be.store.clone());
        let st = host(fault.clone(), true);
        let r = route("flt");
        let reference = bound_ref(&st, "alice", &r).await;
        fault.fail_get_attrs(&reference);
        let refused = deploy(&st, "alice", &gated_q(&r, &reference, "")).await;
        assert!(fault.injected() >= 1, "[{}] the fault fired", be.name);
        assert_eq!(
            (refused.status, refused.code()),
            (StatusCode::SERVICE_UNAVAILABLE, "unavailable"),
            "[{}] {}",
            be.name,
            refused.text
        );
        assert_eq!(refused.retry_after.as_deref(), Some("1"), "[{}] a repeat is safe and is invited", be.name);
        assert!(!refused.text.contains("injected"), "[{}] no store error text: {}", be.name, refused.text);
        assert!(record_json(&st, &r).is_none(), "[{}] nothing was stored", be.name);
        fault.heal();
        let healed = deploy(&st, "alice", &gated_q(&r, &reference, "")).await;
        assert_eq!(healed.status, StatusCode::CREATED, "[{}] control: {}", be.name, healed.text);
    }
}

async fn an_unbound_route_is_secret_not_bound_and_says_which_case_with_the_entry_expected() {
    for be in backends() {
        let st = host(be.store.clone(), true);
        let r = route("nb");
        let want = entry(&r, "alice");
        let other = entry(&route("elsewhere"), "alice");
        let cases: Vec<(&str, Option<String>)> = vec![
            ("no verifiers member", None),
            ("lists another route", Some(format!("[{other}]"))),
            ("lists the route for another owner", Some(format!("[{}]", entry(&r, "bob")))),
            ("a malformed member", Some("this is not json".to_string())),
            ("not an array", Some(want.clone())),
        ];
        let mut details: Vec<(&str, String)> = Vec::new();
        for (label, verifiers) in &cases {
            let reference = put_ref(&st, Some("alice"), GOOD_VALUE, verifiers.as_deref()).await;
            let resp = deploy(&st, "alice", &gated_q(&r, &reference, "")).await;
            assert_secret_refusal(&resp, "secret-not-bound", &format!("[{}] {label}", be.name));
            assert!(
                resp.detail().contains(&want),
                "[{}] {label}: prints the entry expected, byte for byte: {}",
                be.name,
                resp.text
            );
            assert!(record_json(&st, &r).is_none(), "[{}] {label}", be.name);
            details.push((label, resp.detail().replace(&reference, "<ref>")));
        }
        let by = |l: &str| details.iter().find(|(n, _)| *n == l).map(|(_, d)| d.clone()).expect("case");
        assert_ne!(by("a malformed member"), by("lists another route"), "[{}] the two cases are told apart", be.name);
        assert!(
            by("a malformed member").contains("verifiers"),
            "[{}] names the member: {}",
            be.name,
            by("a malformed member")
        );
        // The control: the exact entry deploys.
        let reference = put_ref(&st, Some("alice"), GOOD_VALUE, Some(&format!("[{other},{want}]"))).await;
        let ok = deploy(&st, "alice", &gated_q(&r, &reference, "")).await;
        assert_eq!(ok.status, StatusCode::CREATED, "[{}] a listing that holds the entry: {}", be.name, ok.text);
    }
}

/// A `verifiers` value the reference does not store lists no route, whether a default or an ancestor supplies it.
async fn a_listing_the_reference_does_not_store_lists_no_route() {
    for be in backends() {
        let st = host(be.store.clone(), true);
        let r = route("own");
        let listed = format!("[{}]", entry(&r, "alice"));
        // Fresh names: the PostgreSQL cells share one database.
        let folder = format!("ws/{}/secrets", uniq("w"));
        let mark = format!("{folder}/{{id}}:mark");
        let up = deploy(&st, "alice", &format!("verb={folder}/%7Bid%7D:mark&kind=action")).await;
        assert_eq!(up.status, StatusCode::CREATED, "[{}] setup: {}", be.name, up.text);
        let props = json!({"dataProperties": [{"name": "verifiers", "inherit": true, "default": listed,
            "acl": {"read": ["public"], "write": ["owner"]}}]});
        let uri = format!("/act/{}/props", mark.replace('{', "%7B").replace('}', "%7D"));
        let tok = token("alice");
        let body = props.to_string().into_bytes();
        let set = send(&st, "PUT", &uri, Some(&tok), "application/json", body).await;
        assert_eq!(set.status, StatusCode::NO_CONTENT, "[{}] setup: {}", be.name, set.text);

        let reference = format!("{folder}/{}", uniq("k"));
        let (status, text) = put_secret(&st, Some(&tok), &reference, GOOD_VALUE).await;
        assert!(status.is_success(), "[{}] setup: {status} {text}", be.name);
        for from in ["default", "ancestor"] {
            if from == "ancestor" {
                let body = json!({ "verifiers": listed }).to_string().into_bytes();
                let put = send(&st, "PUT", &format!("/act/{folder}"), Some(&tok), "application/json", body).await;
                assert!(put.status.is_success(), "[{}] setup: {}", be.name, put.text);
            }
            let shown =
                send(&st, "GET", &format!("/act/{reference}"), Some(&tok), "application/json", Vec::new()).await;
            assert_eq!(shown.status, StatusCode::OK, "[{} {from}] {}", be.name, shown.text);
            assert!(shown.json.get("verifiers").is_none(), "[{} {from}] GET shows no list: {}", be.name, shown.text);
            let resp = deploy(&st, "alice", &gated_q(&r, &reference, "")).await;
            assert_secret_refusal(&resp, "secret-not-bound", &format!("[{} {from}]", be.name));
            assert!(record_json(&st, &r).is_none(), "[{} {from}] nothing was stored", be.name);
        }
        // Control: the same list stored on the reference.
        let body = json!({ "verifiers": listed }).to_string().into_bytes();
        let put = send(&st, "PUT", &format!("/act/{reference}"), Some(&tok), "application/json", body).await;
        assert!(put.status.is_success(), "[{}] {}", be.name, put.text);
        let ok = deploy(&st, "alice", &gated_q(&r, &reference, "")).await;
        assert_eq!(ok.status, StatusCode::CREATED, "[{}] control: {}", be.name, ok.text);
    }
}

async fn a_short_key_is_secret_too_short_with_the_remedy_and_never_the_length() {
    for be in backends() {
        let st = host(be.store.clone(), true);
        let r = route("short");
        let reference = put_ref(&st, Some("alice"), "short-key", Some(&format!("[{}]", entry(&r, "alice")))).await;
        let resp = deploy(&st, "alice", &gated_q(&r, &reference, "")).await;
        assert_secret_refusal(&resp, "secret-too-short", &format!("[{}] nine bytes", be.name));
        assert!(resp.detail().contains(TOO_SHORT), "[{}] the draft's remedy: {}", be.name, resp.text);
        for n in ["9 bytes", "9-byte", "length 9", "(9)"] {
            assert!(!resp.detail().contains(n), "[{}] never prints the length: {}", be.name, resp.text);
        }
        assert!(record_json(&st, &r).is_none(), "[{}]", be.name);
        // The control at the boundary: exactly 16 bytes verifies.
        let exact = put_ref(&st, Some("alice"), "0123456789abcdef", Some(&format!("[{}]", entry(&r, "alice")))).await;
        let ok = deploy(&st, "alice", &gated_q(&r, &exact, "")).await;
        assert_eq!(ok.status, StatusCode::CREATED, "[{}] sixteen bytes: {}", be.name, ok.text);
    }
}

async fn the_secret_checks_answer_the_first_that_applies() {
    for be in backends() {
        let st = host(be.store.clone(), true);
        let r = route("ord");
        // Unbound and too short: the binding comes first.
        let both = put_ref(&st, Some("alice"), "short", None).await;
        let resp = deploy(&st, "alice", &gated_q(&r, &both, "")).await;
        assert_secret_refusal(&resp, "secret-not-bound", &format!("[{}] not-bound before too-short", be.name));
        // Not on the mount and unreadable: the mount comes first.
        let resp = deploy(&st, "bob", &gated_q(&r, "ws/1/pages/x", "")).await;
        assert_secret_refusal(&resp, "secret-not-mount", &format!("[{}] not-mount before denied", be.name));
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn an_absent_unreadable_route_secret_checks_cases() {
    crate::tests::test_support::run_async_cases!(
        an_absent_or_unreadable_reference_is_secret_denied_alike_and_before_the_binding,
        a_store_fault_reading_the_reference_is_unavailable_and_stores_nothing,
        an_unbound_route_is_secret_not_bound_and_says_which_case_with_the_entry_expected,
        a_listing_the_reference_does_not_store_lists_no_route,
        a_short_key_is_secret_too_short_with_the_remedy_and_never_the_length,
        the_secret_checks_answer_the_first_that_applies,
    );
}

// ---- warnings ---------------------------------------------------------------------------------

async fn a_secret_that_verifies_two_routes_warns_and_one_that_verifies_one_does_not() {
    for be in backends() {
        let st = host(be.store.clone(), true);
        let r = route("two");
        let reference = put_ref(
            &st,
            Some("alice"),
            GOOD_VALUE,
            Some(&format!("[{},{}]", entry(&r, "alice"), entry(&route("peer"), "alice"))),
        )
        .await;
        let resp = deploy(&st, "alice", &gated_q(&r, &reference, "")).await;
        assert_eq!(resp.status, StatusCode::CREATED, "[{}] {}", be.name, resp.text);
        assert!(
            resp.warnings().iter().any(|w| w.contains("accepted once at each listed route")),
            "[{}] the shared-secret warning: {}",
            be.name,
            resp.text
        );
        let single = route("one");
        let (ok, _) = gated(&st, "alice", &single, "").await;
        assert!(ok.warnings().is_empty(), "[{}] one route, no warning: {}", be.name, ok.text);
    }
}

async fn verify_on_a_caller_run_verb_that_imports_object_warns_of_anonymous_storage() {
    for be in backends() {
        let st = host(be.store.clone(), true);
        let object = || importing("rest-act:plugin/object@0.1.0");
        let r = route("objw");
        let reference = bound_ref(&st, "alice", &r).await;
        let resp = deploy_code(&st, "alice", &gated_q(&r, &reference, ""), object()).await;
        assert_eq!(resp.status, StatusCode::CREATED, "[{}] {}", be.name, resp.text);
        assert!(resp.warnings().iter().any(|w| w == ANON_STORAGE), "[{}] {}", be.name, resp.text);

        // Controls: running as the owner, or not importing object, draws no such warning.
        let r2 = route("objown");
        let k2 = bound_ref(&st, "alice", &r2).await;
        let own = deploy_code(&st, "alice", &gated_q(&r2, &k2, "&runs_as=owner"), object()).await;
        assert_eq!(own.status, StatusCode::CREATED, "[{}] {}", be.name, own.text);
        assert!(!own.warnings().iter().any(|w| w == ANON_STORAGE), "[{}] {}", be.name, own.text);
        let r3 = route("noobj");
        let (plain, _) = gated(&st, "alice", &r3, "").await;
        assert!(!plain.warnings().iter().any(|w| w == ANON_STORAGE), "[{}] {}", be.name, plain.text);
    }
}

// ---- owner only -------------------------------------------------------------------------------

async fn only_the_owner_sets_keeps_or_clears_verify() {
    for be in backends() {
        let st = host(be.store.clone(), true);
        let gated_route = route("own");
        gated_ok(&st, "alice", &gated_route, "").await;
        grant_write(&st, "alice", &gated_route, "bob").await;
        let before = record_json(&st, &gated_route).expect("record");

        // Bob may write, so each refusal below is the verify rule's.
        let plain_route = route("ownplain");
        let p = deploy(&st, "alice", &format!("verb={plain_route}&kind=action&exec=public&http=true")).await;
        assert_eq!(p.status, StatusCode::CREATED, "{}", p.text);
        grant_write(&st, "alice", &plain_route, "bob").await;
        let control =
            send(&st, "PUT", &format!("/act/{plain_route}/code"), Some(&token("bob")), "application/wasm", code_b())
                .await;
        assert!(
            control.status.is_success(),
            "[{}] control: a grantee replaces a verb that is not gated: {} {}",
            be.name,
            control.status,
            control.text
        );

        let bob_code =
            send(&st, "PUT", &format!("/act/{gated_route}/code"), Some(&token("bob")), "application/wasm", code_b())
                .await;
        assert_eq!(bob_code.status, StatusCode::FORBIDDEN, "[{}] a non-owner replace: {}", be.name, bob_code.text);
        assert_eq!(bob_code.code(), "forbidden", "[{}]", be.name);

        let keep = deploy(&st, "bob", &format!("verb={gated_route}&kind=action&exec=public")).await;
        assert_eq!(
            keep.status,
            StatusCode::FORBIDDEN,
            "[{}] a non-owner profile replace that keeps verify: {}",
            be.name,
            keep.text
        );
        let clear =
            deploy(&st, "bob", &format!("verb={gated_route}&kind=action&exec=public&verify=none&runs_as=caller")).await;
        assert_eq!(clear.status, StatusCode::FORBIDDEN, "[{}] a non-owner clear: {}", be.name, clear.text);

        // A non-owner may not set verify on an existing verb either.
        let bobs_ref = bound_ref(&st, "bob", &plain_route).await;
        let set = deploy(&st, "bob", &gated_q(&plain_route, &bobs_ref, "")).await;
        assert_eq!(set.status, StatusCode::FORBIDDEN, "[{}] a non-owner sets verify: {}", be.name, set.text);
        assert!(verify_of(&st, &plain_route).is_none(), "[{}] nothing was set", be.name);

        assert_eq!(
            record_json(&st, &gated_route).expect("record"),
            before,
            "[{}] the gated record is untouched",
            be.name
        );
        // The owner keeps it.
        let own =
            send(&st, "PUT", &format!("/act/{gated_route}/code"), Some(&token("alice")), "application/wasm", code_b())
                .await;
        assert!(own.status.is_success(), "[{}] the owner replaces: {}", be.name, own.text);
    }
}

// ---- replacement keeps the gate -----------------------------------------------------------------

async fn a_code_replacement_keeps_verify_and_who_accepted_it() {
    for be in backends() {
        let st = host(be.store.clone(), true);
        let r = route("keepc");
        gated_ok(&st, "alice", &r, "").await;
        let before = verify_of(&st, &r).expect("gated");
        let resp =
            send(&st, "PUT", &format!("/act/{r}/code"), Some(&token("alice")), "application/wasm", code_b()).await;
        assert!(resp.status.is_success(), "[{}] {}", be.name, resp.text);
        assert_eq!(verify_of(&st, &r), Some(before), "[{}] PUT :code keeps verify", be.name);
        let req = requires_of(&st, &r);
        assert!(req.iter().any(|t| t == "webhook-verification"), "[{}] still stamped: {req:?}", be.name);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_secret_verifies_caller_owner_replacement_cases() {
    crate::tests::test_support::run_async_cases!(
        a_secret_that_verifies_two_routes_warns_and_one_that_verifies_one_does_not,
        verify_on_a_caller_run_verb_that_imports_object_warns_of_anonymous_storage,
        only_the_owner_sets_keeps_or_clears_verify,
        a_code_replacement_keeps_verify_and_who_accepted_it,
    );
}

async fn a_profile_deploy_that_omits_verify_keeps_the_gate_and_the_declared_headers() {
    for be in backends() {
        let st = host(be.store.clone(), true);
        let r = route("keepp");
        gated_ok(&st, "alice", &r, "").await;
        let before = record_json(&st, &r).expect("record");
        let resp = deploy_code(&st, "alice", &format!("verb={r}&kind=action&exec=public"), code_b()).await;
        assert_eq!(resp.status, StatusCode::CREATED, "[{}] {}", be.name, resp.text);
        let after = record_json(&st, &r).expect("record");
        assert_eq!(
            after["http"], before["http"],
            "[{}] the whole http declaration, request headers and verify, is kept",
            be.name
        );
        assert!(after["http"]["request_headers"].to_string().contains("x-github-event"), "[{}] {after}", be.name);
        assert!(
            resp.json["http"].to_string().contains("x-github-event"),
            "[{}] the response names what it kept: {}",
            be.name,
            resp.text
        );
        assert!(resp.json["http"].to_string().contains("github"), "[{}] {}", be.name, resp.text);

        // The kept record is re-checked: the same omission with execute no longer public is refused.
        let tight = deploy(&st, "alice", &format!("verb={r}&kind=action&exec=owner")).await;
        assert_invalid(&tight, &format!("[{}] a kept gate on an owner-only execute", be.name));
        assert!(tight.detail().contains("exec=public"), "[{}] {}", be.name, tight.text);
        assert_eq!(record_json(&st, &r).expect("record")["http"], before["http"], "[{}] unchanged on refusal", be.name);
    }
}

async fn a_kept_gate_is_checked_against_the_reference_again() {
    for be in backends() {
        let st = host(be.store.clone(), true);
        let r = route("rebind");
        let reference = gated_ok(&st, "alice", &r, "").await;
        // The owner rewrites the reference so it no longer lists the route.
        let unbound = send(
            &st,
            "PUT",
            &format!("/act/{reference}"),
            Some(&token("alice")),
            "application/json",
            json!({ "verifiers": "[]" }).to_string().into_bytes(),
        )
        .await;
        assert!(unbound.status.is_success(), "setup: {}", unbound.text);
        let resp = deploy(&st, "alice", &format!("verb={r}&kind=action&exec=public")).await;
        assert_secret_refusal(
            &resp,
            "secret-not-bound",
            &format!("[{}] the carried-over record is re-checked", be.name),
        );
    }
}

/// A kept gate refuses a query declaration added by a later deploy that does not mention verify, and a deploy that
/// clears the gate (`verify=none`) may declare one.
async fn a_verify_gated_verb_cannot_gain_a_query_declaration_on_a_redeploy() {
    for be in backends() {
        let st = host(be.store.clone(), true);
        let r = route("qkeep");
        gated_ok(&st, "alice", &r, "").await;
        let before = record_json(&st, &r).expect("record");
        for extra in ["request_query=tag", "request_query=*"] {
            let resp = deploy(&st, "alice", &format!("verb={r}&kind=action&exec=public&http=true&{extra}")).await;
            assert_invalid(&resp, &format!("[{}] {extra} on a kept gate", be.name));
            assert!(resp.detail().contains("request_query"), "[{}] {}", be.name, resp.text);
            assert_eq!(record_json(&st, &r).expect("record")["http"], before["http"], "[{}] unchanged", be.name);
        }
        // Control: with the gate cleared the same declaration deploys, so the refusal above is the gate's.
        let ok = deploy(
            &st,
            "alice",
            &format!("verb={r}&kind=action&exec=public&http=true&verify=none&runs_as=caller&request_query=tag"),
        )
        .await;
        assert_eq!(ok.status, StatusCode::CREATED, "[{}] {}", be.name, ok.text);
    }
}

async fn a_rollback_keeps_verify() {
    for be in backends() {
        let st = host(be.store.clone(), true);
        let r = route("rb");
        gated_ok(&st, "alice", &r, "").await;
        let first = record_json(&st, &r).expect("record");
        let before = verify_of(&st, &r).expect("gated");
        let rep =
            send(&st, "PUT", &format!("/act/{r}/code"), Some(&token("alice")), "application/wasm", code_b()).await;
        assert!(rep.status.is_success(), "[{}] {}", be.name, rep.text);
        let hist =
            send(&st, "GET", &format!("/act/{r}/history"), Some(&token("alice")), "application/json", Vec::new()).await;
        let sha = hist.json["history"][0]["sha256"].as_str().unwrap_or_default().to_string();
        assert_eq!(
            sha,
            first["sha256"].as_str().unwrap_or_default(),
            "[{}] the history holds the first code: {}",
            be.name,
            hist.text
        );
        let body = json!({ "sha256": sha }).to_string().into_bytes();
        let rb =
            send(&st, "POST", &format!("/act/{r}/rollback"), Some(&token("alice")), "application/json", body).await;
        assert!(rb.status.is_success(), "[{}] {} {}", be.name, rb.status, rb.text);
        assert_eq!(record_json(&st, &r).expect("record")["sha256"], first["sha256"], "[{}] rolled back", be.name);
        assert_eq!(verify_of(&st, &r), Some(before), "[{}] a rollback keeps verify", be.name);
    }
}

/// The executors a deploy can run on, over one store, each with a tag for its messages.
fn each_executor(store: &Arc<dyn Store>) -> [(&'static str, Arc<AppState>); 3] {
    [("inproc", On::InProcess), ("child", On::CompileChild), ("isolated", On::Isolated)]
        .map(|(x, on)| (x, host_on(store.clone(), Some(HttpVerbsConfig::for_test(&CEILING, &[], true)), true, on)))
}

const SERVER_ONLY: [&str; 3] = ["application/problem%2Bjson", "application/problem%2Bxml", "text/event-stream"];

/// A redeploy that keeps the HTTP declaration meets the `produces` rule a deploy that states it meets.
async fn a_kept_declaration_refuses_a_produces_only_the_server_writes() {
    for be in backends() {
        for (x, st) in each_executor(&be.store) {
            let at = format!("[{} {x}]", be.name);
            let r = route("keptp");
            gated_ok(&st, "alice", &r, "").await;
            let before = record_json(&st, &r).expect("record");
            for ty in SERVER_ONLY {
                for http in ["", "&http=false"] {
                    let q = format!("verb={r}&kind=action&exec=public&produces={ty}{http}");
                    let resp = deploy_code(&st, "alice", &q, code_b()).await;
                    assert_invalid(&resp, &format!("{at} produces={ty}{http} on a kept declaration"));
                    assert!(resp.detail().contains("produces"), "{at} {ty}{http}: {}", resp.text);
                    assert_eq!(
                        resp.json["errors"][0]["source"]["parameter"], "produces",
                        "{at} {ty}{http}: {}",
                        resp.text
                    );
                    assert_eq!(record_json(&st, &r).expect("record"), before, "{at} {ty}{http}: nothing changed");
                }
            }
            // Controls: another type deploys, and so does the same type once the declaration is gone.
            let other = deploy(&st, "alice", &format!("verb={r}&kind=action&exec=public&produces=text/plain")).await;
            assert_eq!(other.status, StatusCode::CREATED, "{at} {}", other.text);
            let cleared =
                format!("verb={r}&kind=action&exec=public&verify=none&runs_as=caller&produces={}", SERVER_ONLY[0]);
            let plain = deploy(&st, "alice", &cleared).await;
            assert_eq!(plain.status, StatusCode::CREATED, "{at} a verb that is no HTTP verb: {}", plain.text);
        }
    }
}

/// The kept declaration is what admits the `request` and `response` imports, so the redeploy need not restate it.
async fn a_kept_declaration_admits_the_http_imports() {
    for be in backends() {
        for (x, st) in each_executor(&be.store) {
            let at = format!("[{} {x}]", be.name);
            let code = || {
                crate::tests::link_at_deploy_tests::verb_component(
                    r#"(import "rest-act:plugin/request@0.1.0" (instance)) (import "rest-act:plugin/response@0.1.0" (instance))"#,
                )
            };
            for http in ["", "&http=false"] {
                let r = route("kepti");
                gated_ok(&st, "alice", &r, "").await;
                let before = record_json(&st, &r).expect("record");
                let q = format!("verb={r}&kind=action&exec=public{http}");
                let resp = deploy_code(&st, "alice", &q, code()).await;
                assert_eq!(resp.status, StatusCode::CREATED, "{at} {http}: {}", resp.text);
                let after = record_json(&st, &r).expect("record");
                assert_eq!(after["http"], before["http"], "{at} {http}: the declaration is kept");
                assert_ne!(after["sha256"], before["sha256"], "{at} {http}: the code is the new one");
            }
            // Controls: with no declaration to keep, stored or not, the imports still need `http=true`.
            let gated_route = route("keptc");
            gated_ok(&st, "alice", &gated_route, "").await;
            let plain = route("keptn");
            let made = deploy(&st, "alice", &format!("verb={plain}&kind=action&exec=public&http=true")).await;
            assert_eq!(made.status, StatusCode::CREATED, "{at} {}", made.text);
            for q in [
                format!("verb={}&kind=action&exec=public", route("keptx")),
                format!("verb={plain}&kind=action&exec=public"),
                format!("verb={gated_route}&kind=action&exec=public&verify=none&runs_as=caller"),
            ] {
                let resp = deploy_code(&st, "alice", &q, code()).await;
                assert_invalid(&resp, &format!("{at} {q}"));
                assert!(resp.detail().contains("without the http parameter"), "{at} {q}: {}", resp.text);
            }
        }
    }
}

/// A refusal that depends on the stored verb comes after the owner check, so a principal who may not keep the gate
/// learns nothing of the declaration.
async fn a_kept_declaration_is_judged_after_the_owner_check() {
    for be in backends() {
        for (x, st) in each_executor(&be.store) {
            let r = route("kepto");
            gated_ok(&st, "alice", &r, "").await;
            grant_write(&st, "alice", &r, "bob").await;
            for who in ["bob", "carol"] {
                let plain = deploy(&st, who, &format!("verb={r}&kind=action")).await;
                assert_eq!(plain.status, StatusCode::FORBIDDEN, "[{} {x}] {who}: {}", be.name, plain.text);
                let typed = deploy(&st, who, &format!("verb={r}&kind=action&produces={}", SERVER_ONLY[0])).await;
                let imports = importing("rest-act:plugin/request@0.1.0");
                let imported = deploy_code(&st, who, &format!("verb={r}&kind=action"), imports).await;
                for got in [typed, imported] {
                    assert_eq!(got.status, plain.status, "[{} {x}] {who}: {}", be.name, got.text);
                    assert_eq!(got.detail(), plain.detail(), "[{} {x}] {who}", be.name);
                }
            }
        }
    }
}

/// A stored HTTP verb whose `produces` a deploy would refuse stays readable, and a policy write and a code
/// replacement of it still pass.
async fn a_stored_verb_with_such_a_produces_stays_usable() {
    for be in backends() {
        let r = route("kepts");
        {
            let st = host(be.store.clone(), true);
            gated_ok(&st, "alice", &r, "").await;
        }
        let mut rec = record_json(&host(be.store.clone(), true), &r).expect("record");
        rec["produces"] = json!("application/problem+json");
        be.store.put_deployment(&serde_json::from_value(rec).expect("record")).expect("store the record");
        for (x, st) in each_executor(&be.store) {
            let at = format!("[{} {x}]", be.name);
            let alice = token("alice");
            let meta = send(&st, "GET", &format!("/act/{r}/meta"), Some(&alice), "application/json", Vec::new()).await;
            assert_eq!(meta.status, StatusCode::OK, "{at} {}", meta.text);
            assert!(meta.text.contains("application/problem+json"), "{at} {}", meta.text);
            grant_write(&st, "alice", &r, "bob").await;
            let code = send(&st, "PUT", &format!("/act/{r}/code"), Some(&alice), "application/wasm", code_b()).await;
            assert!(code.status.is_success(), "{at} {} {}", code.status, code.text);
            let kept = record_json(&st, &r).expect("record");
            assert_eq!(kept["produces"], "application/problem+json", "{at}");
        }
    }
}

/// A node that has not yet seen another node add or clear the gate judges the code against the wrong declaration, so
/// a refusal from that asks for a retry, and the retry is judged against the stored one.
async fn a_refusal_from_a_declaration_that_changed_asks_for_a_retry() {
    use crate::coordinator::InProcessCoordinator;
    let http = || Some(HttpVerbsConfig::for_test(&CEILING, &[], true));
    for be in backends() {
        for on in [On::InProcess, On::CompileChild] {
            let stripes = InProcessCoordinator::new(be.store.clone()).expect("coordinator");
            let coord = Arc::new(crate::tests::multi_node_mem_tests::SpanningCoord(stripes));
            let node = || {
                let st = Arc::try_unwrap(host_on(be.store.clone(), http(), true, on));
                let mut st = st.unwrap_or_else(|_| panic!("state already shared"));
                st.coordinator = coord.clone();
                Arc::new(st)
            };
            let (a, b) = (node(), node());
            let r = route("keptr");
            let redeploy = |extra: &str| format!("verb={r}&kind=action&exec=public{extra}");

            gated_ok(&a, "alice", &r, "").await;
            let before = record_json(&a, &r).expect("record");
            let code = || importing("rest-act:plugin/request@0.1.0");
            let added = deploy_code(&b, "alice", &redeploy(""), code()).await;
            assert_eq!(added.status, StatusCode::CONFLICT, "[{}] the gate was added: {}", be.name, added.text);
            assert_eq!(record_json(&a, &r).expect("record"), before, "[{}] nothing changed", be.name);
            let again = deploy_code(&b, "alice", &redeploy(""), code()).await;
            assert_eq!(again.status, StatusCode::CREATED, "[{}] the retry: {}", be.name, again.text);

            let clear = deploy(&a, "alice", &redeploy("&verify=none&runs_as=caller")).await;
            assert_eq!(clear.status, StatusCode::CREATED, "[{}] {}", be.name, clear.text);
            let cleared = deploy(&b, "alice", &redeploy("&calls=*:x")).await;
            assert_eq!(cleared.status, StatusCode::CONFLICT, "[{}] the gate was cleared: {}", be.name, cleared.text);
            let again = deploy(&b, "alice", &redeploy("&calls=*:x")).await;
            assert_eq!(again.status, StatusCode::CREATED, "[{}] the retry: {}", be.name, again.text);

            // Code that passes only as an HTTP verb's is refused at the commit once the gate is gone.
            gated_ok(&b, "alice", &r, "").await;
            let clear = deploy(&a, "alice", &redeploy("&verify=none&runs_as=caller")).await;
            assert_eq!(clear.status, StatusCode::CREATED, "[{}] {}", be.name, clear.text);
            let before = record_json(&a, &r).expect("record");
            let late = deploy_code(&b, "alice", &redeploy(""), code()).await;
            assert_invalid(&late, &format!("[{}] the gate is gone", be.name));
            assert!(late.detail().contains("without the http parameter"), "[{}] {}", be.name, late.text);
            assert_eq!(record_json(&a, &r).expect("record"), before, "[{}] nothing changed", be.name);
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_kept_http_declaration_cases() {
    crate::tests::test_support::run_async_cases!(
        a_kept_declaration_refuses_a_produces_only_the_server_writes,
        a_kept_declaration_admits_the_http_imports,
        a_kept_declaration_is_judged_after_the_owner_check,
        a_stored_verb_with_such_a_produces_stays_usable,
        a_refusal_from_a_declaration_that_changed_asks_for_a_retry,
    );
}

// ---- clearing the gate of a verb that runs as its owner (D22) -------------------------------------

fn clear_q(r: &str, extra: &str) -> String {
    format!("verb={r}&kind=action&exec=public&verify=none{extra}")
}

async fn clearing_the_gate_of_an_owner_run_verb_needs_runs_as() {
    for be in backends() {
        let st = host(be.store.clone(), true);
        let r = route("f5");
        gated_ok(&st, "alice", &r, "&runs_as=owner").await;
        let before = record_json(&st, &r).expect("record");
        assert_eq!(before["runs_as_owner"], true, "[{}] setup: runs as its owner", be.name);

        let resp = deploy(&st, "alice", &clear_q(&r, "")).await;
        assert_invalid(&resp, &format!("[{}] verify=none without runs_as", be.name));
        assert_eq!(resp.detail(), F5_DETAIL, "[{}] the exact detail", be.name);
        assert_eq!(record_json(&st, &r).expect("record"), before, "[{}] the record is unchanged on refusal", be.name);
        assert!(verify_of(&st, &r).is_some(), "[{}] still verify-gated", be.name);
        assert_eq!(
            record_json(&st, &r).expect("record")["runs_as_owner"],
            true,
            "[{}] still runs as its owner",
            be.name
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_profile_deploy_gate_keeps_owner_cases() {
    crate::tests::test_support::run_async_cases!(
        a_profile_deploy_that_omits_verify_keeps_the_gate_and_the_declared_headers,
        a_kept_gate_is_checked_against_the_reference_again,
        a_verify_gated_verb_cannot_gain_a_query_declaration_on_a_redeploy,
        a_rollback_keeps_verify,
        clearing_the_gate_of_an_owner_run_verb_needs_runs_as,
    );
}

async fn clearing_with_runs_as_caller_deploys_and_the_verb_runs_as_the_caller() {
    for be in backends() {
        let st = host(be.store.clone(), true);
        let r = route("f5c");
        gated_ok(&st, "alice", &r, "&runs_as=owner").await;
        let resp = deploy(&st, "alice", &clear_q(&r, "&runs_as=caller")).await;
        assert_eq!(resp.status, StatusCode::CREATED, "[{}] {}", be.name, resp.text);
        assert!(verify_of(&st, &r).is_none(), "[{}] the gate is cleared", be.name);
        let rec = record_json(&st, &r).expect("record");
        assert!(!rec["runs_as_owner"].as_bool().unwrap_or(false), "[{}] runs as the caller", be.name);
        let req = requires_of(&st, &r);
        assert!(
            !req.iter().any(|t| t == "webhook-verification"),
            "[{}] the stamp goes with the gate: {req:?}",
            be.name
        );
    }
}

async fn clearing_with_runs_as_owner_and_public_execute_deploys_with_a_warning() {
    for be in backends() {
        let st = host(be.store.clone(), true);
        let r = route("f5o");
        gated_ok(&st, "alice", &r, "&runs_as=owner").await;
        let resp = deploy(&st, "alice", &clear_q(&r, "&runs_as=owner&http=true")).await;
        assert_eq!(resp.status, StatusCode::CREATED, "[{}] {}", be.name, resp.text);
        assert!(verify_of(&st, &r).is_none(), "[{}]", be.name);
        assert_eq!(record_json(&st, &r).expect("record")["runs_as_owner"], true, "[{}]", be.name);
        assert!(
            resp.warnings().iter().any(|w| w.contains("anyone") && w.contains("owner")),
            "[{}] anyone may now run it as its owner: {}",
            be.name,
            resp.text
        );

        // The control: the same on a verb whose execute does not admit the anonymous principal.
        let r2 = route("f5o2");
        gated_ok(&st, "alice", &r2, "&runs_as=owner").await;
        let quiet =
            deploy(&st, "alice", &format!("verb={r2}&kind=action&verify=none&runs_as=owner&exec=owner&http=true"))
                .await;
        assert_eq!(quiet.status, StatusCode::CREATED, "[{}] {}", be.name, quiet.text);
        assert!(quiet.warnings().is_empty(), "[{}] owner-only execute needs no warning: {}", be.name, quiet.text);
    }
}

async fn clearing_the_gate_of_a_caller_run_verb_needs_no_runs_as() {
    for be in backends() {
        let st = host(be.store.clone(), true);
        let r = route("f5k");
        gated_ok(&st, "alice", &r, "").await;
        assert!(!record_json(&st, &r).expect("record")["runs_as_owner"].as_bool().unwrap_or(false));
        let resp = deploy(&st, "alice", &clear_q(&r, "")).await;
        assert_eq!(resp.status, StatusCode::CREATED, "[{}] {}", be.name, resp.text);
        assert!(verify_of(&st, &r).is_none(), "[{}]", be.name);
    }
}

// ---- llm (S-1) ----------------------------------------------------------------------------------------

fn llm_code() -> Vec<u8> {
    importing("rest-act:plugin/llm@0.1.0")
}

async fn llm_and_verify_refuse_each_other_whatever_the_order() {
    for be in backends() {
        let st = host(be.store.clone(), true);

        // One deployment that sets both.
        let r = route("llm1");
        let k = bound_ref(&st, "alice", &r).await;
        let both = deploy_code(&st, "alice", &gated_q(&r, &k, "&llm=allow"), llm_code()).await;
        assert_invalid(&both, &format!("[{}] llm=allow with verify", be.name));
        assert!(both.detail().contains(LLM_DETAIL), "[{}] the detail: {}", be.name, both.text);
        assert!(both.detail().contains("llm=deny"), "[{}] names the way to deploy: {}", be.name, both.text);
        assert!(record_json(&st, &r).is_none(), "[{}] nothing deployed", be.name);

        // llm first, verify second: the verb holds llm, so verify is refused.
        let r2 = route("llm2");
        let first =
            deploy_code(&st, "alice", &format!("verb={r2}&kind=action&exec=public&http=true&llm=allow"), llm_code())
                .await;
        assert_eq!(first.status, StatusCode::CREATED, "[{}] setup: {}", be.name, first.text);
        let k2 = bound_ref(&st, "alice", &r2).await;
        let second = deploy_code(&st, "alice", &gated_q(&r2, &k2, ""), llm_code()).await;
        assert_invalid(&second, &format!("[{}] verify on a verb that holds llm", be.name));
        assert!(
            second.detail().contains(LLM_DETAIL) && second.detail().contains("llm=deny"),
            "[{}] {}",
            be.name,
            second.text
        );
        assert!(verify_of(&st, &r2).is_none(), "[{}] verify was not set", be.name);

        // verify first, llm second: the gate is kept, so the grant is refused.
        let r3 = route("llm3");
        let k3 = bound_ref(&st, "alice", &r3).await;
        let gated_first = deploy_code(&st, "alice", &gated_q(&r3, &k3, "&llm=deny"), llm_code()).await;
        assert_eq!(gated_first.status, StatusCode::CREATED, "[{}] llm=deny deploys: {}", be.name, gated_first.text);
        assert!(!record_json(&st, &r3).expect("record")["granted_llm"].as_bool().unwrap_or(false), "[{}]", be.name);
        let before = record_json(&st, &r3).expect("record");
        let grant =
            deploy_code(&st, "alice", &format!("verb={r3}&kind=action&exec=public&llm=allow"), llm_code()).await;
        assert_invalid(&grant, &format!("[{}] llm=allow on a verify-gated verb", be.name));
        assert!(grant.detail().contains(LLM_DETAIL), "[{}] {}", be.name, grant.text);
        assert_eq!(record_json(&st, &r3).expect("record"), before, "[{}] unchanged on refusal", be.name);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn clearing_with_runs_owner_gate_verify_cases() {
    crate::tests::test_support::run_async_cases!(
        clearing_with_runs_as_caller_deploys_and_the_verb_runs_as_the_caller,
        clearing_with_runs_as_owner_and_public_execute_deploys_with_a_warning,
        clearing_the_gate_of_a_caller_run_verb_needs_no_runs_as,
        llm_and_verify_refuse_each_other_whatever_the_order,
    );
}

async fn a_code_replacement_that_adds_an_llm_import_to_a_verify_gated_verb_grants_no_llm() {
    for be in backends() {
        let st = host(be.store.clone(), true);
        let r = route("llmput");
        gated_ok(&st, "alice", &r, "").await;
        assert!(
            !st.exec.verb_info(&r).expect("deployed").granted_llm,
            "[{}] control: no llm import, no effective llm",
            be.name
        );
        // The verb was deployed with no llm flag, so the record holds no llm grant, and a code write changes no
        // grant: the import is accepted and gives nothing (ADR-0205).
        let put =
            send(&st, "PUT", &format!("/act/{r}/code"), Some(&token("alice")), "application/wasm", llm_code()).await;
        assert!(put.status.is_success(), "[{}] code that adds an llm import: {} {}", be.name, put.status, put.text);
        assert!(!st.exec.verb_info(&r).expect("deployed").granted_llm, "[{}] still no llm", be.name);

        let ok = send(&st, "PUT", &format!("/act/{r}/code"), Some(&token("alice")), "application/wasm", code_b()).await;
        assert!(
            ok.status.is_success(),
            "[{}] a replacement without the import is fine: {} {}",
            be.name,
            ok.status,
            ok.text
        );
    }
}

async fn a_verify_gated_verb_that_does_not_import_llm_deploys_without_llm_deny() {
    let st = host(Arc::new(crate::store::MemStore::new()), true);
    let r = route("nollm");
    gated_ok(&st, "alice", &r, "").await;
    // The control for the refusals above: the refusal is the grant's, not verify's.
    let r2 = route("llmok");
    let ok =
        deploy_code(&st, "alice", &format!("verb={r2}&kind=action&exec=public&http=true&llm=allow"), llm_code()).await;
    assert_eq!(ok.status, StatusCode::CREATED, "{}", ok.text);
}

async fn the_llm_parameter_stays_strict_under_verify() {
    let st = host(Arc::new(crate::store::MemStore::new()), true);
    let r = route("llmbad");
    let k = bound_ref(&st, "alice", &r).await;
    let resp = deploy(&st, "alice", &gated_q(&r, &k, "&llm=maybe")).await;
    assert_invalid(&resp, "llm=maybe");
    assert!(resp.detail().contains("llm"), "names the parameter: {}", resp.text);
}

// ---- object-cas (C-1) ------------------------------------------------------------------------------------

async fn http_with_object_cas_is_refused_naming_both() {
    for be in backends() {
        let st = host(be.store.clone(), true);
        let r = route("cas");
        let resp = deploy(&st, "alice", &format!("verb={r}&kind=action&http=true&requires=object-cas")).await;
        assert_invalid(&resp, &format!("[{}] http with object-cas", be.name));
        assert!(
            resp.detail().contains("http") && resp.detail().contains("object-cas"),
            "[{}] names both: {}",
            be.name,
            resp.text
        );
        assert!(record_json(&st, &r).is_none(), "[{}]", be.name);
        // The controls: each half alone deploys.
        let cas = deploy(&st, "alice", &format!("verb={}&kind=action&requires=object-cas", route("casonly"))).await;
        assert_eq!(cas.status, StatusCode::CREATED, "[{}] {}", be.name, cas.text);
        let http = deploy(&st, "alice", &format!("verb={}&kind=action&http=true", route("httponly"))).await;
        assert_eq!(http.status, StatusCode::CREATED, "[{}] {}", be.name, http.text);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_code_replacement_gated_parameter_object_cases() {
    crate::tests::test_support::run_async_cases!(
        a_code_replacement_that_adds_an_llm_import_to_a_verify_gated_verb_grants_no_llm,
        a_verify_gated_verb_that_does_not_import_llm_deploys_without_llm_deny,
        the_llm_parameter_stays_strict_under_verify,
        http_with_object_cas_is_refused_naming_both,
    );
}

// ---- the parameter-list detail ------------------------------------------------------------------------------

async fn an_unadvertised_token_names_the_feature_in_the_unknown_parameter_detail() {
    let store = || -> Arc<dyn Store> { Arc::new(crate::store::MemStore::new()) };
    // Only verb-http-handler is on.
    let st = host(store(), false);
    for p in ["verify=github", "verify_secret=ws/1/secrets/x"] {
        let name = p.split('=').next().unwrap_or("");
        let resp = deploy(&st, "alice", &format!("verb={}&kind=action&http=true&{p}", route("w"))).await;
        assert_invalid(&resp, p);
        assert_eq!(
            resp.detail(),
            format!("unknown deploy parameter '{name}': it needs the feature 'webhook-verification', which this server does not advertise"),
            "{p}"
        );
    }
    // No HTTP token at all.
    let off = host_with(store(), None, true);
    for p in ["http=true", "request_headers=x-a", "http_produces=text/csv", "redirects=none"] {
        let name = p.split('=').next().unwrap_or("");
        let resp = deploy(&off, "alice", &format!("verb={}&kind=action&{p}", route("h"))).await;
        assert_invalid(&resp, p);
        assert_eq!(
            resp.detail(),
            format!("unknown deploy parameter '{name}': it needs the feature 'verb-http-handler', which this server does not advertise"),
            "{p}"
        );
    }
    // The control: a parameter no token adds is just unknown.
    let resp = deploy(&off, "alice", &format!("verb={}&kind=action&frobnicate=1", route("u"))).await;
    assert_invalid(&resp, "an unknown parameter");
    assert!(resp.detail().contains("frobnicate") && !resp.detail().contains("needs the feature"), "{}", resp.text);
}

async fn no_deploy_detail_says_not_supported_by_this_server() {
    for webhooks in [false, true] {
        let st = host(Arc::new(crate::store::MemStore::new()), webhooks);
        let k = format!("ws/1/secrets/{}", uniq("k"));
        let mut bodies = Vec::new();
        for q in [
            format!("verb={}&kind=action&exec=public&http=true&verify=github&verify_secret={k}", route("n1")),
            format!("verb={}&kind=action&verify=github", route("n2")),
            format!("verb={}&kind=action&verify_secret={k}", route("n3")),
            format!("verb={}&kind=action&exec=public&http=true&verify=none", route("n4")),
            format!("verb={}&kind=action&http=true&verify=nonesuch&verify_secret={k}", route("n5")),
        ] {
            bodies.push((q.clone(), deploy(&st, "alice", &q).await));
        }
        for (q, r) in bodies {
            assert!(!r.text.contains(NOT_SUPPORTED), "[webhooks={webhooks}] {q}: {}", r.text);
        }
    }
}

// ---- a verify-gated verb with only the webhook switch off --------------------------------------------------

async fn a_verify_gated_verb_answers_501_naming_webhook_verification_when_only_that_switch_is_off() {
    for be in backends() {
        let on = host(be.store.clone(), true);
        let r = route("sw");
        gated_ok(&on, "alice", &r, "").await;

        // A restart with HTTP verbs on and webhook verification off.
        let off = host(be.store.clone(), false);
        let resp =
            send(&off, "POST", &format!("/act/{r}"), Some(&token("alice")), "application/json", b"{}".to_vec()).await;
        assert_eq!(resp.status, StatusCode::NOT_IMPLEMENTED, "[{}] {}", be.name, resp.text);
        assert_eq!(resp.code(), "unsupported-feature", "[{}] {}", be.name, resp.text);
        assert!(resp.detail().contains("webhook-verification"), "[{}] names the token: {}", be.name, resp.text);
        assert!(!resp.detail().contains("verb-http-handler"), "[{}] the HTTP switch is on: {}", be.name, resp.text);
        assert!(verify_of(&off, &r).is_some(), "[{}] the record is not rewritten by being refused", be.name);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn an_unadvertised_token_detail_gated_cases() {
    crate::tests::test_support::run_async_cases!(
        an_unadvertised_token_names_the_feature_in_the_unknown_parameter_detail,
        no_deploy_detail_says_not_supported_by_this_server,
        a_verify_gated_verb_answers_501_naming_webhook_verification_when_only_that_switch_is_off,
    );
}

// ---- verify=none clears the http declaration with the gate (D22) ----------------------------------

async fn verify_none_without_http_drops_the_declaration_and_warns() {
    for be in backends() {
        let st = host(be.store.clone(), true);
        let r = route("retire");
        gated_ok(&st, "alice", &r, "").await;
        let resp = deploy(&st, "alice", &clear_q(&r, "&runs_as=caller")).await;
        assert_eq!(resp.status, StatusCode::CREATED, "[{}] {}", be.name, resp.text);
        let rec = record_json(&st, &r).expect("record");
        assert!(rec["http"].is_null(), "[{}] the declaration goes with the gate: {}", be.name, rec["http"]);
        assert!(resp.json["http"].is_null(), "[{}] the response shows no http: {}", be.name, resp.text);
        assert!(
            resp.warnings().iter().any(|w| w.contains("removes the http declaration")),
            "[{}] the drop warns: {}",
            be.name,
            resp.text
        );
        let req = requires_of(&st, &r);
        assert!(
            !req.iter().any(|t| t == "verb-http-handler" || t == "webhook-verification"),
            "[{}] stamps go too: {req:?}",
            be.name
        );
    }
}

async fn verify_none_with_http_true_declares_http_again_without_the_gate() {
    for be in backends() {
        let st = host(be.store.clone(), true);
        let r = route("redecl");
        gated_ok(&st, "alice", &r, "").await;
        let resp = deploy(&st, "alice", &clear_q(&r, "&runs_as=caller&http=true")).await;
        assert_eq!(resp.status, StatusCode::CREATED, "[{}] {}", be.name, resp.text);
        let rec = record_json(&st, &r).expect("record");
        assert!(rec["http"].is_object(), "[{}] http is declared again: {rec}", be.name);
        assert!(rec["http"]["verify"].is_null(), "[{}] without the gate", be.name);
        assert!(
            !rec["http"].to_string().contains("x-github-event"),
            "[{}] the old headers do not carry over: {rec}",
            be.name
        );
        assert!(
            !resp.warnings().iter().any(|w| w.contains("removes the http declaration")),
            "[{}] {}",
            be.name,
            resp.text
        );
    }
}

// ---- parameter hygiene ----------------------------------------------------------------------------

async fn a_code_replacement_with_a_verify_parameter_does_not_blame_the_switch() {
    for be in backends() {
        let st = host(be.store.clone(), true);
        let r = route("putcode");
        gated_ok(&st, "alice", &r, "").await;
        let resp = send(
            &st,
            "PUT",
            &format!("/act/{r}/code?verify=none"),
            Some(&token("alice")),
            "application/wasm",
            code_b(),
        )
        .await;
        assert_invalid(&resp, &format!("[{}] PUT :code takes no parameters", be.name));
        assert!(resp.detail().contains("takes no parameters"), "[{}] {}", be.name, resp.text);
        assert!(!resp.detail().contains("does not advertise"), "[{}] the switch is on: {}", be.name, resp.text);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn verify_none_without_http_replacement_cases() {
    crate::tests::test_support::run_async_cases!(
        verify_none_without_http_drops_the_declaration_and_warns,
        verify_none_with_http_true_declares_http_again_without_the_gate,
        a_code_replacement_with_a_verify_parameter_does_not_blame_the_switch,
    );
}

async fn a_repeated_verify_parameter_is_refused() {
    for be in backends() {
        let st = host(be.store.clone(), true);
        let r = route("twice");
        let reference = bound_ref(&st, "alice", &r).await;
        let q = gated_q(&r, &reference, "&verify=none");
        let resp = deploy(&st, "alice", &q).await;
        assert_invalid(&resp, &format!("[{}] verify twice", be.name));
        assert!(resp.detail().contains("given more than once"), "[{}] {}", be.name, resp.text);
        assert!(verify_of(&st, &r).is_none(), "[{}] nothing deployed", be.name);
    }
}

async fn a_non_canonical_secret_reference_is_refused() {
    for be in backends() {
        let st = host(be.store.clone(), true);
        let r = route("canon");
        let reference = bound_ref(&st, "alice", &r).await;
        let sloppy = reference.replacen("secrets/", "secrets//", 1);
        let resp = deploy(&st, "alice", &gated_q(&r, &sloppy, "")).await;
        assert_secret_refusal(&resp, "secret-not-mount", &format!("[{}] a path with an empty segment", be.name));
        assert!(verify_of(&st, &r).is_none(), "[{}] nothing stored: {}", be.name, resp.text);
    }
}

// ---- warnings and details that name the right cause -------------------------------------------------

async fn a_standard_webhooks_secret_that_is_not_base64_says_so_under_secret_too_short() {
    for be in backends() {
        let st = host(be.store.clone(), true);
        let r = route("b64");
        let reference =
            put_ref(&st, Some("alice"), "this is !! not base64 ??", Some(&format!("[{}]", entry(&r, "alice")))).await;
        let q =
            format!("verb={r}&kind=action&exec=public&http=true&verify=standard-webhooks&verify_secret={reference}");
        let resp = deploy(&st, "alice", &q).await;
        assert_secret_refusal(&resp, "secret-too-short", &format!("[{}] not base64", be.name));
        assert!(resp.detail().contains("not valid base64"), "[{}] names the real cause: {}", be.name, resp.text);
        assert!(!resp.detail().contains(TOO_SHORT), "[{}] not the length remedy: {}", be.name, resp.text);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_repeated_verify_canonical_webhooks_cases() {
    crate::tests::test_support::run_async_cases!(
        a_repeated_verify_parameter_is_refused,
        a_non_canonical_secret_reference_is_refused,
        a_standard_webhooks_secret_that_is_not_base64_says_so_under_secret_too_short,
    );
}

async fn clearing_a_verb_that_never_had_a_gate_draws_no_owner_run_warning() {
    for be in backends() {
        let st = host(be.store.clone(), true);
        let r = route("nogate");
        let first = deploy(&st, "alice", &format!("verb={r}&kind=action&exec=public&http=true&runs_as=owner")).await;
        assert_eq!(first.status, StatusCode::CREATED, "[{}] {}", be.name, first.text);
        let resp = deploy(&st, "alice", &clear_q(&r, "&runs_as=owner&http=true")).await;
        assert_eq!(resp.status, StatusCode::CREATED, "[{}] {}", be.name, resp.text);
        assert!(
            !resp.warnings().iter().any(|w| w.contains("anyone")),
            "[{}] there was no gate to clear: {}",
            be.name,
            resp.text
        );
    }
}

async fn the_anonymous_storage_warning_needs_the_object_grant() {
    for be in backends() {
        let st = host(be.store.clone(), true);
        let r = route("objdeny");
        let reference = bound_ref(&st, "alice", &r).await;
        let resp = deploy_code(
            &st,
            "alice",
            &gated_q(&r, &reference, "&object=deny"),
            importing("rest-act:plugin/object@0.1.0"),
        )
        .await;
        assert_eq!(resp.status, StatusCode::CREATED, "[{}] {}", be.name, resp.text);
        assert!(
            !resp.warnings().iter().any(|w| w == ANON_STORAGE),
            "[{}] no storage is granted: {}",
            be.name,
            resp.text
        );
    }
}

// ---- discovery and OpenAPI name the scheme only ----------------------------------------------

/// A deployed verify-gated verb is listed with `httpVerb.verify == {scheme}` by discovery and by
/// `/openapi.json`, to an authenticated caller and to an anonymous one, and neither rendering carries
/// the secret reference, its path or the acceptor (ADR-0161 D24).
async fn discovery_and_openapi_render_verify_as_the_scheme_only() {
    for be in backends() {
        let st = host(be.store.clone(), true);
        // A verb requiring a token the server does not advertise is hidden from every listing, so
        // the token is advertised here whatever the discovery document's own feature list says.
        let mut features = st.exec.advertised_features().map(|f| (*f).clone()).unwrap_or_default();
        features.insert("webhook-verification".to_string());
        st.exec.set_advertised_features(Arc::new(features));
        let r = route("disc");
        let reference = gated_ok(&st, "alice", &r, "").await;
        let plain_route = route("discplain");
        let plain = deploy(&st, "alice", &format!("verb={plain_route}&kind=action&exec=public&http=true")).await;
        assert_eq!(plain.status, StatusCode::CREATED, "[{}] setup: {}", be.name, plain.text);
        let tok = token("alice");
        for (who, bearer) in [("alice", Some(tok.as_str())), ("anonymous", None)] {
            let disc = send(&st, "GET", "/.well-known/restact", bearer, "application/json", Vec::new()).await;
            assert_eq!(disc.status, StatusCode::OK, "[{} {who}] {}", be.name, disc.text);
            let entry = disc.json["verbs"]
                .as_array()
                .expect("verbs")
                .iter()
                .find(|e| e["route"] == r.as_str())
                .cloned()
                .unwrap_or_else(|| panic!("[{} {who}] the verb is listed: {}", be.name, disc.text));
            assert_eq!(
                entry["verb"]["httpVerb"]["verify"],
                json!({"scheme": "github"}),
                "[{} {who}] discovery: {entry}",
                be.name
            );
            let control = disc.json["verbs"]
                .as_array()
                .expect("verbs")
                .iter()
                .find(|e| e["route"] == plain_route.as_str())
                .cloned()
                .unwrap_or_else(|| panic!("[{} {who}] control listed", be.name));
            assert!(
                control["verb"]["httpVerb"].get("verify").is_none(),
                "[{} {who}] an unverified verb has no verify: {control}",
                be.name
            );

            let oa = send(&st, "GET", "/openapi.json", bearer, "application/json", Vec::new()).await;
            assert_eq!(oa.status, StatusCode::OK, "[{} {who}] {}", be.name, oa.text);
            let ops: Vec<&Value> = oa.json["paths"]
                .as_object()
                .expect("paths")
                .iter()
                .filter(|(k, _)| k.ends_with(r.rsplit(':').next().unwrap()))
                .flat_map(|(_, item)| item.as_object().expect("item").values())
                .collect();
            assert_eq!(ops.len(), 1, "[{} {who}] one operation for the verb: {}", be.name, oa.json["paths"]);
            assert_eq!(
                ops[0]["x-restact-verb"]["httpVerb"]["verify"],
                json!({"scheme": "github"}),
                "[{} {who}] openapi: {}",
                be.name,
                ops[0]
            );

            for (what, text) in [("discovery", entry.to_string()), ("openapi", ops[0].to_string())] {
                for leak in [reference.as_str(), "ws/1/secrets", "accepted_by", "acceptedBy"] {
                    assert!(!text.contains(leak), "[{} {who}] {what} must not carry `{leak}`: {text}", be.name);
                }
            }
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn clearing_a_verb_storage_openapi_cases() {
    crate::tests::test_support::run_async_cases!(
        clearing_a_verb_that_never_had_a_gate_draws_no_owner_run_warning,
        the_anonymous_storage_warning_needs_the_object_grant,
        discovery_and_openapi_render_verify_as_the_scheme_only,
    );
}
