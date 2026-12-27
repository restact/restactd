//! HTTP-shaped verbs, the stamp and the off switch (ADR-0161 D2, D3, D4):
//!
//! - every write of a deployment record stamps the tokens its shape implies into `requires`, one
//!   cell per write path, and a deployer cannot remove a stamp;
//! - a host whose `RESTACT_VERB_HTTP_HANDLERS` is off answers `501 unsupported-feature` naming
//!   `verb-http-handler` for a stored HTTP verb, before it runs, and leaves it out of discovery,
//!   `/openapi.json` and the MCP facet's `list_verbs`. The union of the stored and the
//!   shape-implied tokens decides, so a record written without the stamp is refused the same way;
//! - the boot lines (exact texts) and the inert-variable warnings.
//!
//! A "restart" is a second state over the same store: its executor reloads the records, and the
//! switch is whatever `AppState.http_verbs` says. The composition and accessor-dispatch cells live
//! in this file; the end-to-end run on a durable data directory is
//! `scripts/verb-contract-test.sh`.

use std::sync::Arc;

use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use serde_json::{json, Value};
use tower::ServiceExt;

use crate::app_state::AppState;
use crate::http_verb::{config_from_values, EnvValues, HttpVerbsConfig};
use crate::store::{DeploymentRecord, Store};
use crate::tests::grants_tests::{backends, token, uniq};
use crate::tests::sec_principal_tests::{build, Cfg};

const HTTP_TOKEN: &str = "verb-http-handler";
const WEBHOOK_TOKEN: &str = "webhook-verification";

struct R {
    status: StatusCode,
    text: String,
    json: Value,
}

fn code_a() -> Vec<u8> {
    crate::tests::link_at_deploy_tests::verb_component("")
}

/// Different bytes from `code_a`, so a replacement or rollback moves the live code.
fn code_b() -> Vec<u8> {
    crate::tests::link_at_deploy_tests::verb_component("(core module)")
}

/// A host over `store` whose HTTP-verb switch is `switch`. Building it reloads the stored
/// records, as a restart does.
fn open(store: Arc<dyn Store>, switch: bool) -> Arc<AppState> {
    let st = build(store, Cfg { mcp: true, ..Default::default() });
    let mut st = Arc::try_unwrap(st).unwrap_or_else(|_| panic!("state already shared"));
    st.http_verbs = switch.then(|| HttpVerbsConfig::for_test(&["x-a", "x-b"], &[], false));
    let st = Arc::new(st);
    crate::discovery::refresh_advertised_features(&st);
    st
}

async fn send(
    st: &Arc<AppState>,
    method: &str,
    uri: &str,
    tok: &str,
    ct: &str,
    body: Vec<u8>,
    extra: &[(&str, &str)],
) -> R {
    let mut b = Request::builder()
        .method(method)
        .uri(uri)
        .header(header::HOST, "localhost")
        .header(header::CONTENT_TYPE, ct)
        .header(header::AUTHORIZATION, format!("Bearer {tok}"));
    for (k, v) in extra {
        b = b.header(*k, *v);
    }
    let resp = crate::build_router(st.clone(), Vec::new())
        .oneshot(b.body(Body::from(body)).expect("request"))
        .await
        .expect("response");
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.expect("body");
    let text = String::from_utf8_lossy(&bytes).to_string();
    let json = serde_json::from_str(&text).unwrap_or(Value::Null);
    R { status, text, json }
}

async fn deploy(st: &Arc<AppState>, tok: &str, query: &str) -> R {
    send(st, "POST", &format!("/act/modules?{query}"), tok, "application/wasm", code_a(), &[]).await
}

fn record(st: &Arc<AppState>, route: &str) -> Option<DeploymentRecord> {
    st.store.deployments().expect("deployments").into_iter().find(|r| r.route == route)
}

fn requires_of(st: &Arc<AppState>, route: &str) -> Vec<String> {
    record(st, route).expect("a stored record").requires
}

/// Rewrite the stored record as a build without the stamps wrote it.
fn unstamp(st: &Arc<AppState>, route: &str) {
    let mut rec = record(st, route).expect("a stored record");
    rec.requires.clear();
    st.store.put_deployment(&rec).expect("write the unstamped record");
}

fn refused(r: &R) -> bool {
    r.status == StatusCode::NOT_IMPLEMENTED && r.json["restact_code"] == "unsupported-feature"
}

fn assert_refused_naming(r: &R, token: &str, what: &str) {
    assert!(refused(r), "{what}: want 501 unsupported-feature, got {} {}", r.status, r.text);
    assert!(r.json["detail"].as_str().unwrap_or("").contains(token), "{what}: the detail names {token}: {}", r.text);
}

// ---- the stamp: one cell per write path -------------------------------------------------------

/// Deploy an HTTP verb on `be`, then drop its stamp from the stored record and reload, so the
/// write under test is the only thing that can put it back.
async fn unstamped_http_verb(store: Arc<dyn Store>, tok: &str, tag: &str) -> (Arc<AppState>, String) {
    let on = open(store.clone(), true);
    let route = format!("{}:{tag}", uniq("t7a"));
    let r = deploy(&on, tok, &format!("verb={route}&kind=function&http=true&request_headers=x-a")).await;
    assert_eq!(r.status, StatusCode::CREATED, "setup: {}", r.text);
    unstamp(&on, &route);
    let on = open(store, true);
    assert!(requires_of(&on, &route).is_empty(), "setup: the record carries no stamp");
    (on, route)
}

fn assert_stamped(st: &Arc<AppState>, route: &str, be: &str, path: &str) {
    assert_eq!(requires_of(st, route), [HTTP_TOKEN], "[{be}] {path}: the stored requires holds the shape's token");
}

