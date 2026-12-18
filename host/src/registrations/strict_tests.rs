//! Strict registration bodies: the `dueAt` firing input, `lastFiredAt` only after a first firing,
//! strict create bodies, 405 on an item write, `429 quota`, and the `registration-outcomes` token.
//!
//! Everything is asserted over HTTP (`POST /act/schedules`, `GET`, `DELETE`) and through the
//! chosen-`now` sweep `fire_due_schedules(now)`. A native verb target records the JSON input of
//! each firing, so `dueAt`/`firedAt` are read as the target sees them.
//! Registrations are owned by `anonymous` (no auth configured).

use std::sync::{Arc, Mutex};

use axum::body::Body;
use axum::http::{header, Method, Request, StatusCode};
use serde_json::{json, Value};
use tower::ServiceExt;

use crate::app_state::AppState;
use crate::policy::{Policy, Subject};
use crate::registrations::RegState;
use crate::store::MemStore;
use crate::wasm_exec::{NativeVerbSpec, VerbKind, WasmtimeExecutor};

const TARGET: &str = "rat/tick:act";

struct Fx {
    st: Arc<AppState>,
    inputs: Arc<Mutex<Vec<Value>>>,
}

impl Fx {
    fn new() -> Self {
        Self::with_cap(1000)
    }
    fn with_cap(max_schedules: usize) -> Self {
        let exec = Arc::new(WasmtimeExecutor::new(Arc::new(MemStore::new())).expect("executor"));
        let inputs: Arc<Mutex<Vec<Value>>> = Default::default();
        let sink = inputs.clone();
        exec.register_native_verb(
            TARGET,
            NativeVerbSpec::new(
                VerbKind::Action,
                Policy {
                    owner: "rat".to_string(),
                    read: vec![Subject::Public],
                    execute: vec![Subject::Public],
                    write: vec![Subject::Owner],
                },
            ),
            Arc::new(move |ctx| {
                sink.lock().unwrap().push(serde_json::from_slice(ctx.input()).unwrap_or(Value::Null));
                Ok(Vec::new())
            }),
        );
        let st = crate::tests::http_tests::mk_state(exec, None, Default::default());
        let regs = Arc::new(RegState::new(Arc::new(MemStore::new()), true, 1, max_schedules, 1000, 0));
        Self { st: crate::tests::http_tests::with_regs(st, regs), inputs }
    }

