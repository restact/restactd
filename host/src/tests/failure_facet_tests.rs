//! `restact_failure` at the `/mcp` endpoint (ADR-0214): a tool error carries what the HTTP API answers the
//! same call and credential with, the member included only for a caller who may replace the failed code.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use serde_json::{json, Value};
use tower::ServiceExt;
use tracing_subscriber::layer::SubscriberExt;

use crate::app_state::AppState;
use crate::http_verb::HttpVerbsConfig;
use crate::store::{MemStore, Store};
use crate::telemetry::test_capture::CaptureLayer;
use crate::tests::failure_authority_tests::{
    admit_carol, delegated, put_object, replaced, set_policy, sub_token, throwing,
};
use crate::tests::failure_detail_tests::{
    assert_no_runtime_text, deploy_failing, deploy_js, js_runner, ns, run, state, worlds, Failing, MARK,
};
use crate::tests::grants_tests::{token, Resp};
use crate::tests::sec_principal_tests::stock;
use crate::wasm_exec::WasmtimeExecutor;

/// Mints are rate-limited per subject across the test process, so this module has its own owner.
const OWNER: &str = "ff-owner";

fn mcp_on(st: Arc<AppState>) -> Arc<AppState> {
    let mut st = Arc::try_unwrap(st).unwrap_or_else(|_| panic!("state already shared"));
    st.mcp_enabled = true;
    st.http_verbs = Some(HttpVerbsConfig::for_test(&[], &[], false));
    let st = Arc::new(st);
    crate::discovery::refresh_advertised_features(&st);
    st
}

/// Both executors, with the facet mounted.
fn facets() -> Vec<(String, Arc<AppState>, Box<dyn std::any::Any>)> {
    worlds().into_iter().map(|(name, st, keep)| (name, mcp_on(st), keep)).collect()
}

async fn tool(st: &Arc<AppState>, who: Option<&str>, name: &str, args: Value) -> Resp {
    rpc(st, who, "tools/call", json!({"name": name, "arguments": args})).await
}

async fn rpc(st: &Arc<AppState>, who: Option<&str>, method: &str, params: Value) -> Resp {
    let body = json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params});
    let mut req = Request::builder()
        .method("POST")
        .uri("/mcp")
        .header(header::HOST, "localhost")
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::ACCEPT, "application/json, text/event-stream")
        .header("mcp-protocol-version", "2025-11-25");
    if let Some(t) = who {
        req = req.header(header::AUTHORIZATION, format!("Bearer {t}"));
    }
    let req = req.body(Body::from(body.to_string())).unwrap();
    let resp = crate::grants::test_router(st).oneshot(req).await.expect("response");
    let (status, headers) = (resp.status(), resp.headers().clone());
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.expect("body");
    let text = String::from_utf8_lossy(&bytes).to_string();
    let json = serde_json::from_str(&text).unwrap_or(Value::Null);
    Resp { status, headers, text, json }
}

async fn action(st: &Arc<AppState>, who: Option<&str>, route: &str) -> Resp {
    tool(st, who, "call_action", json!({"route": route, "input": {}})).await
}

async fn function(st: &Arc<AppState>, who: Option<&str>, route: &str) -> Resp {
    tool(st, who, "call_function", json!({"route": route, "input": {}})).await
}

async fn operation(st: &Arc<AppState>, who: Option<&str>, id: &str) -> Resp {
    tool(st, who, "get_operation", json!({"name": format!("operations/{id}")})).await
}

async fn http_get(st: &Arc<AppState>, who: Option<&str>, path: &str) -> Resp {
    stock(st, "GET", path, who, &[], None).await
}

async fn deploy_function(st: &Arc<AppState>, who: &str, route: &str, extra: &str, src: &str) {
    let uri = format!("/act/modules?verb={route}&kind=function&exec=public&wall_ms=30000&lang=text/javascript{extra}");
    let req = Request::builder()
        .method("POST")
        .uri(uri)
        .header(header::HOST, "localhost")
        .header(header::AUTHORIZATION, format!("Bearer {who}"))
        .header(header::CONTENT_TYPE, "text/javascript")
        .body(Body::from(src.to_string()))
        .unwrap();
    let resp = crate::grants::test_router(st).oneshot(req).await.expect("response");
    assert_eq!(resp.status(), StatusCode::CREATED, "deploy {route}");
}

