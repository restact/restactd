//! A verb that requires a feature the server does not advertise is refused `501
//! unsupported-feature` before it runs, on every path that runs a deployed verb: a keyed POST, an
//! asynchronous start, a composed call, a lifecycle hook and a schedule firing. Each leg has a
//! control in the advertised state, so a refusal is never the verb failing for another reason.
//!
//! The two states share one executor and differ only in whether eventing, and so the
//! `event-subscriptions` token, is on; the executor's advertised set is switched with `go`.
//! Needs the JS runner (a test skips when it is absent).

use std::sync::Arc;

use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use serde_json::{json, Value};
use tower::ServiceExt;

use crate::app_state::AppState;
use crate::tests::grants_tests::{backends, token, uniq, SECRET};

const TOK: &str = "event-subscriptions";
const RUNNER_REL: &str = "../examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm";

fn have_runner() -> Option<String> {
    let p = std::env::var("RESTACT_JS_RUNNER_WASM")
        .ok()
        .filter(|p| !p.is_empty())
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(RUNNER_REL));
    if p.exists() {
        return Some(p.to_string_lossy().into_owned());
    }
    if std::env::var("RESTACT_REQUIRE_JS").as_deref() == Ok("1") {
        panic!("RESTACT_REQUIRE_JS=1 but js-runner unavailable at {}", p.display());
    }
    eprintln!("  (skip) js-runner unavailable");
    None
}

struct Fx {
    on: Arc<AppState>,
    off: Arc<AppState>,
    alice: String,
    tag: String,
}

struct R {
    status: StatusCode,
    text: String,
    json: Value,
}

impl Fx {
    fn new(store: Arc<dyn crate::store::Store>, runner: &str) -> Fx {
        let exec = Arc::new(crate::wasm_exec::WasmtimeExecutor::new(store).expect("executor"));
        let on = crate::tests::http_tests::mk_state(exec.clone(), Some(SECRET.to_vec()), Default::default());
        let mut off = crate::tests::http_tests::mk_state(exec, Some(SECRET.to_vec()), Default::default());
        Arc::get_mut(&mut off).expect("sole owner").events_enabled = false;
        crate::bootstrap::bootstrap_js_runner(&on, runner);
        let tag = uniq("rq").chars().filter(|c| c.is_ascii_alphanumeric()).collect::<String>().to_lowercase();
        let fx = Fx { on, off, alice: token("alice"), tag };
        fx.go(true);
        fx
    }

    /// Make the executor advertise what the `on` or the `off` state's discovery does.
    fn go(&self, advertised: bool) {
        crate::discovery::refresh_advertised_features(if advertised { &self.on } else { &self.off });
    }

    async fn req(&self, method: &str, uri: &str, extra: &[(&str, &str)], ct: &str, body: &str) -> R {
        let mut b = Request::builder()
            .method(method)
            .uri(uri)
            .header(header::AUTHORIZATION, format!("Bearer {}", self.alice))
            .header(header::CONTENT_TYPE, ct);
        for (k, v) in extra {
            b = b.header(*k, *v);
        }
        let resp = crate::build_router(self.on.clone(), Vec::new())
            .oneshot(b.body(Body::from(body.to_string())).expect("request"))
            .await
            .expect("response");
        let status = resp.status();
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.expect("body");
        let text = String::from_utf8_lossy(&bytes).to_string();
        let json = serde_json::from_str(&text).unwrap_or(Value::Null);
        R { status, text, json }
    }

