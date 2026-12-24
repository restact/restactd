//! What an HTTP verb's outcome means under the entries that are not a route (ADR-0161 D15): fired by a
//! lifecycle hook, a schedule or a subscription, and dispatched as an accessor. (Composition is in
//! `wasm_exec/http_response_tests.rs`, over the probe guest.)
//!
//! Every verb is a Python source verb with a `handle`, deployed through `POST /act/modules` on each store
//! backend, since a firing's input is fixed by the host and the probe guest takes its ops from the input.
//! Each cell has a control (the same entry with an admitted status) so a renamed route or a moved check
//! breaks it loudly instead of passing vacuously. The runner is required, never skipped, under
//! `RESTACT_REQUIRE_PY=1`. Process isolation is covered black-box (`scripts/accessor-test.sh`).
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::sync::Arc;

use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use serde_json::{json, Value};
use tower::ServiceExt;
use tracing_subscriber::layer::SubscriberExt;

use crate::app_state::AppState;
use crate::registrations::RegState;
use crate::store::{RegistrationRecord, Store};
use crate::telemetry::test_capture::CaptureLayer;
use crate::tests::grants_tests::{backends, token, uniq};
use crate::tests::http_verb_py_tests::{deploy, open, py_runner, HTTP_ACTION, HTTP_FUNCTION};

const OWNER: &str = "alice";

/// A host with the Python tier, the HTTP-verb switch and live registrations over `store`.
fn host(store: Arc<dyn Store>, py: &str) -> Arc<AppState> {
    let st = open(store.clone(), py);
    let mut st = Arc::try_unwrap(st).unwrap_or_else(|_| panic!("state already shared"));
    st.regs = Arc::new(RegState::new(store, true, 1, 1000, 1000, 0));
    // A shared database may hold other tests' registrations: fire only this test's.
    st.regs.test_clear();
    Arc::new(st)
}

struct Reply {
    status: StatusCode,
    headers: Vec<(String, String)>,
    text: String,
}

impl Reply {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers.iter().find(|(n, _)| n.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str())
    }
}

async fn call(st: &Arc<AppState>, method: &str, uri: &str, body: &str) -> Reply {
    let req = Request::builder()
        .method(method)
        .uri(uri)
        .header(header::HOST, "localhost")
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::AUTHORIZATION, format!("Bearer {}", token(OWNER)))
        .body(Body::from(body.to_string()))
        .expect("request");
    let resp = crate::build_router(st.clone(), Vec::new()).oneshot(req).await.expect("response");
    let status = resp.status();
    let headers = resp
        .headers()
        .iter()
        .map(|(n, v)| (n.as_str().to_string(), String::from_utf8_lossy(v.as_bytes()).into_owned()))
        .collect();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.expect("body");
    Reply { status, headers, text: String::from_utf8_lossy(&bytes).into_owned() }
}

/// A handle that answers `status` with a body.
fn answering(status: u16) -> String {
    format!("def handle(i):\n    return {{'status': {status}, 'body': 'x'}}\n")
}

macro_rules! each_host {
    (|$st:ident, $be:ident| $body:block) => {{
        let Some(py) = py_runner() else { return };
        for backend in backends() {
            let $be = backend.name;
            let $st = host(backend.store.clone(), &py);
            $body
        }
    }};
}

// ---- schedules and subscriptions ---------------------------------------------------------------

/// Persist a registration built from JSON (so no new record field is named here) and make it live.
fn register(st: &Arc<AppState>, kind: &str, target: &str, topic: Option<&str>) -> String {
    let id = format!("{}-{}", if kind == "schedule" { "sch" } else { "sub" }, uniq("t9").replace('-', ""));
    let mut v =
        json!({"id": id, "kind": kind, "owner": OWNER, "target": target, "created_at_unix": 0, "last_fired_unix": 0});
    if kind == "schedule" {
        v["interval_seconds"] = json!(10);
    }
    if let Some(t) = topic {
        v["topic"] = json!(t);
    }
    let rec: RegistrationRecord = serde_json::from_value(v).expect("record from json");
    st.regs.store.put_registration(&rec).expect("persist");
    st.regs.test_insert(rec);
    id
}

