//! A read rule a verb declares does not end with the verb while objects it may cover are stored.
//!
//! A declaration is closed when it is `shared` or its `read` list does not contain `public`. A coupled object
//! `DELETE` that would remove a verb holding one answers `409 object-binding` naming the verbs while anything is
//! stored below the object. A `props` write or a `code` delete that would drop one answers `409 conflict`
//! naming the properties while an object it may govern is stored: strictly below the literal start of a path
//! with a parameter, at or below the path of one without, and any object when the path begins with a parameter.
//! Declaring the property `instance` with `read: ["public"]` first is the way on. None of the three is refused
//! where another verb that stays keeps the same rule over the same objects, and none sends the caller to an
//! opening write that the overlap rule (ADR-0220) refuses.

#![allow(clippy::await_holding_lock)]

use std::sync::Arc;

use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use serde_json::{json, Value};
use tower::ServiceExt;

use crate::app_state::AppState;
use crate::coordinator::{Coordinator, InProcessCoordinator};
use crate::policy::{ObjectBinding, Policy};
use crate::store::{Attrs, DeploymentRecord, MemStore, Store};
use crate::tests::fault_store_tests::FaultStore;
use crate::tests::grants_tests::{backends, backends_own_db, token, uniq, Resp, SECRET};
use crate::tests::link_at_deploy_tests::verb_component;
use crate::tests::multi_node_mem_tests::SpanningCoord;
use crate::wasm_exec::{NativeCtx, NativeHandler, NativeVerbSpec, StoreRole, VerbKind, WasmtimeExecutor};

use ObjectBinding::{Implicit, Strict};

const PROP: &str = "phone";
const BLOCKING: &str = "restact_blocking_verbs";
/// The two verb forms over an object `o`: a pattern below it, and a verb on it (whose rules hold below too).
const FORMS: [&str; 2] = ["/{id}:x", ":x"];

fn closed() -> Value {
    json!({"name": PROP, "acl": {"read": ["owner"]}})
}

/// Closed by its scope alone: the read list is left at its default.
fn shared() -> Value {
    json!({"name": PROP, "scope": "shared"})
}

fn opened() -> Value {
    json!({"name": PROP, "scope": "instance", "acl": {"read": ["public"]}})
}

// ---- fixture ------------------------------------------------------------

/// The identities and names of one run, the same on every node of it.
#[derive(Clone)]
struct Ids {
    tag: String,
    alice_sub: String,
    bob_sub: String,
    alice: String,
    bob: String,
    carol: String,
}

impl Ids {
    fn new() -> Ids {
        let tag = uniq("dr").chars().filter(char::is_ascii_alphanumeric).collect::<String>().to_lowercase();
        let (alice_sub, bob_sub) = (uniq("alice"), uniq("bob"));
        let (alice, bob) = (token(&alice_sub), token(&bob_sub));
        Ids { tag, alice_sub, bob_sub, alice, bob, carol: token(&uniq("carol")) }
    }
}

struct Fx {
    /// The node under test, in the fixture's binding mode.
    st: Arc<AppState>,
    /// The same executor and store under implicit binding, so a caller can bind a verb to another's object.
    imp: Arc<AppState>,
    id: Ids,
    exec: Arc<WasmtimeExecutor>,
}

/// A node's state over `exec`, whose root-scope operator is `operator`.
fn node_state(
    exec: &Arc<WasmtimeExecutor>,
    store: &Arc<dyn Store>,
    coord: &Arc<dyn Coordinator>,
    binding: ObjectBinding,
    operator: &str,
) -> AppState {
    let st = crate::tests::http_tests::mk_state_bound(exec.clone(), Some(SECRET.to_vec()), Default::default(), binding);
    let mut st = Arc::try_unwrap(st).unwrap_or_else(|_| panic!("state already shared"));
    st.store = store.clone();
    st.coordinator = coord.clone();
    st.reset_policy = Some(crate::policy::parse_subjects(&[format!("sub:{operator}")]));
    st
}

/// Deletes the object named by its input and answers with the outcome.
fn delete_input() -> NativeHandler {
    Arc::new(|ctx: &mut NativeCtx| {
        let target = String::from_utf8_lossy(ctx.input()).to_string();
        let line = match ctx.delete_at(&target) {
            Ok(()) => "ok".to_string(),
            Err(e) => format!("ERR:{}:{}", e.code, e.message),
        };
        Ok(line.into_bytes())
    })
}

impl Fx {
    fn new(store: Arc<dyn Store>, binding: ObjectBinding) -> Fx {
        let coord: Arc<dyn Coordinator> = Arc::new(InProcessCoordinator::new(store.clone()).expect("coordinator"));
        Fx::over(store, coord, binding, Ids::new())
    }

    fn over(store: Arc<dyn Store>, coord: Arc<dyn Coordinator>, binding: ObjectBinding, id: Ids) -> Fx {
        let quotas = Arc::new(crate::quota::Quotas::from_env());
        let mut exec =
            WasmtimeExecutor::with_backends(store.clone(), coord.clone(), quotas, StoreRole::Server).expect("executor");
        exec.set_object_binding(binding);
        let mut spec = NativeVerbSpec::new(VerbKind::Action, Policy::default_for(&id.alice_sub));
        spec.granted_data = true;
        exec.register_native_verb(&format!("del{}:go", id.tag), spec, delete_input());
        let exec = Arc::new(exec);
        // Alice is the operator, who alone may declare properties at root scope.
        let state = |binding| Arc::new(node_state(&exec, &store, &coord, binding, &id.alice_sub));
        let (st, imp) = (state(binding), state(Implicit));
        Fx { st, imp, id, exec }
    }

    /// A node in the fixture's binding mode whose root-scope operator is `operator`.
    fn operated_by(&self, operator: &str, binding: ObjectBinding) -> Arc<AppState> {
        Arc::new(node_state(&self.exec, &self.st.store, &self.st.coordinator, binding, operator))
    }

    /// A strict node over the same executor and store with a secrets mount set, which reserves the name `seal`.
    fn mounted(&self, mount: &str) -> Arc<AppState> {
        self.exec.pin_secret_seal(mount);
        let mut st = node_state(&self.exec, &self.st.store, &self.st.coordinator, Strict, &self.id.alice_sub);
        st.secrets_mount = Some(mount.to_string());
        Arc::new(st)
    }

    /// An object path unique to this run.
    fn obj(&self, name: &str) -> String {
        format!("{}{name}", self.id.tag)
    }

    async fn put(&self, tok: &str, path: &str, body: Value) {
        let r = send(&self.st, "PUT", &format!("/act/{path}"), Some(tok), Some(jsonb(body))).await;
        assert!(r.status.is_success(), "setup PUT {path}: {} {}", r.status, r.text);
    }

    async fn upload(st: &Arc<AppState>, tok: &str, route: &str, component: Vec<u8>) -> Resp {
        let uri = format!("/act/modules?verb={}&kind=action", enc(route));
        send(st, "POST", &uri, Some(tok), Some(("application/wasm", component))).await
    }

    async fn deploy(&self, st: &Arc<AppState>, tok: &str, route: &str) {
        let r = Fx::upload(st, tok, route, verb_component("")).await;
        assert_eq!(r.status, StatusCode::CREATED, "setup deploy {route}: {}", r.text);
    }

    async fn declare_on(st: &Arc<AppState>, tok: Option<&str>, route: &str, defs: &[Value]) -> Resp {
        let body = jsonb(json!({"dataProperties": defs}));
        send(st, "PUT", &format!("/act/{}/props", enc(route)), tok, Some(body)).await
    }

    /// Alice writes the verb's declarations.
    async fn declare(&self, route: &str, defs: &[Value]) -> Resp {
        Fx::declare_on(&self.st, Some(&self.id.alice), route, defs).await
    }

    async fn declare_ok(&self, route: &str, defs: &[Value]) {
        let r = self.declare(route, defs).await;
        assert!(r.status.is_success(), "declare on {route}: {} {}", r.status, r.text);
    }

    async fn delete_code(&self, tok: Option<&str>, route: &str) -> Resp {
        send(&self.st, "DELETE", &format!("/act/{}/code", enc(route)), tok, None).await
    }

    async fn delete_obj(&self, tok: &str, path_and_query: &str) -> Resp {
        send(&self.st, "DELETE", &format!("/act/{path_and_query}"), Some(tok), None).await
    }

    /// Alice's verb at `route`, carrying `def`.
    async fn verb(&self, route: &str, def: Value) {
        self.deploy(&self.st, &self.id.alice, route).await;
        self.declare_ok(route, &[def]).await;
    }

    /// Alice's object `o` and verb, and bob's object `o/1` holding the property.
    async fn guarded(&self, o: &str, form: &str, def: Value) -> String {
        let route = format!("{o}{form}");
        self.put(&self.id.alice, o, json!({"k": "v"})).await;
        // A shared property is no member of an object, so bob stores none.
        let body = if def["scope"] == "shared" { json!({"k": "v"}) } else { json!({PROP: "555"}) };
        self.verb(&route, def).await;
        self.put(&self.id.bob, &format!("{o}/1"), public_read(body)).await;
        route
    }

    async fn carol_sees(&self, path: &str) -> bool {
        let r = send(&self.st, "GET", &format!("/act/{path}"), Some(&self.id.carol), None).await;
        assert_eq!(r.status, StatusCode::OK, "GET {path}: {}", r.text);
        r.json.get(PROP).is_some()
    }

    fn declared(&self, route: &str) -> Option<String> {
        let rec = self.st.store.deployment(route).expect("deployment read")?;
        Some(serde_json::to_string(&rec.data_properties).expect("declarations"))
    }

    fn stored(&self, path: &str) -> bool {
        !self.st.store.get_attrs(path).expect("object read").is_empty()
    }

    /// Rewrites the stored record of `route` to a state no request of this host would save.
    fn rewrite_record(&self, route: &str, edit: impl FnOnce(&mut Value)) {
        let rec = self.st.store.deployment(route).expect("deployment read").expect("record");
        let mut v = serde_json::to_value(rec).expect("record to json");
        edit(&mut v);
        let rec: DeploymentRecord = serde_json::from_value(v).expect("record from json");
        self.st.store.put_deployment(&rec).expect("write the record");
        self.st.exec.reload_route(route);
    }

    /// `tok`'s verb at `route` carrying `def`, stored past the write rules (ADR-0220).
    async fn also_declares(&self, tok: &str, route: &str, def: Value) {
        self.deploy(&self.imp, tok, route).await;
        self.rewrite_record(route, |v| v["data_properties"] = json!([def]));
    }

    async fn deploy_runs_as_owner(&self, route: &str) {
        let uri = format!("/act/modules?verb={}&kind=action&runs_as=owner", enc(route));
        let body = Some(("application/wasm", verb_component("")));
        let r = send(&self.st, "POST", &uri, Some(&self.id.alice), body).await;
        assert_eq!(r.status, StatusCode::CREATED, "setup deploy {route}: {}", r.text);
    }

    /// The path a call of `route` on the object `o` or its child takes.
    fn call_path(route: &str) -> String {
        format!("/act/{}", route.replace("{id}", "1"))
    }

    async fn runs(&self, route: &str) -> bool {
        send(&self.st, "POST", &Fx::call_path(route), Some(&self.id.alice), None).await.status.is_success()
    }
}

/// `body` as an object anyone may read, so what a reader misses is the property rule's doing.
fn public_read(mut body: Value) -> Value {
    body["$policy"] = json!({"read": ["public"]});
    body
}

fn enc(route: &str) -> String {
    route.replace('{', "%7B").replace('}', "%7D")
}

fn jsonb(v: Value) -> (&'static str, Vec<u8>) {
    ("application/json", v.to_string().into_bytes())
}

async fn send(st: &Arc<AppState>, method: &str, uri: &str, tok: Option<&str>, body: Option<(&str, Vec<u8>)>) -> Resp {
    send_if(st, method, uri, tok, None, body).await
}

async fn send_if(
    st: &Arc<AppState>,
    method: &str,
    uri: &str,
    tok: Option<&str>,
    if_match: Option<&header::HeaderValue>,
    body: Option<(&str, Vec<u8>)>,
) -> Resp {
    let mut b = Request::builder().method(method).uri(uri);
    if let Some(tag) = if_match {
        b = b.header(header::IF_MATCH, tag.clone());
    }
    if let Some(t) = tok {
        b = b.header(header::AUTHORIZATION, format!("Bearer {t}"));
    }
    let body = match body {
        Some((ct, bytes)) => {
            b = b.header(header::CONTENT_TYPE, ct);
            Body::from(bytes)
        }
        None => Body::empty(),
    };
    let resp = crate::grants::test_router(st).oneshot(b.body(body).expect("request")).await.expect("response");
    let status = resp.status();
    let headers = resp.headers().clone();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.expect("body");
    let text = String::from_utf8_lossy(&bytes).to_string();
    let json = serde_json::from_str(&text).unwrap_or(Value::Null);
    Resp { status, headers, text, json }
}

/// The object delete's refusal, listing exactly `routes`.
fn assert_cascade_refused(n: &str, r: &Resp, routes: &[&str]) {
    assert_eq!(r.status, StatusCode::CONFLICT, "[{n}] {}", r.text);
    assert_eq!(r.json["restact_code"], json!("object-binding"), "[{n}] {}", r.text);
    assert_eq!(r.json[BLOCKING], json!(routes), "[{n}] {}", r.text);
}

/// The verb write's refusal, naming each of `names`.
fn assert_write_refused(n: &str, r: &Resp, names: &[&str]) {
    assert_eq!(r.status, StatusCode::CONFLICT, "[{n}] {}", r.text);
    assert_eq!(r.json["restact_code"], json!("conflict"), "[{n}] {}", r.text);
    let detail = r.json["detail"].as_str().unwrap_or_default();
    for name in names {
        assert!(detail.contains(name), "[{n}] the detail names {name}: {detail}");
    }
}

fn assert_ok(n: &str, r: &Resp) {
    assert!(r.status.is_success(), "[{n}] {} {}", r.status, r.text);
}

fn assert_no_content(n: &str, r: &Resp) {
    assert_eq!(r.status, StatusCode::NO_CONTENT, "[{n}] {}", r.text);
}

/// An answer with the names that differ between two otherwise equal setups taken out.
fn answer(r: &Resp, names: &[(&str, &str)]) -> (StatusCode, Value, String, String) {
    let norm = |s: String| names.iter().fold(s, |s, (from, to)| s.replace(from, to));
    let detail = r.json["detail"].as_str().unwrap_or_default().to_string();
    (r.status, r.json["restact_code"].clone(), norm(detail), norm(r.json[BLOCKING].to_string()))
}

// ---- object delete ------------------------------------------------------