    /// A JS action that records `label` on this fixture's marker object, deployed requiring `TOK`
    /// (or nothing) and calling `calls`.
    async fn deploy(&self, route: &str, label: &str, requires: bool, calls: &str) {
        let body = if calls.is_empty() {
            format!(r#"function invoke(i){{ obj.setAt("mk{}/hits", "{label}", "1"); return "ran"; }}"#, self.tag)
        } else {
            format!(r#"function invoke(i){{ return compose("{calls}", "{{}}"); }}"#)
        };
        let mut q = format!("verb={route}&kind=action&object=allow&lang=text/javascript&wall_ms=30000&exec=public");
        if requires {
            q.push_str(&format!("&requires={TOK}"));
        }
        if !calls.is_empty() {
            q.push_str(&format!("&calls={calls}"));
        }
        let r = self.req("POST", &format!("/act/modules?{q}"), &[], "text/javascript", &body).await;
        assert_eq!(r.status, StatusCode::CREATED, "deploy {route}: {}", r.text);
    }

    async fn hit(&self, label: &str) -> bool {
        self.req("GET", &format!("/act/mk{}/hits", self.tag), &[], "application/json", "").await.text.contains(label)
    }

    fn route(&self, name: &str) -> String {
        format!("{}{name}:run", self.tag)
    }
}

macro_rules! each_backend {
    ($fx:ident, $body:block) => {{
        let Some(runner) = have_runner() else { return };
        for b in backends() {
            eprintln!("backend: {}", b.name);
            let $fx = Fx::new(b.store.clone(), &runner);
            $body
        }
    }};
}

fn refused(r: &R) -> bool {
    r.status == StatusCode::NOT_IMPLEMENTED && r.json["restact_code"] == "unsupported-feature"
}

#[tokio::test(flavor = "multi_thread")]
async fn rq_keyed_post_is_refused_and_the_key_is_not_spent() {
    each_backend!(fx, {
        let route = fx.route("k");
        fx.deploy(&route, "keyed", true, "").await;
        let key = [("idempotency-key", "rq-key-1")];
        fx.go(false);
        let r = fx.req("POST", &format!("/act/{route}"), &key, "application/json", "{}").await;
        assert!(refused(&r), "{} {}", r.status, r.text);
        assert!(!fx.hit("keyed").await, "the verb must not run");
        fx.go(true);
        let r = fx.req("POST", &format!("/act/{route}"), &key, "application/json", "{}").await;
        assert_eq!(r.status, StatusCode::OK, "control: the same key runs once advertised: {}", r.text);
        assert!(fx.hit("keyed").await, "control");
    });
}

#[tokio::test(flavor = "multi_thread")]
async fn rq_async_start_settles_with_the_refusal() {
    each_backend!(fx, {
        let route = fx.route("a");
        fx.deploy(&route, "async", true, "").await;
        fx.go(false);
        let r =
            fx.req("POST", &format!("/act/{route}"), &[("prefer", "respond-async")], "application/json", "{}").await;
        assert_eq!(r.status, StatusCode::ACCEPTED, "{}", r.text);
        let id =
            r.json["name"].as_str().expect("name").strip_prefix("operations/").expect("operations/ prefix").to_string();
        let mut done = Value::Null;
        for _ in 0..300 {
            let o = fx.req("GET", &format!("/operations/{id}"), &[], "application/json", "").await;
            if o.json["done"] == true {
                done = o.json;
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
        assert_eq!(done["done"], true, "operation never finished");
        assert!(done.to_string().contains("unsupported-feature"), "{done}");
        assert!(!fx.hit("async").await, "the verb must not run");
    });
}

#[tokio::test(flavor = "multi_thread")]
async fn rq_composed_call_is_refused() {
    each_backend!(fx, {
        let (inner, outer) = (fx.route("ci"), fx.route("co"));
        fx.deploy(&inner, "composed", true, "").await;
        fx.deploy(&outer, "outer", false, &inner).await;
        fx.go(true);
        let ok = fx.req("POST", &format!("/act/{outer}"), &[], "application/json", "{}").await;
        assert_eq!(ok.status, StatusCode::OK, "control: {}", ok.text);
        assert!(fx.hit("composed").await, "control");
        let marker = fx.tag.clone();
        fx.deploy(&format!("{marker}x:run"), "composed2", true, "").await;
        fx.deploy(&format!("{marker}y:run"), "outer2", false, &format!("{marker}x:run")).await;
        fx.go(false);
        let r = fx.req("POST", &format!("/act/{marker}y:run"), &[], "application/json", "{}").await;
        assert!(refused(&r), "the outer verb propagates the host's refusal: {} {}", r.status, r.text);
        assert!(!fx.hit("composed2").await, "the composed verb must not run");
    });
}

#[tokio::test(flavor = "multi_thread")]
async fn rq_lifecycle_hook_is_not_fired() {
    each_backend!(fx, {
        let hook = format!("{}h/{{id}}:onCreate", fx.tag);
        fx.deploy(&hook, "hook", true, "").await;
        fx.go(true);
        let c = fx.req("PUT", &format!("/act/{}h/o1", fx.tag), &[], "application/json", r#"{"k":"v"}"#).await;
        assert_eq!(c.status, StatusCode::CREATED, "{}", c.text);
        assert!(fx.hit("hook").await, "control: the hook fires while the token is advertised");
        // A different marker label, so the second create is not satisfied by the first.
        let hook2 = format!("{}g/{{id}}:onCreate", fx.tag);
        fx.deploy(&hook2, "hook2", true, "").await;
        fx.go(false);
        let c = fx.req("PUT", &format!("/act/{}g/o1", fx.tag), &[], "application/json", r#"{"k":"v"}"#).await;
        assert_eq!(c.status, StatusCode::CREATED, "{}", c.text);
        assert!(!fx.hit("hook2").await, "the hook must not run");
    });
}

#[tokio::test(flavor = "multi_thread")]
async fn rq_schedule_firing_is_refused() {
    each_backend!(fx, {
        let route = fx.route("s");
        fx.deploy(&route, "sched", true, "").await;
        fx.go(false);
        let c = fx
            .req(
                "POST",
                "/act/schedules",
                &[],
                "application/json",
                &json!({"target": route, "intervalSeconds": 10}).to_string(),
            )
            .await;
        assert_eq!(c.status, StatusCode::CREATED, "{}", c.text);
        let id = c.json["id"].as_str().expect("id").to_string();
        let t0 = crate::store::now_unix();
        assert_eq!(crate::registrations::fire_due_schedules(&fx.on, t0 + 10).await, 1);
        fx.on.regs.firings_idle().await;
        let s = fx.req("GET", &format!("/act/schedules/{id}"), &[], "application/json", "").await;
        assert_eq!(s.json["lastOutcome"], "error", "{}", s.text);
        assert!(!fx.hit("sched").await, "the verb must not run");
        fx.go(true);
        assert_eq!(crate::registrations::fire_due_schedules(&fx.on, t0 + 25).await, 1);
        fx.on.regs.firings_idle().await;
        assert!(fx.hit("sched").await, "control: the firing runs once advertised");
    });
}
