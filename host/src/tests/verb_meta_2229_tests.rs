//! The verb property `meta` answers the core text's body: `route`/`verb` equal to the discovery entry, plus
//! `grants`, `limits`, `owner`, `sourceMediaType` and this host's `boundVia`/`paused` at the top level; every verb
//! property that serves `GET` also serves `HEAD` and names it in `Allow` (ADR-0206).
//! Run with `cargo test -p restactd --lib verb_meta_2229`.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::sync::Arc;

use axum::body::Body;
use axum::http::{header, HeaderMap, Request, StatusCode};
use serde_json::{json, Value};
use tower::ServiceExt;

use crate::app_state::AppState;
use crate::policy::{Policy, Subject};
use crate::store::Store;
use crate::tests::grants_tests::{backends, token, SECRET};
use crate::tests::http_tests::mk_state;
use crate::tests::link_at_deploy_tests::{opts, verb_component};
use crate::wasm_exec::{DeployOptions, Limits, NativeVerbSpec, VerbKind, WasmtimeExecutor};

const OBJECT: &str = "rest-act:plugin/object@0.1.0";
const COMPOSE: &str = "rest-act:plugin/compose@0.1.0";
const EVENT: &str = "rest-act:plugin/event@0.1.0";
const RUNNER_REL: &str = "../examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm";