#[tokio::test(flavor = "multi_thread")]
async fn an_object_delete_that_would_drop_a_closed_rule_is_refused() {
    for b in backends() {
        let fx = Fx::new(b.store.clone(), Strict);
        for (i, (form, def)) in FORMS.iter().flat_map(|f| [(f, closed()), (f, shared())]).enumerate() {
            let n = format!("{} {form} {}", b.name, def);
            let o = fx.obj(&format!("o{i}"));
            let route = fx.guarded(&o, form, def.clone()).await;
            let plain = format!("{o}:plain");
            fx.deploy(&fx.st, &fx.id.alice, &plain).await;
            let child = format!("{o}/1");
            let before = fx.declared(&route);
            if def["scope"] != "shared" {
                assert!(!fx.carol_sees(&child).await, "[{n}] control: hidden");
            }

            let r = fx.delete_obj(&fx.id.alice, &o).await;
            assert_cascade_refused(&n, &r, &[&route]);
            assert!(fx.stored(&o) && fx.stored(&child), "[{n}] the objects stand");
            assert_eq!(fx.declared(&route), before, "[{n}] the verb and its rule stand");
            assert!(fx.declared(&plain).is_some(), "[{n}] the other verb stands");
            assert!(!fx.carol_sees(&child).await, "[{n}] still hidden");
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn opening_the_rule_lets_the_object_be_deleted() {
    for b in backends() {
        let fx = Fx::new(b.store.clone(), Strict);
        for (i, def) in [closed(), shared()].into_iter().enumerate() {
            let n = format!("{} {def}", b.name);
            let o = fx.obj(&format!("o{i}"));
            let route = fx.guarded(&o, FORMS[0], def).await;
            let r = fx.delete_obj(&fx.id.alice, &o).await;
            assert_cascade_refused(&n, &r, &[&route]);
            fx.declare_ok(&route, &[opened()]).await;
            assert_no_content(&n, &fx.delete_obj(&fx.id.alice, &o).await);
            assert!(!fx.stored(&o) && fx.declared(&route).is_none(), "[{n}] object and verb are gone");
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn an_object_delete_that_drops_no_closed_rule_over_anything_is_unchanged() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::new(b.store.clone(), Strict);

        let none = fx.obj("none");
        fx.put(&fx.id.alice, &none, json!({})).await;
        fx.deploy(&fx.st, &fx.id.alice, &format!("{none}/{{id}}:x")).await;
        fx.put(&fx.id.bob, &format!("{none}/1"), json!({PROP: "555"})).await;
        assert_no_content(n, &fx.delete_obj(&fx.id.alice, &none).await);

        let public = fx.obj("public");
        fx.guarded(&public, FORMS[0], opened()).await;
        assert_no_content(n, &fx.delete_obj(&fx.id.alice, &public).await);

        // Nothing below; an object that only shares the name prefix has its own child.
        let bare = fx.obj("bare");
        fx.put(&fx.id.alice, &bare, json!({})).await;
        fx.put(&fx.id.bob, &format!("{bare}2/1"), json!({PROP: "555"})).await;
        for form in FORMS {
            fx.verb(&format!("{bare}{form}"), closed()).await;
        }
        assert_no_content(n, &fx.delete_obj(&fx.id.alice, &bare).await);
        assert!(fx.stored(&format!("{bare}2/1")), "[{n}] the sibling stands");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_caller_who_may_not_remove_the_verb_learns_nothing_of_its_rule() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::new(b.store.clone(), Strict);
        let (a, z) = (fx.obj("aaa"), fx.obj("zzz"));

        // Bob's verb on alice's object, which alice may not remove.
        for (o, defs) in [(&a, vec![closed()]), (&z, vec![])] {
            let route = format!("{o}:theirs");
            fx.put(&fx.id.alice, o, json!({})).await;
            fx.deploy(&fx.imp, &fx.id.bob, &route).await;
            let r = Fx::declare_on(&fx.imp, Some(&fx.id.bob), &route, &defs).await;
            assert_ok(n, &r);
            fx.put(&fx.id.bob, &format!("{o}/1"), json!({})).await;
        }
        store_acl(&fx, &format!("{a}:theirs"), json!({"read": ["owner"], "write": ["owner", "rol:admin"]}));
        let with = fx.delete_obj(&fx.id.alice, &a).await;
        let without = fx.delete_obj(&fx.id.alice, &z).await;
        assert_eq!(without.status, StatusCode::FORBIDDEN, "[{n}] control: {}", without.text);
        assert_eq!(answer(&with, &[(&a, "O")]), answer(&without, &[(&z, "O")]), "[{n}]");
        assert!(!with.text.contains(PROP) && !with.text.contains("rol:admin"), "[{n}] {}", with.text);

        // Bob on the delete list of an object he cannot read.
        let (c, d) = (fx.obj("ccc"), fx.obj("ddd"));
        for (o, def) in [(&c, closed()), (&d, opened())] {
            let policy = json!({"read": ["owner"], "delete": ["owner", format!("sub:{}", fx.id.bob_sub)]});
            fx.put(&fx.id.alice, o, json!({"$policy": policy})).await;
            fx.verb(&format!("{o}:x"), def).await;
            fx.put(&fx.id.alice, &format!("{o}/1"), json!({})).await;
        }
        let with = fx.delete_obj(&fx.id.bob, &c).await;
        let without = fx.delete_obj(&fx.id.bob, &d).await;
        assert_eq!(without.status, StatusCode::NOT_FOUND, "[{n}] control: {}", without.text);
        assert_eq!(answer(&with, &[(&c, "O")]), answer(&without, &[(&d, "O")]), "[{n}]");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_delete_that_removes_no_verb_answers_as_it_did() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::new(b.store.clone(), Strict);
        let (a, z) = (fx.obj("aaa"), fx.obj("zzz"));
        fx.guarded(&a, FORMS[0], closed()).await;
        fx.guarded(&z, FORMS[0], opened()).await;

        let with = fx.delete_obj(&fx.id.alice, &format!("{a}?_cascade=refuse")).await;
        let without = fx.delete_obj(&fx.id.alice, &format!("{z}?_cascade=refuse")).await;
        assert_eq!(without.status, StatusCode::CONFLICT, "[{n}] control: {}", without.text);
        assert_eq!(answer(&with, &[(&a, "O")]), answer(&without, &[(&z, "O")]), "[{n}]");

        let go = format!("/act/del{}:go", fx.id.tag);
        let mut lines = Vec::new();
        for o in [&a, &z] {
            let body = Some(("text/plain", o.clone().into_bytes()));
            let r = send(&fx.st, "POST", &go, Some(&fx.id.alice), body).await;
            assert_ok(n, &r);
            lines.push(r.text.replace(o.as_str(), "O"));
            assert!(fx.stored(o) && fx.declared(&format!("{o}/{{id}}:x")).is_some(), "[{n}] nothing removed");
        }
        assert!(lines[1].starts_with("ERR:object-binding:"), "[{n}] control: {}", lines[1]);
        assert_eq!(lines[0], lines[1], "[{n}]");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn under_implicit_binding_the_verb_and_its_rule_outlive_the_object() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::new(b.store.clone(), Implicit);
        let o = fx.obj("o");
        let route = fx.guarded(&o, FORMS[0], closed()).await;
        assert_no_content(n, &fx.delete_obj(&fx.id.alice, &o).await);
        assert!(fx.declared(&route).is_some(), "[{n}] the verb stays");
        assert!(!fx.carol_sees(&format!("{o}/1")).await, "[{n}] still hidden");
    }
}

// ---- object delete, beside the other refusals ----------------------------

#[tokio::test(flavor = "multi_thread")]
async fn one_answer_lists_the_elevated_verb_and_the_verb_with_a_closed_rule() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::new(b.store.clone(), Strict);
        let o = fx.obj("o");
        let closed_rule = fx.guarded(&o, ":x", closed()).await;
        let elevated = format!("{o}:y");
        fx.deploy_runs_as_owner(&elevated).await;

        let r = fx.delete_obj(&fx.id.alice, &o).await;
        assert_cascade_refused(n, &r, &[&closed_rule, &elevated]);
        assert!(fx.stored(&o) && fx.declared(&closed_rule).is_some() && fx.declared(&elevated).is_some(), "[{n}]");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_failed_if_match_is_decided_before_the_refusal() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::new(b.store.clone(), Strict);
        let o = fx.obj("o");
        let route = fx.guarded(&o, ":x", closed()).await;
        let uri = format!("/act/{o}");
        let current = send(&fx.st, "GET", &uri, Some(&fx.id.alice), None).await;
        let current = current.headers.get(header::ETAG).expect("an entity tag").clone();
        let delete_if = |tag: header::HeaderValue| {
            let req = Request::builder()
                .method("DELETE")
                .uri(&uri)
                .header(header::AUTHORIZATION, format!("Bearer {}", fx.id.alice))
                .header(header::IF_MATCH, tag)
                .body(Body::empty())
                .expect("request");
            crate::grants::test_router(&fx.st).oneshot(req)
        };

        let stale = delete_if(header::HeaderValue::from_static("\"stale\"")).await.expect("response");
        assert_eq!(stale.status(), StatusCode::PRECONDITION_FAILED, "[{n}]");
        // Control: with the current tag the same delete reaches the rule.
        let matching = delete_if(current).await.expect("response");
        assert_eq!(matching.status(), StatusCode::CONFLICT, "[{n}]");
        assert!(fx.stored(&o) && fx.declared(&route).is_some(), "[{n}] nothing was removed");
    }
}

/// The list is not narrowed to what discovery shows: the caller may remove each verb in it.
#[tokio::test(flavor = "multi_thread")]
async fn a_verb_the_caller_manages_but_cannot_discover_is_listed() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::new(b.store.clone(), Strict);
        let o = fx.obj("o");
        let closed_rule = fx.guarded(&o, ":x", closed()).await;
        let elevated = format!("{o}:y");
        fx.deploy_runs_as_owner(&elevated).await;
        let plain = format!("{o}:plain");
        fx.deploy(&fx.st, &fx.id.alice, &plain).await;
        // A feature this host does not advertise keeps a verb out of discovery.
        for route in [&closed_rule, &elevated] {
            fx.rewrite_record(route, |rec| rec["requires"] = json!(["not-advertised"]));
        }
        let d = send(&fx.st, "GET", "/.well-known/restact", Some(&fx.id.alice), None).await;
        let listed = |route: &str| d.json["verbs"].as_array().expect("verbs").iter().any(|v| v["route"] == route);
        assert!(listed(&plain), "[{n}] control: {}", d.text);
        assert!(!listed(&closed_rule) && !listed(&elevated), "[{n}] premise: not discoverable");

        let r = fx.delete_obj(&fx.id.alice, &o).await;
        assert_cascade_refused(n, &r, &[&closed_rule, &elevated]);
    }
}

// ---- props writes and code deletes-------------------------------------