async fn stamp_deploy() {
    for be in backends() {
        let st = open(be.store.clone(), true);
        let tok = token("alice");
        let route = format!("{}:dep", uniq("t7a"));
        let r = deploy(&st, &tok, &format!("verb={route}&kind=function&http=true")).await;
        assert_eq!(r.status, StatusCode::CREATED, "[{}] {}", be.name, r.text);
        assert_stamped(&st, &route, be.name, "deploy");

        // The stamp merges with the deployer's own tokens, once each.
        let route = format!("{}:dep2", uniq("t7a"));
        let r =
            deploy(&st, &tok, &format!("verb={route}&kind=function&http=true&requires=data-plane,{HTTP_TOKEN}")).await;
        assert_eq!(r.status, StatusCode::CREATED, "[{}] {}", be.name, r.text);
        let mut got = requires_of(&st, &route);
        got.sort();
        assert_eq!(got, ["data-plane", HTTP_TOKEN], "[{}] merged, no duplicate", be.name);
    }
}

async fn a_deployer_cannot_remove_the_stamp() {
    for be in backends() {
        let st = open(be.store.clone(), true);
        let tok = token("alice");
        let route = format!("{}:keep", uniq("t7a"));
        // An empty `requires`, and one naming only other tokens, still leave the stamp.
        for q in ["requires=", "requires=data-plane"] {
            let r = deploy(&st, &tok, &format!("verb={route}&kind=function&http=true&{q}")).await;
            assert!(r.status.is_success(), "[{}] {q}: {}", be.name, r.text);
            assert!(requires_of(&st, &route).iter().any(|t| t == HTTP_TOKEN), "[{}] {q}: the stamp stays", be.name);
        }
    }
}

async fn a_verb_that_is_not_http_carries_no_stamp() {
    for be in backends() {
        let st = open(be.store.clone(), true);
        let tok = token("alice");
        let route = format!("{}:plain", uniq("t7a"));
        let r = deploy(&st, &tok, &format!("verb={route}&kind=function")).await;
        assert_eq!(r.status, StatusCode::CREATED, "[{}] {}", be.name, r.text);
        assert!(requires_of(&st, &route).is_empty(), "[{}] a plain verb requires nothing", be.name);
        let r = send(&st, "PUT", &format!("/act/{route}/code"), &tok, "application/wasm", code_b(), &[]).await;
        assert!(r.status.is_success(), "[{}] {}", be.name, r.text);
        assert!(requires_of(&st, &route).is_empty(), "[{}] a code replacement does not invent one", be.name);

        // A profile deployment that declares no HTTP shape drops the shape's stamp with it.
        let http = format!("{}:was", uniq("t7a"));
        deploy(&st, &tok, &format!("verb={http}&kind=function&http=true")).await;
        assert_stamped(&st, &http, be.name, "setup");
        let r = deploy(&st, &tok, &format!("verb={http}&kind=function")).await;
        assert!(r.status.is_success(), "[{}] {}", be.name, r.text);
        assert!(requires_of(&st, &http).is_empty(), "[{}] no shape, no stamp", be.name);
    }
}

async fn stamp_profile_redeploy() {
    for be in backends() {
        let tok = token("alice");
        let (st, route) = unstamped_http_verb(be.store.clone(), &tok, "pr").await;
        // The profile's HTTP members change; the deployer names no tokens.
        let r = deploy(
            &st,
            &tok,
            &format!("verb={route}&kind=function&http=true&request_headers=x-b&redirects=same-origin"),
        )
        .await;
        assert!(r.status.is_success(), "[{}] {}", be.name, r.text);
        assert_stamped(&st, &route, be.name, "profile redeploy");
    }
}

async fn stamp_options_redeploy() {
    for be in backends() {
        let tok = token("alice");
        let (st, route) = unstamped_http_verb(be.store.clone(), &tok, "or").await;
        // The same declaration with another option (the description), and no `requires`.
        let r =
            deploy(&st, &tok, &format!("verb={route}&kind=function&http=true&request_headers=x-a&description=second"))
                .await;
        assert!(r.status.is_success(), "[{}] {}", be.name, r.text);
        assert_stamped(&st, &route, be.name, "options redeploy");
    }
}

async fn stamp_profile_write() {
    for be in backends() {
        let tok = token("alice");
        let (st, route) = unstamped_http_verb(be.store.clone(), &tok, "pw").await;
        let r = send(
            &st,
            "PUT",
            &format!("/act/{route}/props"),
            &tok,
            "application/json",
            br#"{"dataProperties":[{"name":"ok"}]}"#.to_vec(),
            &[],
        )
        .await;
        assert!(r.status.is_success(), "[{}] {} {}", be.name, r.status, r.text);
        assert_stamped(&st, &route, be.name, "profile write (PUT :verb/props)");
    }
}

async fn stamp_policy_write() {
    for be in backends() {
        let tok = token("alice");
        let (st, route) = unstamped_http_verb(be.store.clone(), &tok, "po").await;
        let r = send(
            &st,
            "PUT",
            &format!("/act/{route}/policy"),
            &tok,
            "application/json",
            br#"{"write":["owner","sub:bob"]}"#.to_vec(),
            &[],
        )
        .await;
        assert!(r.status.is_success(), "[{}] {} {}", be.name, r.status, r.text);
        assert_stamped(&st, &route, be.name, "PUT :verb/policy");
    }
}