async fn fire_schedule(st: &Arc<AppState>) {
    let n = crate::registrations::fire_due_schedules(st, 1000).await;
    assert_eq!(n, 1, "exactly the one registered schedule is due (the firing is live)");
    st.regs.firings_idle().await;
}

async fn fire_subscription(st: &Arc<AppState>, topic: &str) {
    let ev = crate::events::Event {
        seq: 1,
        topic: topic.to_string(),
        name: "ping".into(),
        data: "{}".into(),
        ..Default::default()
    };
    let n = crate::registrations::deliver_event(st, &ev).await;
    assert_eq!(n, 1, "the one subscription on {topic} is delivered (the firing is live)");
    st.regs.firings_idle().await;
}

async fn record(st: &Arc<AppState>, kind: &str, id: &str) -> Value {
    let noun = if kind == "schedule" { "schedules" } else { "subscriptions" };
    let r = call(st, "GET", &format!("/act/{noun}/{id}"), "").await;
    assert_eq!(r.status, StatusCode::OK, "GET {id}: {}", r.text);
    serde_json::from_str(&r.text).expect("json")
}

/// A firing whose HTTP verb answers 400 or more is a failed firing with the table's code; the same
/// verb answering below 400 is a success (the control, which also proves the firing ran).
#[tokio::test(flavor = "multi_thread")]
async fn a_schedule_firing_an_http_verb_that_answers_422_fails_with_invalid_input() {
    each_host!(|st, be| {
        let bad = format!("{}:run", uniq("t9bad").replace('-', ""));
        let good = format!("{}:run", uniq("t9good").replace('-', ""));
        deploy(&st, &bad, HTTP_ACTION, &answering(422)).await;
        deploy(&st, &good, HTTP_ACTION, &answering(200)).await;

        let id = register(&st, "schedule", &good, None);
        fire_schedule(&st).await;
        assert_eq!(record(&st, "schedule", &id).await["lastOutcome"], "ok", "[{be}] control: a 200 is a good firing");
        st.regs.test_clear();

        let id = register(&st, "schedule", &bad, None);
        fire_schedule(&st).await;
        let v = record(&st, "schedule", &id).await;
        assert_eq!(v["lastOutcome"], "error", "[{be}] a 422 is a failed firing: {v}");
        assert_eq!(v["lastError"]["code"], "invalid-input", "[{be}] with the table's code: {v}");
    });
}

#[tokio::test(flavor = "multi_thread")]
async fn a_subscription_delivering_to_an_http_verb_that_answers_409_fails_with_conflict() {
    each_host!(|st, be| {
        let topic = "@host/t9";
        let bad = format!("{}:run", uniq("t9sb").replace('-', ""));
        let good = format!("{}:run", uniq("t9sg").replace('-', ""));
        deploy(&st, &bad, HTTP_ACTION, &answering(409)).await;
        deploy(&st, &good, HTTP_ACTION, &answering(200)).await;

        let id = register(&st, "subscription", &good, Some(topic));
        fire_subscription(&st, topic).await;
        assert_eq!(
            record(&st, "subscription", &id).await["lastOutcome"],
            "ok",
            "[{be}] control: a 200 is a good delivery"
        );
        st.regs.test_clear();

        let id = register(&st, "subscription", &bad, Some(topic));
        fire_subscription(&st, topic).await;
        let v = record(&st, "subscription", &id).await;
        assert_eq!(v["lastOutcome"], "error", "[{be}] a 409 is a failed delivery: {v}");
        assert_eq!(v["lastError"]["code"], "conflict", "[{be}] with the table's code: {v}");
    });
}

// ---- lifecycle hooks -----------------------------------------------------------------------------

fn hook_lines(layer: &CaptureLayer) -> Vec<String> {
    layer.events().iter().filter_map(|e| e.fields.get("message").filter(|m| m.starts_with("[hook ")).cloned()).collect()
}