#[tokio::test(flavor = "multi_thread")]
async fn a_props_write_that_omits_a_closed_rule_is_refused() {
    for b in backends() {
        let fx = Fx::new(b.store.clone(), Strict);
        for (i, def) in [closed(), shared()].into_iter().enumerate() {
            let n = format!("{} {def}", b.name);
            let o = fx.obj(&format!("o{i}"));
            let route = fx.guarded(&o, FORMS[0], def).await;
            let before = fx.declared(&route);
            let r = fx.declare(&route, &[]).await;
            assert_write_refused(&n, &r, &[PROP]);
            assert_eq!(fx.declared(&route), before, "[{n}] the stored declarations are unchanged");
            assert!(!fx.carol_sees(&format!("{o}/1")).await, "[{n}] still hidden");
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_refused_props_write_names_what_it_would_drop_and_stores_none_of_it() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::new(b.store.clone(), Strict);
        let o = fx.obj("o");
        let route = fx.guarded(&o, FORMS[0], closed()).await;
        let other = json!({"name": "address", "acl": {"read": ["owner"]}});
        let open = json!({"name": "colour"});
        fx.declare_ok(&route, &[closed(), other.clone(), open.clone()]).await;
        let before = fx.declared(&route);

        assert_write_refused(n, &fx.declare(&route, std::slice::from_ref(&open)).await, &[PROP, "address"]);
        // One omission refuses the whole write, its additions included.
        let added = json!({"name": "shoe"});
        assert_write_refused(n, &fx.declare(&route, &[closed(), added]).await, &["address"]);
        assert_eq!(fx.declared(&route), before, "[{n}] unchanged");
        // Omitting only an open declaration drops no closed rule.
        assert_ok(n, &fx.declare(&route, &[closed(), other]).await);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_props_write_that_keeps_the_name_is_admitted() {
    for b in backends() {
        let fx = Fx::new(b.store.clone(), Strict);
        let narrowed = json!({"name": PROP, "acl": {"read": [format!("sub:{}", fx.id.alice_sub)]}});
        let cases = [
            ("keeps", closed(), closed()),
            ("narrows", closed(), narrowed),
            ("widens", closed(), opened()),
            // The name keeps a closed declaration, so none is omitted. The shared value lives outside the
            // objects and no form of the declaration shows it.
            ("shared to instance", shared(), closed()),
            ("shared to public", shared(), opened()),
        ];
        for (i, (label, from, to)) in cases.into_iter().enumerate() {
            let n = format!("{} {label}", b.name);
            let o = fx.obj(&format!("o{i}"));
            let route = fx.guarded(&o, FORMS[0], from).await;
            assert_ok(&n, &fx.declare(&route, &[to]).await);
            if label == "widens" {
                assert!(fx.carol_sees(&format!("{o}/1")).await, "[{n}] shown on purpose");
            }
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_write_grantee_who_omits_a_closed_rule_is_refused_too() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::new(b.store.clone(), Implicit);
        let route = fx.guarded(&fx.obj("o"), FORMS[0], closed()).await;
        let policy = jsonb(json!({"write": [format!("sub:{}", fx.id.bob_sub)]}));
        let uri = format!("/act/{}/policy", enc(&route));
        assert_ok(n, &send(&fx.st, "PUT", &uri, Some(&fx.id.alice), Some(policy)).await);
        // Control: the grant admits bob's writes.
        assert_ok(n, &Fx::declare_on(&fx.st, Some(&fx.id.bob), &route, &[closed()]).await);
        let before = fx.declared(&route);
        assert_write_refused(n, &Fx::declare_on(&fx.st, Some(&fx.id.bob), &route, &[]).await, &[PROP]);
        assert_eq!(fx.declared(&route), before, "[{n}] unchanged");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_code_delete_that_would_drop_a_closed_rule_is_refused() {
    for b in backends() {
        for binding in [Strict, Implicit] {
            let fx = Fx::new(b.store.clone(), binding);
            for (i, (form, def)) in FORMS.iter().flat_map(|f| [(f, closed()), (f, shared())]).enumerate() {
                let n = format!("{} {binding:?} {form} {def}", b.name);
                let o = fx.obj(&format!("o{i}"));
                let route = fx.guarded(&o, form, def).await;
                assert!(fx.runs(&route).await, "[{n}] control: the verb runs");
                let before = fx.declared(&route);

                let r = fx.delete_code(Some(&fx.id.alice), &route).await;
                assert_write_refused(&n, &r, &[PROP]);
                assert_eq!(fx.declared(&route), before, "[{n}] the rule stands");
                assert!(fx.runs(&route).await, "[{n}] the verb still runs");

                fx.declare_ok(&route, &[opened()]).await;
                assert_no_content(&n, &fx.delete_code(Some(&fx.id.alice), &route).await);
                assert!(fx.declared(&route).is_none(), "[{n}] the verb is gone");
            }
        }
    }
}

/// Both verb writes that would drop the rule of `route`, which must go through.
async fn both_writes_admitted(n: &str, fx: &Fx, route: &str) {
    fx.verb(route, closed()).await;
    assert_ok(n, &fx.declare(route, &[]).await);
    fx.declare_ok(route, &[closed()]).await;
    assert_no_content(n, &fx.delete_code(Some(&fx.id.alice), route).await);
}

/// Both of them, which must be refused.
async fn both_writes_refused(n: &str, fx: &Fx, route: &str) {
    assert_write_refused(n, &fx.declare(route, &[]).await, &[PROP]);
    assert_write_refused(n, &fx.delete_code(Some(&fx.id.alice), route).await, &[PROP]);
    assert!(fx.declared(route).is_some(), "[{n}] the verb stands");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_rule_over_no_stored_object_may_be_dropped() {
    for b in backends() {
        let fx = Fx::new(b.store.clone(), Implicit);
        for (i, form) in FORMS.iter().enumerate() {
            let n = format!("{} {form}", b.name);
            let o = fx.obj(&format!("o{i}"));
            // Only objects that share the name prefix.
            fx.put(&fx.id.bob, &format!("{o}2"), json!({})).await;
            fx.put(&fx.id.bob, &format!("{o}2/1"), json!({PROP: "555"})).await;
            both_writes_admitted(&n, &fx, &format!("{o}{form}")).await;
        }
    }
}

/// A pattern verb governs only what lies below its literal start, so the object there holds nothing.
#[tokio::test(flavor = "multi_thread")]
async fn the_object_at_the_literal_start_of_a_pattern_verb_does_not_hold_its_rule() {
    for b in backends() {
        for binding in [Strict, Implicit] {
            let n = format!("{} {binding:?}", b.name);
            let fx = Fx::new(b.store.clone(), binding);
            let o = fx.obj("o");
            fx.put(&fx.id.alice, &o, json!({"k": "v"})).await;
            assert!(fx.stored(&o), "[{n}] premise");
            both_writes_admitted(&n, &fx, &format!("{o}/{{id}}:x")).await;
        }
    }
}

/// The lookup is by the literal start, not by the whole pattern.
#[tokio::test(flavor = "multi_thread")]
async fn an_object_below_the_literal_start_holds_a_rule_whose_pattern_it_does_not_match() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::new(b.store.clone(), Implicit);
        let o = fx.obj("o");
        let route = format!("{o}/{{id}}/sub:x");
        fx.verb(&route, closed()).await;
        fx.put(&fx.id.bob, &format!("{o}/other"), json!({})).await;
        both_writes_refused(n, &fx, &route).await;
    }
}

fn read_by(tokens: &[&str]) -> Value {
    json!({"name": PROP, "acl": {"read": tokens}})
}

fn shared_read_by(tokens: &[&str]) -> Value {
    json!({"name": PROP, "scope": "shared", "acl": {"read": tokens}})
}

/// Both writes that drop the rule of `route`, each admitted on its own setup.
async fn goes(n: &str, fx: &Fx, route: &str, write: &str) {
    match write {
        "props" => assert_ok(n, &fx.declare(route, &[]).await),
        _ => assert_no_content(n, &fx.delete_code(Some(&fx.id.alice), route).await),
    }
}

// ---- a rule another verb keeps ------------------------------------------

#[tokio::test(flavor = "multi_thread")]
async fn a_rule_another_verb_keeps_is_not_held() {
    for b in backends() {
        let fx = Fx::new(b.store.clone(), Implicit);
        // Bob's verb stays: one on the same pattern, then one on a wider pattern.
        let cases = [("same", "/{id}:x"), ("wider", "/1:x")];
        for (i, ((label, form), write)) in
            cases.into_iter().flat_map(|c| [(c, "code delete"), (c, "props")]).enumerate()
        {
            let n = format!("{} {label} {write}", b.name);
            let o = fx.obj(&format!("o{i}"));
            let route = fx.guarded(&o, form, closed()).await;
            fx.also_declares(&fx.id.bob, &format!("{o}/{{id}}:y"), closed()).await;
            goes(&n, &fx, &route, write).await;
            assert!(!fx.carol_sees(&format!("{o}/1")).await, "[{n}] still hidden");
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn the_order_of_a_read_list_does_not_matter() {
    let fx = Fx::new(Arc::new(MemStore::new()), Implicit);
    let o = fx.obj("o");
    let route = fx.guarded(&o, FORMS[0], read_by(&["owner", "role:staff"])).await;
    fx.also_declares(&fx.id.bob, &format!("{o}/{{id}}:y"), read_by(&["role:staff", "owner", "owner"])).await;
    goes("mem", &fx, &route, "code delete").await;
}

/// A shared value is stored under its declaring pattern, so no other verb's rule keeps it.
#[tokio::test(flavor = "multi_thread")]
async fn a_shared_rule_is_always_held() {
    for b in backends() {
        let fx = Fx::new(b.store.clone(), Implicit);
        let owned = shared_read_by(&["owner"]);
        // (label, going form, whether bob's verb stays, the rule)
        let cases = [
            ("owner, another owner", "/{id}:x", true, owned.clone()),
            ("owner, one owner", "/{id}:x", false, owned),
            ("no owner, another owner", "/{id}:x", true, shared()),
            ("no owner, one owner", "/{id}:x", false, shared()),
            ("another pattern", "/1:x", false, shared()),
        ];
        for (i, (label, form, bobs, def)) in cases.into_iter().enumerate() {
            let n = format!("{} {label}", b.name);
            let o = fx.obj(&format!("o{i}"));
            let route = fx.guarded(&o, form, def.clone()).await;
            let tok = if bobs { &fx.id.bob } else { &fx.id.alice };
            fx.also_declares(tok, &format!("{o}/{{id}}:y"), def).await;
            both_writes_refused(&n, &fx, &route).await;
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_rule_that_differs_elsewhere_is_held() {
    for b in backends() {
        let fx = Fx::new(b.store.clone(), Implicit);
        let cases =
            [("wider list", read_by(&["owner", "role:staff"])), ("another scope", shared()), ("open", opened())];
        for (i, (label, def)) in cases.into_iter().enumerate() {
            let n = format!("{} {label}", b.name);
            let o = fx.obj(&format!("o{i}"));
            let route = fx.guarded(&o, FORMS[0], closed()).await;
            fx.also_declares(&fx.id.bob, &format!("{o}/{{id}}:y"), def).await;
            both_writes_refused(&n, &fx, &route).await;
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_rule_kept_over_only_some_of_the_objects_is_held() {
    for b in backends() {
        let fx = Fx::new(b.store.clone(), Implicit);
        let n = format!("{} narrower", b.name);
        let o = fx.obj("o");
        let route = fx.guarded(&o, FORMS[0], closed()).await;
        fx.also_declares(&fx.id.alice, &format!("{o}/1:y"), closed()).await;
        both_writes_refused(&n, &fx, &route).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_rule_that_differs_beside_an_equal_one_does_not_hold_the_name() {
    for b in backends() {
        let fx = Fx::new(b.store.clone(), Implicit);
        // A stranger's public rules, on a longer pattern and on a narrower one.
        let n = format!("{} open", b.name);
        let o = fx.obj("o");
        let route = fx.guarded(&o, FORMS[0], closed()).await;
        fx.also_declares(&fx.id.alice, &format!("{o}/{{id}}:y"), closed()).await;
        fx.also_declares(&fx.id.bob, &format!("{o}/{{id}}/sub:z"), opened()).await;
        fx.also_declares(&fx.id.bob, &format!("{o}/1:z"), opened()).await;
        goes(&n, &fx, &route, "code delete").await;
        assert!(!fx.carol_sees(&format!("{o}/1")).await, "[{n}] still hidden");

        // One more specific than the staying rule and less than the going one.
        for (i, between) in [false, true].into_iter().enumerate() {
            let n = format!("{} between {between}", b.name);
            let o = fx.obj(&format!("m{i}"));
            let route = format!("{o}/1/{{id}}:x");
            fx.put(&fx.id.alice, &o, json!({"k": "v"})).await;
            fx.verb(&route, closed()).await;
            fx.put(&fx.id.bob, &format!("{o}/1/2"), public_read(json!({PROP: "555"}))).await;
            fx.also_declares(&fx.id.alice, &format!("{o}/{{id}}/{{id}}:y"), closed()).await;
            if between {
                let wider = read_by(&["owner", "role:staff"]);
                fx.also_declares(&fx.id.bob, &format!("{o}/{{id}}/2:z"), wider).await;
            }
            goes(&n, &fx, &route, "code delete").await;
            assert!(!fx.carol_sees(&format!("{o}/1/2")).await, "[{n}] still hidden");
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn verbs_that_go_in_one_delete_do_not_keep_each_others_rules() {
    let fx = Fx::new(Arc::new(MemStore::new()), Strict);
    let o = fx.obj("o");
    let route = fx.guarded(&o, ":x", closed()).await;
    let beside = format!("{o}:y");
    fx.also_declares(&fx.id.alice, &beside, closed()).await;
    let r = fx.delete_obj(&fx.id.alice, &o).await;
    assert_cascade_refused("both go", &r, &[&route, &beside]);
    assert!(fx.stored(&o), "nothing removed");

    // A verb at root scope stays.
    let fx = Fx::new(Arc::new(MemStore::new()), Strict);
    let o = fx.obj("o");
    let route = fx.guarded(&o, ":x", closed()).await;
    fx.also_declares(&fx.id.alice, "{id}:y", closed()).await;
    assert_no_content("one stays", &fx.delete_obj(&fx.id.alice, &o).await);
    assert!(fx.declared(&route).is_none(), "the verb is gone");
    assert!(!fx.carol_sees(&format!("{o}/1")).await, "still hidden");
}

/// Two removals that would each count on the other's rule: one of them is refused.
#[tokio::test(flavor = "multi_thread")]
async fn two_removals_do_not_rely_on_each_other() {
    for b in backends() {
        let fx = Fx::new(b.store.clone(), Implicit);
        for i in 0..8 {
            let n = format!("{} {i}", b.name);
            let o = fx.obj(&format!("o{i}"));
            let route = fx.guarded(&o, FORMS[0], closed()).await;
            let other = format!("{o}/{{id}}:y");
            fx.also_declares(&fx.id.alice, &other, closed()).await;
            let tok = Some(fx.id.alice.as_str());
            let (x, y) = tokio::join!(fx.delete_code(tok, &route), fx.delete_code(tok, &other));
            let mut got = [x.status, y.status];
            got.sort();
            assert_eq!(got, [StatusCode::NO_CONTENT, StatusCode::CONFLICT], "[{n}]");
        }
    }
}

/// An object `DELETE` takes no `props` lock. A verb that goes with it keeps no rule of a wider one, and it goes only
/// where a wider one keeps its rule.
#[tokio::test(flavor = "multi_thread")]
async fn an_object_delete_and_a_verb_removal_do_not_rely_on_each_other() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::new(b.store.clone(), Strict);
        let top = fx.obj("p");
        let o = format!("{top}/c");
        let going = format!("{o}/{{id}}:x");
        let (wide, narrow) = (format!("{top}/{{id}}/{{id}}:w"), format!("{o}/7:y"));
        for path in [&top, &o] {
            fx.put(&fx.id.alice, path, json!({"k": "v"})).await;
        }
        let tok = Some(fx.id.alice.as_str());
        let code = |route: &str| format!("/act/{}/code", enc(route));
        for route in [&going, &narrow] {
            fx.deploy(&fx.imp, &fx.id.alice, route).await;
            assert_ok(n, &Fx::declare_on(&fx.imp, tok, route, &[closed()]).await);
        }
        fx.put(&fx.id.bob, &format!("{o}/7"), json!({PROP: "555"})).await;

        // The narrower verb may go, counting on this one, which the object delete therefore does not take.
        assert_cascade_refused(n, &fx.delete_obj(&fx.id.alice, &o).await, &[&going]);
        assert_no_content(n, &send(&fx.imp, "DELETE", &code(&narrow), tok, None).await);
        assert_cascade_refused(n, &fx.delete_obj(&fx.id.alice, &o).await, &[&going]);

        // With a wider verb the object delete takes this one, and the wider one is held before and after.
        fx.deploy(&fx.imp, &fx.id.alice, &wide).await;
        assert_ok(n, &Fx::declare_on(&fx.imp, tok, &wide, &[closed()]).await);
        assert_write_refused(n, &send(&fx.imp, "DELETE", &code(&wide), tok, None).await, &[PROP]);
        assert_no_content(n, &fx.delete_obj(&fx.id.alice, &o).await);
        assert!(fx.declared(&going).is_none(), "[{n}] the verb went with its object");
        assert_write_refused(n, &send(&fx.imp, "DELETE", &code(&wide), tok, None).await, &[PROP]);
    }
}

// ---- a rule the overlap rule keeps closed --------------------------------

const HIGHER: &str = "Another verb's rule for 'phone' overlaps this one and belongs to a higher owner, so opening it \
                      here is refused. That owner has to remove that rule first; opening theirs is not enough.";

#[tokio::test(flavor = "multi_thread")]
async fn a_refusal_does_not_send_the_caller_to_a_write_a_higher_owners_rule_refuses() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::new(b.store.clone(), Implicit);
        let o = fx.obj("o");
        fx.put(&fx.id.alice, &o, json!({"k": "v"})).await;
        let route = format!("{o}/{{id}}:x");
        fx.also_declares(&fx.id.bob, &route, closed()).await;
        fx.also_declares(&fx.id.alice, &format!("{o}/1:y"), read_by(&["role:staff"])).await;
        fx.put(&fx.id.bob, &format!("{o}/2"), json!({PROP: "555"})).await;

        let refused = [
            fx.delete_code(Some(&fx.id.bob), &route).await,
            Fx::declare_on(&fx.st, Some(&fx.id.bob), &route, &[]).await,
        ];
        for r in refused {
            assert_write_refused(n, &r, &[PROP]);
            let detail = r.json["detail"].as_str().unwrap_or_default();
            assert!(detail.contains(HIGHER), "[{n}] {detail}");
            for hidden in ["First GET", ":y", &format!("{o}/1"), &fx.id.alice_sub] {
                assert!(!detail.contains(hidden), "[{n}] the detail holds {hidden}: {detail}");
            }
        }
        // The write it does not send the caller to is in fact refused.
        let opening = Fx::declare_on(&fx.st, Some(&fx.id.bob), &route, &[opened()]).await;
        assert_eq!(opening.status, StatusCode::CONFLICT, "[{n}] {}", opening.text);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn an_overlap_with_no_higher_owner_is_said_without_one() {
    let fx = Fx::new(Arc::new(MemStore::new()), Implicit);
    let o = fx.obj("o");
    let route = fx.guarded(&o, FORMS[0], closed()).await;
    fx.also_declares(&fx.id.alice, &format!("{o}/{{id}}:y"), read_by(&["role:staff"])).await;
    let r = fx.delete_code(Some(&fx.id.alice), &route).await;
    assert_write_refused("mem", &r, &[PROP]);
    let detail = r.json["detail"].as_str().unwrap_or_default();
    let said = "Another verb's rule for 'phone' overlaps this one, so opening it here is refused.";
    assert!(detail.contains(said) && !detail.contains("higher owner"), "{detail}");
    assert!(!detail.contains("First GET"), "{detail}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_higher_owners_rule_over_the_same_objects_may_also_be_given_the_same_read_list() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::new(b.store.clone(), Strict);
        let t = fx.obj("t");
        let o = format!("{t}/o");
        fx.put(&fx.id.bob, &t, json!({"k": "v"})).await;
        fx.put(&fx.id.alice, &o, json!({"k": "v"})).await;
        let route = format!("{o}/{{id}}:x");
        fx.also_declares(&fx.id.alice, &route, closed()).await;
        fx.also_declares(&fx.id.bob, &format!("{t}/{{id}}/{{id}}:y"), read_by(&["role:staff"])).await;
        fx.put(&fx.id.bob, &format!("{o}/1"), json!({PROP: "555"})).await;

        let r = fx.delete_obj(&fx.id.alice, &o).await;
        assert_cascade_refused(n, &r, &[&route]);
        let detail = r.json["detail"].as_str().unwrap_or_default();
        let said = "At least one of these rules overlaps a rule of a higher owner, who has to remove that rule or \
                    give it the same read list first; opening theirs is not enough.";
        assert!(detail.contains(said), "[{n}] {detail}");
        for hidden in ["PUT that list back", ":y", &fx.id.bob_sub] {
            assert!(!detail.contains(hidden), "[{n}] the detail holds {hidden}: {detail}");
        }
        let r = fx.delete_code(Some(&fx.id.alice), &route).await;
        assert_write_refused(n, &r, &[PROP]);
        let detail = r.json["detail"].as_str().unwrap_or_default();
        let said =
            "That owner has to remove that rule or give it the same read list first; opening theirs is not enough.";
        assert!(detail.contains(said), "[{n}] {detail}");

        // Opening theirs does not let the delete go; the same read list does.
        let theirs = format!("{t}/{{id}}/{{id}}:y");
        assert_ok(n, &Fx::declare_on(&fx.imp, Some(&fx.id.bob), &theirs, &[opened()]).await);
        assert_cascade_refused(n, &fx.delete_obj(&fx.id.alice, &o).await, &[&route]);
        assert_ok(n, &Fx::declare_on(&fx.imp, Some(&fx.id.bob), &theirs, &[closed()]).await);
        assert_no_content(n, &fx.delete_obj(&fx.id.alice, &o).await);
    }
}

/// The same as one sequence of requests: a higher owner's rule over a lower owner's object.
#[tokio::test(flavor = "multi_thread")]
async fn a_lower_owner_removes_a_verb_whose_rule_a_higher_owners_takes_over() {
    for b in backends() {
        let fx = Fx::new(b.store.clone(), Strict);
        for (i, same) in [true, false].into_iter().enumerate() {
            let n = format!("{} same {same}", b.name);
            let o = fx.obj(&format!("o{i}"));
            let (child, below) = (format!("{o}/1"), format!("{o}/1/a"));
            let theirs = format!("{child}:y");
            fx.put(&fx.id.alice, &o, json!({"k": "v"})).await;
            fx.put(&fx.id.bob, &child, public_read(json!({PROP: "555"}))).await;
            fx.deploy(&fx.st, &fx.id.bob, &theirs).await;
            assert_ok(&n, &Fx::declare_on(&fx.st, Some(&fx.id.bob), &theirs, &[closed()]).await);
            fx.put(&fx.id.bob, &below, public_read(json!({PROP: "666"}))).await;

            let route = format!("{o}/{{id}}:x");
            fx.deploy(&fx.st, &fx.id.alice, &route).await;
            let def = if same { closed() } else { read_by(&["role:staff"]) };
            assert_ok(&n, &fx.declare(&route, &[def]).await);

            let r = fx.delete_code(Some(&fx.id.bob), &theirs).await;
            if same {
                assert_no_content(&n, &r);
                assert!(!fx.carol_sees(&child).await && !fx.carol_sees(&below).await, "[{n}] still hidden");
            } else {
                assert_write_refused(&n, &r, &[PROP]);
                let detail = r.json["detail"].as_str().unwrap_or_default();
                let said = "That owner has to remove that rule or give it the same read list first";
                assert!(detail.contains(said), "[{n}] {detail}");
                for hidden in [":x", &o, &fx.id.alice_sub] {
                    assert!(!detail.contains(hidden), "[{n}] the detail holds {hidden}: {detail}");
                }
            }
        }
    }
}

// ---- two verbs on one pattern -------------------------------------------

const SAME_LEVEL: &str = "At least one of these rules overlaps another verb's rule, so opening it here is refused. \
                          Where one of the two rules is open, or both are instance rules with the same read list, \
                          first delete one verb's code (DELETE /act/<verb>/code), the open one if there is one, then \
                          open the rule that stays";

const NO_STEP: &str = "Two overlapping closed rules that differ, or are shared, have no step besides deleting the \
                       objects stored below.";

/// The text's step works, and another listed verb whose rule may be opened keeps its instruction.
#[tokio::test(flavor = "multi_thread")]
async fn an_object_delete_gives_the_step_for_two_verbs_on_one_pattern() {
    for b in backends() {
        let fx = Fx::new(b.store.clone(), Strict);
        for (i, other) in [closed(), opened()].into_iter().enumerate() {
            let n = format!("{} {other}", b.name);
            let o = fx.obj(&format!("o{i}"));
            let route = fx.guarded(&o, FORMS[0], closed()).await;
            let second = format!("{o}/{{id}}:y");
            fx.also_declares(&fx.id.alice, &second, other.clone()).await;

            let r = fx.delete_obj(&fx.id.alice, &o).await;
            assert_eq!(r.status, StatusCode::CONFLICT, "[{n}] {}", r.text);
            let detail = r.json["detail"].as_str().unwrap_or_default();
            assert!(detail.contains(SAME_LEVEL) && detail.contains(NO_STEP), "[{n}] {detail}");

            // The open one first where there is one.
            let (gone, stays) = if other == opened() { (&second, &route) } else { (&route, &second) };
            assert_no_content(&n, &fx.delete_code(Some(&fx.id.alice), gone).await);
            fx.declare_ok(stays, &[opened()]).await;
            assert_no_content(&n, &fx.delete_obj(&fx.id.alice, &o).await);
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn one_overlapped_rule_leaves_the_instruction_for_the_other_verbs() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::new(b.store.clone(), Strict);
        let o = fx.obj("o");
        let route = fx.guarded(&o, FORMS[0], closed()).await;
        let second = format!("{o}/{{id}}:y");
        fx.also_declares(&fx.id.alice, &second, read_by(&["role:staff"])).await;
        let apart = format!("{o}:z");
        fx.also_declares(&fx.id.alice, &apart, json!({"name": "email", "acl": {"read": ["owner"]}})).await;

        let r = fx.delete_obj(&fx.id.alice, &o).await;
        assert_cascade_refused(n, &r, &[&route, &second, &apart]);
        let detail = r.json["detail"].as_str().unwrap_or_default();
        let lead = "Where opening a rule of a verb in restact_blocking_verbs is not refused, GET /act/<verb>/props";
        assert!(detail.contains(lead) && detail.contains(SAME_LEVEL) && detail.contains(NO_STEP), "[{n}] {detail}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn an_object_at_or_below_the_literal_start_holds_the_rule() {
    for b in backends() {
        let fx = Fx::new(b.store.clone(), Implicit);
        let cases = [("at, plain verb", ":x", ""), ("below, plain verb", ":x", "/1"), ("below", "/{id}:x", "/1")];
        for (i, (label, form, at)) in cases.into_iter().enumerate() {
            let n = format!("{} {label}", b.name);
            let o = fx.obj(&format!("o{i}"));
            let route = format!("{o}{form}");
            fx.verb(&route, closed()).await;
            fx.put(&fx.id.bob, &format!("{o}{at}"), json!({})).await;
            both_writes_refused(&n, &fx, &route).await;
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_route_that_begins_with_a_parameter_counts_every_object_and_no_internal_row() {
    // Its own database: the verb is at root scope and "nothing stored" means the whole store.
    for b in backends_own_db().await {
        let n = b.name;
        let fx = Fx::new(b.store.clone(), Implicit);
        let internal = "@shared/{id}";
        let row: Attrs = [(PROP.to_string(), json!("555"))].into_iter().collect();
        fx.st.store.put_attrs(internal, &row).expect("write the internal row");
        assert!(fx.stored(internal), "[{n}] premise: the internal row is stored");
        let objects = fx.st.store.list_objects().expect("list");
        assert!(objects.iter().all(|p| p.starts_with('@')), "[{n}] premise: no object: {objects:?}");
        both_writes_admitted(n, &fx, "{id}:x").await;

        fx.verb("{id}:x", closed()).await;
        fx.put(&fx.id.bob, &fx.obj("anywhere"), json!({})).await;
        both_writes_refused(n, &fx, "{id}:x").await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_redeploy_and_a_rollback_keep_the_rule_and_are_not_refused() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::new(b.store.clone(), Strict);
        let o = fx.obj("o");
        let route = fx.guarded(&o, FORMS[0], closed()).await;
        let before = fx.declared(&route);
        let first = fx.st.store.deployment(&route).expect("read").expect("record").sha256;

        let r = Fx::upload(&fx.st, &fx.id.alice, &route, verb_component("(core module)")).await;
        assert_ok(n, &r);
        assert_ne!(r.json["sha256"], json!(first), "[{n}] premise: other code");
        assert_eq!(fx.declared(&route), before, "[{n}] the redeploy keeps the rule");

        let body = Some(jsonb(json!({"sha256": first})));
        let uri = format!("/act/{}/rollback", enc(&route));
        assert_ok(n, &send(&fx.st, "POST", &uri, Some(&fx.id.alice), body).await);
        assert_eq!(fx.st.store.deployment(&route).expect("read").expect("record").sha256, first, "[{n}]");
        assert_eq!(fx.declared(&route), before, "[{n}] the rollback keeps the rule");
        assert!(!fx.carol_sees(&format!("{o}/1")).await, "[{n}] still hidden");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_caller_who_may_not_write_the_verb_gets_the_answer_of_a_verb_without_a_rule() {
    for b in backends() {
        for binding in [Strict, Implicit] {
            let n = format!("{} {binding:?}", b.name);
            let fx = Fx::new(b.store.clone(), binding);
            let o = fx.obj("o");
            let route = fx.guarded(&o, ":x", closed()).await;
            let plain = format!("{o}:plain");
            fx.deploy(&fx.st, &fx.id.alice, &plain).await;
            // Public, so the binding gate meets carol with an object she may read.
            fx.put(&fx.id.alice, &o, public_read(json!({"k": "v"}))).await;
            let before = fx.declared(&route);

            for tok in [None, Some(fx.id.carol.as_str())] {
                let pairs = [
                    (fx.delete_code(tok, &route).await, fx.delete_code(tok, &plain).await),
                    (Fx::declare_on(&fx.st, tok, &route, &[]).await, Fx::declare_on(&fx.st, tok, &plain, &[]).await),
                ];
                for (with, without) in pairs {
                    let want: &[StatusCode] = if tok.is_none() {
                        &[StatusCode::UNAUTHORIZED]
                    } else {
                        &[StatusCode::FORBIDDEN, StatusCode::NOT_FOUND]
                    };
                    assert!(want.contains(&without.status), "[{n}] control: {} {}", without.status, without.text);
                    let strip = |r: &Resp, route: &str| answer(r, &[(route, "V")]);
                    assert_eq!(strip(&with, &route), strip(&without, &plain), "[{n}]");
                    assert!(!with.text.contains(PROP), "[{n}] {}", with.text);
                }
            }
            assert_eq!(fx.declared(&route), before, "[{n}] unchanged");
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_refusal_identifies_no_object_below_no_owner_and_no_value() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::new(b.store.clone(), Strict);
        let o = fx.obj("o");
        let route = format!("{o}/{{id}}:x");
        let (child, value) = (format!("kid{}", fx.id.tag), format!("value{}", fx.id.tag));
        fx.put(&fx.id.alice, &o, json!({})).await;
        fx.verb(&route, closed()).await;
        fx.put(&fx.id.bob, &format!("{o}/{child}"), json!({PROP: value})).await;

        let refusals = [
            fx.delete_obj(&fx.id.alice, &o).await,
            fx.declare(&route, &[]).await,
            fx.delete_code(Some(&fx.id.alice), &route).await,
        ];
        for r in refusals {
            assert_eq!(r.status, StatusCode::CONFLICT, "[{n}] {}", r.text);
            let wire = format!("{:?} {}", r.headers, r.text);
            for (what, text) in [("the child", &child), ("its value", &value), ("its owner", &fx.id.bob_sub)] {
                assert!(!wire.contains(text.as_str()), "[{n}] {what} is in the answer");
            }
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_lost_write_limit_is_not_refused() {
    let limits = json!({"name": PROP, "final": true, "acl": {"read": ["public"], "write": ["role:admin"]}});
    for b in backends() {
        let n = b.name;
        let fx = Fx::new(b.store.clone(), Strict);
        let (a, z) = (fx.obj("aaa"), fx.obj("zzz"));
        for o in [&a, &z] {
            fx.put(&fx.id.alice, o, json!({})).await;
            fx.verb(&format!("{o}/{{id}}:x"), limits.clone()).await;
            fx.put(&fx.id.bob, &format!("{o}/1"), json!({})).await;
        }
        assert_no_content(n, &fx.delete_obj(&fx.id.alice, &a).await);
        let route = format!("{z}/{{id}}:x");
        assert_ok(n, &fx.declare(&route, &[]).await);
        fx.declare_ok(&route, std::slice::from_ref(&limits)).await;
        assert_no_content(n, &fx.delete_code(Some(&fx.id.alice), &route).await);
    }
}

// ---- beside the refusal -------------------------------------------------

#[tokio::test(flavor = "multi_thread")]
async fn a_failed_lookup_answers_unavailable_and_changes_nothing() {
    for b in backends() {
        let n = b.name;
        let fault = FaultStore::new(b.store.clone());
        let fx = Fx::new(fault.clone(), Strict);
        let o = fx.obj("o");
        let route = fx.guarded(&o, FORMS[0], closed()).await;
        let before = fx.declared(&route);
        let unavailable = |r: &Resp| {
            assert_eq!(r.status, StatusCode::SERVICE_UNAVAILABLE, "[{n}] {}", r.text);
            assert_eq!(r.json["restact_code"], json!("unavailable"), "[{n}] {}", r.text);
        };

        // The lookup of the stored objects, on each of the three routes.
        fault.fail_probe();
        let answers = [
            fx.delete_obj(&fx.id.alice, &o).await,
            fx.declare(&route, &[]).await,
            fx.delete_code(Some(&fx.id.alice), &route).await,
        ];
        assert!(fault.injected() >= answers.len(), "[{n}] premise: each route met the fault");
        fault.heal();
        answers.iter().for_each(unavailable);
        assert!(fx.stored(&o) && fx.stored(&format!("{o}/1")), "[{n}] the objects stand");
        assert_eq!(fx.declared(&route), before, "[{n}] the verb and its rule stand");

        // The read of the stored record.
        let met = fault.injected();
        fault.fail_deployment_read(&route);
        let r = fx.delete_code(Some(&fx.id.alice), &route).await;
        assert!(fault.injected() > met, "[{n}] premise: the code delete met the fault");
        fault.heal();
        unavailable(&r);
        assert_eq!(fx.declared(&route), before, "[{n}] the verb and its rule stand");

        // Control: with the faults gone the same delete reaches the rule.
        assert_write_refused(n, &fx.delete_code(Some(&fx.id.alice), &route).await, &[PROP]);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_verb_that_runs_as_its_owner_and_holds_a_closed_rule_is_opened_then_removed() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::new(b.store.clone(), Strict);
        let o = fx.obj("o");
        let route = format!("{o}:x");
        fx.put(&fx.id.alice, &o, json!({"k": "v"})).await;
        fx.deploy_runs_as_owner(&route).await;
        fx.declare_ok(&route, &[closed()]).await;
        fx.put(&fx.id.bob, &format!("{o}/1"), json!({PROP: "555"})).await;

        assert_cascade_refused(n, &fx.delete_obj(&fx.id.alice, &o).await, &[&route]);
        assert_write_refused(n, &fx.delete_code(Some(&fx.id.alice), &route).await, &[PROP]);
        fx.declare_ok(&route, &[opened()]).await;
        // An object delete still never removes a verb that runs as its owner.
        assert_cascade_refused(n, &fx.delete_obj(&fx.id.alice, &o).await, &[&route]);
        assert_no_content(n, &fx.delete_code(Some(&fx.id.alice), &route).await);
        assert_no_content(n, &fx.delete_obj(&fx.id.alice, &o).await);
        assert!(!fx.stored(&o) && fx.declared(&route).is_none(), "[{n}] object and verb are gone");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_repeated_delete_of_an_absent_object_is_still_refused_for_a_closed_rule() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::new(b.store.clone(), Strict);
        let o = fx.obj("o");
        let route = fx.guarded(&o, FORMS[0], closed()).await;
        let before = fx.declared(&route);
        let child = format!("{o}/1");
        // Implicit binding removes the object and leaves its verbs.
        let r = send(&fx.imp, "DELETE", &format!("/act/{o}"), Some(&fx.id.alice), None).await;
        assert_no_content(n, &r);
        assert!(!fx.stored(&o) && fx.stored(&child), "[{n}] premise");

        for _ in 0..2 {
            assert_cascade_refused(n, &fx.delete_obj(&fx.id.alice, &o).await, &[&route]);
            assert!(fx.stored(&child), "[{n}] the object below stands");
            assert_eq!(fx.declared(&route), before, "[{n}] the verb and its rule stand");
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_route_with_no_object_path_counts_every_object() {
    // Its own database: the verb is at root scope and "nothing stored" means the whole store.
    for b in backends_own_db().await {
        let n = b.name;
        let fx = Fx::new(b.store.clone(), Implicit);
        both_writes_admitted(n, &fx, ":x").await;
        fx.verb(":x", closed()).await;
        fx.put(&fx.id.bob, &fx.obj("o"), json!({})).await;
        both_writes_refused(n, &fx, ":x").await;
    }
}

// ---- the way on where a write gate refuses ---------------------------

/// The status and body a caller gets, with `from` written as `to`.
fn wire(r: &Resp, from: &str, to: &str) -> (StatusCode, String) {
    (r.status, r.text.replace(from, to))
}

/// A closed rule over an object stored below `o`, whose verb stands after `o` is gone.
async fn stranded(fx: &Fx, o: &str, form: &str, def: Value) -> String {
    let route = fx.guarded(o, form, def).await;
    assert_no_content(o, &send(&fx.imp, "DELETE", &format!("/act/{o}"), Some(&fx.id.alice), None).await);
    route
}

fn props_uri(route: &str) -> String {
    format!("/act/{}/props", enc(route))
}

fn policy_uri(route: &str) -> String {
    format!("/act/{}/policy", enc(route))
}

async fn props_tag(st: &Arc<AppState>, tok: &str, route: &str) -> header::HeaderValue {
    let r = send(st, "GET", &props_uri(route), Some(tok), None).await;
    r.headers.get(header::ETAG).cloned().expect("an entity tag")
}

fn any_tag() -> header::HeaderValue {
    header::HeaderValue::from_static("*")
}

async fn declare_if(st: &Arc<AppState>, tok: &str, route: &str, tag: &header::HeaderValue, defs: &[Value]) -> Resp {
    let body = Some(jsonb(json!({"dataProperties": defs})));
    send_if(st, "PUT", &props_uri(route), Some(tok), Some(tag), body).await
}

#[tokio::test(flavor = "multi_thread")]
async fn the_opening_write_is_admitted_where_the_bound_object_is_missing() {
    for b in backends() {
        let fx = Fx::new(b.store.clone(), Strict);
        for (i, (form, def)) in FORMS.iter().flat_map(|f| [(f, closed()), (f, shared())]).enumerate() {
            let n = format!("{} {form} {def}", b.name);
            let o = fx.obj(&format!("o{i}"));
            let route = stranded(&fx, &o, form, def).await;

            let r = fx.delete_obj(&fx.id.alice, &o).await;
            assert_cascade_refused(&n, &r, &[&route]);
            let detail = r.json["detail"].as_str().unwrap_or_default();
            assert!(!detail.contains("Create the object again"), "[{n}] {detail}");

            let tag = props_tag(&fx.st, &fx.id.alice, &route).await;
            assert_no_content(&n, &declare_if(&fx.st, &fx.id.alice, &route, &tag, &[opened()]).await);
            assert_no_content(&n, &fx.delete_obj(&fx.id.alice, &o).await);
            assert!(fx.declared(&route).is_none(), "[{n}] the verb is gone");
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn only_an_opening_write_is_admitted_where_the_bound_object_is_missing() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::new(b.store.clone(), Strict);
        let o = fx.obj("o");
        let route = stranded(&fx, &o, FORMS[0], closed()).await;
        let other = json!({"name": "colour"});
        let stored = [closed(), other.clone()];
        assert_ok(n, &Fx::declare_on(&fx.imp, Some(&fx.id.alice), &route, &stored).await);
        let before = fx.declared(&route);
        // What the object gate answers any other verb write.
        let body = Some(jsonb(json!({"read": ["public"]})));
        let gate = send(&fx.st, "PUT", &policy_uri(&route), Some(&fx.id.alice), body).await;
        assert_eq!(gate.json["restact_code"], json!("object-binding"), "[{n}] {}", gate.text);

        let opened_with = |k: &str, v: Value| {
            let mut def = opened();
            def[k] = v;
            def
        };
        let cases = [
            ("nothing opened", stored.to_vec()),
            (
                "a write list too",
                vec![opened_with("acl", json!({"read": ["public"], "write": ["public"]})), other.clone()],
            ),
            ("final too", vec![opened_with("final", json!(true)), other.clone()]),
            ("a type too", vec![opened_with("type", json!("string")), other.clone()]),
            ("a name added", vec![opened(), other.clone(), json!({"name": "shoe"})]),
            ("a name dropped", vec![opened()]),
            ("another name closed", vec![opened(), json!({"name": "colour", "acl": {"read": ["owner"]}})]),
            ("readers changed", vec![json!({"name": PROP, "acl": {"read": ["owner", "sub:x"]}}), other.clone()]),
        ];
        let tag = props_tag(&fx.st, &fx.id.alice, &route).await;
        for (label, defs) in cases {
            let r = declare_if(&fx.st, &fx.id.alice, &route, &tag, &defs).await;
            assert_eq!(wire(&r, "", ""), wire(&gate, "", ""), "[{n} {label}]");
            assert_eq!(fx.declared(&route), before, "[{n} {label}] unchanged");
        }
        let good = [other, opened()];
        for (label, r) in [
            ("no tag", fx.declare(&route, &good).await),
            ("any tag", declare_if(&fx.st, &fx.id.alice, &route, &any_tag(), &good).await),
        ] {
            assert_eq!(wire(&r, "", ""), wire(&gate, "", ""), "[{n} {label}]");
            assert_eq!(fx.declared(&route), before, "[{n} {label}] unchanged");
        }
        assert_no_content(n, &declare_if(&fx.st, &fx.id.alice, &route, &tag, &good).await);
    }
}

/// The repeated delete would not remove these verbs, so no write reaches their declarations either.
#[tokio::test(flavor = "multi_thread")]
async fn no_opening_write_where_the_repeated_delete_would_keep_the_verb() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::new(b.store.clone(), Strict);

        let o = fx.obj("elevated");
        let route = format!("{o}:x");
        fx.put(&fx.id.alice, &o, json!({"k": "v"})).await;
        fx.deploy_runs_as_owner(&route).await;
        fx.declare_ok(&route, &[closed()]).await;
        fx.put(&fx.id.bob, &format!("{o}/1"), json!({PROP: "555"})).await;
        assert_no_content(n, &send(&fx.imp, "DELETE", &format!("/act/{o}"), Some(&fx.id.alice), None).await);
        let tag = props_tag(&fx.st, &fx.id.alice, &route).await;
        let r = declare_if(&fx.st, &fx.id.alice, &route, &tag, &[opened()]).await;
        assert_eq!(r.json["restact_code"], json!("object-binding"), "[{n}] {}", r.text);
        let r = fx.delete_obj(&fx.id.alice, &o).await;
        let detail = r.json["detail"].as_str().unwrap_or_default();
        assert!(detail.contains("Create the object again first. "), "[{n}] {detail}");

        // Another's verb at the same object: the delete answers `404`.
        let o = fx.obj("shared-anchor");
        let route = fx.guarded(&o, FORMS[0], closed()).await;
        fx.deploy(&fx.imp, &fx.id.bob, &format!("{o}:theirs")).await;
        assert_no_content(n, &send(&fx.imp, "DELETE", &format!("/act/{o}"), Some(&fx.id.alice), None).await);
        assert_eq!(fx.delete_obj(&fx.id.alice, &o).await.status, StatusCode::NOT_FOUND, "[{n}] control");
        let tag = props_tag(&fx.st, &fx.id.alice, &route).await;
        let r = declare_if(&fx.st, &fx.id.alice, &route, &tag, &[opened()]).await;
        assert_eq!(r.json["restact_code"], json!("object-binding"), "[{n}] {}", r.text);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn an_opening_write_over_a_changed_declaration_is_not_applied_blindly() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::new(b.store.clone(), Strict);
        let o = fx.obj("o");
        let route = stranded(&fx, &o, FORMS[0], closed()).await;
        let old = props_tag(&fx.st, &fx.id.alice, &route).await;

        let narrowed = json!({"name": PROP, "acl": {"read": [format!("sub:{}", fx.id.alice_sub)]}});
        assert_ok(n, &Fx::declare_on(&fx.imp, Some(&fx.id.alice), &route, std::slice::from_ref(&narrowed)).await);
        let r = declare_if(&fx.st, &fx.id.alice, &route, &old, &[opened()]).await;
        assert_eq!(r.status, StatusCode::PRECONDITION_FAILED, "[{n}] {}", r.text);

        // A name closed since: the write no longer keeps the stored names.
        let email = json!({"name": "email", "acl": {"read": ["owner"]}});
        assert_ok(n, &Fx::declare_on(&fx.imp, Some(&fx.id.alice), &route, &[narrowed, email]).await);
        let tag = props_tag(&fx.st, &fx.id.alice, &route).await;
        let r = declare_if(&fx.st, &fx.id.alice, &route, &tag, &[opened()]).await;
        assert_eq!(r.json["restact_code"], json!("object-binding"), "[{n}] {}", r.text);

        let open_email = json!({"name": "email", "acl": {"read": ["public"]}});
        let current = props_tag(&fx.st, &fx.id.alice, &route).await;
        let r = declare_if(&fx.st, &fx.id.alice, &route, &current, &[opened(), open_email]).await;
        assert_no_content(n, &r);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_caller_who_may_not_remove_the_verb_is_answered_the_same_where_the_object_is_missing() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::new(b.store.clone(), Strict);
        let mut answers = Vec::new();
        for (i, (verb, below)) in [(true, true), (true, false), (false, true), (false, false)].into_iter().enumerate() {
            let o = fx.obj(&format!("o{i}"));
            let route = format!("{o}/{{id}}:x");
            fx.put(&fx.id.alice, &o, json!({"k": "v"})).await;
            if verb {
                fx.verb(&route, closed()).await;
            }
            if below {
                fx.put(&fx.id.bob, &format!("{o}/1"), json!({PROP: "555"})).await;
            }
            assert_no_content(n, &send(&fx.imp, "DELETE", &format!("/act/{o}"), Some(&fx.id.alice), None).await);
            let opening = Fx::declare_on(&fx.st, Some(&fx.id.carol), &route, &[opened()]).await;
            let other = Fx::declare_on(&fx.st, Some(&fx.id.carol), &route, &[closed()]).await;
            assert_eq!(wire(&opening, &o, "O"), wire(&other, &o, "O"), "[{n}] verb {verb} below {below}");
            assert!(!opening.text.contains(PROP), "[{n}] {}", opening.text);
            let tagged = declare_if(&fx.st, &fx.id.carol, &route, &any_tag(), &[opened()]).await;
            assert_eq!(wire(&tagged, "", ""), wire(&opening, "", ""), "[{n}] verb {verb} below {below}, tagged");
            answers.push(wire(&opening, &o, "O"));
        }
        assert_eq!(answers[0], answers[1], "[{n}] objects below change nothing");
        assert_eq!(answers[2], answers[3], "[{n}] objects below change nothing");
    }
}

/// The two nodes differ in binding mode only, so equal answers are the answer with no read for a remover.
async fn assert_same_read(n: &str, fx: &Fx, tok: Option<&str>, uri: &str) -> Resp {
    let here = send(&fx.st, "GET", uri, tok, None).await;
    let there = send(&fx.imp, "GET", uri, tok, None).await;
    assert_eq!(wire(&here, "", ""), wire(&there, "", ""), "[{n}] {uri}");
    assert_eq!(here.headers, there.headers, "[{n}] {uri}");
    here
}

async fn read_by_bob_alone(n: &str, fx: &Fx, route: &str) {
    let body = Some(jsonb(json!({"read": [format!("sub:{}", fx.id.bob_sub)]})));
    assert_ok(n, &send(&fx.imp, "PUT", &policy_uri(route), Some(&fx.id.alice), body).await);
}

/// Makes `anonymous` the owner of the verb at `route`, as a deploy on an open host leaves it.
fn owned_by_anonymous(n: &str, fx: &Fx, route: &str) {
    fx.rewrite_record(route, |v| v["owner"] = json!("anonymous"));
    let rec = fx.st.store.deployment(route).expect("deployment read").expect("record");
    assert_eq!(rec.owner, "anonymous", "[{n}] premise: the owner");
}

/// Who may delete the missing object a verb is bound to also reads what the opening write repeats.
#[tokio::test(flavor = "multi_thread")]
async fn the_declarations_are_read_by_who_may_delete_the_missing_object() {
    for b in backends() {
        let n = b.name;
        let fault = FaultStore::new(b.store.clone());
        let fx = Fx::new(fault.clone(), Strict);
        let o = fx.obj("o");
        let route = fx.guarded(&o, FORMS[0], closed()).await;
        // Bob alone may read the declarations, so the owner does so only as the one who may remove the verb.
        read_by_bob_alone(n, &fx, &route).await;
        let uri = props_uri(&route);
        let r = assert_same_read(n, &fx, Some(&fx.id.alice), &uri).await;
        assert_eq!(r.status, StatusCode::FORBIDDEN, "[{n}] the object exists: {}", r.text);

        assert_no_content(n, &send(&fx.imp, "DELETE", &format!("/act/{o}"), Some(&fx.id.alice), None).await);
        for who in [Some(fx.id.carol.as_str()), None] {
            let r = assert_same_read(n, &fx, who, &uri).await;
            assert_ne!(r.status, StatusCode::OK, "[{n}] {}", r.text);
            assert!(!r.text.contains(PROP), "[{n}] {}", r.text);
        }

        // A store fault is no authority.
        for fails in 0..3 {
            match fails {
                0 => fault.fail_get_attrs(&o),
                1 => fault.fail_deployments(),
                _ => fault.fail_deployment_read(&route),
            }
            let met = fault.injected();
            let r = send(&fx.st, "GET", &uri, Some(&fx.id.alice), None).await;
            assert!(fault.injected() > met, "[{n} {fails}] premise: the read met the fault");
            assert_ne!(r.status, StatusCode::OK, "[{n} {fails}] {}", r.text);
            assert_same_read(n, &fx, Some(&fx.id.alice), &uri).await;
            fault.heal();
        }

        let read = send(&fx.st, "GET", &uri, Some(&fx.id.alice), None).await;
        assert_eq!(read.status, StatusCode::OK, "[{n}] {}", read.text);
        let tag = read.headers.get(header::ETAG).cloned().expect("an entity tag");
        assert_no_content(n, &declare_if(&fx.st, &fx.id.alice, &route, &tag, &[opened()]).await);
        // With nothing left closed there is nothing to open.
        let r = assert_same_read(n, &fx, Some(&fx.id.alice), &uri).await;
        assert_eq!(r.status, StatusCode::FORBIDDEN, "[{n}] {}", r.text);
        assert_no_content(n, &fx.delete_obj(&fx.id.alice, &o).await);

        // One who manages only some of the verbs left there.
        let o = fx.obj("two");
        let route = fx.guarded(&o, FORMS[0], closed()).await;
        // Bob alone may read the declarations, so the owner does so only as the one who may remove the verb.
        read_by_bob_alone(n, &fx, &route).await;
        fx.deploy(&fx.imp, &fx.id.bob, &format!("{o}:theirs")).await;
        assert_no_content(n, &send(&fx.imp, "DELETE", &format!("/act/{o}"), Some(&fx.id.alice), None).await);
        let r = assert_same_read(n, &fx, Some(&fx.id.alice), &props_uri(&route)).await;
        assert_eq!(r.status, StatusCode::FORBIDDEN, "[{n}] {}", r.text);

        // A verb that `anonymous` owns: under authentication an anonymous caller may delete neither it nor the object.
        let o = fx.obj("anon");
        let route = fx.guarded(&o, FORMS[0], closed()).await;
        read_by_bob_alone(n, &fx, &route).await;
        owned_by_anonymous(n, &fx, &route);
        assert_no_content(n, &send(&fx.imp, "DELETE", &format!("/act/{o}"), Some(&fx.id.alice), None).await);
        let r = assert_same_read(n, &fx, None, &props_uri(&route)).await;
        assert_ne!(r.status, StatusCode::OK, "[{n}] {}", r.text);
        assert!(!r.text.contains(PROP), "[{n}] {}", r.text);

        // The same under a reserved name, set up before the name is reserved. As long as `never`, so the lengths agree.
        let anon = fx.obj("arv");
        let anon_route = format!("{anon}/{{id}}:seal");
        fx.put(&fx.id.alice, &anon, json!({"k": "v"})).await;
        fx.verb(&anon_route, closed()).await;
        owned_by_anonymous(n, &fx, &anon_route);
        fx.put(&fx.id.bob, &format!("{anon}/1"), json!({PROP: "555"})).await;
        assert_no_content(n, &send(&fx.imp, "DELETE", &format!("/act/{anon}"), Some(&fx.id.alice), None).await);

        // A reserved name, which anyone but the remover finds no verb under.
        let (o, never) = (fx.obj("rsv"), fx.obj("nvr"));
        let route = format!("{o}/{{id}}:seal");
        fx.put(&fx.id.alice, &o, json!({"k": "v"})).await;
        fx.verb(&route, closed()).await;
        fx.put(&fx.id.bob, &format!("{o}/1"), json!({PROP: "555"})).await;
        assert_no_content(n, &send(&fx.imp, "DELETE", &format!("/act/{o}"), Some(&fx.id.alice), None).await);
        let st = fx.mounted(&format!("{}/{{id}}", fx.obj("vault")));
        let read = send(&st, "GET", &props_uri(&route), Some(&fx.id.alice), None).await;
        assert_eq!(read.status, StatusCode::OK, "[{n}] {}", read.text);
        let none = send(&st, "GET", &props_uri(&format!("{never}/{{id}}:seal")), Some(&fx.id.carol), None).await;
        assert_eq!(none.status, StatusCode::NOT_FOUND, "[{n}] control: {}", none.text);
        let carol = send(&st, "GET", &props_uri(&route), Some(&fx.id.carol), None).await;
        assert_eq!(wire(&carol, &o, "O"), wire(&none, &never, "O"), "[{n}]");
        assert_eq!(carol.headers, none.headers, "[{n}]");

        let none = send(&st, "GET", &props_uri(&format!("{never}/{{id}}:seal")), None, None).await;
        assert_eq!(none.status, StatusCode::NOT_FOUND, "[{n}] control: {}", none.text);
        let read = send(&st, "GET", &props_uri(&anon_route), None, None).await;
        assert_eq!(wire(&read, &anon, "O"), wire(&none, &never, "O"), "[{n}]");
        assert_eq!(read.headers, none.headers, "[{n}]");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn the_operator_may_open_the_rule_of_a_verb_at_root_scope() {
    // Its own database: the verb is at root scope and its rule covers the whole store.
    for b in backends_own_db().await {
        let n = b.name;
        let fx = Fx::new(b.store.clone(), Strict);
        let route = "{id}:x";
        let carol_before = Fx::declare_on(&fx.st, Some(&fx.id.carol), route, &[opened()]).await;
        fx.deploy(&fx.imp, &fx.id.alice, route).await;
        assert_ok(n, &Fx::declare_on(&fx.imp, Some(&fx.id.alice), route, &[closed()]).await);
        fx.put(&fx.id.bob, &fx.obj("o"), json!({PROP: "555"})).await;
        // The verb's own policy no longer admits the operator's write either.
        let body = Some(jsonb(json!({"write": [format!("sub:{}", fx.id.bob_sub)]})));
        assert_ok(n, &send(&fx.imp, "PUT", &policy_uri(route), Some(&fx.id.alice), body).await);
        assert_write_refused(n, &fx.delete_code(Some(&fx.id.alice), route).await, &[PROP]);

        let body = Some(jsonb(json!({"read": ["public"]})));
        let gate = send(&fx.st, "PUT", &policy_uri(route), Some(&fx.id.alice), body).await;
        assert_eq!(gate.json["restact_code"], json!("object-binding"), "[{n}] {}", gate.text);
        let tag = props_tag(&fx.st, &fx.id.alice, route).await;
        let r = declare_if(&fx.st, &fx.id.alice, route, &tag, &[]).await;
        assert_eq!(wire(&r, "", ""), wire(&gate, "", ""), "[{n}] not an opening");
        let r = fx.declare(route, &[opened()]).await;
        assert_eq!(wire(&r, "", ""), wire(&gate, "", ""), "[{n}] no tag");

        for carol in [
            Fx::declare_on(&fx.st, Some(&fx.id.carol), route, &[opened()]).await,
            declare_if(&fx.st, &fx.id.carol, route, &tag, &[opened()]).await,
        ] {
            assert_eq!(carol.status, StatusCode::FORBIDDEN, "[{n}] {}", carol.text);
            assert_eq!(wire(&carol, "", ""), wire(&carol_before, "", ""), "[{n}] no hint of the verb or the objects");
        }

        assert_no_content(n, &declare_if(&fx.st, &fx.id.alice, route, &tag, &[opened()]).await);
        assert_no_content(n, &fx.delete_code(Some(&fx.id.alice), route).await);
        assert!(fx.declared(route).is_none(), "[{n}] the verb is gone");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn the_rule_of_a_verb_whose_name_is_reserved_is_opened_by_who_may_remove_it() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::new(b.store.clone(), Strict);
        let (o, bare) = (fx.obj("o"), fx.obj("p"));
        let (route, bare_route) = (format!("{o}/{{id}}:seal"), format!("{bare}/{{id}}:seal"));
        let mut tag = None;
        // The last tag kept is that of `route`.
        for (object, route) in [(&bare, &bare_route), (&o, &route)] {
            fx.put(&fx.id.alice, object, json!({"k": "v"})).await;
            fx.deploy(&fx.st, &fx.id.alice, route).await;
            let r = fx.declare(route, &[closed()]).await;
            assert_ok(n, &r);
            tag = r.headers.get(header::ETAG).cloned();
        }
        let tag = tag.expect("an entity tag");
        fx.put(&fx.id.bob, &format!("{o}/1"), json!({PROP: "555"})).await;
        let st = fx.mounted(&format!("{}/{{id}}", fx.obj("vault")));
        let code = format!("/act/{}/code", enc(&route));
        assert_write_refused(n, &send(&st, "DELETE", &code, Some(&fx.id.alice), None).await, &[PROP]);

        let reserved = Fx::declare_on(&st, Some(&fx.id.alice), &route, &[closed()]).await;
        assert_eq!(reserved.status, StatusCode::FORBIDDEN, "[{n}] {}", reserved.text);
        assert!(reserved.text.contains("reserved"), "[{n}] {}", reserved.text);
        let before = fx.declared(&route);
        // The read of the stored verb waits for a blocking-read permit, as other property reads do.
        let mut busy = node_state(&fx.exec, &fx.st.store, &fx.st.coordinator, Strict, &fx.id.alice_sub);
        busy.secrets_mount = st.secrets_mount.clone();
        let wait = std::time::Duration::from_millis(10);
        busy.read_limiter = Arc::new(crate::read_limiter::ReadLimiter::new(Some(0), None, wait));
        let r = Fx::declare_on(&Arc::new(busy), Some(&fx.id.alice), &route, &[opened()]).await;
        assert_eq!(r.status, StatusCode::SERVICE_UNAVAILABLE, "[{n}] {}", r.text);
        for defs in [vec![], vec![opened(), json!({"name": "colour"})]] {
            let r = declare_if(&st, &fx.id.alice, &route, &tag, &defs).await;
            assert_eq!(wire(&r, "", ""), wire(&reserved, "", ""), "[{n}] not an opening");
        }
        for (label, r) in [
            ("no tag", Fx::declare_on(&st, Some(&fx.id.alice), &route, &[opened()]).await),
            ("any tag", declare_if(&st, &fx.id.alice, &route, &any_tag(), &[opened()]).await),
        ] {
            assert_eq!(wire(&r, "", ""), wire(&reserved, "", ""), "[{n}] {label}");
        }
        // Who may remove the verb reads its declarations; anyone else is answered as for no verb.
        let absent = format!("{}/{{id}}:seal", fx.obj("q"));
        let read = send(&st, "GET", &props_uri(&route), Some(&fx.id.alice), None).await;
        assert_eq!(read.status, StatusCode::OK, "[{n}] {}", read.text);
        assert_eq!(read.headers.get(header::ETAG), Some(&tag), "[{n}] the tag");
        let none = send(&st, "GET", &props_uri(&absent), Some(&fx.id.carol), None).await;
        assert_eq!(none.status, StatusCode::NOT_FOUND, "[{n}] control: {}", none.text);
        let carol = send(&st, "GET", &props_uri(&route), Some(&fx.id.carol), None).await;
        assert_eq!(wire(&carol, &fx.obj("o"), "O"), wire(&none, &fx.obj("q"), "O"), "[{n}]");

        // A caller who may not remove the verb, with and without the verb and the objects below.
        let carol = Fx::declare_on(&st, Some(&fx.id.carol), &route, &[opened()]).await;
        let other = Fx::declare_on(&st, Some(&fx.id.carol), &route, &[closed()]).await;
        assert_eq!(wire(&carol, "", ""), wire(&other, "", ""), "[{n}]");
        for (name, elsewhere) in [(fx.obj("p"), &bare_route), (fx.obj("q"), &absent)] {
            let r = Fx::declare_on(&st, Some(&fx.id.carol), elsewhere, &[opened()]).await;
            assert_eq!(wire(&r, &name, "O"), wire(&carol, &o, "O"), "[{n}] {elsewhere}");
        }
        assert_eq!(fx.declared(&route), before, "[{n}] unchanged");

        let stale = header::HeaderValue::from_static("\"stale\"");
        let r = declare_if(&st, &fx.id.alice, &route, &stale, &[opened()]).await;
        assert_eq!(r.status, StatusCode::PRECONDITION_FAILED, "[{n}] {}", r.text);
        let r = declare_if(&st, &fx.id.alice, &route, &tag, &[opened()]).await;
        assert_no_content(n, &r);
        assert!(r.headers.get(header::ETAG).is_some_and(|t| *t != tag && !t.is_empty()), "[{n}] the new entity tag");
        assert_no_content(n, &send(&st, "DELETE", &code, Some(&fx.id.alice), None).await);
        assert!(fx.declared(&route).is_none(), "[{n}] the verb is gone");
    }
}

/// The operator, who may open the rule, also reads what the opening write repeats.
#[tokio::test(flavor = "multi_thread")]
async fn the_root_operator_reads_the_declarations_it_may_open() {
    // Its own database: the verb is at root scope and its rule covers the whole store.
    for b in backends_own_db().await {
        let n = b.name;
        let fx = Fx::new(b.store.clone(), Strict);
        let (route, none) = ("{id}:x", "{id}:none");
        fx.deploy(&fx.imp, &fx.id.alice, route).await;
        assert_ok(n, &Fx::declare_on(&fx.imp, Some(&fx.id.alice), route, &[closed()]).await);
        fx.put(&fx.id.bob, &fx.obj("o"), json!({PROP: "555"})).await;
        // Only the owner reads the verb, and bob, who is not the owner, operates this node.
        let body = Some(jsonb(json!({"read": ["owner"]})));
        assert_ok(n, &send(&fx.imp, "PUT", &policy_uri(route), Some(&fx.id.alice), body).await);
        let op = fx.operated_by(&fx.id.bob_sub, Strict);

        let control = send(&fx.st, "GET", &props_uri(route), Some(&fx.id.bob), None).await;
        assert_eq!(control.status, StatusCode::FORBIDDEN, "[{n}] control: {}", control.text);
        let read = send(&op, "GET", &props_uri(route), Some(&fx.id.bob), None).await;
        assert_eq!(read.status, StatusCode::OK, "[{n}] {}", read.text);
        let tag = read.headers.get(header::ETAG).cloned().expect("an entity tag");
        assert_eq!(tag, props_tag(&fx.st, &fx.id.alice, route).await, "[{n}] the owner's tag");

        for who in [Some(fx.id.carol.as_str()), None] {
            for route in [route, none] {
                let here = send(&op, "GET", &props_uri(route), who, None).await;
                let there = send(&fx.st, "GET", &props_uri(route), who, None).await;
                assert_ne!(here.status, StatusCode::OK, "[{n}] {}", here.text);
                assert_eq!(wire(&here, "", ""), wire(&there, "", ""), "[{n}] {route}");
            }
        }
        let gone = send(&op, "GET", &props_uri(none), Some(&fx.id.bob), None).await;
        assert_eq!(gone.status, StatusCode::NOT_FOUND, "[{n}] {}", gone.text);

        let body = Some(jsonb(json!({"read": ["public"]})));
        let gate = send(&op, "PUT", &policy_uri(route), Some(&fx.id.bob), body).await;
        assert_eq!(gate.json["restact_code"], json!("object-binding"), "[{n}] {}", gate.text);
        let r = Fx::declare_on(&op, Some(&fx.id.bob), route, &[opened()]).await;
        assert_eq!(wire(&r, "", ""), wire(&gate, "", ""), "[{n}] no tag");
        assert_no_content(n, &declare_if(&op, &fx.id.bob, route, &tag, &[opened()]).await);
        let code = format!("/act/{}/code", enc(route));
        assert_no_content(n, &send(&op, "DELETE", &code, Some(&fx.id.bob), None).await);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_body_prepared_before_a_name_was_closed_does_not_open_it() {
    // Its own database: the verb is at root scope and its rule covers the whole store.
    for b in backends_own_db().await {
        let n = b.name;
        let fx = Fx::new(b.store.clone(), Strict);
        let route = "{id}:x";
        let email = |read: &str| json!({"name": "email", "acl": {"read": [read]}});
        fx.deploy(&fx.imp, &fx.id.alice, route).await;
        assert_ok(n, &Fx::declare_on(&fx.imp, Some(&fx.id.alice), route, &[closed(), email("public")]).await);
        let o = fx.obj("o");
        fx.put(&fx.id.bob, &o, public_read(json!({PROP: "555", "email": "b@example.test"}))).await;
        let op = fx.operated_by(&fx.id.bob_sub, Strict);
        let seen = props_tag(&op, &fx.id.bob, route).await;
        let prepared = [opened(), email("public")];

        // The other operator closes a name before the prepared write arrives.
        assert_ok(n, &Fx::declare_on(&fx.imp, Some(&fx.id.alice), route, &[closed(), email("owner")]).await);
        let before = fx.declared(route);
        let body = Some(jsonb(json!({"read": ["public"]})));
        let gate = send(&op, "PUT", &policy_uri(route), Some(&fx.id.bob), body).await;
        assert_eq!(gate.json["restact_code"], json!("object-binding"), "[{n}] {}", gate.text);

        let r = declare_if(&op, &fx.id.bob, route, &seen, &prepared).await;
        assert_eq!(r.status, StatusCode::PRECONDITION_FAILED, "[{n}] {}", r.text);
        for (label, r) in [
            ("no tag", Fx::declare_on(&op, Some(&fx.id.bob), route, &prepared).await),
            ("any tag", declare_if(&op, &fx.id.bob, route, &any_tag(), &prepared).await),
        ] {
            assert_eq!(wire(&r, "", ""), wire(&gate, "", ""), "[{n}] {label}");
        }
        assert_eq!(fx.declared(route), before, "[{n}] unchanged");

        let current = props_tag(&op, &fx.id.bob, route).await;
        assert_no_content(n, &declare_if(&op, &fx.id.bob, route, &current, &[opened(), email("owner")]).await);
        let r = send(&fx.st, "GET", &format!("/act/{o}"), Some(&fx.id.carol), None).await;
        assert!(r.json.get(PROP).is_some() && r.json.get("email").is_none(), "[{n}] {}", r.text);
    }
}

/// A reserved name stored beside the rule declares nothing, so the opening write leaves it out.
#[tokio::test(flavor = "multi_thread")]
async fn an_opening_write_leaves_out_a_stored_reserved_name() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::new(b.store.clone(), Strict);
        let o = fx.obj("o");
        let route = stranded(&fx, &o, FORMS[0], closed()).await;
        fx.rewrite_record(&route, |v| {
            let defs = v["data_properties"].as_array_mut().expect("declarations");
            let mut reserved = defs[0].clone();
            reserved["name"] = json!("$x");
            defs.push(reserved);
        });
        let tag = props_tag(&fx.st, &fx.id.alice, &route).await;
        assert_no_content(n, &declare_if(&fx.st, &fx.id.alice, &route, &tag, &[opened()]).await);
        assert_no_content(n, &fx.delete_obj(&fx.id.alice, &o).await);
    }
}

// ---- reserved names -----------------------------------------------------

/// A reserved name in a stored declaration has no effect and cannot be declared again, so it keeps no rule.
#[tokio::test(flavor = "multi_thread")]
async fn a_reserved_name_in_a_stored_declaration_keeps_no_rule() {
    for b in backends() {
        let fx = Fx::new(b.store.clone(), Strict);
        for (i, name) in ["$x", "@x"].into_iter().enumerate() {
            for write in ["object delete", "props", "code delete"] {
                let n = format!("{} {name} {write}", b.name);
                let o = fx.obj(&format!("o{i}{}", write.replace(' ', "")));
                let route = fx.guarded(&o, FORMS[0], closed()).await;
                fx.rewrite_record(&route, |v| v["data_properties"][0]["name"] = json!(name));
                assert!(fx.declared(&route).is_some_and(|d| d.contains(name)), "[{n}] premise: the name is stored");
                match write {
                    "object delete" => assert_no_content(&n, &fx.delete_obj(&fx.id.alice, &o).await),
                    "props" => assert_ok(&n, &fx.declare(&route, &[]).await),
                    _ => assert_ok(&n, &fx.delete_code(Some(&fx.id.alice), &route).await),
                }
            }
        }
    }
}

// ---- a stored matcher the host does not know ------------------------------

/// Gives the first declaration of `route` the lists `acl`, past the write rules.
fn store_acl(fx: &Fx, route: &str, acl: Value) {
    fx.rewrite_record(route, |v| v["data_properties"][0]["acl"] = acl);
}

fn detail(r: &Resp) -> &str {
    r.json["detail"].as_str().unwrap_or_default()
}

/// `GET …/props` and the opening write judge one tag, also where a stored list holds an unknown matcher.
#[tokio::test(flavor = "multi_thread")]
async fn a_rule_with_an_unknown_reader_is_opened_with_the_tag_its_declarations_are_read_with() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::new(b.store.clone(), Strict);
        let o = fx.obj("reader");
        let route = stranded(&fx, &o, FORMS[0], closed()).await;
        store_acl(&fx, &route, json!({"read": ["rol:admin"]}));
        let shown = send(&fx.st, "GET", &props_uri(&route), Some(&fx.id.alice), None).await;
        assert!(shown.text.contains("rol:admin"), "[{n}] premise: the stored word is shown: {}", shown.text);
        let tag = shown.headers.get(header::ETAG).cloned().expect("an entity tag");
        assert_no_content(n, &declare_if(&fx.st, &fx.id.alice, &route, &tag, &[opened()]).await);
        assert_no_content(n, &fx.delete_obj(&fx.id.alice, &o).await);
    }
}

/// The opening write repeats the `write` list, so a matcher in it that no write may hold is named first.
#[tokio::test(flavor = "multi_thread")]
async fn a_refusal_names_a_stored_matcher_that_has_to_be_corrected_before_the_rule_is_opened() {
    let correct = "First, whoever may write the declarations has to correct each matcher this server does not accept, \
                   because a PUT that repeats it is refused: ";
    for b in backends() {
        let fx = Fx::new(b.store.clone(), Strict);
        for (i, word) in ["rol:admin", "role:"].into_iter().enumerate() {
            let n = format!("{} {word}", b.name);
            let o = fx.obj(&format!("writer{i}"));
            let route = fx.guarded(&o, FORMS[0], closed()).await;
            store_acl(&fx, &route, json!({"read": ["owner"], "write": ["owner", word]}));
            let before = fx.declared(&route);

            let named = format!("{correct}'{word}' in the write list of 'phone'");
            let r = fx.delete_code(Some(&fx.id.alice), &route).await;
            assert_write_refused(&n, &r, &[PROP]);
            assert!(detail(&r).contains(&format!("{named}. Then GET /act/<verb>/props")), "[{n}] {}", r.text);
            let r = fx.delete_obj(&fx.id.alice, &o).await;
            assert_cascade_refused(&n, &r, &[&route]);
            assert!(detail(&r).contains(&format!("{named} on '{route}'. On each verb")), "[{n}] {}", r.text);

            // The step the detail puts second is refused until the first is done.
            let repeated = json!({"name": PROP, "acl": {"read": ["public"], "write": ["owner", word]}});
            let r = fx.declare(&route, &[repeated]).await;
            assert_eq!(r.status, StatusCode::BAD_REQUEST, "[{n}] {}", r.text);
            assert_eq!(fx.declared(&route), before, "[{n}] unchanged");

            fx.declare_ok(&route, &[closed()]).await;
            let r = fx.delete_obj(&fx.id.alice, &o).await;
            assert_cascade_refused(&n, &r, &[&route]);
            assert!(!detail(&r).contains("has to correct"), "[{n}] corrected: {}", r.text);
            fx.declare_ok(&route, &[opened()]).await;
            assert_no_content(&n, &fx.delete_obj(&fx.id.alice, &o).await);
        }
    }
}

/// The refusal of a `props` write names no stored matcher: a `write` grant does not include reading the declarations.
#[tokio::test(flavor = "multi_thread")]
async fn a_refused_props_write_names_no_stored_matcher() {
    let want = "First, whoever may write the declarations has to correct each matcher this server does not accept, \
                because a PUT that repeats it is refused: the stored declarations hold at least one, which GET \
                /act/<verb>/props shows to whoever may read them. Then GET /act/<verb>/props";
    for b in backends() {
        let n = b.name;
        let fx = Fx::new(b.store.clone(), Implicit);
        let route = fx.guarded(&fx.obj("o"), FORMS[0], closed()).await;
        fx.rewrite_record(&route, |v| {
            let other = json!({"name": "colour", "acl": {"read": ["public"], "write": ["owner", "rol:admin"]}});
            v["data_properties"] = json!([closed(), other]);
        });
        let policy = jsonb(json!({"read": ["owner"], "write": [format!("sub:{}", fx.id.bob_sub)]}));
        assert_ok(n, &send(&fx.st, "PUT", &policy_uri(&route), Some(&fx.id.alice), Some(policy)).await);
        let shown = send(&fx.st, "GET", &props_uri(&route), Some(&fx.id.bob), None).await;
        assert_eq!(shown.status, StatusCode::FORBIDDEN, "[{n}] premise: bob reads no declaration: {}", shown.text);

        let before = fx.declared(&route);
        let r = Fx::declare_on(&fx.st, Some(&fx.id.bob), &route, &[]).await;
        assert_write_refused(n, &r, &[PROP]);
        assert!(!r.text.contains("rol:admin") && !r.text.contains("colour"), "[{n}] {}", r.text);
        assert!(detail(&r).contains(want), "[{n}] {}", r.text);
        assert_eq!(fx.declared(&route), before, "[{n}] unchanged");

        // A delete needs `manage`, which also sets who may read the declarations, so its refusal names the matcher.
        let r = fx.delete_code(Some(&fx.id.alice), &route).await;
        assert!(detail(&r).contains("'rol:admin' in the write list of 'colour'"), "[{n}] control: {}", r.text);
    }
}

/// An opening write replaces the `read` list of the name it opens and repeats every other list.
#[tokio::test(flavor = "multi_thread")]
async fn only_a_matcher_the_opening_write_repeats_is_named() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::new(b.store.clone(), Strict);
        let o = fx.obj("repeats");
        let route = fx.guarded(&o, FORMS[0], closed()).await;
        store_acl(&fx, &route, json!({"read": ["rol:admin"]}));
        let r = fx.delete_code(Some(&fx.id.alice), &route).await;
        assert_write_refused(n, &r, &[PROP]);
        assert!(!r.text.contains("rol:admin"), "[{n}] {}", r.text);

        fx.rewrite_record(&route, |v| {
            let other = json!({"name": "colour", "acl": {"read": ["public", "rol:a"], "write": ["rol:b"]}});
            v["data_properties"] = json!([closed(), other]);
        });
        let r = fx.delete_code(Some(&fx.id.alice), &route).await;
        let want = "is refused: 'rol:a' in the read list of 'colour' and 1 more. Then GET";
        assert!(detail(&r).contains(want), "[{n}] {}", r.text);
    }
}

/// With the bound object missing no other `props` write is taken, so the matcher is corrected once it is back.
#[tokio::test(flavor = "multi_thread")]
async fn an_unknown_writer_is_corrected_once_the_missing_object_is_back() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::new(b.store.clone(), Strict);
        let o = fx.obj("missing");
        let route = stranded(&fx, &o, FORMS[0], closed()).await;
        // A write that leaves the unknown word out changes more than the readers, whatever else the list holds.
        store_acl(&fx, &route, json!({"read": ["owner"], "write": ["owner", "rol:admin"]}));
        let before = fx.declared(&route);
        let tag = props_tag(&fx.st, &fx.id.alice, &route).await;
        for def in [opened(), closed()] {
            let r = declare_if(&fx.st, &fx.id.alice, &route, &tag, &[def]).await;
            assert_eq!(r.json["restact_code"], json!("object-binding"), "[{n}] {}", r.text);
            assert_eq!(fx.declared(&route), before, "[{n}] unchanged");
        }
        let r = fx.delete_obj(&fx.id.alice, &o).await;
        assert_cascade_refused(n, &r, &[&route]);
        let want = "Create the object again first. Then whoever may write the declarations has to correct";
        assert!(detail(&r).contains(want), "[{n}] {}", r.text);

        fx.put(&fx.id.alice, &o, json!({"k": "v"})).await;
        fx.declare_ok(&route, &[opened()]).await;
        assert_no_content(n, &fx.delete_obj(&fx.id.alice, &o).await);
    }
}

const RULE_IN_THE_WAY: &str = "Where another verb's rule refuses that correction, that rule has to be out of the way \
                               first, as described next. ";

/// Two verbs on one pattern: the one that stays is opened later, so its matcher is named too.
#[tokio::test(flavor = "multi_thread")]
async fn a_matcher_of_an_overlapped_rule_that_is_opened_later_is_named() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::new(b.store.clone(), Strict);
        // Beside a word the host knows the correction is taken at once; alone it is refused while the other rule stands.
        for (i, (write, at_once)) in
            [(json!(["owner", "rol:admin"]), true), (json!(["rol:admin"]), false)].into_iter().enumerate()
        {
            let n = format!("{n} {write}");
            let o = fx.obj(&format!("overlapped{i}"));
            let route = fx.guarded(&o, FORMS[0], closed()).await;
            let stays = format!("{o}/{{id}}:y");
            fx.also_declares(&fx.id.alice, &stays, closed()).await;
            store_acl(&fx, &stays, json!({"read": ["owner"], "write": write}));

            let r = fx.delete_obj(&fx.id.alice, &o).await;
            assert_cascade_refused(&n, &r, &[&route, &stays]);
            let named = format!("'rol:admin' in the write list of 'phone' on '{stays}'. ");
            assert!(detail(&r).contains(&format!("{named}{RULE_IN_THE_WAY}{SAME_LEVEL}")), "[{n}] {}", r.text);

            let r = fx.declare(&stays, &[closed()]).await;
            if at_once {
                assert_ok(&n, &r);
            } else {
                assert_eq!(r.status, StatusCode::CONFLICT, "[{n}] {}", r.text);
            }
            assert_no_content(&n, &fx.delete_code(Some(&fx.id.alice), &route).await);
            fx.declare_ok(&stays, &[closed()]).await;
            fx.declare_ok(&stays, &[opened()]).await;
            assert_no_content(&n, &fx.delete_obj(&fx.id.alice, &o).await);
        }
    }
}

/// Where only some names of a verb can be opened, that write repeats the `read` lists of the others.
#[tokio::test(flavor = "multi_thread")]
async fn a_reader_of_a_name_that_stays_closed_is_named() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::new(b.store.clone(), Strict);
        let o = fx.obj("partly");
        let route = fx.guarded(&o, FORMS[0], closed()).await;
        fx.also_declares(&fx.id.alice, &format!("{o}/{{id}}:y"), closed()).await;
        fx.rewrite_record(&route, |v| {
            let phone = json!({"name": PROP, "acl": {"read": ["owner", "rol:a"]}});
            let email = json!({"name": "email", "acl": {"read": ["owner", "rol:b"]}});
            v["data_properties"] = json!([phone, email]);
        });
        let r = fx.delete_obj(&fx.id.alice, &o).await;
        assert_eq!(r.status, StatusCode::CONFLICT, "[{n}] {}", r.text);
        let named = format!("is refused: 'rol:a' in the read list of 'phone' on '{route}'. ");
        let want = format!("{named}{RULE_IN_THE_WAY}Where opening a rule");
        assert!(detail(&r).contains(&want), "[{n}] {}", r.text);
    }
}

const NO_OTHER_WRITE: &str = "Where this server takes no such write, because the verb's name is reserved or its path \
                              begins with {…} under strict object binding, the operator has to change that setting \
                              first; once the stored objects are deleted, no rule has to be opened. Then GET";

/// A verb at root scope takes no other write of its declarations under strict binding, nor does one of a reserved name.
#[tokio::test(flavor = "multi_thread")]
async fn a_matcher_that_no_write_can_correct_gets_a_step_that_works() {
    // Its own database: one verb is at root scope and its rule covers the whole store.
    for b in backends_own_db().await {
        let n = b.name;
        let fx = Fx::new(b.store.clone(), Strict);
        let acl = json!({"read": ["owner"], "write": ["owner", "rol:admin"]});

        let o = fx.obj("o");
        let route = fx.guarded(&o, FORMS[0], closed()).await;
        store_acl(&fx, &route, acl.clone());
        let r = fx.delete_code(Some(&fx.id.alice), &route).await;
        assert!(detail(&r).contains("has to correct"), "[{n}] control: {}", r.text);
        assert!(!detail(&r).contains("takes no such write"), "[{n}] control: {}", r.text);

        let sealed = format!("{o}/{{id}}:seal");
        fx.verb(&sealed, json!({"name": "email", "acl": {"read": ["owner"]}})).await;
        store_acl(&fx, &sealed, acl.clone());
        let st = fx.mounted(&format!("{}/{{id}}", fx.obj("vault")));
        let r = send(&st, "DELETE", &format!("/act/{}/code", enc(&sealed)), Some(&fx.id.alice), None).await;
        assert!(detail(&r).contains(NO_OTHER_WRITE), "[{n}] reserved: {}", r.text);

        let root = "{id}:x";
        fx.deploy(&fx.imp, &fx.id.alice, root).await;
        assert_ok(n, &Fx::declare_on(&fx.imp, Some(&fx.id.alice), root, &[closed()]).await);
        fx.put(&fx.id.bob, &fx.obj("p"), json!({PROP: "555"})).await;
        store_acl(&fx, root, acl);
        let r = fx.delete_code(Some(&fx.id.alice), root).await;
        assert!(detail(&r).contains(NO_OTHER_WRITE), "[{n}] root scope: {}", r.text);
        let r = fx.declare(root, &[closed()]).await;
        assert_eq!(r.json["restact_code"], json!("object-binding"), "[{n}] {}", r.text);
    }
}

/// The step for two overlapping verbs begins with a code delete, which needs the bound object.
#[tokio::test(flavor = "multi_thread")]
async fn two_overlapping_verbs_of_a_missing_object_need_it_again_first() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::new(b.store.clone(), Strict);
        let o = fx.obj("both");
        let route = fx.guarded(&o, FORMS[0], closed()).await;
        let stays = format!("{o}/{{id}}:y");
        fx.also_declares(&fx.id.alice, &stays, closed()).await;
        assert_no_content(n, &send(&fx.imp, "DELETE", &format!("/act/{o}"), Some(&fx.id.alice), None).await);

        let gone = fx.delete_code(Some(&fx.id.alice), &route).await;
        assert_eq!(gone.json["restact_code"], json!("object-binding"), "[{n}] {}", gone.text);
        let r = fx.delete_obj(&fx.id.alice, &o).await;
        assert_cascade_refused(n, &r, &[&route, &stays]);
        let want = format!("Create the object again first. {SAME_LEVEL}");
        assert!(detail(&r).contains(&want), "[{n}] {}", r.text);
    }
}

// ---- the texts ----------------------------------------------------------

#[tokio::test(flavor = "multi_thread")]
async fn a_refused_verb_write_says_the_way_on_for_one_and_for_many_names() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::new(b.store.clone(), Strict);
        let not_retryable = "This is not retryable: resubmitting the request unchanged will not succeed.";

        let o = fx.obj("one");
        let route = fx.guarded(&o, FORMS[0], closed()).await;
        let way = "First GET /act/<verb>/props and PUT that list back with its ETag as If-Match, changing only this \
                   rule to scope instance and read [\"public\"] and leaving every other name and field as it is, because \
                   a PUT replaces the whole list; everyone who may read an object can then read a value it holds under \
                   that name.";
        let r = fx.delete_code(Some(&fx.id.alice), &route).await;
        let want = format!(
            "the verb was not removed: its data property 'phone' is shared or not readable by public, and objects its \
             rule may cover are stored. {way} Then delete the verb's code. {not_retryable}"
        );
        assert_eq!(r.json["detail"], json!(want), "[{n}] {}", r.text);
        let r = fx.declare(&route, &[]).await;
        let want = format!(
            "nothing was stored: the write leaves out 'phone', which is shared or not readable by public, and objects \
             its rule may cover are stored. {way} Then repeat the write. {not_retryable}"
        );
        assert_eq!(r.json["detail"], json!(want), "[{n}] {}", r.text);

        let o = fx.obj("many");
        let route = fx.guarded(&o, FORMS[0], closed()).await;
        fx.declare_ok(&route, &[closed(), json!({"name": "email", "acl": {"read": ["owner"]}})]).await;
        let way = "First GET /act/<verb>/props and PUT that list back with its ETag as If-Match, changing only these \
                   rules to scope instance and read [\"public\"] and leaving every other name and field as it is, because \
                   a PUT replaces the whole list; everyone who may read an object can then read a value it holds under \
                   those names.";
        let r = fx.delete_code(Some(&fx.id.alice), &route).await;
        let want = format!(
            "the verb was not removed: its data properties 'email', 'phone' are shared or not readable by public, and \
             objects their rules may cover are stored. {way} Then delete the verb's code. {not_retryable}"
        );
        assert_eq!(r.json["detail"], json!(want), "[{n}] {}", r.text);
        let r = fx.declare(&route, &[]).await;
        let want = format!(
            "nothing was stored: the write leaves out 'email', 'phone', which are shared or not readable by public, \
             and objects their rules may cover are stored. {way} Then repeat the write. {not_retryable}"
        );
        assert_eq!(r.json["detail"], json!(want), "[{n}] {}", r.text);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_refused_object_delete_says_who_can_read_once_the_rule_is_open() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::new(b.store.clone(), Strict);
        let o = fx.obj("text");
        let route = fx.guarded(&o, FORMS[0], closed()).await;
        let r = fx.delete_obj(&fx.id.alice, &o).await;
        let want = format!(
            "object '{o}' was not deleted: objects are stored below it, and 1 verb that would be removed with it \
             declares a data property that is shared or not readable by public, '{route}' first. This is not \
             retryable: resubmitting the request unchanged will not succeed. On each verb in restact_blocking_verbs, \
             GET /act/<verb>/props and PUT that list back with its ETag as If-Match, changing only each such property \
             to scope instance and read [\"public\"] and leaving every other name and field as it is, because a PUT \
             replaces the whole list; everyone who may read an object can then read a value it holds under that name. \
             Then delete the object."
        );
        assert_eq!(r.json["detail"], json!(want), "[{n}] {}", r.text);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_refusal_names_sixteen_properties_and_counts_the_rest() {
    let fx = Fx::new(Arc::new(MemStore::new()), Strict);
    let o = fx.obj("o");
    let route = format!("{o}/{{id}}:x");
    fx.put(&fx.id.alice, &o, json!({"k": "v"})).await;
    fx.deploy(&fx.st, &fx.id.alice, &route).await;
    let defs: Vec<Value> = (0..20).map(|i| json!({"name": format!("p{i:02}"), "acl": {"read": ["owner"]}})).collect();
    fx.declare_ok(&route, &defs).await;
    fx.put(&fx.id.bob, &format!("{o}/1"), json!({})).await;

    let listed = (0..16).map(|i| format!("'p{i:02}'")).collect::<Vec<_>>().join(", ");
    let listed = format!("{listed} and 4 more");
    for r in [fx.delete_code(Some(&fx.id.alice), &route).await, fx.declare(&route, &[]).await] {
        assert_eq!(r.status, StatusCode::CONFLICT, "{}", r.text);
        let detail = r.json["detail"].as_str().unwrap_or_default();
        assert!(detail.contains(&listed) && !detail.contains("'p16'"), "{detail}");
    }
}

// ---- two nodes ----------------------------------------------------------

/// A host with several nodes reads a staying verb's record once, however many names both declare.
#[tokio::test(flavor = "multi_thread")]
async fn a_staying_verb_is_read_once_for_all_its_names() {
    let store = FaultStore::new(Arc::new(MemStore::new()));
    let coord = Arc::new(SpanningCoord(InProcessCoordinator::new(store.clone()).expect("coordinator")));
    let fx = Fx::over(store.clone(), coord, Implicit, Ids::new());
    let named = |count: usize, read: &str| -> Vec<Value> {
        (0..count).map(|i| json!({"name": format!("p{i}"), "acl": {"read": [read]}})).collect()
    };
    let mut reads = Vec::new();
    for count in [1, 6] {
        let o = fx.obj(&format!("n{count}"));
        let route = fx.guarded(&o, "/1:x", closed()).await;
        fx.rewrite_record(&route, |v| v["data_properties"] = json!(named(count, "owner")));
        for (verb, read) in [("y", "role:staff"), ("z", "role:admin")] {
            let staying = format!("{o}/{{id}}:{verb}");
            fx.also_declares(&fx.id.bob, &staying, closed()).await;
            fx.rewrite_record(&staying, |v| v["data_properties"] = json!(named(count, read)));
        }
        let before = store.deployment_reads();
        let r = fx.delete_code(Some(&fx.id.alice), &route).await;
        assert_eq!(r.status, StatusCode::CONFLICT, "{}", r.text);
        reads.push(store.deployment_reads() - before);
    }
    assert_eq!(reads[0], reads[1], "record reads for one name and for six");
}

/// Node B is built before node A deploys and hears nothing, so it decides on the stored records.
#[cfg(feature = "postgres")]
#[tokio::test(flavor = "multi_thread")]
async fn a_node_that_has_not_loaded_the_verb_refuses_the_same() {
    use crate::pg::test_support as ts;
    let url = match std::env::var("RESTACT_DATABASE_URL") {
        Ok(u) if !u.is_empty() => u,
        _ => {
            assert!(
                std::env::var("RESTACT_TEST_REQUIRE_PG").is_err(),
                "RESTACT_TEST_REQUIRE_PG is set but RESTACT_DATABASE_URL is not"
            );
            eprintln!("SKIP two-node leg: RESTACT_DATABASE_URL unset");
            return;
        }
    };
    let _shared = crate::tests::grants_tests::PG_SHARED.read().unwrap_or_else(|e| e.into_inner());
    let mut budget = ts::reserve(2 * ts::POOLS_WEIGHT);
    let one = ts::connect_in(budget.split(ts::POOLS_WEIGHT), &url).expect("node A");
    let two = ts::connect_in(budget, &url).expect("node B");
    let ids = Ids::new();
    let a = Fx::over(one.store.clone(), one.coordinator.clone(), Strict, ids.clone());
    let b = Fx::over(two.store.clone(), two.coordinator.clone(), Strict, ids);

    for (i, write) in ["object delete", "props", "code delete"].into_iter().enumerate() {
        let o = a.obj(&format!("o{i}"));
        let route = a.guarded(&o, FORMS[0], closed()).await;
        assert!(b.st.exec.verb_props(&route).is_none(), "[{write}] premise: B has not loaded the verb");
        let before = a.declared(&route);
        match write {
            "object delete" => {
                let r = b.delete_obj(&b.id.alice, &o).await;
                assert_cascade_refused(write, &r, &[&route]);
            }
            "props" => assert_write_refused(write, &b.declare(&route, &[]).await, &[PROP]),
            _ => assert_write_refused(write, &b.delete_code(Some(&b.id.alice), &route).await, &[PROP]),
        }
        assert!(a.stored(&o), "[{write}] the object stands");
        assert_eq!(a.declared(&route), before, "[{write}] the verb and its rule stand");
    }

    // A rule another verb keeps is read from the store too.
    let o = a.obj("kept");
    let route = a.guarded(&o, FORMS[0], closed()).await;
    a.also_declares(&a.id.bob, &format!("{o}/{{id}}:y"), closed()).await;
    assert_no_content("kept", &b.delete_code(Some(&b.id.alice), &route).await);

    // So is a staying rule with other readers, which keeps nothing.
    let o = a.obj("differs");
    let route = a.guarded(&o, FORMS[0], closed()).await;
    a.also_declares(&a.id.bob, &format!("{o}/{{id}}:y"), read_by(&["owner", "role:staff"])).await;
    assert_write_refused("differs", &b.delete_code(Some(&b.id.alice), &route).await, &[PROP]);
}