async fn stamp_code_replacement() {
    for be in backends() {
        let tok = token("alice");
        let (st, route) = unstamped_http_verb(be.store.clone(), &tok, "cr").await;
        let r = send(&st, "PUT", &format!("/act/{route}/code"), &tok, "application/wasm", code_b(), &[]).await;
        assert!(r.status.is_success(), "[{}] {} {}", be.name, r.status, r.text);
        assert_stamped(&st, &route, be.name, "code replacement");
    }
}

async fn stamp_rollback() {
    for be in backends() {
        let tok = token("alice");
        let (st, route) = unstamped_http_verb(be.store.clone(), &tok, "rb").await;
        let first = record(&st, &route).expect("record").sha256;
        let r = send(&st, "PUT", &format!("/act/{route}/code"), &tok, "application/wasm", code_b(), &[]).await;
        assert!(r.status.is_success(), "[{}] replace: {}", be.name, r.text);
        // The replacement stamped; drop it again so the rollback is the write under test.
        unstamp(&st, &route);
        let st = open(be.store.clone(), true);
        let body = json!({ "sha256": first }).to_string().into_bytes();
        let r = send(&st, "POST", &format!("/act/{route}/rollback"), &tok, "application/json", body, &[]).await;
        assert!(r.status.is_success(), "[{}] rollback: {} {}", be.name, r.status, r.text);
        assert_eq!(record(&st, &route).expect("record").sha256, first, "[{}] rolled back", be.name);
        assert_stamped(&st, &route, be.name, "rollback");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn stamp_write_paths_preserve_and_merge_http_token() {
    crate::tests::test_support::run_async_cases!(
        stamp_deploy,
        a_deployer_cannot_remove_the_stamp,
        a_verb_that_is_not_http_carries_no_stamp,
        stamp_profile_redeploy,
        stamp_options_redeploy,
        stamp_profile_write,
        stamp_policy_write,
        stamp_code_replacement,
        stamp_rollback,
    );
}

// ---- the off switch ---------------------------------------------------------------------------

/// An HTTP function and an HTTP action deployed with the switch on, then a restart with it off.
struct Pair {
    store: Arc<dyn Store>,
    tok: String,
    func: String,
    action: String,
}

async fn pair(store: Arc<dyn Store>) -> Pair {
    let on = open(store.clone(), true);
    let tok = token("alice");
    let ns = uniq("t7a").replace('-', "");
    let (func, action) = (format!("{ns}:f"), format!("{ns}:a"));
    let r = deploy(&on, &tok, &format!("verb={func}&kind=function&http=true")).await;
    assert_eq!(r.status, StatusCode::CREATED, "setup: {}", r.text);
    let r = deploy(&on, &tok, &format!("verb={action}&kind=action&http=true&exec=public")).await;
    assert_eq!(r.status, StatusCode::CREATED, "setup: {}", r.text);
    Pair { store, tok, func, action }
}

async fn the_switch_is_advertised_exactly_when_it_is_on() {
    let store: Arc<dyn Store> = Arc::new(crate::store::MemStore::new());
    for (switch, want) in [(true, true), (false, false)] {
        let st = open(store.clone(), switch);
        let disc = send(&st, "GET", "/.well-known/restact", &token("alice"), "application/json", Vec::new(), &[]).await;
        let feats: Vec<&str> =
            disc.json["service"]["features"].as_array().expect("features").iter().filter_map(Value::as_str).collect();
        assert_eq!(feats.contains(&HTTP_TOKEN), want, "switch {switch}: {feats:?}");
        assert!(!feats.contains(&WEBHOOK_TOKEN), "webhook verification is not on: {feats:?}");
    }
}

async fn a_stored_http_verb_answers_501_through_the_verb_route_when_the_switch_is_off() {
    for be in backends() {
        let p = pair(be.store.clone()).await;
        let on = open(p.store.clone(), true);
        // The control: with the switch on, neither is refused for a missing feature.
        for (m, route) in [("GET", &p.func), ("POST", &p.action)] {
            let r = send(&on, m, &format!("/act/{route}"), &p.tok, "application/json", b"{}".to_vec(), &[]).await;
            assert_ne!(r.status, StatusCode::NOT_IMPLEMENTED, "[{}] control {m} {route}: {}", be.name, r.text);
        }
        let off = open(p.store.clone(), false);
        for (m, route) in [("GET", &p.func), ("POST", &p.action)] {
            let r = send(&off, m, &format!("/act/{route}"), &p.tok, "application/json", b"{}".to_vec(), &[]).await;
            assert_refused_naming(&r, HTTP_TOKEN, &format!("[{}] {m} {route}", be.name));
        }
        // An idempotency key is not spent by the refusal: the same key runs once the switch is on.
        let key = [("idempotency-key", "t7a-key")];
        let r =
            send(&off, "POST", &format!("/act/{}", p.action), &p.tok, "application/json", b"{}".to_vec(), &key).await;
        assert_refused_naming(&r, HTTP_TOKEN, "keyed POST");
        let on = open(p.store.clone(), true);
        let r =
            send(&on, "POST", &format!("/act/{}", p.action), &p.tok, "application/json", b"{}".to_vec(), &key).await;
        assert_ne!(r.status, StatusCode::NOT_IMPLEMENTED, "[{}] the key was not spent: {}", be.name, r.text);
    }
}

async fn an_async_start_settles_with_the_refusal_when_the_switch_is_off() {
    for be in backends() {
        let p = pair(be.store.clone()).await;
        let off = open(p.store.clone(), false);
        let r = send(
            &off,
            "POST",
            &format!("/act/{}", p.action),
            &p.tok,
            "application/json",
            b"{}".to_vec(),
            &[("prefer", "respond-async")],
        )
        .await;
        assert_eq!(r.status, StatusCode::ACCEPTED, "[{}] {}", be.name, r.text);
        let id = r.json["name"].as_str().and_then(|n| n.strip_prefix("operations/")).expect("name").to_string();
        let mut done = Value::Null;
        for _ in 0..300 {
            let o = send(&off, "GET", &format!("/operations/{id}"), &p.tok, "application/json", Vec::new(), &[]).await;
            if o.json["done"] == true {
                done = o.json;
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
        assert_eq!(done["done"], true, "[{}] the operation never finished", be.name);
        assert!(done.to_string().contains("unsupported-feature"), "[{}] {done}", be.name);
        assert!(done.to_string().contains(HTTP_TOKEN), "[{}] names the token: {done}", be.name);
    }
}

async fn a_schedule_firing_a_stored_http_verb_fails_when_the_switch_is_off() {
    for be in backends() {
        let p = pair(be.store.clone()).await;
        let off = open(p.store.clone(), false);
        let body = json!({"target": p.action, "intervalSeconds": 10}).to_string().into_bytes();
        let c = send(&off, "POST", "/act/schedules", &p.tok, "application/json", body, &[]).await;
        assert_eq!(c.status, StatusCode::CREATED, "[{}] {}", be.name, c.text);
        let id = c.json["id"].as_str().expect("id").to_string();
        let t0 = crate::store::now_unix();
        assert_eq!(
            crate::registrations::fire_due_schedules(&off, t0 + 10).await,
            1,
            "[{}] the schedule fired",
            be.name
        );
        off.regs.firings_idle().await;
        let s = send(&off, "GET", &format!("/act/schedules/{id}"), &p.tok, "application/json", Vec::new(), &[]).await;
        assert_eq!(s.json["lastOutcome"], "error", "[{}] a failed firing: {}", be.name, s.text);
        assert!(s.text.contains("unsupported-feature"), "[{}] it records the code: {}", be.name, s.text);
    }
}

/// One `tools/call` through the facet: `(isError, the whole result as text)`.
async fn facet_call(st: &Arc<AppState>, tok: &str, name: &str, args: Value) -> (bool, String) {
    let body = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": name, "arguments": args}});
    let r = send(
        st,
        "POST",
        "/mcp",
        tok,
        "application/json",
        serde_json::to_vec(&body).expect("body"),
        &[("accept", "application/json, text/event-stream"), ("mcp-protocol-version", "2025-11-25")],
    )
    .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    (r.json["result"]["isError"] == true, r.json["result"].to_string())
}

async fn the_mcp_facet_reports_the_refusal_and_does_not_list_the_verb_when_the_switch_is_off() {
    for be in backends() {
        let p = pair(be.store.clone()).await;
        let on = open(p.store.clone(), true);
        let (err, text) = facet_call(&on, &p.tok, "call_function", json!({"route": p.func})).await;
        assert!(!text.contains("unsupported-feature"), "[{}] control: {err} {text}", be.name);
        let (_, listed) = facet_call(&on, &p.tok, "list_verbs", json!({})).await;
        assert!(listed.contains(&p.func), "[{}] control: listed while the switch is on: {listed}", be.name);

        let off = open(p.store.clone(), false);
        let (err, text) = facet_call(&off, &p.tok, "call_function", json!({"route": p.func})).await;
        assert!(err, "[{}] a tool error: {text}", be.name);
        assert!(text.contains("unsupported-feature") && text.contains("501"), "[{}] carries the 501: {text}", be.name);
        assert!(text.contains(HTTP_TOKEN), "[{}] names the token: {text}", be.name);
        let (_, listed) = facet_call(&off, &p.tok, "list_verbs", json!({})).await;
        assert!(
            !listed.contains(&p.func) && !listed.contains(&p.action),
            "[{}] left out of list_verbs: {listed}",
            be.name
        );
    }
}

/// The routes discovery lists and the paths `/openapi.json` documents.
async fn surfaces(st: &Arc<AppState>, tok: &str) -> (Vec<String>, String) {
    let disc = send(st, "GET", "/.well-known/restact", tok, "application/json", Vec::new(), &[]).await;
    assert_eq!(disc.status, StatusCode::OK, "{}", disc.text);
    let routes = disc.json["verbs"]
        .as_array()
        .expect("verbs")
        .iter()
        .filter_map(|v| v["route"].as_str().map(String::from))
        .collect();
    let oa = send(st, "GET", "/openapi.json", tok, "application/json", Vec::new(), &[]).await;
    assert_eq!(oa.status, StatusCode::OK, "{}", oa.text);
    (routes, oa.text)
}

async fn discovery_and_openapi_leave_the_verb_out_while_the_switch_is_off_and_list_it_after_a_restart_with_it_on() {
    for be in backends() {
        let p = pair(be.store.clone()).await;
        let (routes, oa) = surfaces(&open(p.store.clone(), true), &p.tok).await;
        for r in [&p.func, &p.action] {
            assert!(routes.contains(r), "[{}] control: discovery lists {r}", be.name);
            assert!(oa.contains(r.as_str()), "[{}] control: /openapi.json documents {r}", be.name);
        }
        let (routes, oa) = surfaces(&open(p.store.clone(), false), &p.tok).await;
        for r in [&p.func, &p.action] {
            assert!(!routes.contains(r), "[{}] discovery omits {r}: {routes:?}", be.name);
            assert!(!oa.contains(r.as_str()), "[{}] /openapi.json omits {r}", be.name);
        }
        let (routes, oa) = surfaces(&open(p.store.clone(), true), &p.tok).await;
        for r in [&p.func, &p.action] {
            assert!(routes.contains(r), "[{}] listed again after a restart with the switch on: {r}", be.name);
            assert!(oa.contains(r.as_str()), "[{}] documented again: {r}", be.name);
        }
    }
}

/// The stamp is the server's addition, and it is shown: `requiresFeatures` on discovery and
/// `/openapi.json` holds the derived token, merged with the deployer's own without a duplicate.
async fn the_stamp_appears_in_requires_features_merged_with_the_declared_tokens() {
    for be in backends() {
        let st = open(be.store.clone(), true);
        let tok = token("alice");
        let (bare, declared) = (format!("{}:bare", uniq("t7a")), format!("{}:decl", uniq("t7a")));
        deploy(&st, &tok, &format!("verb={bare}&kind=function&http=true")).await;
        deploy(&st, &tok, &format!("verb={declared}&kind=function&http=true&requires=data-plane")).await;
        assert_stamped(&st, &bare, be.name, "setup");
        let disc = send(&st, "GET", "/.well-known/restact", &tok, "application/json", Vec::new(), &[]).await;
        let oa = send(&st, "GET", "/openapi.json", &tok, "application/json", Vec::new(), &[]).await;
        let entry = |route: &str| {
            disc.json["verbs"].as_array().expect("verbs").iter().find(|e| e["route"] == route).cloned().expect("listed")
        };
        let op = |route: &str| {
            oa.json["paths"][format!("/act/{route}")]
                .as_object()
                .and_then(|m| m.values().find(|o| o.get("x-restact-verb").is_some()))
                .map(|o| o["x-restact-verb"].clone())
                .expect("documented")
        };
        let set = |v: &Value| {
            let mut t: Vec<String> = v
                .as_array()
                .map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect())
                .unwrap_or_default();
            t.sort();
            t
        };
        assert_eq!(
            set(&entry(&bare)["verb"]["requiresFeatures"]),
            [HTTP_TOKEN],
            "[{}] discovery: {}",
            be.name,
            entry(&bare)
        );
        assert_eq!(set(&op(&bare)["requiresFeatures"]), [HTTP_TOKEN], "[{}] /openapi.json: {}", be.name, op(&bare));
        let want = ["data-plane", HTTP_TOKEN];
        assert_eq!(set(&entry(&declared)["verb"]["requiresFeatures"]), want, "[{}] discovery, merged", be.name);
        assert_eq!(set(&op(&declared)["requiresFeatures"]), want, "[{}] /openapi.json, merged", be.name);
    }
}

/// The union: a record whose stored `requires` lacks the stamp, but whose shape declares `http`, is
/// refused and hidden exactly as a stamped one, and runs again when the switch is on.
async fn a_record_planted_without_the_stamp_is_refused_and_hidden_the_same() {
    for be in backends() {
        let tok = token("alice");
        let (st, route) = unstamped_http_verb(be.store.clone(), &tok, "pl").await;
        assert!(requires_of(&st, &route).is_empty(), "[{}] setup: planted without the stamp", be.name);

        let on_run = send(&st, "GET", &format!("/act/{route}"), &tok, "application/json", Vec::new(), &[]).await;
        assert_ne!(on_run.status, StatusCode::NOT_IMPLEMENTED, "[{}] control, switch on: {}", be.name, on_run.text);
        assert!(surfaces(&st, &tok).await.0.contains(&route), "[{}] control: listed while on", be.name);

        let off = open(be.store.clone(), false);
        let r = send(&off, "GET", &format!("/act/{route}"), &tok, "application/json", Vec::new(), &[]).await;
        assert_refused_naming(&r, HTTP_TOKEN, &format!("[{}] planted record", be.name));
        let (routes, oa) = surfaces(&off, &tok).await;
        assert!(!routes.contains(&route), "[{}] hidden from discovery", be.name);
        assert!(!oa.contains(route.as_str()), "[{}] hidden from /openapi.json", be.name);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn off_switch_refuses_and_hides_http_verbs() {
    crate::tests::test_support::run_async_cases!(
        the_switch_is_advertised_exactly_when_it_is_on,
        a_stored_http_verb_answers_501_through_the_verb_route_when_the_switch_is_off,
        an_async_start_settles_with_the_refusal_when_the_switch_is_off,
        a_schedule_firing_a_stored_http_verb_fails_when_the_switch_is_off,
        the_mcp_facet_reports_the_refusal_and_does_not_list_the_verb_when_the_switch_is_off,
        discovery_and_openapi_leave_the_verb_out_while_the_switch_is_off_and_list_it_after_a_restart_with_it_on,
        the_stamp_appears_in_requires_features_merged_with_the_declared_tokens,
        a_record_planted_without_the_stamp_is_refused_and_hidden_the_same,
    );
}

// ---- composition, accessor dispatch and the source-verb stamp -----------------------------------

const RUNNER_REL: &str = "../examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm";
const PY_RUNNER_REL: &str = "../examples/py-runner/target/wasm32-wasip2/release/py_runner.wasm";

fn runner_path(rel: &str, require_var: &str) -> Option<String> {
    let p = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(rel);
    if p.exists() {
        return Some(p.to_string_lossy().into_owned());
    }
    assert!(
        std::env::var(require_var).as_deref() != Ok("1"),
        "{require_var}=1 but the runner is unavailable at {}",
        p.display()
    );
    eprintln!("  (skip) runner unavailable: {}", p.display());
    None
}

/// Like `open`, with the script runners loaded so a source verb deploys and runs.
fn open_scripts(store: Arc<dyn Store>, switch: bool, js: &str, py: Option<&str>) -> Arc<AppState> {
    let st = build(store, Cfg { mcp: true, ..Default::default() });
    crate::bootstrap::bootstrap_js_runner(&st, js);
    if let Some(py) = py {
        crate::bootstrap::bootstrap_py_runner(&st, py);
    }
    let mut st = Arc::try_unwrap(st).unwrap_or_else(|_| panic!("state already shared"));
    st.http_verbs = switch.then(|| HttpVerbsConfig::for_test(&["x-a", "x-b"], &[], false));
    let st = Arc::new(st);
    crate::discovery::refresh_advertised_features(&st);
    st
}

/// A composing cell runs several frames under one wall, and the 2 s default 504s it on a loaded runner (restactd#2107);
/// none of these cells asserts timing, so a deploy gets a generous wall.
async fn deploy_src(st: &Arc<AppState>, tok: &str, query: &str, ct: &str, src: &str) -> R {
    send(st, "POST", &format!("/act/modules?{query}&wall_ms=30000"), tok, ct, src.as_bytes().to_vec(), &[]).await
}

async fn a_plain_verb_composing_a_stored_http_verb_gets_the_mapped_501_when_the_switch_is_off() {
    let Some(js) = runner_path(RUNNER_REL, "RESTACT_REQUIRE_JS") else { return };
    for be in backends() {
        let on = open_scripts(be.store.clone(), true, &js, None);
        let tok = token("alice");
        let ns = uniq("t7a").replace('-', "");
        let (inner, outer) = (format!("{ns}i:run"), format!("{ns}o:run"));
        let r = deploy_src(
            &on,
            &tok,
            &format!("verb={inner}&kind=function&lang=text/javascript&http=true"),
            "text/javascript",
            r#"function invoke(i){ return "inner-ran"; }"#,
        )
        .await;
        assert_eq!(r.status, StatusCode::CREATED, "[{}] setup inner: {}", be.name, r.text);
        // The outer verb is plain: no HTTP shape and no stamp of its own.
        let q = format!("verb={outer}&kind=action&lang=text/javascript&exec=public&calls={inner}");
        let r = deploy_src(
            &on,
            &tok,
            &q,
            "text/javascript",
            &format!(r#"function invoke(i){{ return compose("{inner}", "{{}}"); }}"#),
        )
        .await;
        assert_eq!(r.status, StatusCode::CREATED, "[{}] setup outer: {}", be.name, r.text);
        assert!(requires_of(&on, &outer).is_empty(), "[{}] the composing verb is not itself stamped", be.name);

        let ok = send(&on, "POST", &format!("/act/{outer}"), &tok, "application/json", b"{}".to_vec(), &[]).await;
        assert_eq!(
            ok.status,
            StatusCode::OK,
            "[{}] control: the composition runs with the switch on: {}",
            be.name,
            ok.text
        );
        assert!(ok.text.contains("inner-ran"), "[{}] control: the inner verb ran: {}", be.name, ok.text);

        let off = open_scripts(be.store.clone(), false, &js, None);
        let r = send(&off, "POST", &format!("/act/{outer}"), &tok, "application/json", b"{}".to_vec(), &[]).await;
        assert_refused_naming(&r, HTTP_TOKEN, &format!("[{}] the outer verb propagates the refusal", be.name));
        assert!(!r.text.contains("inner-ran"), "[{}] the composed verb must not run: {}", be.name, r.text);
    }
}

async fn an_accessor_dispatched_to_a_stored_http_verb_answers_501_when_the_switch_is_off() {
    let Some(js) = runner_path(RUNNER_REL, "RESTACT_REQUIRE_JS") else { return };
    for be in backends() {
        let on = open_scripts(be.store.clone(), true, &js, None);
        let tok = token("alice");
        let base = uniq("t7a").replace('-', "");
        let r = deploy_src(
            &on,
            &tok,
            &format!("verb={base}/%7Bid%7D:get&kind=function&lang=text/javascript&http=true&redirects=none"),
            "text/javascript",
            r#"function invoke(i){ return "accessor-ran"; }"#,
        )
        .await;
        assert_eq!(r.status, StatusCode::CREATED, "[{}] setup: {}", be.name, r.text);
        assert_eq!(
            requires_of(&on, &format!("{base}/{{id}}:get")),
            [HTTP_TOKEN],
            "[{}] setup: the accessor is stamped",
            be.name
        );

        let ok = send(&on, "GET", &format!("/act/{base}/x1"), &tok, "application/json", Vec::new(), &[]).await;
        assert_eq!(
            ok.status,
            StatusCode::OK,
            "[{}] control: the accessor dispatches with the switch on: {}",
            be.name,
            ok.text
        );
        assert!(ok.text.contains("accessor-ran"), "[{}] control: the accessor ran: {}", be.name, ok.text);

        let off = open_scripts(be.store.clone(), false, &js, None);
        let r = send(&off, "GET", &format!("/act/{base}/x1"), &tok, "application/json", Vec::new(), &[]).await;
        assert_refused_naming(&r, HTTP_TOKEN, &format!("[{}] GET through the accessor", be.name));
        assert!(!r.text.contains("accessor-ran"), "[{}] the accessor verb must not run: {}", be.name, r.text);
    }
}

async fn a_source_verb_deployed_as_http_is_stamped_in_the_stored_record() {
    let Some(js) = runner_path(RUNNER_REL, "RESTACT_REQUIRE_JS") else { return };
    let py = runner_path(PY_RUNNER_REL, "RESTACT_REQUIRE_PY");
    for be in backends() {
        let st = open_scripts(be.store.clone(), true, &js, py.as_deref());
        let tok = token("alice");
        let ns = uniq("t7a").replace('-', "");

        let route = format!("{ns}:js");
        let r = deploy_src(
            &st,
            &tok,
            &format!("verb={route}&kind=function&lang=text/javascript&http=true"),
            "text/javascript",
            "function invoke(i){ return 'A'; }",
        )
        .await;
        assert_eq!(r.status, StatusCode::CREATED, "[{}] js: {}", be.name, r.text);
        assert_stamped(&st, &route, be.name, "JavaScript source deploy");

        if py.is_some() {
            let route = format!("{ns}:py");
            let r = deploy_src(
                &st,
                &tok,
                &format!("verb={route}&kind=function&lang=text/x-python&http=true"),
                "text/x-python",
                "def invoke(i):\n    return 'A'\n",
            )
            .await;
            assert_eq!(r.status, StatusCode::CREATED, "[{}] py: {}", be.name, r.text);
            assert_stamped(&st, &route, be.name, "Python source deploy");
        }

        // The control: a source verb without the declaration carries no stamp.
        let route = format!("{ns}:plain");
        let r = deploy_src(
            &st,
            &tok,
            &format!("verb={route}&kind=function&lang=text/javascript"),
            "text/javascript",
            "function invoke(i){ return 'A'; }",
        )
        .await;
        assert_eq!(r.status, StatusCode::CREATED, "[{}] plain: {}", be.name, r.text);
        assert!(requires_of(&st, &route).is_empty(), "[{}] a plain source verb is not stamped", be.name);
    }
}

/// The stored record is read straight from the store, so a stamp applied only when the registry
/// loads it would not satisfy this.
async fn a_wasm_verb_deployed_as_http_is_stamped_in_the_stored_record() {
    for be in backends() {
        let st = open(be.store.clone(), true);
        let tok = token("alice");
        let route = format!("{}:wasm", uniq("t7a"));
        let r = deploy(&st, &tok, &format!("verb={route}&kind=function&http=true")).await;
        assert_eq!(r.status, StatusCode::CREATED, "[{}] {}", be.name, r.text);
        assert_stamped(&st, &route, be.name, "Wasm deploy");
        let plain = format!("{}:wasmplain", uniq("t7a"));
        let r = deploy(&st, &tok, &format!("verb={plain}&kind=function")).await;
        assert_eq!(r.status, StatusCode::CREATED, "[{}] {}", be.name, r.text);
        assert!(requires_of(&st, &plain).is_empty(), "[{}] a plain Wasm verb is not stamped", be.name);
    }
}

/// An HTTP script verb that returns from `invoke` answers through the runner whatever mode the
/// host frames the call in. It fails if the host sends a mode a runner does not know.
async fn a_script_http_verb_that_returns_a_string_still_answers_200_through_the_runner() {
    let Some(js) = runner_path(RUNNER_REL, "RESTACT_REQUIRE_JS") else { return };
    let py = runner_path(PY_RUNNER_REL, "RESTACT_REQUIRE_PY");
    for be in backends() {
        let st = open_scripts(be.store.clone(), true, &js, py.as_deref());
        let tok = token("alice");
        let ns = uniq("t12z").replace('-', "");
        let mut cases = vec![("js", "text/javascript", "function invoke(i){ return 'A'; }")];
        if py.is_some() {
            cases.push(("py", "text/x-python", "def invoke(i):\n    return 'A'\n"));
        }
        for (tag, lang, src) in cases {
            let route = format!("{ns}:{tag}");
            let r =
                deploy_src(&st, &tok, &format!("verb={route}&kind=function&lang={lang}&http=true"), lang, src).await;
            assert_eq!(r.status, StatusCode::CREATED, "[{}] {tag} setup: {}", be.name, r.text);
            assert_eq!(
                requires_of(&st, &route),
                [HTTP_TOKEN],
                "[{}] {tag}: control, the verb is an HTTP verb",
                be.name
            );
            let r = send(&st, "GET", &format!("/act/{route}"), &tok, "application/json", Vec::new(), &[]).await;
            assert_eq!(r.status, StatusCode::OK, "[{}] {tag}: {}", be.name, r.text);
            assert_eq!(r.text.trim_matches('"'), "A", "[{}] {tag}", be.name);
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn composition_accessor_and_source_http_verbs() {
    crate::tests::test_support::run_async_cases!(
        a_plain_verb_composing_a_stored_http_verb_gets_the_mapped_501_when_the_switch_is_off,
        an_accessor_dispatched_to_a_stored_http_verb_answers_501_when_the_switch_is_off,
        a_source_verb_deployed_as_http_is_stamped_in_the_stored_record,
        a_wasm_verb_deployed_as_http_is_stamped_in_the_stored_record,
        a_script_http_verb_that_returns_a_string_still_answers_200_through_the_runner,
    );
}

// ---- boot lines ---------------------------------------------------------------------------------

/// What `f` logged, as (level, message) pairs.
fn logged<T>(f: impl FnOnce() -> T) -> (T, Vec<(String, String)>) {
    use tracing_subscriber::layer::SubscriberExt as _;
    let layer = crate::telemetry::test_capture::CaptureLayer::new();
    let out = tracing::subscriber::with_default(tracing_subscriber::registry().with(layer.clone()), || {
        tracing::callsite::rebuild_interest_cache();
        f()
    });
    let lines =
        layer.events().iter().filter_map(|e| e.fields.get("message").map(|m| (e.level.clone(), m.clone()))).collect();
    (out, lines)
}

fn has_warning(lines: &[(String, String)], text: &str) -> bool {
    lines.iter().any(|(level, m)| level == "WARN" && m == text)
}

fn webhook_verification_on_without_a_secrets_mount_warns_that_it_is_not_offered() {
    let (cfg, lines) = logged(|| {
        config_from_values(&EnvValues {
            handlers: Some("1"),
            webhook: Some("1"),
            secrets_in_service: false,
            ..Default::default()
        })
        .expect("not an error")
    });
    assert!(cfg.expect("on").webhooks.is_none(), "the token is not offered");
    let want = "warning: RESTACT_WEBHOOK_VERIFICATION is on but there is neither a RESTACT_SECRETS_URL nor an embedder's HostBuilder::secret_lookup, so webhook verification is not offered";
    assert!(has_warning(&lines, want), "{lines:?}");

    // A mount configured, or the switch off, is silent about it.
    let (_, lines) = logged(|| {
        config_from_values(&EnvValues {
            handlers: Some("1"),
            webhook: Some("1"),
            secrets_in_service: true,
            ..Default::default()
        })
    });
    assert!(!lines.iter().any(|(_, m)| m.contains("there is neither")), "{lines:?}");
    let (_, lines) = logged(|| {
        config_from_values(&EnvValues {
            handlers: Some("1"),
            webhook: Some("0"),
            secrets_in_service: false,
            ..Default::default()
        })
    });
    assert!(!lines.iter().any(|(_, m)| m.contains("there is neither")), "{lines:?}");
}

fn a_default_ceiling_name_that_carries_identity_leaves_the_ceiling_with_the_exact_warning() {
    let identity = vec![crate::http_verb::IdentityHeader {
        name: "Webhook-Id".to_string(),
        source: "RESTACT_TRUSTED_IDENTITY_HEADER",
    }];
    let (cfg, lines) = logged(|| {
        config_from_values(&EnvValues { handlers: Some("1"), identity, ..Default::default() }).expect("boots")
    });
    assert!(!cfg.expect("on").ceiling.iter().any(|n| n == "webhook-id"), "left the ceiling");
    let want = "warning: 'webhook-id' leaves the default request-header ceiling: RESTACT_TRUSTED_IDENTITY_HEADER names it as a header the server reads identity from; a deployment that declares it is refused, and a stored verb that declares it answers 501";
    assert!(has_warning(&lines, want), "{lines:?}");
}

/// The webhook switch's default is not an operator's setting, so nothing names it whatever the constant says.
fn an_unset_webhook_switch_draws_no_warning_that_names_it() {
    for handlers in [None, Some("1")] {
        for secrets_mount in [false, true] {
            let (_, lines) = logged(|| {
                config_from_values(&EnvValues { handlers, secrets_in_service: secrets_mount, ..Default::default() })
                    .expect("boots")
            });
            assert!(
                !lines.iter().any(|(_, m)| m.contains("RESTACT_WEBHOOK_VERIFICATION")),
                "handlers={handlers:?} mount={secrets_mount}: {lines:?}"
            );
        }
    }
}

fn an_inert_dependent_variable_warns_with_the_exact_text_and_an_invalid_one_refuses_boot_whatever_the_switch_says() {
    // Valid values with the first switch off: no effect, said once each.
    let (cfg, lines) = logged(|| {
        config_from_values(&EnvValues {
            handlers: Some("0"),
            request_headers: Some("x-event-type"),
            redirect_origins: Some("https://a.example"),
            ..Default::default()
        })
        .expect("valid values boot")
    });
    assert!(cfg.is_none(), "the switch is off");
    for var in ["RESTACT_VERB_HTTP_REQUEST_HEADERS", "RESTACT_VERB_HTTP_REDIRECT_ORIGINS"] {
        let want = format!("warning: {var} has no effect while RESTACT_VERB_HTTP_HANDLERS is off");
        assert!(has_warning(&lines, &want), "{want}: {lines:?}");
    }

    // The webhook switch on with HTTP verbs off.
    let (_, lines) = logged(|| {
        config_from_values(&EnvValues { handlers: Some("0"), webhook: Some("1"), ..Default::default() }).expect("boots")
    });
    assert!(
        has_warning(
            &lines,
            "warning: RESTACT_WEBHOOK_VERIFICATION has no effect while RESTACT_VERB_HTTP_HANDLERS is off"
        ),
        "{lines:?}"
    );

    // With the switch on, the variable has its effect and draws no such warning.
    let (_, lines) = logged(|| {
        config_from_values(&EnvValues {
            handlers: Some("1"),
            request_headers: Some("x-event-type"),
            ..Default::default()
        })
    });
    assert!(!lines.iter().any(|(_, m)| m.contains("has no effect")), "{lines:?}");

    // An invalid value refuses boot with the switch off, so a typo shows today.
    let e = config_from_values(&EnvValues {
        handlers: Some("0"),
        request_headers: Some("not a name"),
        ..Default::default()
    })
    .expect_err("refuses");
    assert!(e.contains("RESTACT_VERB_HTTP_REQUEST_HEADERS"), "{e}");
    let e = config_from_values(&EnvValues {
        handlers: Some("0"),
        redirect_origins: Some("http://a.example"),
        ..Default::default()
    })
    .expect_err("refuses");
    assert!(e.contains("RESTACT_VERB_HTTP_REDIRECT_ORIGINS"), "{e}");
}

#[test]
fn boot_warnings_and_inert_variables() {
    crate::tests::test_support::run_cases!(
        webhook_verification_on_without_a_secrets_mount_warns_that_it_is_not_offered,
        a_default_ceiling_name_that_carries_identity_leaves_the_ceiling_with_the_exact_warning,
        an_unset_webhook_switch_draws_no_warning_that_names_it,
        an_inert_dependent_variable_warns_with_the_exact_text_and_an_invalid_one_refuses_boot_whatever_the_switch_says,
    );
}