/// A hook that answers 400 or more did not succeed: the host logs it as not fired with the table's
/// code and the status, and the write that fired it stands. The control hook answering 200 logs nothing.
#[tokio::test(flavor = "multi_thread")]
async fn a_hook_answering_422_is_a_failed_firing_and_the_write_stands() {
    each_host!(|st, be| {
        let root = uniq("t9hk").replace('-', "");
        deploy(&st, &format!("{root}/{{id}}:onCreate"), &format!("{HTTP_ACTION}&object=allow"), &answering(200)).await;
        let layer = CaptureLayer::new();
        let _g = tracing::subscriber::set_default(tracing_subscriber::registry().with(layer.clone()));
        tracing::callsite::rebuild_interest_cache();
        let put = call(&st, "PUT", &format!("/act/{root}/1"), r#"{"k":"v"}"#).await;
        assert_eq!(put.status, StatusCode::CREATED, "[{be}] {}", put.text);
        assert!(
            hook_lines(&layer).is_empty(),
            "[{be}] control: a hook answering 200 is quiet: {:?}",
            hook_lines(&layer)
        );

        let root = uniq("t9hb").replace('-', "");
        deploy(&st, &format!("{root}/{{id}}:onCreate"), &format!("{HTTP_ACTION}&object=allow"), &answering(422)).await;
        let put = call(&st, "PUT", &format!("/act/{root}/1"), r#"{"k":"v"}"#).await;
        assert_eq!(put.status, StatusCode::CREATED, "[{be}] the write is not failed by its hook: {}", put.text);
        let lines = hook_lines(&layer);
        assert_eq!(lines.len(), 1, "[{be}] exactly one failed-hook line: {lines:?}");
        assert!(
            lines[0].contains("not fired") && lines[0].contains("invalid-input") && lines[0].contains("422"),
            "[{be}] {}",
            lines[0]
        );
        assert_eq!(
            call(&st, "GET", &format!("/act/{root}/1"), "").await.status,
            StatusCode::OK,
            "[{be}] the write stands"
        );
    });
}

// ---- accessors -------------------------------------------------------------------------------------

/// Seed `/act/<obj>` with k=0 (before an accessor is deployed, so the write is the stored data plane's) and
/// deploy `src` as the object's accessor `verb`.
async fn with_accessor(st: &Arc<AppState>, tag: &str, verb: &str, kind: &str, src: &str) -> String {
    let obj = uniq(tag).replace('-', "");
    let seed = call(st, "PUT", &format!("/act/{obj}"), r#"{"k":"0"}"#).await;
    assert_eq!(seed.status, StatusCode::CREATED, "seed {obj}: {}", seed.text);
    deploy(st, &format!("{obj}:{verb}"), &format!("{kind}&object=allow"), src).await;
    obj
}

async fn stored_k(st: &Arc<AppState>, obj: &str, be: &str) -> String {
    let r = call(st, "GET", &format!("/act/{obj}"), "").await;
    assert_eq!(r.status, StatusCode::OK, "[{be}] read back {obj}: {}", r.text);
    serde_json::from_str::<Value>(&r.text).expect("json")["k"].as_str().unwrap_or_default().to_string()
}

/// An accessor answering 204 gives the client 204, and its write commits (a status below 400).
#[tokio::test(flavor = "multi_thread")]
async fn a_put_dispatched_to_an_http_update_accessor_answering_204_is_204() {
    each_host!(|st, be| {
        let src = "def handle(i):\n    obj.set('k', '1')\n    return {'status': 204}\n";
        let obj = with_accessor(&st, "t9a204", "update", HTTP_ACTION, src).await;
        let r = call(&st, "PUT", &format!("/act/{obj}"), r#"{"k":"9"}"#).await;
        assert_eq!(r.status, StatusCode::NO_CONTENT, "[{be}] {}", r.text);
        assert!(r.text.is_empty(), "[{be}] a 204 carries no body: {}", r.text);
        assert_eq!(stored_k(&st, &obj, be).await, "1", "[{be}] the accessor's write committed");
    });
}

/// The same accessor answering 409 leaves the object as it was: a status of 400 or more discards the
/// frame's writes, and the client sees the 409.
#[tokio::test(flavor = "multi_thread")]
async fn an_http_accessor_answering_409_leaves_the_object_unchanged() {
    each_host!(|st, be| {
        let src = "def handle(i):\n    obj.set('k', '2')\n    return {'status': 409, 'body': 'taken'}\n";
        let obj = with_accessor(&st, "t9a409", "update", HTTP_ACTION, src).await;
        let r = call(&st, "PUT", &format!("/act/{obj}"), r#"{"k":"9"}"#).await;
        assert_eq!(r.status, StatusCode::CONFLICT, "[{be}] {}", r.text);
        assert_eq!(r.text, "taken", "[{be}] the verb's own body is served");
        assert_eq!(stored_k(&st, &obj, be).await, "0", "[{be}] a 409 discards the accessor's write");
    });
}

/// The accessor's header fields are the data-plane response's (the accessor subset of the status table
/// still holds, so this is a status the table admits).
#[tokio::test(flavor = "multi_thread")]
async fn an_http_accessors_header_fields_reach_the_data_plane_response() {
    each_host!(|st, be| {
        let src = "def handle(i):\n    return {'status': 200, 'headers': {'content-language': 'fr'}, 'body': 'oui'}\n";
        let obj = with_accessor(&st, "t9ahdr", "update", HTTP_ACTION, src).await;
        let r = call(&st, "PUT", &format!("/act/{obj}"), r#"{"k":"9"}"#).await;
        assert_eq!((r.status, r.text.as_str()), (StatusCode::OK, "oui"), "[{be}]");
        assert_eq!(r.header("content-language"), Some("fr"), "[{be}] {:?}", r.headers);
    });
}

/// An accessor named `get` can never redirect: the status is refused as `500 invalid-verb-response`,
/// and a deployment that grants `get` a redirect is refused up front.
#[tokio::test(flavor = "multi_thread")]
async fn an_http_get_accessor_that_tries_302_gets_a_500_invalid_verb_response() {
    each_host!(|st, be| {
        let src = "def handle(i):\n    return {'status': 302, 'headers': {'Location': '/elsewhere'}}\n";
        let obj = with_accessor(&st, "t9a302", "get", HTTP_FUNCTION, src).await;
        let r = call(&st, "GET", &format!("/act/{obj}"), "").await;
        assert_eq!(r.status, StatusCode::INTERNAL_SERVER_ERROR, "[{be}] {}", r.text);
        assert!(r.text.contains("invalid-verb-response"), "[{be}] {}", r.text);
        assert!(r.header("location").is_none(), "[{be}] no Location is served: {:?}", r.headers);

        let granted =
            format!("kind=function&http=true&redirects=same-origin&object=allow&lang=text/x-python&verb={obj}2:get");
        let req = Request::builder()
            .method("POST")
            .uri(format!("/act/modules?{granted}"))
            .header(header::HOST, "localhost")
            .header(header::CONTENT_TYPE, "text/x-python")
            .header(header::AUTHORIZATION, format!("Bearer {}", token(OWNER)))
            .body(Body::from(src.to_string()))
            .expect("request");
        let resp = crate::build_router(st.clone(), Vec::new()).oneshot(req).await.expect("response");
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST, "[{be}] control: an accessor cannot be granted a redirect");
    });
}

/// Accessor dispatch hands the verb the data-plane request's own method (the synthetic request's
/// `method()`), and every other frame still sees the kind's. The `GET` accessor is the control.
#[tokio::test(flavor = "multi_thread")]
async fn an_http_accessor_sees_the_data_plane_requests_method() {
    each_host!(|st, be| {
        let src = "def handle(i):\n    return {'status': 200, 'body': request.method()}\n";
        for (verb, method, kind) in [
            ("get", "GET", HTTP_FUNCTION),
            ("update", "PUT", HTTP_ACTION),
            ("set", "PATCH", HTTP_ACTION),
            ("create", "POST", HTTP_ACTION),
            ("delete", "DELETE", HTTP_ACTION),
        ] {
            let obj = with_accessor(&st, &format!("t9m{verb}"), verb, kind, src).await;
            let r = call(&st, method, &format!("/act/{obj}"), "{}").await;
            assert_eq!(r.status, StatusCode::OK, "[{be}] {method} -> {verb}: {}", r.text);
            assert_eq!(r.text, method, "[{be}] the {verb} accessor sees the request's method");
        }
    });
}