async fn start(st: &Arc<AppState>, who: &str, route: &str) -> String {
    let uri = format!("/act/{route}");
    let r = stock(st, "POST", &uri, Some(who), &[("prefer", "respond-async")], Some(json!({}))).await;
    assert_eq!(r.status, StatusCode::ACCEPTED, "respond-async start of {route}: {}", r.text);
    let id = r.json["name"].as_str().and_then(|n| n.strip_prefix("operations/")).expect("name").to_string();
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        if http_get(st, Some(who), &format!("/operations/{id}")).await.json["done"] == true {
            return id;
        }
        assert!(Instant::now() < deadline, "operation {id} never settled");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// The tool result's structured content, which the one text item repeats as JSON.
#[track_caller]
fn structured(what: &str, r: &Resp, is_error: bool) -> Value {
    assert_eq!(r.status, StatusCode::OK, "{what}: {}", r.text);
    let result = &r.json["result"];
    assert_eq!(result["isError"], is_error, "{what}: {}", r.text);
    let content = result["content"].as_array().unwrap_or_else(|| panic!("{what}: no content: {}", r.text));
    assert_eq!(content.len(), 1, "{what}: {}", r.text);
    let text = content[0]["text"].as_str().unwrap_or_else(|| panic!("{what}: no text item: {}", r.text));
    let repeated: Value = serde_json::from_str(text).unwrap_or_else(|_| panic!("{what}: not JSON: {text}"));
    assert_eq!(repeated, result["structuredContent"], "{what}: the two forms differ");
    repeated
}

/// Mutant: drop the header `authenticate_post` adds, or add it to tool calls alone.
#[track_caller]
fn assert_no_store(what: &str, r: &Resp) {
    let sent: Vec<_> = r.headers.get_all(header::CACHE_CONTROL).iter().collect();
    assert_eq!(sent, ["no-store"], "{what}: {:?}", r.headers);
    assert!(!r.headers.contains_key(header::EXPIRES), "{what}: {:?}", r.headers);
}

/// A permitted caller: the tool error is the HTTP problem, member and all.
#[track_caller]
fn assert_member(what: &str, mcp: &Resp, http: &Resp, route: &str) {
    let member = &http.json["restact_failure"];
    assert!(member["message"].is_string(), "{what}: setup, HTTP gives the member: {}", http.text);
    // A trap's member names no verb.
    if http.json["restact_code"] != "trap" {
        assert_eq!(member["source"]["name"], route, "{what}: {}", http.text);
    }
    assert_eq!(structured(what, mcp, true), http.json, "{what}: not what HTTP gives");
    assert_no_store(what, mcp);
}

/// A refused caller: the HTTP problem without the member, and nothing of the failure in the whole answer.
#[track_caller]
fn assert_refused(what: &str, mcp: &Resp, http: &Resp) {
    assert_no_runtime_text(&format!("{what} over HTTP"), http);
    assert!(http.json["restact_code"].is_string(), "{what}: setup, the call failed: {}", http.text);
    assert_eq!(structured(what, mcp, true), http.json, "{what}: not what HTTP gives");
    assert_no_runtime_text(what, mcp);
    assert_no_store(what, mcp);
}

#[tokio::test]
async fn the_owner_reads_the_member_from_every_tool_that_runs_a_verb() {
    if js_runner().is_none() {
        return;
    }
    let mut kinds = vec![Failing::Js, Failing::Trap];
    if crate::tests::http_verb_py_tests::py_runner().is_some() {
        kinds.push(Failing::Py);
    }
    let src = throwing(MARK);
    for (name, st, _keep) in facets() {
        let alice = token(OWNER);
        let who = Some(alice.as_str());
        for how in &kinds {
            let route = format!("{}:run", ns());
            deploy_failing(&st, &alice, &route, *how, MARK).await;
            let http = run(&st, who, &route).await;
            assert_member(&format!("{name} call_action {how:?}"), &action(&st, who, &route).await, &http, &route);
        }

        let route = format!("{}:read", ns());
        deploy_function(&st, &alice, &route, "", &src).await;
        let http = http_get(&st, who, &format!("/act/{route}?input=%7B%7D")).await;
        assert_member(&format!("{name} call_function"), &function(&st, who, &route).await, &http, &route);

        // An object read an accessor serves over HTTP is `call_function` of that accessor here.
        let obj = ns();
        let accessor = format!("{obj}:get");
        put_object(&st, &alice, &obj, json!({"k": 1})).await;
        deploy_function(&st, &alice, &accessor, "", &src).await;
        let http = http_get(&st, who, &format!("/act/{obj}")).await;
        assert_member(&format!("{name} accessor"), &function(&st, who, &accessor).await, &http, &accessor);

        let route = format!("{}:hook", ns());
        let handler = format!("function handle(i){{ throw new Error(\"{MARK}\"); }}");
        deploy_js(&st, &alice, &route, "&http=true&llm=deny", &handler).await;
        let http = run(&st, who, &route).await;
        assert_member(&format!("{name} HTTP verb"), &action(&st, who, &route).await, &http, &route);
    }
}

#[tokio::test]
async fn a_write_grantee_and_a_writing_delegate_read_the_member() {
    if js_runner().is_none() {
        return;
    }
    for (name, st, _keep) in facets() {
        let alice = token(OWNER);
        let route = format!("{}:run", ns());
        deploy_js(&st, &alice, &route, "", &throwing(MARK)).await;
        admit_carol(&st, OWNER, &route).await;
        let carol = token("carol");
        let delegate = delegated(&st, OWNER, false).await;
        for (what, tok) in [("write grantee", &carol), ("writing delegate", &delegate)] {
            let http = run(&st, Some(tok), &route).await;
            assert_member(&format!("{name} {what}"), &action(&st, Some(tok), &route).await, &http, &route);
        }
    }
}

#[tokio::test]
async fn on_a_host_with_no_authentication_the_anonymous_caller_reads_the_member() {
    let Some(js) = js_runner() else { return };
    let store: Arc<dyn Store> = Arc::new(MemStore::new());
    let exec = WasmtimeExecutor::new(store.clone()).expect("executor");
    let st = crate::tests::http_tests::mk_state(Arc::new(exec), None, Default::default());
    let mut st = Arc::try_unwrap(st).unwrap_or_else(|_| panic!("state already shared"));
    st.store = store;
    let st = Arc::new(st);
    crate::bootstrap::bootstrap_js_runner(&st, &js);
    let st = mcp_on(st);
    let route = format!("{}a:run", ns());
    let uri = format!("/act/modules?verb={route}&kind=action&exec=public&wall_ms=30000&lang=text/javascript");
    let req = Request::builder()
        .method("POST")
        .uri(uri)
        .header(header::HOST, "localhost")
        .header(header::CONTENT_TYPE, "text/javascript")
        .body(Body::from(throwing(MARK)))
        .unwrap();
    let resp = crate::build_router(st.clone(), Vec::new()).oneshot(req).await.expect("response");
    assert_eq!(resp.status(), StatusCode::CREATED);
    let http = run(&st, None, &route).await;
    assert_member("anonymous, no auth", &action(&st, None, &route).await, &http, &route);
}

/// Mutant for the refused cells: test the verb the call named instead of the one that failed.
#[tokio::test]
async fn a_composed_failure_is_tested_on_the_callee() {
    if js_runner().is_none() {
        return;
    }
    for (name, st, _keep) in facets() {
        let (alice, carol, bob) = (token(OWNER), token("carol"), token("bob"));
        let n = ns();
        let (callee, outer) = (format!("{n}c:run"), format!("{n}r:run"));
        deploy_js(&st, &carol, &callee, "", &throwing(MARK)).await;
        let src = format!("function invoke(i){{ return compose(\"{callee}\"); }}");
        deploy_js(&st, &alice, &outer, &format!("&calls={callee}"), &src).await;
        for (who, tok) in [("alice, who wrote the outer verb", &alice), ("bob", &bob)] {
            let http = run(&st, Some(tok), &outer).await;
            assert_refused(&format!("{name} {who}"), &action(&st, Some(tok), &outer).await, &http);
        }
        let http = run(&st, Some(&carol), &outer).await;
        assert_member(&format!("{name} carol"), &action(&st, Some(&carol), &outer).await, &http, &callee);
    }
}

#[tokio::test]
async fn a_failure_on_lent_authority_reaches_the_failed_verbs_owner_alone() {
    if js_runner().is_none() {
        return;
    }
    for (name, st, _keep) in facets() {
        let (alice, carol) = (token(OWNER), token("carol"));
        let n = ns();
        let (callee, outer) = (format!("{n}c:run"), format!("{n}r:run"));
        deploy_js(&st, &alice, &callee, "", &throwing(MARK)).await;
        admit_carol(&st, OWNER, &callee).await;
        let src = format!("function invoke(i){{ return compose(\"{callee}\"); }}");
        deploy_js(&st, &alice, &outer, &format!("&runs_as=owner&calls={callee}"), &src).await;
        let delegate = delegated(&st, OWNER, false).await;
        for (who, tok) in [("a writer of the callee", &carol), ("the owner's delegate", &delegate)] {
            let http = run(&st, Some(tok), &outer).await;
            assert_refused(&format!("{name} {who}"), &action(&st, Some(tok), &outer).await, &http);
        }
        let http = run(&st, Some(&alice), &outer).await;
        assert_member(&format!("{name} the owner"), &action(&st, Some(&alice), &outer).await, &http, &callee);
    }
}

/// Mutants: show the member without the test; give `call_function` no delegation, which admits the
/// read-only delegate.
#[tokio::test]
async fn a_caller_who_may_not_replace_the_code_reads_nothing_of_the_failure() {
    if js_runner().is_none() {
        return;
    }
    for (name, st, _keep) in facets() {
        let (alice, carol, bob) = (token(OWNER), token("carol"), token("bob"));
        let n = ns();
        let (read, open, owned) = (format!("{n}f:read"), format!("{n}w:run"), format!("{n}o:run"));
        let exec = format!("{n}x:run");
        deploy_js(&st, &alice, &exec, "", &throwing(MARK)).await;
        set_policy(&st, &alice, &exec, json!({"write": ["owner"], "execute": ["public"]})).await;
        deploy_function(&st, &alice, &read, "", &throwing(MARK)).await;
        deploy_js(&st, &alice, &open, "", &throwing(MARK)).await;
        set_policy(&st, &alice, &open, json!({"write": ["public"], "execute": ["public"]})).await;
        deploy_js(&st, &alice, &owned, "&runs_as=owner", &throwing(MARK)).await;
        admit_carol(&st, OWNER, &owned).await;
        let ro = delegated(&st, OWNER, true).await;
        let sub = sub_token(&st, OWNER, &n).await;

        let logs = CaptureLayer::new();
        let guard = tracing::subscriber::set_default(tracing_subscriber::registry().with(logs.clone()));
        tracing::callsite::rebuild_interest_cache();

        for (who, tok) in [("bob", Some(&bob)), ("anonymous", None), ("read-only delegate", Some(&ro))] {
            let tok = tok.map(String::as_str);
            let http = http_get(&st, tok, &format!("/act/{read}?input=%7B%7D")).await;
            assert_refused(&format!("{name} {who} function"), &function(&st, tok, &read).await, &http);
        }
        for (who, route, tok) in [
            ("bob", &exec, Some(&bob)),
            ("anonymous, write is public", &open, None),
            ("a write grantee on an owner-only verb", &owned, Some(&carol)),
            ("read-only delegate, action", &open, Some(&ro)),
        ] {
            let tok = tok.map(String::as_str);
            let http = run(&st, tok, route).await;
            assert_refused(&format!("{name} {who}"), &action(&st, tok, route).await, &http);
        }
        // The facet refuses a path-scoped token whole, before any verb runs.
        for r in [function(&st, Some(&sub), &read).await, action(&st, Some(&sub), &open).await] {
            assert_eq!(structured(&format!("{name} sub-token"), &r, true)["status"], 403, "{}", r.text);
            assert_no_runtime_text(&format!("{name} sub-token"), &r);
        }

        drop(guard);
        let logged = logs.all_text();
        assert!(!logged.is_empty(), "{name}: setup, the calls were captured");
        assert!(!logged.contains(MARK), "{name}: runtime text in the logs or traces: {logged}");
    }
}

/// The same HTTP verb through the facet's tool and over HTTP, as one caller.
async fn both(st: &Arc<AppState>, who: &str, kind: &str, route: &str) -> (Resp, Resp) {
    if kind == "function" {
        let http = http_get(st, Some(who), &format!("/act/{route}")).await;
        (function(st, Some(who), route).await, http)
    } else {
        let http = run(st, Some(who), route).await;
        (action(st, Some(who), route).await, http)
    }
}

/// Mutants: give `invoke_http_function` or `invoke_http_action` no delegation, which admits the delegate on
/// lent authority and, for a function, the read-only one. A read-only delegate's action is refused before
/// that call, by the facet's own `deny_change`.
#[tokio::test]
async fn an_http_verbs_failure_is_tested_against_the_caller_and_the_delegation() {
    if js_runner().is_none() {
        return;
    }
    let handler = format!("function handle(i){{ throw new Error(\"{MARK}\"); }}");
    for (name, st, _keep) in facets() {
        let (alice, bob) = (token(OWNER), token("bob"));
        let read_only = delegated(&st, OWNER, true).await;
        let writing = delegated(&st, OWNER, false).await;
        let n = ns();
        for kind in ["function", "action"] {
            let (plain, lent) = (format!("{n}p:{kind}"), format!("{n}l:{kind}"));
            for (route, lend) in [(&plain, ""), (&lent, "&runs_as=owner")] {
                let extra = format!("&http=true&llm=deny{lend}");
                if kind == "function" {
                    deploy_function(&st, &alice, route, &extra, &handler).await;
                } else {
                    deploy_js(&st, &alice, route, &extra, &handler).await;
                }
                let what = format!("{name} {kind} {route} owner");
                let (mcp, http) = both(&st, &alice, kind, route).await;
                assert_member(&what, &mcp, &http, route);
            }
            for (who, tok, route) in [
                ("read-only delegate", &read_only, &plain),
                ("bob", &bob, &plain),
                ("delegate on lent authority", &writing, &lent),
            ] {
                let (mcp, http) = both(&st, tok, kind, route).await;
                assert_refused(&format!("{name} {kind} {who}"), &mcp, &http);
            }
        }
    }
}

#[tokio::test]
async fn an_answer_that_runs_no_tool_is_no_store() {
    let st = mcp_on(state(Arc::new(MemStore::new())));
    let alice = token(OWNER);
    for who in [Some(alice.as_str()), None] {
        let r = rpc(&st, who, "tools/list", json!({})).await;
        assert!(r.json["result"]["tools"].is_array(), "setup: {}", r.text);
        assert_no_store("tools/list", &r);
        let r = rpc(&st, who, "no/such-method", json!({})).await;
        assert!(r.json["error"]["code"].is_i64(), "setup: {}", r.text);
        assert_no_store("an unknown method", &r);
    }
}

/// The MCP SDK prints each tool answer at `trace`. Mutant: let `no_mcp_payloads` pass an `rmcp` line (the
/// black-box suite pins that the host's subscriber holds it).
#[tokio::test]
async fn the_sdk_lines_that_print_an_answer_are_dropped() {
    if js_runner().is_none() {
        return;
    }
    let st = mcp_on(state(Arc::new(MemStore::new())));
    let alice = token(OWNER);
    let route = format!("{}:run", ns());
    deploy_js(&st, &alice, &route, "", &throwing(MARK)).await;
    for filtered in [false, true] {
        let logs = CaptureLayer::new();
        let guard = if filtered {
            let subscriber = tracing_subscriber::registry().with(crate::telemetry::no_mcp_payloads());
            tracing::subscriber::set_default(subscriber.with(logs.clone()))
        } else {
            tracing::subscriber::set_default(tracing_subscriber::registry().with(logs.clone()))
        };
        tracing::callsite::rebuild_interest_cache();
        let r = action(&st, Some(&alice), &route).await;
        drop(guard);
        assert!(structured("owner", &r, true)["restact_failure"]["message"].is_string(), "{}", r.text);
        // Unfiltered is the control: the SDK does print the answer.
        assert_eq!(logs.all_text().contains(MARK), !filtered, "filtered={filtered}: {}", logs.all_text());
    }
}

/// Mutant for the refused cells: give `get_operation` no delegation.
#[tokio::test]
async fn get_operation_answers_as_the_poll_does() {
    if js_runner().is_none() {
        return;
    }
    for (name, st, _keep) in facets() {
        let (alice, carol, bob) = (token(OWNER), token("carol"), token("bob"));
        let n = ns();
        let (route, callee, outer) = (format!("{n}f:run"), format!("{n}c:run"), format!("{n}r:run"));
        deploy_js(&st, &alice, &route, "", &throwing(MARK)).await;
        deploy_js(&st, &carol, &callee, "", &throwing(MARK)).await;
        let src = format!("function invoke(i){{ return compose(\"{callee}\"); }}");
        deploy_js(&st, &alice, &outer, &format!("&calls={callee}"), &src).await;
        let id = start(&st, &alice, &route).await;
        let composed = start(&st, &alice, &outer).await;
        let theirs = start(&st, &carol, &outer).await;
        let ro = delegated(&st, OWNER, true).await;

        let same = |r: &Resp, http: &Resp, error: bool| {
            assert_eq!(structured(&name, r, error), http.json, "{name}: not what HTTP gives");
            assert_no_store(&name, r);
        };
        // A finished operation is a successful read, its failure inside `error`.
        for (what, tok, id) in [("read-only delegate", &ro, &id), ("outer verb's writer", &alice, &composed)] {
            let http = http_get(&st, Some(tok), &format!("/operations/{id}")).await;
            assert_no_runtime_text(&format!("{name} {what} over HTTP"), &http);
            let r = operation(&st, Some(tok), id).await;
            same(&r, &http, false);
            assert_no_runtime_text(&format!("{name} {what}"), &r);
        }
        let http = http_get(&st, Some(&bob), &format!("/operations/{id}")).await;
        assert_eq!(http.status, StatusCode::NOT_FOUND, "setup: {}", http.text);
        let r = operation(&st, Some(&bob), &id).await;
        same(&r, &http, true);
        assert_no_runtime_text(&format!("{name} another principal"), &r);

        for (what, tok, id, failed) in [("owner", &alice, &id, &route), ("callee's writer", &carol, &theirs, &callee)] {
            let http = http_get(&st, Some(tok), &format!("/operations/{id}")).await;
            assert_eq!(
                http.json["error"]["restact_failure"]["source"]["name"],
                failed.as_str(),
                "{what}: {}",
                http.text
            );
            same(&operation(&st, Some(tok), id).await, &http, false);
        }

        let (put, answer) = replaced(&st, Some(&alice), &route, "invoke").await;
        assert!(put, "setup: {answer}");
        let http = http_get(&st, Some(&alice), &format!("/operations/{id}")).await;
        let r = operation(&st, Some(&alice), &id).await;
        same(&r, &http, false);
        assert_no_runtime_text(&format!("{name} replaced code"), &r);
    }
}

/// Mutants: omit the member instead of refusing; take a permit for a reader who needs no test.
#[tokio::test]
async fn get_operation_without_a_read_permit_is_the_polls_503() {
    if js_runner().is_none() {
        return;
    }
    let st = mcp_on(state(Arc::new(MemStore::new())));
    let mut st = Arc::try_unwrap(st).unwrap_or_else(|_| panic!("state already shared"));
    st.read_limiter = Arc::new(crate::read_limiter::ReadLimiter::new(Some(1), None, Duration::from_millis(50)));
    let st = Arc::new(st);
    let alice = token(OWNER);
    let route = format!("{}:run", ns());
    deploy_js(&st, &alice, &route, "", &throwing(MARK)).await;
    let id = start(&st, &alice, &route).await;
    let ro = delegated(&st, OWNER, true).await;

    let held = st.read_limiter.acquire(false, "").await.expect("the test's own permit");
    let r = operation(&st, Some(&ro), &id).await;
    structured("a reader who needs no test", &r, false);
    assert_no_runtime_text("a reader who needs no test", &r);
    let http = http_get(&st, Some(&alice), &format!("/operations/{id}")).await;
    assert_eq!(http.status, StatusCode::SERVICE_UNAVAILABLE, "setup: {}", http.text);
    let r = operation(&st, Some(&alice), &id).await;
    assert_eq!(structured("owner, no permit", &r, true), http.json, "not what HTTP gives");
    assert_no_runtime_text("owner, no permit", &r);
    drop(held);
    let r = operation(&st, Some(&alice), &id).await;
    let body = structured("owner, permit free", &r, false);
    assert!(body["error"]["restact_failure"]["message"].is_string(), "{}", r.text);
}