fn component(ifaces: &[&str]) -> Vec<u8> {
    let imports: Vec<String> = ifaces.iter().map(|i| format!(r#"(import "{i}" (instance))"#)).collect();
    verb_component(&imports.join(" "))
}

fn enc(route: &str) -> String {
    route.replace('{', "%7B").replace('}', "%7D")
}

/// The js-runner path, or None (skip) when it is not built; a panic under RESTACT_REQUIRE_JS=1.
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

struct Resp {
    status: StatusCode,
    headers: HeaderMap,
    body: Vec<u8>,
}

impl Resp {
    fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }
    fn json(&self) -> Value {
        serde_json::from_slice(&self.body).unwrap_or_else(|e| panic!("not JSON ({e}): {}", self.text()))
    }
    fn allow(&self) -> Vec<String> {
        self.headers
            .get(header::ALLOW)
            .map(|v| v.to_str().unwrap().split(',').map(|s| s.trim().to_string()).collect())
            .unwrap_or_default()
    }
}

struct Fx {
    st: Arc<AppState>,
    exec: Arc<WasmtimeExecutor>,
}

impl Fx {
    /// A host with HS256 auth over `store`; a second `Fx::on` over the same store is a restart.
    fn on(store: Arc<dyn Store>) -> Fx {
        let exec = Arc::new(WasmtimeExecutor::new(store.clone()).expect("executor"));
        let st = mk_state(exec.clone(), Some(SECRET.to_vec()), Default::default());
        let mut st = Arc::try_unwrap(st).unwrap_or_else(|_| panic!("state already shared"));
        st.store = store;
        Fx { st: Arc::new(st), exec }
    }

    fn deploy(&self, route: &str, wasm: &[u8], f: impl FnOnce(&mut DeployOptions)) {
        let mut o = opts(VerbKind::Action, true, true);
        o.policy = Policy::default_for("alice");
        f(&mut o);
        self.exec.deploy(route, wasm, o).unwrap_or_else(|e| panic!("deploy {route}: {e:?}"));
    }

    async fn call(&self, method: &str, uri: &str, tok: Option<&str>, ctype: Option<&str>, body: &str) -> Resp {
        let mut b = Request::builder().method(method).uri(uri).header(header::HOST, "localhost");
        if let Some(t) = tok {
            b = b.header(header::AUTHORIZATION, format!("Bearer {t}"));
        }
        if let Some(c) = ctype {
            b = b.header(header::CONTENT_TYPE, c);
        }
        let resp = crate::build_router(self.st.clone(), Vec::new())
            .oneshot(b.body(Body::from(body.to_string())).unwrap())
            .await
            .unwrap();
        let (status, headers) = (resp.status(), resp.headers().clone());
        let body = axum::body::to_bytes(resp.into_body(), usize::MAX).await.unwrap().to_vec();
        Resp { status, headers, body }
    }

    async fn get(&self, uri: &str, tok: Option<&str>) -> Resp {
        self.call("GET", uri, tok, None, "").await
    }

    async fn prop(&self, method: &str, route: &str, prop: &str, tok: Option<&str>) -> Resp {
        self.call(method, &format!("/act/{}/{prop}", enc(route)), tok, None, "").await
    }

    async fn meta(&self, route: &str, tok: Option<&str>) -> Value {
        let r = self.prop("GET", route, "meta", tok).await;
        assert_eq!(r.status, StatusCode::OK, "meta {route}: {}", r.text());
        r.json()
    }

    /// The route's discovery entry as `tok` is served it.
    async fn entry(&self, route: &str, tok: Option<&str>) -> Value {
        let r = self.get("/.well-known/restact", tok).await;
        assert_eq!(r.status, StatusCode::OK);
        r.json()["verbs"]
            .as_array()
            .unwrap()
            .iter()
            .find(|e| e["route"] == route)
            .unwrap_or_else(|| panic!("discovery lists no entry for {route}"))
            .clone()
    }

    async fn put_props(&self, route: &str, body: &str) {
        let r = self
            .call("PUT", &format!("/act/{}/props", enc(route)), Some(&token("alice")), Some("application/json"), body)
            .await;
        assert_eq!(r.status, StatusCode::NO_CONTENT, "{}", r.text());
    }

    /// Deploy a JavaScript verb as alice over HTTP; the caller has checked `have_runner`.
    async fn deploy_js(&self, route: &str, flags: &str) -> Value {
        let q = format!("verb={}&kind=action&lang=text/javascript&wall_ms=30000{flags}", enc(route));
        let r = self
            .call(
                "POST",
                &format!("/act/modules?{q}"),
                Some(&token("alice")),
                Some("text/javascript"),
                "function invoke(i){ return 1; }",
            )
            .await;
        assert_eq!(r.status, StatusCode::CREATED, "deploy {route}: {}", r.text());
        r.json()
    }
}

/// The gated capability names a descriptor's interfaces list holds, in the profile's flag order.
fn gated(verb: &Value) -> Vec<String> {
    let have: Vec<&str> = verb["capabilities"]["interfaces"]
        .as_array()
        .map(|a| a.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    ["compose", "object", "event", "llm"]
        .into_iter()
        .filter(|n| have.iter().any(|i| i.starts_with(&format!("rest-act:plugin/{n}"))))
        .map(String::from)
        .collect()
}

fn grants(meta: &Value) -> Vec<String> {
    meta["grants"]
        .as_array()
        .unwrap_or_else(|| panic!("meta carries no grants array: {meta}"))
        .iter()
        .map(|g| g.as_str().unwrap().to_string())
        .collect()
}

fn native(fx: &Fx, route: &str, wall_ms: u64) {
    let mut spec = NativeVerbSpec::new(VerbKind::Action, Policy::default_for("hostowner"));
    spec.limits = Limits { wall_clock_ms: wall_ms, ..Limits::default() };
    fx.exec.register_native_verb(route, spec, Arc::new(|_| Ok(b"{}".to_vec())));
}

/// One of each shape of verb the body is built from: (route to read `meta` at, defining route).
fn fixtures(fx: &Fx) -> Vec<(String, String)> {
    let plain = component(&[]);
    let both = component(&[OBJECT, COMPOSE]);
    fx.deploy("vm/a:fn", &plain, |o| o.kind = VerbKind::Function);
    fx.deploy("vm/b:act", &both, |_| {});
    fx.deploy("vm/{id}:ent", &both, |_| {});
    fx.deploy("vm/c:inh", &plain, |_| {});
    fx.deploy("vm/d:withprops", &both, |_| {});
    native(fx, "vm/n:nat", 1500);
    [
        ("vm/a:fn", "vm/a:fn"),
        ("vm/b:act", "vm/b:act"),
        ("vm/{id}:ent", "vm/{id}:ent"),
        ("vm/c/x:inh", "vm/c:inh"),
        ("vm/d:withprops", "vm/d:withprops"),
        ("vm/n:nat", "vm/n:nat"),
    ]
    .into_iter()
    .map(|(a, b)| (a.to_string(), b.to_string()))
    .collect()
}

#[tokio::test]
async fn meta_route_and_verb_equal_the_discovery_entry() {
    for b in backends() {
        let fx = Fx::on(b.store.clone());
        let list = fixtures(&fx);
        fx.put_props("vm/d:withprops", r#"{"dataProperties":[{"name":"apikey","default":"SECRET-XYZ","acl":{"read":["sub:alice"],"write":["owner"]}}]}"#).await;
        let alice = token("alice");
        for (read_at, defined) in &list {
            let meta = fx.meta(read_at, Some(&alice)).await;
            let entry = fx.entry(defined, Some(&alice)).await;
            assert_eq!(meta["route"], entry["route"], "[{}] {read_at}: route", b.name);
            assert_eq!(meta["verb"], entry["verb"], "[{}] {read_at}: verb must equal the discovery entry's", b.name);
            assert!(
                meta.get("ownedByCaller").is_none(),
                "[{}] {read_at}: ownedByCaller stays out of meta: {meta}",
                b.name
            );
        }
    }
}

#[tokio::test]
async fn meta_is_one_body_for_every_reader() {
    for b in backends() {
        let fx = Fx::on(b.store.clone());
        fx.deploy("vm/o:shared", &component(&[OBJECT]), |o| {
            o.policy.read = vec![Subject::Owner, Subject::Sub("bob".into())];
        });
        fx.deploy("vm/o:open", &component(&[OBJECT]), |_| {});
        let (alice, bob) = (token("alice"), token("bob"));
        let a = fx.prop("GET", "vm/o:shared", "meta", Some(&alice)).await;
        let bo = fx.prop("GET", "vm/o:shared", "meta", Some(&bob)).await;
        assert_eq!((a.status, bo.status), (StatusCode::OK, StatusCode::OK), "[{}] both may read", b.name);
        assert_eq!(a.body, bo.body, "[{}] the owner and a granted reader get the same bytes", b.name);
        let denied = fx.prop("GET", "vm/o:shared", "meta", Some(&token("carol"))).await;
        assert_ne!(denied.status, StatusCode::OK, "[{}] control: an ungranted reader is refused", b.name);
        let a = fx.prop("GET", "vm/o:open", "meta", Some(&alice)).await;
        let anon = fx.prop("GET", "vm/o:open", "meta", None).await;
        assert_eq!(anon.status, StatusCode::OK, "[{}] control: read is public", b.name);
        assert_eq!(a.body, anon.body, "[{}] the anonymous body is the owner's", b.name);
    }
}

#[tokio::test]
async fn grants_name_what_the_verb_holds() {
    for b in backends() {
        let fx = Fx::on(b.store.clone());
        let alice = token("alice");
        type Case<'a> = (&'a str, Vec<&'a str>, fn(&mut DeployOptions), &'a [&'a str]);
        let cases: [Case; 5] = [
            ("vm/g1:a", vec![OBJECT, COMPOSE], |_| {}, &["compose", "object"]),
            ("vm/g2:a", vec![OBJECT, COMPOSE], |o| o.grant_data = false, &["compose"]),
            ("vm/g3:a", vec![], |_| {}, &[]),
            ("vm/g4:a", vec![OBJECT, COMPOSE, EVENT], |o| o.grant_event = true, &["compose", "object", "event"]),
            ("vm/g5:a", vec![OBJECT, COMPOSE, EVENT], |_| {}, &["compose", "object"]),
        ];
        for (route, imports, tweak, want) in cases {
            fx.deploy(route, &component(&imports), tweak);
            let meta = fx.meta(route, Some(&alice)).await;
            assert_eq!(grants(&meta), want, "[{}] {route}: {meta}", b.name);
            let entry = fx.entry(route, Some(&alice)).await;
            assert_eq!(
                grants(&meta),
                gated(&entry["verb"]),
                "[{}] {route}: grants agree with discovery's interfaces",
                b.name
            );
        }
    }
}

#[tokio::test]
async fn limits_copy_the_capability_limit_members() {
    for b in backends() {
        let fx = Fx::on(b.store.clone());
        let alice = token("alice");
        fx.deploy("vm/l1:a", &component(&[]), |o| {
            o.limits = Limits { fuel: 12_345_678, memory_bytes: 8 << 20, wall_clock_ms: 1500 };
        });
        let meta = fx.meta("vm/l1:a", Some(&alice)).await;
        let caps = &meta["verb"]["capabilities"];
        let want = json!({
            "maxComputeUnits": caps["maxComputeUnits"],
            "maxDurationSeconds": caps["maxDurationSeconds"],
            "maxMemoryBytes": caps["maxMemoryBytes"],
        });
        assert_eq!(meta["limits"], want, "[{}] limits equal capabilities' limit members: {meta}", b.name);
        assert_eq!(meta["limits"]["maxComputeUnits"], 12_345_678, "[{}] the custom fuel: {meta}", b.name);
        assert_eq!(meta["limits"]["maxDurationSeconds"], 1.5, "[{}] the custom wall: {meta}", b.name);
        assert_eq!(meta["limits"]["maxMemoryBytes"], 8 << 20, "[{}] the custom memory: {meta}", b.name);

        native(&fx, "vm/l2:nat", 1500);
        let meta = fx.meta("vm/l2:nat", Some(&alice)).await;
        assert_eq!(
            meta["limits"],
            json!({"maxDurationSeconds": 1.5}),
            "[{}] a native advertises only its wall: {meta}",
            b.name
        );
    }
}

#[tokio::test]
async fn owner_is_the_policy_owner() {
    for b in backends() {
        let fx = Fx::on(b.store.clone());
        let alice = token("alice");
        fx.deploy("vm/w1:a", &component(&[]), |_| {});
        native(&fx, "vm/w2:nat", 1500);
        for route in ["vm/w1:a", "vm/w2:nat"] {
            let meta = fx.meta(route, Some(&alice)).await;
            let policy = fx.prop("GET", route, "policy", Some(&alice)).await;
            assert_eq!(policy.status, StatusCode::OK, "[{}] {route}: {}", b.name, policy.text());
            assert_eq!(
                meta["owner"],
                policy.json()["owner"],
                "[{}] {route}: meta owner is the policy owner: {meta}",
                b.name
            );
            assert!(meta["owner"].is_string(), "[{}] {route}: {meta}", b.name);
        }
        let meta = fx.meta("vm/w1:a", Some(&alice)).await;
        assert_eq!(meta["owner"], "alice", "[{}] {meta}", b.name);
    }
}

#[tokio::test]
async fn source_media_type_is_present_only_for_a_verb_deployed_from_source() {
    for b in backends() {
        let fx = Fx::on(b.store.clone());
        let alice = token("alice");
        fx.deploy("vm/s1:a", &component(&[]), |_| {});
        native(&fx, "vm/s2:nat", 1500);
        for route in ["vm/s1:a", "vm/s2:nat"] {
            let meta = fx.meta(route, Some(&alice)).await;
            assert!(meta.get("sourceMediaType").is_none(), "[{}] {route}: no source, no member: {meta}", b.name);
            assert!(meta["grants"].is_array(), "[{}] {route}: control that the new body is served: {meta}", b.name);
        }
    }
}

#[tokio::test]
async fn a_javascript_verb_reports_its_source_media_type_and_grants() {
    let Some(runner) = have_runner() else { return };
    for b in backends() {
        let fx = Fx::on(b.store.clone());
        crate::bootstrap::bootstrap_js_runner(&fx.st, &runner);
        let alice = token("alice");
        let cases: [(&str, &str, &[&str]); 3] = [
            ("vm/j1:a", "&event=allow", &["compose", "object", "event"]),
            ("vm/j2:a", "&compose=deny&object=deny&event=deny&llm=deny", &[]),
            ("vm/j3:a", "", &["compose", "object"]),
        ];
        for (route, flags, want) in cases {
            let deployed = fx.deploy_js(route, flags).await;
            let meta = fx.meta(route, Some(&alice)).await;
            assert_eq!(meta["sourceMediaType"], "text/javascript", "[{}] {route}: {meta}", b.name);
            assert_eq!(grants(&meta), want, "[{}] {route}: {meta}", b.name);
            let held: Vec<String> = ["compose", "object", "event", "llm"]
                .into_iter()
                .filter(|n| {
                    deployed["imports"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .any(|i| i.as_str().unwrap().contains(&format!("plugin/{n}")))
                })
                .map(String::from)
                .collect();
            assert_eq!(
                grants(&meta),
                held,
                "[{}] {route}: grants equal the gated names in the 201 answer's imports",
                b.name
            );
            let entry = fx.entry(route, Some(&alice)).await;
            assert_eq!(meta["verb"], entry["verb"], "[{}] {route}", b.name);
        }
    }
}

#[tokio::test]
async fn paused_is_a_meta_member_and_never_part_of_the_descriptor() {
    for b in backends() {
        let fx = Fx::on(b.store.clone());
        let alice = token("alice");
        fx.deploy("vm/{id}:onCreate", &component(&[OBJECT]), |o| o.paused = true);
        fx.deploy("vm/{id}:onChange", &component(&[OBJECT]), |_| {});
        let paused = fx.meta("vm/{id}:onCreate", Some(&alice)).await;
        assert_eq!(paused["paused"], json!(true), "[{}] {paused}", b.name);
        assert!(paused["verb"].get("paused").is_none(), "[{}] paused is not inside verb: {paused}", b.name);
        let entry = fx.entry("vm/{id}:onCreate", Some(&alice)).await;
        assert_eq!(paused["verb"], entry["verb"], "[{}] verb equals discovery, which never shows paused", b.name);
        let live = fx.meta("vm/{id}:onChange", Some(&alice)).await;
        assert!(
            live.get("paused").is_none() && live["verb"].get("paused").is_none(),
            "[{}] absent otherwise: {live}",
            b.name
        );
        assert!(
            live.get("boundVia").is_none() && live["verb"].get("boundVia").is_none(),
            "[{}] an unstamped verb has none: {live}",
            b.name
        );
    }
}

/// The data-property `default`/`acl` question is a pending maintainer ruling: this is the one test that holds the
/// expectation (they are absent from `meta` and served at `…/props`); flip it here if the ruling flips.
#[tokio::test]
async fn data_property_default_and_acl_are_absent_from_meta_and_present_at_props() {
    for b in backends() {
        let fx = Fx::on(b.store.clone());
        let alice = token("alice");
        fx.deploy("vm/p:probe", &component(&[OBJECT]), |_| {});
        fx.put_props("vm/p:probe", r#"{"dataProperties":[{"name":"apikey","default":"SECRET-XYZ","acl":{"read":["sub:alice"],"write":["owner"]}}]}"#).await;
        let meta = fx.prop("GET", "vm/p:probe", "meta", Some(&alice)).await;
        assert_eq!(meta.status, StatusCode::OK);
        let text = meta.text();
        assert!(text.contains("apikey"), "[{}] meta names the property: {text}", b.name);
        assert!(!text.contains("SECRET-XYZ"), "[{}] meta must not carry the default: {text}", b.name);
        assert!(!text.contains("sub:alice"), "[{}] meta must not carry the acl: {text}", b.name);
        let props = fx.prop("GET", "vm/p:probe", "props", Some(&alice)).await;
        assert_eq!(props.status, StatusCode::OK);
        assert!(
            props.text().contains("SECRET-XYZ") && props.text().contains("sub:alice"),
            "[{}] props keeps both: {}",
            b.name,
            props.text()
        );
    }
}

const ALLOWED: [(&str, &[&str]); 6] = [
    ("code", &["GET", "HEAD", "PUT", "DELETE", "OPTIONS"]),
    ("policy", &["GET", "HEAD", "PUT", "OPTIONS"]),
    ("props", &["GET", "HEAD", "PUT", "OPTIONS"]),
    ("meta", &["GET", "HEAD", "OPTIONS"]),
    ("history", &["GET", "HEAD", "OPTIONS"]),
    ("rollback", &["POST", "OPTIONS"]),
];

#[tokio::test]
async fn options_names_head_beside_get_on_every_serving_property() {
    let b = backends().into_iter().next().unwrap();
    let fx = Fx::on(b.store.clone());
    let alice = token("alice");
    fx.deploy("vm/a:fn", &component(&[]), |_| {});
    for (prop, want) in ALLOWED {
        let r = fx.prop("OPTIONS", "vm/a:fn", prop, Some(&alice)).await;
        assert!(r.status.is_success(), "OPTIONS {prop}: {}", r.status);
        assert_eq!(r.allow(), want, "OPTIONS …/{prop}");
    }
    // The 405 carries the same table, and so does the /a/:x alias.
    let r = fx.prop("POST", "vm/a:fn", "meta", Some(&alice)).await;
    assert_eq!(r.status, StatusCode::METHOD_NOT_ALLOWED, "control: POST meta is refused");
    assert_eq!(r.allow(), ["GET", "HEAD", "OPTIONS"], "405 Allow");
    let r = fx.call("OPTIONS", "/act/vm/a/:fn/meta", Some(&alice), None, "").await;
    assert!(r.status.is_success(), "alias OPTIONS: {}", r.status);
    assert_eq!(r.allow(), ["GET", "HEAD", "OPTIONS"], "alias Allow");
}

#[tokio::test]
async fn head_answers_like_get_without_a_body_under_the_same_authorization() {
    for b in backends() {
        let fx = Fx::on(b.store.clone());
        fx.deploy("vm/h:open", &component(&[OBJECT]), |_| {});
        fx.deploy("vm/h:closed", &component(&[OBJECT]), |o| o.policy.read = vec![Subject::Owner]);
        for (route, who, ok) in [
            ("vm/h:open", "alice", true),
            ("vm/h:closed", "alice", true),
            ("vm/h:closed", "bob", false),
            ("vm/h:closed", "", false),
        ] {
            let tok_owned = (!who.is_empty()).then(|| token(who));
            let tok = tok_owned.as_deref();
            for prop in ["code", "policy", "meta", "props", "history"] {
                let g = fx.prop("GET", route, prop, tok).await;
                let h = fx.prop("HEAD", route, prop, tok).await;
                assert_eq!(
                    g.status == StatusCode::OK,
                    ok,
                    "[{}] {route}/{prop}: the intercept: GET is {}",
                    b.name,
                    g.status
                );
                assert_eq!(h.status, g.status, "[{}] {route}/{prop}: HEAD answers GET's status", b.name);
                assert!(h.body.is_empty(), "[{}] {route}/{prop}: HEAD has no body", b.name);
                if g.status == StatusCode::OK {
                    assert_eq!(
                        h.headers.get(header::CONTENT_LENGTH).map(|v| v.to_str().unwrap().to_string()),
                        Some(g.body.len().to_string()),
                        "[{}] {route}/{prop}: Content-Length is the GET body's length",
                        b.name
                    );
                    assert_eq!(
                        h.headers.get(header::ETAG),
                        g.headers.get(header::ETAG),
                        "[{}] {route}/{prop}: ETag",
                        b.name
                    );
                }
            }
        }
    }
}

#[tokio::test]
async fn meta_survives_a_restart_and_still_equals_the_discovery_entry() {
    for b in backends() {
        let alice = token("alice");
        let before = {
            let fx = Fx::on(b.store.clone());
            fx.deploy("vm/r:act", &component(&[OBJECT, COMPOSE]), |o| o.grant_data = false);
            fx.deploy("vm/{id}:onCreate", &component(&[OBJECT]), |o| o.paused = true);
            [fx.meta("vm/r:act", Some(&alice)).await, fx.meta("vm/{id}:onCreate", Some(&alice)).await]
        };
        assert_eq!(grants(&before[0]), ["compose"], "[{}] before the restart: {}", b.name, before[0]);
        let fx = Fx::on(b.store.clone());
        for (route, was) in ["vm/r:act", "vm/{id}:onCreate"].into_iter().zip(&before) {
            let now = fx.meta(route, Some(&alice)).await;
            assert_eq!(&now, was, "[{}] {route}: unchanged by a restart", b.name);
            let entry = fx.entry(route, Some(&alice)).await;
            assert_eq!(now["verb"], entry["verb"], "[{}] {route}: still the entry's verb", b.name);
        }
        assert_eq!(
            fx.meta("vm/{id}:onCreate", Some(&alice)).await["paused"],
            json!(true),
            "[{}] paused persists",
            b.name
        );
    }
}