    async fn http(&self, method: Method, uri: &str, body: Option<&str>) -> (StatusCode, axum::http::HeaderMap, Value) {
        let mut b = Request::builder().method(method).uri(uri).header("host", "localhost");
        if body.is_some() {
            b = b.header("content-type", "application/json");
        }
        let req = b.body(Body::from(body.unwrap_or("").to_string())).unwrap();
        let resp = crate::build_router(self.st.clone(), Vec::new()).oneshot(req).await.unwrap();
        let (status, headers) = (resp.status(), resp.headers().clone());
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.unwrap();
        (status, headers, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
    }

    async fn post(&self, noun: &str, body: Value) -> (StatusCode, Value) {
        let (s, _, v) = self.http(Method::POST, &format!("/act/{noun}"), Some(&body.to_string())).await;
        (s, v)
    }
    /// A schedule body for TARGET with `extra` members merged in.
    async fn sched(&self, extra: Value) -> (StatusCode, Value) {
        let mut b = json!({ "target": TARGET });
        for (k, v) in extra.as_object().unwrap() {
            b[k] = v.clone();
        }
        self.post("schedules", b).await
    }
    async fn created(&self, extra: Value) -> Value {
        let (s, v) = self.sched(extra).await;
        assert_eq!(s, StatusCode::CREATED, "{v}");
        v
    }
    async fn get(&self, id: &str) -> (StatusCode, Value) {
        let (s, _, v) = self.http(Method::GET, &format!("/act/schedules/{id}"), None).await;
        (s, v)
    }
    async fn must_get(&self, id: &str) -> Value {
        let (s, v) = self.get(id).await;
        assert_eq!(s, StatusCode::OK, "GET {id}: {v}");
        v
    }
    async fn count(&self, noun: &str) -> usize {
        let (s, _, v) = self.http(Method::GET, &format!("/act/{noun}"), None).await;
        assert_eq!(s, StatusCode::OK);
        v[noun].as_array().expect("list").len()
    }
    async fn sweep(&self, now: u64) -> usize {
        let n = crate::registrations::fire_due_schedules(&self.st, now).await;
        self.st.regs.firings_idle().await;
        n
    }
    fn fired(&self) -> Vec<Value> {
        self.inputs.lock().unwrap().clone()
    }
    async fn features(&self) -> Vec<String> {
        let (s, _, v) = self.http(Method::GET, "/.well-known/restact", None).await;
        assert_eq!(s, StatusCode::OK);
        v["service"]["features"]
            .as_array()
            .expect("features")
            .iter()
            .filter_map(|f| f.as_str().map(String::from))
            .collect()
    }
}

#[track_caller]
fn assert_problem(r: &(StatusCode, Value), status: StatusCode, code: &str) {
    assert_eq!(r.0, status, "{}", r.1);
    assert_eq!(r.1["restact_code"], code, "{}", r.1);
}

// ---- tokens -----------------------------------------------------------------------------

#[tokio::test]
async fn discovery_advertises_the_outcomes_token_alongside_its_base() {
    let fx = Fx::new();
    let f = fx.features().await;
    assert!(f.contains(&"schedules".to_string()), "{f:?}");
    assert!(f.contains(&"registration-outcomes".to_string()), "{f:?}");
}

#[test]
fn the_x_restact_schema_declares_the_outcomes_token() {
    let schema: Value =
        serde_json::from_str(include_str!("../../../openapi/x-restact-extension.schema.json")).expect("schema");
    let tokens = schema["$defs"]["featureToken"]["enum"].as_array().expect("featureToken enum");
    assert!(tokens.iter().any(|v| v == "registration-outcomes"), "featureToken lacks registration-outcomes");
}

// ---- strict create bodies ---------------------------------------------------------------

#[tokio::test]
async fn a_schedule_create_with_an_unknown_or_ill_typed_member_is_400_and_creates_nothing() {
    let fx = Fx::new();
    let bad = [
        json!({"target": TARGET, "intervalSeconds": 5, "bogus": 1}),
        json!({"target": TARGET, "intervalSeconds": 5, "id": "x"}),
        json!({"target": TARGET, "intervalSeconds": 5, "createdAt": 1}),
        json!({"target": TARGET, "intervalSeconds": 5, "lastOutcome": "ok"}),
        json!({"target": TARGET, "intervalSeconds": 5, "topic": "a/b"}),
        json!({"target": TARGET, "intervalSeconds": "5"}),
        json!({"target": TARGET, "intervalSeconds": 1.5}),
        json!({"target": TARGET, "intervalSeconds": null}),
        json!({"target": 7, "intervalSeconds": 5}),
        json!({"target": null, "intervalSeconds": 5}),
        json!({"target": TARGET}),
        json!({"intervalSeconds": 60}),
        json!({}),
        // An integer carries no fraction or exponent, so a whole-valued double is refused too.
        json!({"target": TARGET, "intervalSeconds": 60.0}),
    ];
    for b in bad {
        let r = fx.post("schedules", b.clone()).await;
        assert_problem(&r, StatusCode::BAD_REQUEST, "invalid-input");
    }
    let (s, _, v) = fx.http(Method::POST, "/act/schedules", Some("[1]")).await;
    assert_problem(&(s, v), StatusCode::BAD_REQUEST, "invalid-input");
    // The exponent form is sent raw: serde_json would write the f64 as `60.0`.
    let (s, _, v) =
        fx.http(Method::POST, "/act/schedules", Some(r#"{"target":"rat/tick:act","intervalSeconds":6e1}"#)).await;
    assert_problem(&(s, v), StatusCode::BAD_REQUEST, "invalid-input");
    assert_eq!(fx.count("schedules").await, 0, "a refused create creates nothing");
}

#[tokio::test]
async fn a_subscription_create_with_an_unknown_or_ill_typed_member_is_400_and_creates_nothing() {
    let fx = Fx::new();
    let topic = "@host/rat-strict";
    let ok = fx.post("subscriptions", json!({"target": TARGET, "topic": topic, "event": "onChange"})).await;
    assert_eq!(ok.0, StatusCode::CREATED, "{}", ok.1);
    let bad = [
        json!({"target": TARGET, "topic": topic, "bogus": true}),
        json!({"target": TARGET, "topic": topic, "intervalSeconds": 5}),
        json!({"target": TARGET, "topic": topic, "lastFiredAt": 1}),
        json!({"target": TARGET, "topic": topic, "event": 5}),
        json!({"target": TARGET, "topic": topic, "event": null}),
        json!({"target": TARGET, "topic": topic, "event": ["a"]}),
        json!({"target": TARGET, "topic": 5}),
        json!({"target": TARGET, "topic": null}),
        json!({"target": TARGET}),
        json!({"topic": topic}),
    ];
    for b in bad {
        let r = fx.post("subscriptions", b.clone()).await;
        assert_problem(&r, StatusCode::BAD_REQUEST, "invalid-input");
    }
    assert_eq!(fx.count("subscriptions").await, 1, "only the valid create exists");
}

// ---- item writes and the cap ------------------------------------------------------------

#[tokio::test]
async fn put_and_patch_on_a_schedule_item_are_405_with_a_problem_body_and_allow() {
    let fx = Fx::new();
    let id = fx.created(json!({"intervalSeconds": 60})).await["id"].as_str().unwrap().to_string();
    for m in [Method::PUT, Method::PATCH] {
        let (s, h, v) = fx
            .http(m.clone(), &format!("/act/schedules/{id}"), Some(r#"{"target":"rat/tick:act","intervalSeconds":5}"#))
            .await;
        assert_eq!(s, StatusCode::METHOD_NOT_ALLOWED, "{m}: {v}");
        assert_eq!(h.get(header::ALLOW).and_then(|a| a.to_str().ok()), Some("GET, HEAD, DELETE, OPTIONS"), "{m}");
        assert_eq!(v["restact_code"], "method-not-allowed", "{m}: {v}");
        assert!(
            h.get(header::CONTENT_TYPE)
                .and_then(|c| c.to_str().ok())
                .unwrap_or("")
                .starts_with("application/problem+json"),
            "{m}"
        );
    }
    assert_eq!(fx.must_get(&id).await["intervalSeconds"], 60, "the registration is unchanged");
}

#[tokio::test]
async fn the_per_owner_cap_is_429_quota() {
    let fx = Fx::with_cap(2);
    fx.created(json!({"intervalSeconds": 60})).await;
    fx.created(json!({"intervalSeconds": 60})).await;
    let r = fx.sched(json!({"intervalSeconds": 60})).await;
    assert_problem(&r, StatusCode::TOO_MANY_REQUESTS, "quota");
}

// ---- dueAt and lastFiredAt --------------------------------------------------------------

/// A coordinator whose claim reports the row's previous `last_fired` as `prev - 100`, as a
/// cluster does when another node's claim made this node's copy stale.
struct EarlierRowCoord(Arc<dyn crate::coordinator::Coordinator>);

impl crate::coordinator::Coordinator for EarlierRowCoord {
    fn lock_for(&self, key: &str) -> Arc<Mutex<()>> {
        self.0.lock_for(key)
    }
    fn stripe_of(&self, key: &str) -> usize {
        self.0.stripe_of(key)
    }
    fn with_locks(
        &self,
        keys: &[&str],
        body: &mut dyn FnMut() -> Result<(), crate::wasm_exec::InvokeError>,
    ) -> Result<(), crate::wasm_exec::InvokeError> {
        self.0.with_locks(keys, body)
    }
    fn claim_schedule(&self, rec: &crate::store::RegistrationRecord, prev: u64) -> std::io::Result<Option<u64>> {
        Ok(self.0.claim_schedule(rec, prev)?.map(|p| p - 100))
    }
    fn claim_subscription_fire(&self, id: &str, seq: u64) -> bool {
        self.0.claim_subscription_fire(id, seq)
    }
    fn notify_registry_change(&self, route: &str) {
        self.0.notify_registry_change(route)
    }
    fn notify_registration_change(&self) {
        self.0.notify_registration_change()
    }
}

#[tokio::test]
async fn due_at_comes_from_the_claimed_row_not_this_nodes_copy() {
    let mut fx = Fx::new();
    let st = Arc::get_mut(&mut fx.st).expect("unshared state");
    st.coordinator = Arc::new(EarlierRowCoord(st.coordinator.clone()));
    let v = fx.created(json!({"intervalSeconds": 60})).await;
    let created = v["createdAt"].as_u64().unwrap();
    assert_eq!(fx.sweep(created + 60).await, 1);
    // The row's previous firing was `created - 100`, so the due time served is 100 s earlier
    // than this node's copy says.
    assert_eq!(fx.fired()[0]["dueAt"], created - 100 + 60, "{}", fx.fired()[0]);
}

#[tokio::test]
async fn an_interval_firing_carries_due_at_and_last_fired_at_is_absent_until_it_fires() {
    let fx = Fx::new();
    let v = fx.created(json!({"intervalSeconds": 60})).await;
    let (id, created) = (v["id"].as_str().unwrap().to_string(), v["createdAt"].as_u64().unwrap());
    assert!(v.get("lastFiredAt").is_none(), "not fired yet, so no lastFiredAt: {v}");
    assert!(fx.must_get(&id).await.get("lastFiredAt").is_none());
    assert_eq!(fx.must_get(&id).await["nextFireAt"], created + 60, "due one interval after creation");

    // Not due yet: never before its due time.
    assert_eq!(fx.sweep(created + 59).await, 0);
    // Fires late: dueAt is the due time, firedAt is when the server took it.
    assert_eq!(fx.sweep(created + 500).await, 1);
    let f = fx.fired();
    assert_eq!(f.len(), 1);
    assert_eq!(f[0]["event"], "schedule");
    assert_eq!(f[0]["schedule"], id.as_str());
    assert_eq!(f[0]["firedAt"], created + 500);
    assert_eq!(f[0]["dueAt"], created + 60, "dueAt is the due time served, earlier than firedAt: {}", f[0]);
    assert_eq!(fx.must_get(&id).await["lastFiredAt"], created + 500, "lastFiredAt is that firing's firedAt");

    // Next due is one interval after the previous firedAt.
    assert_eq!(fx.sweep(created + 500 + 59).await, 0);
    assert_eq!(fx.sweep(created + 500 + 60).await, 1);
    assert_eq!(fx.fired()[1]["dueAt"], created + 560, "{}", fx.fired()[1]);
}

#[tokio::test]
async fn a_subscription_never_carries_last_fired_at_and_its_delivery_has_no_due_at() {
    let fx = Fx::new();
    let topic = "@host/rat-sub";
    let (s, v) = fx.post("subscriptions", json!({"target": TARGET, "topic": topic})).await;
    assert_eq!(s, StatusCode::CREATED, "{v}");
    let id = v["id"].as_str().unwrap();
    assert!(v.get("lastFiredAt").is_none(), "{v}");
    let ev = crate::events::Event {
        seq: 1,
        topic: topic.into(),
        name: "onChange".into(),
        data: "{}".into(),
        ..Default::default()
    };
    assert_eq!(crate::registrations::deliver_event(&fx.st, &ev).await, 1);
    fx.st.regs.firings_idle().await;
    let (_, _, got) = fx.http(Method::GET, &format!("/act/subscriptions/{id}"), None).await;
    assert!(got.get("lastFiredAt").is_none(), "a subscription has no lastFiredAt even after a delivery: {got}");
    assert!(fx.fired()[0].get("dueAt").is_none(), "{}", fx.fired()[0]);
}

// ---- every other item method; the cap's headers ----------------------------------------

#[tokio::test]
async fn every_other_method_on_an_item_is_405_with_the_problem_body_and_allow() {
    let fx = Fx::new();
    let sid = fx.created(json!({"intervalSeconds": 60})).await["id"].as_str().unwrap().to_string();
    let topic = "@host/rat-405";
    let (s, sub) = fx.post("subscriptions", json!({"target": TARGET, "topic": topic})).await;
    assert_eq!(s, StatusCode::CREATED, "{sub}");
    let subid = sub["id"].as_str().unwrap().to_string();
    for (noun, id) in [("schedules", sid.as_str()), ("subscriptions", subid.as_str())] {
        for m in [Method::PUT, Method::PATCH, Method::POST] {
            let (s, h, v) = fx.http(m.clone(), &format!("/act/{noun}/{id}"), Some("{}")).await;
            assert_eq!(s, StatusCode::METHOD_NOT_ALLOWED, "{noun} {m}: {v}");
            assert_eq!(
                h.get(header::ALLOW).and_then(|a| a.to_str().ok()),
                Some("GET, HEAD, DELETE, OPTIONS"),
                "{noun} {m}"
            );
            assert_eq!(v["restact_code"], "method-not-allowed", "{noun} {m}: {v}");
        }
    }
}

#[tokio::test]
async fn the_cap_429_carries_no_retry_after() {
    let fx = Fx::with_cap(1);
    fx.created(json!({"intervalSeconds": 60})).await;
    let body = json!({"target": TARGET, "intervalSeconds": 60}).to_string();
    let (s, h, v) = fx.http(Method::POST, "/act/schedules", Some(&body)).await;
    assert_eq!(s, StatusCode::TOO_MANY_REQUESTS, "{v}");
    assert_eq!(v["restact_code"], "quota", "{v}");
    assert!(h.get(header::RETRY_AFTER).is_none(), "the cap does not reset with time: {h:?}");
}
