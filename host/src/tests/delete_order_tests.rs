//! The steps of an object delete run in this order under strict binding: the object's row, then the stored
//! verbs, then the registry entries.
//!
//! Every case loops [`backends`]: Mem, Fs and, under `--features postgres` with `RESTACT_DATABASE_URL`, a
//! scratch PostgreSQL database.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use serde_json::{json, Value};
use tower::ServiceExt;

use crate::app_state::AppState;
use crate::coordinator::{Coordinator, InProcessCoordinator};
use crate::policy::ObjectBinding;
use crate::store::{FsStore, MemStore, Store};
use crate::tests::fault_store_tests::{FaultStore, Park};
use crate::tests::grants_tests::{token, uniq, Resp, SECRET};
use crate::wasm_exec::{StoreRole, WasmtimeExecutor};

#[path = "delete_order_shared_step_tests.rs"]
mod shared_step;

struct Backend {
    name: &'static str,
    store: Arc<dyn Store>,
    _dir: Option<tempfile::TempDir>,
    #[cfg(feature = "postgres")]
    _own: Option<crate::pg::test_support::DropScratch>,
}

async fn backends() -> Vec<Backend> {
    let dir = tempfile::tempdir().expect("tempdir");
    let fs = FsStore::open(dir.path()).expect("open FsStore");
    #[cfg_attr(not(feature = "postgres"), allow(unused_mut))]
    let mut v = vec![
        Backend {
            name: "mem",
            store: Arc::new(MemStore::new()),
            _dir: None,
            #[cfg(feature = "postgres")]
            _own: None,
        },
        Backend {
            name: "fs",
            store: Arc::new(fs),
            _dir: Some(dir),
            #[cfg(feature = "postgres")]
            _own: None,
        },
    ];
    #[cfg(feature = "postgres")]
    match std::env::var("RESTACT_DATABASE_URL") {
        Ok(url) if !url.is_empty() => {
            use crate::pg::test_support as ts;
            let mut all = ts::reserve(ts::POOLS_WEIGHT + 2);
            let (drop_unit, admin_unit) = (all.split(1), all.split(1));
            let (own_url, own) = {
                let _admin = ts::scope(admin_unit);
                ts::scratch_database(&url, "pg_delete_order_", drop_unit).await
            };
            let pg = ts::connect_in(all, &own_url).expect("connect the PostgreSQL test backend");
            v.push(Backend { name: "postgres", store: pg.store, _dir: None, _own: Some(own) });
        }
        _ => {
            assert!(std::env::var("RESTACT_TEST_REQUIRE_PG").is_err(), "RESTACT_DATABASE_URL is not set");
            eprintln!("SKIP postgres leg: RESTACT_DATABASE_URL unset");
        }
    }
    v
}

#[derive(Clone)]
struct Who {
    alice: String,
    bob: String,
    carol: String,
}

struct Fx {
    st: Arc<AppState>,
    imp: Arc<AppState>,
    exec: Arc<WasmtimeExecutor>,
    fault: Arc<FaultStore>,
    who: Who,
    root: String,
}

fn state(
    exec: &Arc<WasmtimeExecutor>,
    store: &Arc<dyn Store>,
    coord: &Arc<dyn Coordinator>,
    binding: ObjectBinding,
) -> Arc<AppState> {
    let st = crate::tests::http_tests::mk_state_bound(exec.clone(), Some(SECRET.to_vec()), Default::default(), binding);
    let mut st = Arc::try_unwrap(st).unwrap_or_else(|_| panic!("state already shared"));
    st.store = store.clone();
    st.coordinator = coord.clone();
    st.policy_inheritance = true;
    st.events_enabled = true;
    Arc::new(st)
}

/// A node over `fault`: its own executor (which loads the registry from the store), coordinator and states.
fn node(fault: &Arc<FaultStore>) -> (Arc<AppState>, Arc<AppState>, Arc<WasmtimeExecutor>) {
    node_with(fault, |_| {})
}

/// As [`node`], with the executor adjusted by `tweak`.
fn node_with(
    fault: &Arc<FaultStore>,
    tweak: impl FnOnce(&mut WasmtimeExecutor),
) -> (Arc<AppState>, Arc<AppState>, Arc<WasmtimeExecutor>) {
    let coord: Arc<dyn Coordinator> = Arc::new(InProcessCoordinator::new(fault.clone()).expect("coordinator"));
    node_over(fault, coord, tweak)
}

/// As [`node_with`], under `coord`.
fn node_over(
    fault: &Arc<FaultStore>,
    coord: Arc<dyn Coordinator>,
    tweak: impl FnOnce(&mut WasmtimeExecutor),
) -> (Arc<AppState>, Arc<AppState>, Arc<WasmtimeExecutor>) {
    let store: Arc<dyn Store> = fault.clone();
    let quotas = Arc::new(crate::quota::Quotas::from_env());
    let mut exec =
        WasmtimeExecutor::with_backends(store.clone(), coord.clone(), quotas, StoreRole::Server).expect("executor");
    exec.set_events_enabled(true);
    exec.set_policy_inheritance(true);
    exec.set_object_binding(ObjectBinding::Strict);
    tweak(&mut exec);
    let exec = Arc::new(exec);
    let st = state(&exec, &store, &coord, ObjectBinding::Strict);
    let imp = state(&exec, &store, &coord, ObjectBinding::Implicit);
    (st, imp, exec)
}

/// A verb that answers `{}`. The input is written past the result, which the shared fixture would overwrite.
fn answering_component() -> Vec<u8> {
    let export = crate::tests::link_at_deploy_tests::INVOKE_EXPORT;
    let answering = export
        .replacen(
            r#"(memory (export "memory") 1)"#,
            r#"(memory (export "memory") 1)
    (data (i32.const 0) "\00\00\00\00\10\00\00\00\02\00\00\00\00\00\00\00{}")"#,
            1,
        )
        .replacen(
            r#"(param i32 i32 i32 i32) (result i32) i32.const 0)"#,
            r#"(param i32 i32 i32 i32) (result i32) i32.const 1024)"#,
            1,
        );
    wat::parse_str(format!("(component {answering})")).expect("fixture is valid WAT")
}

fn enc(route: &str) -> String {
    route.replace('{', "%7B").replace('}', "%7D")
}

async fn send(st: &Arc<AppState>, method: &str, uri: &str, tok: &str, body: Option<(&str, Vec<u8>)>) -> Resp {
    send_with(st, method, uri, Some(tok), &[], body).await
}

async fn send_with(
    st: &Arc<AppState>,
    method: &str,
    uri: &str,
    tok: Option<&str>,
    headers: &[(&str, &str)],
    body: Option<(&str, Vec<u8>)>,
) -> Resp {
    let mut b = Request::builder().method(method).uri(uri);
    if let Some(tok) = tok {
        b = b.header(header::AUTHORIZATION, format!("Bearer {tok}"));
    }
    for (name, value) in headers {
        b = b.header(*name, *value);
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

fn body_json(v: &Value) -> Option<(&'static str, Vec<u8>)> {
    Some(("application/json", v.to_string().into_bytes()))
}

impl Fx {
    fn new(store: Arc<dyn Store>) -> Fx {
        let fault = FaultStore::new(store);
        let (st, imp, exec) = node(&fault);
        let tag: String = uniq("do").chars().filter(char::is_ascii_alphanumeric).collect::<String>().to_lowercase();
        let who = Who { alice: token(&uniq("alice")), bob: token(&uniq("bob")), carol: token(&uniq("carol")) };
        Fx { st, imp, exec, fault, who, root: tag }
    }

    /// The same store and callers, served by a new node.
    fn restart(&self) -> Fx {
        let (st, imp, exec) = node(&self.fault);
        Fx { st, imp, exec, fault: self.fault.clone(), who: self.who.clone(), root: self.root.clone() }
    }

    async fn put(&self, tok: &str, path: &str, body: Value) {
        let r = send(&self.st, "PUT", &format!("/act/{}", enc(path)), tok, body_json(&body)).await;
        assert!(r.status.is_success(), "setup PUT {path}: {} {}", r.status, r.text);
    }

    async fn get(&self, tok: &str, path: &str) -> Resp {
        send(&self.st, "GET", &format!("/act/{}", enc(path)), tok, None).await
    }

    /// The members another caller is answered for `path`, `None` on a `404`.
    async fn members(&self, path: &str) -> Option<Vec<String>> {
        let r = self.get(&self.who.carol, path).await;
        if r.status == StatusCode::NOT_FOUND {
            return None;
        }
        assert_eq!(r.status, StatusCode::OK, "GET {path}: {}", r.text);
        let mut keys: Vec<String> = r.json.as_object().expect("an object body").keys().cloned().collect();
        keys.sort();
        Some(keys)
    }

    async fn delete(&self, path: &str) -> Resp {
        send(&self.st, "DELETE", &format!("/act/{}", enc(path)), &self.who.alice, None).await
    }

    async fn delete_verb(&self, route: &str) -> Resp {
        send(&self.st, "DELETE", &format!("/act/{}/code", enc(route)), &self.who.alice, None).await
    }

    /// Deploy at `route` and declare `member` on it, readable by the owner only.
    async fn verb(&self, route: &str, member: &str) {
        let uri = format!("/act/modules?verb={}&kind=action", enc(route));
        let r = send(&self.st, "POST", &uri, &self.who.alice, Some(("application/wasm", answering_component()))).await;
        assert_eq!(r.status, StatusCode::CREATED, "setup deploy {route}: {}", r.text);
        let props = json!({"dataProperties": [{"name": member, "acl": {"read": ["owner"]}}]});
        let uri = format!("/act/{}/props", enc(route));
        let r = send(&self.st, "PUT", &uri, &self.who.alice, body_json(&props)).await;
        assert!(r.status.is_success(), "setup props {route}: {} {}", r.status, r.text);
    }

    /// Declare `member` on `route` readable by every reader of the object, which leaves no closed rule.
    async fn open(&self, route: &str, member: &str) {
        let props = json!({"dataProperties": [{"name": member, "scope": "instance", "acl": {"read": ["public"]}}]});
        let uri = format!("/act/{}/props", enc(route));
        let r = send(&self.st, "PUT", &uri, &self.who.alice, body_json(&props)).await;
        assert!(r.status.is_success(), "setup open {route}: {} {}", r.status, r.text);
    }

    fn stored(&self, route: &str) -> bool {
        self.st.store.deployment(route).expect("deployment read").is_some()
    }

    fn exists(&self, path: &str) -> bool {
        !self.st.store.get_attrs(path).expect("object read").is_empty()
    }

    /// Whether this node's registry still declares `member` for the verb at `route`.
    async fn declares(&self, route: &str, member: &str) -> bool {
        let r = send(&self.st, "GET", &format!("/act/{}/props", enc(route)), &self.who.alice, None).await;
        r.status == StatusCode::OK && r.text.contains(&format!("\"{member}\""))
    }

    async fn served(&self, route: &str) -> StatusCode {
        self.served_to(&self.who.alice, route).await
    }

    async fn served_to(&self, tok: &str, route: &str) -> StatusCode {
        let uri = format!("/act/{}", enc(route));
        let call = send(&self.st, "POST", &uri, tok, body_json(&json!({})));
        tokio::time::timeout(Duration::from_secs(10), call).await.expect("the call returns").status
    }

    /// An object of alice's with two verbs, each declaring one of its members.
    async fn fixture(&self) -> Object {
        let path = format!("{}/o", self.root);
        let mut body = content();
        body["$policy"] = json!({"read": ["public"], "write": ["owner"], "delete": ["owner"]});
        self.put(&self.who.alice, &path, body).await;
        let verbs = [(format!("{path}:first"), "secret"), (format!("{path}:second"), "other")];
        for (route, member) in &verbs {
            self.verb(route, member).await;
        }
        let before = self.members(&path).await.expect("premise: the object is read");
        assert!(before.iter().any(|m| m == "k"), "premise: {before:?}");
        assert!(!before.iter().any(|m| m == "secret" || m == "other"), "premise: {before:?}");
        Object { path, verbs, before }
    }

    /// The object, its verbs and their declarations are all there, and the member set is unchanged.
    async fn assert_whole(&self, n: &str, o: &Object) {
        let mut wrong = Vec::new();
        if !self.exists(&o.path) {
            wrong.push("the object is not stored".to_string());
        }
        for (route, member) in &o.verbs {
            if !self.stored(route) {
                wrong.push(format!("{route} is not stored"));
            }
            if !self.declares(route, member).await {
                wrong.push(format!("{route} does not declare {member} in the registry"));
            }
        }
        let now = self.members(&o.path).await;
        if now.as_ref() != Some(&o.before) {
            wrong.push(format!("the member set is unchanged: before {:?}, now {now:?}", o.before));
        }
        assert!(wrong.is_empty(), "[{n}] the steps of a delete run in this order: {wrong:#?}");
    }
}

struct Object {
    path: String,
    verbs: [(String, &'static str); 2],
    before: Vec<String>,
}

fn content() -> Value {
    json!({"k": "v", "secret": "s", "other": "t"})
}

fn reached(park: &Arc<Park>) -> bool {
    tokio::task::block_in_place(|| park.wait_reached(Duration::from_secs(10)))
}

fn spawn_delete(fx: &Fx, path: &str) -> tokio::task::JoinHandle<Resp> {
    let (st, tok, uri) = (fx.st.clone(), fx.who.alice.clone(), format!("/act/{}", enc(path)));
    tokio::spawn(async move { send(&st, "DELETE", &uri, &tok, None).await })
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn before_the_row_is_removed_the_verbs_and_declarations_are_in_place() {
    for b in backends().await {
        let n = b.name;
        let fx = Fx::new(b.store.clone());
        let o = fx.fixture().await;
        for (route, _) in &o.verbs {
            assert_eq!(fx.served(route).await, StatusCode::OK, "[{n}] premise: {route} answers");
        }
        let park = fx.fault.park_next_delete_attrs(&o.path);
        let delete = spawn_delete(&fx, &o.path);
        assert!(reached(&park), "[{n}] the delete reached the row removal");
        let mut wrong = Vec::new();
        for (route, member) in &o.verbs {
            let status = fx.served(route).await;
            if status != StatusCode::OK {
                wrong.push(format!("{route} answers {status}"));
            }
            if !fx.declares(route, member).await {
                wrong.push(format!("{route} does not declare {member} in the registry"));
            }
        }
        let now = fx.members(&o.path).await;
        if now.as_ref().is_some_and(|m| *m != o.before) {
            wrong.push(format!("the member set is unchanged: before {:?}, now {now:?}", o.before));
        }
        park.release();
        let r = delete.await.expect("delete task");
        assert!(wrong.is_empty(), "[{n}] the steps of a delete run in this order: {wrong:#?}");
        assert_eq!(r.status, StatusCode::NO_CONTENT, "[{n}] {}", r.text);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn after_the_row_is_removed_the_object_is_not_found() {
    for b in backends().await {
        let n = b.name;
        let fx = Fx::new(b.store.clone());
        let o = fx.fixture().await;
        let park = fx.fault.park_after_next_delete_attrs(&o.path);
        let delete = spawn_delete(&fx, &o.path);
        assert!(reached(&park), "[{n}] the delete passed the row removal");
        let now = fx.members(&o.path).await;
        park.release();
        let r = delete.await.expect("delete task");
        assert_eq!(now, None, "[{n}] the row is gone");
        assert_eq!(r.status, StatusCode::NO_CONTENT, "[{n}] {}", r.text);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_failed_row_removal_leaves_the_object_and_its_verbs_whole() {
    for b in backends().await {
        let n = b.name;
        let fx = Fx::new(b.store.clone());
        let o = fx.fixture().await;
        fx.fault.fail_delete_attrs(&o.path);
        let r = fx.delete(&o.path).await;
        assert_eq!(fx.fault.injected(), 1, "[{n}] the fault fired: {} {}", r.status, r.text);
        assert_eq!(r.status, StatusCode::SERVICE_UNAVAILABLE, "[{n}] {}", r.text);
        fx.assert_whole(n, &o).await;
        let fx = fx.restart();
        fx.assert_whole(&format!("{n}, after a restart"), &o).await;
        fx.fault.heal();
        let r = fx.delete(&o.path).await;
        assert_eq!(r.status, StatusCode::NO_CONTENT, "[{n}] the repeated delete: {}", r.text);
        assert!(!fx.exists(&o.path), "[{n}] the object is gone");
        for (route, _) in &o.verbs {
            assert!(!fx.stored(route), "[{n}] {route} is gone");
        }
    }
}

/// Fail the `nth` removal of a stored verb during the delete of the fixture object. Returns the node after a
/// restart, the object and the verbs still stored, having checked what is left on both nodes.
async fn delete_with_a_failed_verb_removal(n: &str, b: &Backend, nth: usize) -> (Fx, Object, Vec<String>) {
    let fx = Fx::new(b.store.clone());
    let o = fx.fixture().await;
    fx.fault.fail_delete_deployment_nth(nth);
    let r = fx.delete(&o.path).await;
    assert_eq!(fx.fault.injected(), 1, "[{n}] the fault fired: {} {}", r.status, r.text);
    assert_eq!(r.status, StatusCode::SERVICE_UNAVAILABLE, "[{n}] {}", r.text);
    let failed = fx.fault.failed_delete_route().expect("a refused route");
    assert!(
        !fx.exists(&o.path) && fx.members(&o.path).await.is_none(),
        "[{n}] the steps of a delete run in this order: the row goes before any stored verb"
    );
    let left: Vec<String> = o.verbs.iter().map(|(r, _)| r.clone()).filter(|r| fx.stored(r)).collect();
    assert!(left.contains(&failed), "[{n}] the refused verb is still stored: {failed} {left:?}");
    assert_eq!(left.len(), o.verbs.len() + 1 - nth, "[{n}] the delete stops at the refused verb: {left:?}");
    let restarted = fx.restart();
    for (node, name) in [(&fx, "same node"), (&restarted, "after a restart")] {
        for (route, member) in o.verbs.iter().filter(|(r, _)| left.contains(r)) {
            assert!(node.stored(route), "[{n}, {name}] {route} is stored");
            assert!(node.declares(route, member).await, "[{n}, {name}] {route} declares {member}");
        }
    }
    (restarted, o, left)
}

/// The owner removes each verb left while the object is absent. Strict binding answers `409` `object-binding`
/// (ADR-0030), so the removal goes through once the owner has created the object again and opened the read rules.
async fn assert_owner_removes(n: &str, fx: &Fx, o: &Object, left: &[String]) {
    for route in left {
        let r = fx.delete_verb(route).await;
        eprintln!("[{n}] DELETE {route}/code, object absent: {} {}", r.status, r.text);
        assert_eq!(r.status, StatusCode::CONFLICT, "[{n}] DELETE {route}/code: {}", r.text);
        assert_eq!(r.json["restact_code"], json!("object-binding"), "[{n}] {}", r.text);
        assert!(fx.stored(route), "[{n}] {route} is stored");
    }
    fx.put(&fx.who.alice, &o.path, json!({})).await;
    for (route, member) in o.verbs.iter().filter(|(r, _)| left.contains(r)) {
        fx.open(route, member).await;
    }
    for route in left {
        let r = fx.delete_verb(route).await;
        assert_eq!(r.status, StatusCode::NO_CONTENT, "[{n}] DELETE {route}/code: {}", r.text);
        assert!(!fx.stored(route), "[{n}] {route} is gone");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_failed_removal_of_the_first_verb_comes_after_the_row_removal() {
    for b in backends().await {
        let (fx, o, left) = delete_with_a_failed_verb_removal(b.name, &b, 1).await;
        assert_owner_removes(b.name, &fx, &o, &left).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_failed_removal_of_the_second_verb_comes_after_the_row_removal() {
    for b in backends().await {
        let (fx, o, left) = delete_with_a_failed_verb_removal(b.name, &b, 2).await;
        assert_owner_removes(b.name, &fx, &o, &left).await;
    }
}

/// Another principal writes the path again. No ancestry guard runs on these nodes, so the write creates the object,
/// and a third caller's member set follows the declarations still stored.
async fn assert_second_creation(n: &str, fx: &Fx, o: &Object, left: &[String]) {
    // The third caller reads the new object, which would be private without this.
    let mut body = content();
    body["$policy"] = json!({"read": ["public"]});
    let r = send(&fx.st, "PUT", &format!("/act/{}", enc(&o.path)), &fx.who.bob, body_json(&body)).await;
    assert_eq!(r.status, StatusCode::CREATED, "[{n}] second creation by another principal: {}", r.text);
    let seen = fx.members(&o.path).await.expect("the new object is read");
    assert!(seen.iter().any(|m| m == "k"), "[{n}] premise: {seen:?}");
    for (route, member) in o.verbs.iter().filter(|(r, _)| left.contains(r)) {
        assert!(!seen.iter().any(|m| m == member), "[{n}] the member set follows {route}'s {member}: {seen:?}");
    }
    for route in left {
        let r = fx.delete_verb(route).await;
        eprintln!("[{n}] DELETE {route}/code after that creation: {} {}", r.status, r.text);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_second_creation_after_a_failed_verb_removal_keeps_the_declarations() {
    for b in backends().await {
        let (fx, o, left) = delete_with_a_failed_verb_removal(b.name, &b, 1).await;
        assert_second_creation(b.name, &fx, &o, &left).await;
    }
}

/// An object removed under implicit binding, which leaves its verbs, then served strictly again.
async fn absent_object_with_verbs(b: &Backend) -> (Fx, Object, Vec<String>) {
    let fx = Fx::new(b.store.clone());
    let o = fx.fixture().await;
    let r = send(&fx.imp, "DELETE", &format!("/act/{}", enc(&o.path)), &fx.who.alice, None).await;
    assert_eq!(r.status, StatusCode::NO_CONTENT, "[{}] setup: {}", b.name, r.text);
    let left: Vec<String> = o.verbs.iter().map(|(r, _)| r.clone()).collect();
    assert!(!fx.exists(&o.path) && left.iter().all(|r| fx.stored(r)), "[{}] premise", b.name);
    (fx, o, left)
}

#[tokio::test(flavor = "multi_thread")]
async fn a_second_creation_beside_stored_verbs_keeps_the_declarations() {
    for b in backends().await {
        let (fx, o, left) = absent_object_with_verbs(&b).await;
        assert_second_creation(b.name, &fx, &o, &left).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn the_owner_removes_a_verb_whose_object_is_absent() {
    for b in backends().await {
        let (fx, o, left) = absent_object_with_verbs(&b).await;
        assert_owner_removes(b.name, &fx, &o, &left).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_successful_delete_publishes_on_delete_and_runs_the_hook_once() {
    let Some(runner) = crate::tests::anchored_definitions_tests::have_runner() else { return };
    for b in backends().await {
        let n = b.name;
        let fx = Fx::new(b.store.clone());
        crate::bootstrap::bootstrap_js_runner(&fx.st, &runner);
        fx.put(&fx.who.alice, &fx.root, json!({})).await;
        let hits = format!("{}/hits", fx.root);
        fx.put(&fx.who.alice, &hits, json!({"k": "v"})).await;
        // The hook counts its runs in one member.
        let hook = format!(
            r#"function invoke(i){{ var c; try {{ c = obj.getAt("{hits}", "runs") }} catch (e) {{}}
                var n = parseInt(String(c).replace(/[^0-9]/g, "")) || 0;
                obj.setAt("{hits}", "runs", String(n + 1)); return "ran"; }}"#
        );
        let uri = format!(
            "/act/modules?verb={}&kind=action&lang=text/javascript&wall_ms=30000",
            enc(&format!("{}/{{id}}:onDelete", fx.root))
        );
        let r = send(&fx.st, "POST", &uri, &fx.who.alice, Some(("text/javascript", hook.into_bytes()))).await;
        assert_eq!(r.status, StatusCode::CREATED, "[{n}] setup hook: {}", r.text);
        let o = fx.fixture().await;
        let r = fx.delete(&o.path).await;
        assert_eq!(r.status, StatusCode::NO_CONTENT, "[{n}] {}", r.text);
        let events = fx.exec.event_bus().subscribe(&o.path, 0).0.into_iter().filter(|e| e.name == "onDelete").count();
        assert_eq!(events, 1, "[{n}] one onDelete event");
        let counted = fx.get(&fx.who.alice, &hits).await;
        assert!(counted.json["runs"] == json!("1") || counted.json["runs"] == json!(1), "[{n}] {}", counted.text);
    }
}

// A DELETE of a path that holds no object, under strict binding, removes the verbs still anchored there when the
// caller may manage every one of them, and is otherwise answered `404`.

/// A verb of a fixture: its definition route, the route a call takes, and the member it declares.
struct Verb {
    route: String,
    call: String,
    member: &'static str,
}

/// `{path}:first`, and `:second` on the `{id}` pattern beneath `path`.
fn literal_and_pattern(path: &str) -> [Verb; 2] {
    [
        Verb { route: format!("{path}:first"), call: format!("{path}:first"), member: "secret" },
        Verb { route: format!("{path}/{{id}}:second"), call: format!("{path}/1:second"), member: "other" },
    ]
}

/// The shared-state keys of the two definitions of [`literal_and_pattern`].
fn shared_keys(path: &str) -> [String; 2] {
    [format!("@shared/{path}"), format!("@shared/{path}/{{id}}")]
}

impl Fx {
    /// Deploy `v` as `tok` through `st` with the upload options `options`, and declare its member.
    async fn deploy(&self, st: &Arc<AppState>, tok: &str, v: &Verb, options: &str) {
        let uri = format!("/act/modules?verb={}&kind=action{options}", enc(&v.route));
        let r = send(st, "POST", &uri, tok, Some(("application/wasm", answering_component()))).await;
        assert_eq!(r.status, StatusCode::CREATED, "setup deploy {}: {}", v.route, r.text);
        let props = json!({"dataProperties": [{"name": v.member, "acl": {"read": ["owner"]}}]});
        let uri = format!("/act/{}/props", enc(&v.route));
        let r = send(st, "PUT", &uri, tok, body_json(&props)).await;
        assert!(r.status.is_success(), "setup props {}: {} {}", v.route, r.status, r.text);
    }

    fn seed_shared(&self, key: &str) {
        let attrs: crate::store::Attrs = [("n".to_string(), json!(1))].into_iter().collect();
        self.st.store.put_attrs(key, &attrs).expect("seed shared state");
    }

    /// Delete `path` under implicit binding, which removes the object and leaves its verbs.
    async fn remove_object_only(&self, path: &str) {
        let r = send(&self.imp, "DELETE", &format!("/act/{}", enc(path)), &self.who.alice, None).await;
        assert_eq!(r.status, StatusCode::NO_CONTENT, "setup delete {path}: {}", r.text);
        assert!(!self.exists(path), "premise: {path} holds no object");
    }

    /// Every verb is stored, answers a call and, where alice's, declares its member on this node.
    async fn assert_present(&self, n: &str, verbs: &[Verb]) {
        for v in verbs {
            assert!(self.stored(&v.route), "[{n}] {} is stored", v.route);
            assert_eq!(self.served(&v.call).await, StatusCode::OK, "[{n}] {} answers", v.call);
            assert!(self.declares(&v.route, v.member).await, "[{n}] {} declares {}", v.route, v.member);
        }
    }

    /// No verb is stored, answers a call or declares its member on this node.
    async fn assert_gone(&self, n: &str, verbs: &[Verb]) {
        for v in verbs {
            assert!(!self.stored(&v.route), "[{n}] {} is not stored", v.route);
            assert_eq!(self.served(&v.call).await, StatusCode::NOT_FOUND, "[{n}] {} answers no call", v.call);
            assert!(!self.declares(&v.route, v.member).await, "[{n}] {} declares nothing", v.route);
        }
    }

    fn assert_shared(&self, n: &str, keys: &[String], there: bool) {
        for k in keys {
            assert_eq!(self.exists(k), there, "[{n}] shared state at {k} is present: {there}");
        }
    }
}

/// Alice's `{root}/o` with [`literal_and_pattern`] and their shared state, then the object removed.
async fn absent_with_anchored(b: &Backend, first_options: &str) -> (Fx, String, [Verb; 2]) {
    let fx = Fx::new(b.store.clone());
    let path = format!("{}/o", fx.root);
    fx.put(&fx.who.alice, &path, content()).await;
    let verbs = literal_and_pattern(&path);
    fx.deploy(&fx.st, &fx.who.alice, &verbs[0], first_options).await;
    fx.deploy(&fx.st, &fx.who.alice, &verbs[1], "").await;
    fx.remove_object_only(&path).await;
    for k in shared_keys(&path) {
        fx.seed_shared(&k);
    }
    fx.assert_present(b.name, &verbs).await;
    (fx, path, verbs)
}

/// As [`absent_with_anchored`], with the `{id}` verb deployed, and so managed, by bob.
async fn absent_with_two_owners(b: &Backend, first_options: &str) -> (Fx, String, [Verb; 2]) {
    let fx = Fx::new(b.store.clone());
    let path = format!("{}/o", fx.root);
    fx.put(&fx.who.alice, &path, content()).await;
    let verbs = literal_and_pattern(&path);
    fx.deploy(&fx.st, &fx.who.alice, &verbs[0], first_options).await;
    fx.deploy(&fx.imp, &fx.who.bob, &verbs[1], "").await;
    fx.remove_object_only(&path).await;
    for k in shared_keys(&path) {
        fx.seed_shared(&k);
    }
    assert_nothing_removed(b.name, &fx, &path, &verbs).await;
    (fx, path, verbs)
}

/// The verbs and shared state of a two-owner fixture are as they were.
async fn assert_nothing_removed(n: &str, fx: &Fx, path: &str, verbs: &[Verb]) {
    // Only a verb's owner may call it: alice the first, bob the second.
    for (v, tok) in verbs.iter().zip([&fx.who.alice, &fx.who.bob]) {
        assert!(fx.stored(&v.route), "[{n}] {} is stored", v.route);
        assert_eq!(fx.served_to(tok, &v.call).await, StatusCode::OK, "[{n}] {} answers", v.call);
    }
    fx.assert_shared(n, &shared_keys(path), true);
}

/// The first delete fails at the `nth` verb removal; the owner repeats it, on this node or a restarted one.
async fn repeat_after_a_failed_removal(b: &Backend, nth: usize, restart: bool) {
    let n = &format!("{}, removal {nth}, restart {restart}", b.name);
    let fx = Fx::new(b.store.clone());
    let path = format!("{}/o", fx.root);
    fx.put(&fx.who.alice, &path, content()).await;
    let verbs = literal_and_pattern(&path);
    for v in &verbs {
        fx.deploy(&fx.st, &fx.who.alice, v, "").await;
    }
    for k in shared_keys(&path) {
        fx.seed_shared(&k);
    }
    fx.assert_present(n, &verbs).await;
    fx.fault.fail_delete_deployment_nth(nth);
    let r = fx.delete(&path).await;
    assert_eq!(fx.fault.injected(), 1, "[{n}] the fault fired: {} {}", r.status, r.text);
    assert_eq!(r.status, StatusCode::SERVICE_UNAVAILABLE, "[{n}] {}", r.text);
    assert!(!fx.exists(&path), "[{n}] premise: the object is gone");
    let refused = fx.fault.failed_delete_route().expect("a refused route");
    assert!(fx.stored(&refused), "[{n}] premise: {refused} is left");

    let fx = if restart { fx.restart() } else { fx };
    let r = fx.delete(&path).await;
    assert_eq!(r.status, StatusCode::NO_CONTENT, "[{n}] the repeated delete: {}", r.text);
    fx.assert_gone(n, &verbs).await;
    fx.assert_shared(n, &shared_keys(&path), false);
    fx.restart().assert_gone(&format!("{n}, then restarted"), &verbs).await;
    let r = fx.delete(&path).await;
    assert_eq!(r.status, StatusCode::NOT_FOUND, "[{n}] a third delete: {}", r.text);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_repeated_delete_finishes_after_the_first_verb_removal_failed() {
    for b in backends().await {
        repeat_after_a_failed_removal(&b, 1, false).await;
        repeat_after_a_failed_removal(&b, 1, true).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_repeated_delete_finishes_after_the_second_verb_removal_failed() {
    for b in backends().await {
        repeat_after_a_failed_removal(&b, 2, false).await;
        repeat_after_a_failed_removal(&b, 2, true).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_repeated_delete_that_fails_again_can_be_repeated() {
    for b in backends().await {
        let n = b.name;
        let (fx, path, verbs) = absent_with_anchored(&b, "").await;
        fx.fault.fail_delete_deployment_nth(1);
        let r = fx.delete(&path).await;
        assert_eq!(r.status, StatusCode::SERVICE_UNAVAILABLE, "[{n}] the first removal is refused: {}", r.text);
        assert_eq!(fx.fault.injected(), 1, "[{n}] the fault fired");
        fx.assert_present(n, &verbs).await;
        fx.fault.fail_delete_deployment_nth(2);
        let r = fx.delete(&path).await;
        assert_eq!(r.status, StatusCode::SERVICE_UNAVAILABLE, "[{n}] the second removal is refused: {}", r.text);
        assert_eq!(fx.fault.injected(), 2, "[{n}] the second fault fired");
        let left = verbs.iter().filter(|v| fx.stored(&v.route)).count();
        assert_eq!(left, 1, "[{n}] one verb is left");
        let r = fx.delete(&path).await;
        assert_eq!(r.status, StatusCode::NO_CONTENT, "[{n}] {}", r.text);
        fx.assert_gone(n, &verbs).await;
        fx.assert_shared(n, &shared_keys(&path), false);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_delete_of_an_absent_object_removes_its_anchored_verbs() {
    let runner = crate::tests::anchored_definitions_tests::have_runner();
    for b in backends().await {
        let n = b.name;
        let fx = Fx::new(b.store.clone());
        fx.put(&fx.who.alice, &fx.root, json!({})).await;
        let hits = format!("{}/hits", fx.root);
        fx.put(&fx.who.alice, &hits, json!({"k": "v"})).await;
        if let Some(runner) = &runner {
            crate::bootstrap::bootstrap_js_runner(&fx.st, runner);
            let hook = format!(
                r#"function invoke(i){{ var c; try {{ c = obj.getAt("{hits}", "runs") }} catch (e) {{}}
                    var n = parseInt(String(c).replace(/[^0-9]/g, "")) || 0;
                    obj.setAt("{hits}", "runs", String(n + 1)); return "ran"; }}"#
            );
            let uri = format!(
                "/act/modules?verb={}&kind=action&lang=text/javascript&wall_ms=30000",
                enc(&format!("{}/{{id}}:onDelete", fx.root))
            );
            let r = send(&fx.st, "POST", &uri, &fx.who.alice, Some(("text/javascript", hook.into_bytes()))).await;
            assert_eq!(r.status, StatusCode::CREATED, "[{n}] setup hook: {}", r.text);
        }
        let path = format!("{}/o", fx.root);
        fx.put(&fx.who.alice, &path, content()).await;
        fx.put(&fx.who.alice, &format!("{path}/lit"), content()).await;
        let verbs = literal_and_pattern(&path);
        for v in &verbs {
            fx.deploy(&fx.st, &fx.who.alice, v, "").await;
            // A closed rule would keep the verb while `{path}/lit` is stored.
            fx.open(&v.route, v.member).await;
        }
        // Neither is anchored at the object: one on a deeper literal object, one on the parent's pattern.
        let elsewhere = [
            Verb { route: format!("{path}/lit:deep"), call: format!("{path}/lit:deep"), member: "deep" },
            Verb { route: format!("{}/{{id}}:up", fx.root), call: format!("{}/o:up", fx.root), member: "up" },
        ];
        for v in &elsewhere {
            fx.deploy(&fx.st, &fx.who.alice, v, "").await;
        }
        fx.remove_object_only(&path).await;
        for k in shared_keys(&path) {
            fx.seed_shared(&k);
        }
        fx.assert_present(n, &verbs).await;
        let on_delete =
            |fx: &Fx| fx.exec.event_bus().subscribe(&path, 0).0.into_iter().filter(|e| e.name == "onDelete").count();
        let events = on_delete(&fx);
        assert_eq!(events, 1, "[{n}] premise: the object's own delete published");
        let runs = fx.get(&fx.who.alice, &hits).await.json["runs"].clone();
        assert_eq!(!runs.is_null(), runner.is_some(), "[{n}] premise: the hook ran for the object's delete");

        let r = fx.delete(&path).await;
        assert_eq!(r.status, StatusCode::NO_CONTENT, "[{n}] {}", r.text);
        fx.assert_gone(n, &verbs).await;
        fx.assert_shared(n, &shared_keys(&path), false);
        fx.assert_present(&format!("{n}, anchored elsewhere"), &elsewhere).await;
        assert_eq!(on_delete(&fx), events, "[{n}] no object was deleted, so no onDelete event");
        let now = fx.get(&fx.who.alice, &hits).await.json["runs"].clone();
        assert_eq!(now, runs, "[{n}] no object was deleted, so the onDelete hook did not run");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_caller_who_manages_every_verb_of_an_absent_object_needs_nothing_else() {
    for b in backends().await {
        let n = b.name;
        let fx = Fx::new(b.store.clone());
        let path = format!("{}/o", fx.root);
        fx.put(&fx.who.alice, &path, content()).await;
        let verbs = literal_and_pattern(&path);
        for v in &verbs {
            fx.deploy(&fx.imp, &fx.who.bob, v, "").await;
        }
        fx.remove_object_only(&path).await;
        for v in &verbs {
            assert_eq!(fx.served_to(&fx.who.bob, &v.call).await, StatusCode::OK, "[{n}] premise: {}", v.call);
        }
        // Alice held the object and manages neither verb.
        let r = fx.delete(&path).await;
        assert_eq!(r.status, StatusCode::NOT_FOUND, "[{n}] {}", r.text);
        let r = send(&fx.st, "DELETE", &format!("/act/{}", enc(&path)), &fx.who.bob, None).await;
        assert_eq!(r.status, StatusCode::NO_CONTENT, "[{n}] {}", r.text);
        for v in &verbs {
            assert!(!fx.stored(&v.route), "[{n}] {} is not stored", v.route);
            assert_eq!(fx.served_to(&fx.who.bob, &v.call).await, StatusCode::NOT_FOUND, "[{n}] {}", v.call);
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_delete_removes_stored_verbs_this_node_has_not_loaded() {
    for b in backends().await {
        let n = b.name;
        let fx = Fx::new(b.store.clone());
        let path = format!("{}/o", fx.root);
        fx.put(&fx.who.alice, &path, content()).await;
        let other = fx.restart();
        let verbs = literal_and_pattern(&path);
        for v in &verbs {
            fx.deploy(&fx.st, &fx.who.alice, v, "").await;
        }
        fx.remove_object_only(&path).await;
        for v in &verbs {
            assert!(other.stored(&v.route), "[{n}] premise: {} is stored", v.route);
            let status = other.served(&v.call).await;
            assert_eq!(status, StatusCode::NOT_FOUND, "[{n}] premise: the other node has not loaded {}", v.call);
        }
        let r = other.delete(&path).await;
        assert_eq!(r.status, StatusCode::NO_CONTENT, "[{n}] {}", r.text);
        for v in &verbs {
            assert!(!fx.stored(&v.route), "[{n}] {} is not stored", v.route);
        }
        other.restart().assert_gone(n, &verbs).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_delete_of_an_absent_object_keeps_an_elevated_verb_and_names_it() {
    for b in backends().await {
        let n = b.name;
        let (fx, path, verbs) = absent_with_anchored(&b, "&runs_as=owner").await;
        let r = fx.delete(&path).await;
        assert_eq!(r.status, StatusCode::CONFLICT, "[{n}] {}", r.text);
        assert_eq!(r.json["restact_code"], json!("object-binding"), "[{n}] {}", r.text);
        assert_eq!(r.json["restact_blocking_verbs"], json!([verbs[0].route]), "[{n}] {}", r.text);
        fx.assert_present(n, &verbs).await;
        fx.assert_shared(n, &shared_keys(&path), true);
        fx.restart().assert_present(&format!("{n}, after a restart"), &verbs).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_delete_of_an_absent_object_that_asks_to_remove_no_verb_names_them_all() {
    for b in backends().await {
        let n = b.name;
        for options in ["", "&runs_as=owner"] {
            let (fx, path, verbs) = absent_with_anchored(&b, options).await;
            let uri = format!("/act/{}?_cascade=refuse", enc(&path));
            let r = send(&fx.st, "DELETE", &uri, &fx.who.alice, None).await;
            assert_eq!(r.status, StatusCode::CONFLICT, "[{n}] {options:?} {}", r.text);
            assert_eq!(r.json["restact_code"], json!("object-binding"), "[{n}] {}", r.text);
            let mut want: Vec<&str> = verbs.iter().map(|v| v.route.as_str()).collect();
            want.sort_unstable();
            assert_eq!(r.json["restact_blocking_verbs"], json!(want), "[{n}] {}", r.text);
            fx.assert_present(n, &verbs).await;
            fx.assert_shared(n, &shared_keys(&path), true);
        }
    }
}

/// What a caller can compare of an answer: status, header names, content type and body, with `path` normalised.
fn shape(r: &Resp, path: &str) -> (StatusCode, Vec<String>, Option<String>, String) {
    let mut names: Vec<String> = r.headers.keys().map(|k| k.as_str().to_string()).collect();
    names.sort();
    let kind = r.headers.get(header::CONTENT_TYPE).map(|v| v.to_str().expect("content type").to_string());
    (r.status, names, kind, r.text.replace(path, "<path>"))
}

/// `tok`'s DELETE at `path` is answered as its DELETE at a path that never existed.
async fn assert_as_never_existed(n: &str, fx: &Fx, path: &str, tok: Option<&str>, query: &str) -> StatusCode {
    assert_as_never_existed_with(n, fx, path, tok, query, &[]).await
}

/// [`assert_as_never_existed`] for a request that also carries `headers`.
async fn assert_as_never_existed_with(
    n: &str,
    fx: &Fx,
    path: &str,
    tok: Option<&str>,
    query: &str,
    headers: &[(&str, &str)],
) -> StatusCode {
    let never = format!("{}/never", fx.root);
    let there = send_with(&fx.st, "DELETE", &format!("/act/{}{query}", enc(path)), tok, headers, None).await;
    let not_there = send_with(&fx.st, "DELETE", &format!("/act/{}{query}", enc(&never)), tok, headers, None).await;
    assert_eq!(shape(&there, path), shape(&not_there, &never), "[{n}] {query} {headers:?}");
    there.status
}

#[tokio::test(flavor = "multi_thread")]
async fn a_caller_who_does_not_manage_every_verb_is_answered_as_for_a_path_that_never_existed() {
    for b in backends().await {
        for options in ["", "&runs_as=owner"] {
            let n = &format!("{} {options:?}", b.name);
            let (fx, path, verbs) = absent_with_two_owners(&b, options).await;
            // Alice and bob each manage one verb, carol neither.
            for (who, tok) in [("alice", &fx.who.alice), ("bob", &fx.who.bob), ("carol", &fx.who.carol)] {
                for query in ["", "?_cascade=refuse"] {
                    let status = assert_as_never_existed(&format!("{n}, {who}"), &fx, &path, Some(tok), query).await;
                    assert_eq!(status, StatusCode::NOT_FOUND, "[{n}, {who}] {query}");
                }
            }
            assert_as_never_existed(&format!("{n}, anonymous"), &fx, &path, None, "").await;
            assert_nothing_removed(n, &fx, &path, &verbs).await;
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_delete_of_a_path_with_no_object_and_no_verb_is_not_found() {
    for b in backends().await {
        let n = b.name;
        let fx = Fx::new(b.store.clone());
        let path = format!("{}/o", fx.root);
        for query in ["", "?_cascade=refuse"] {
            let r = send(&fx.st, "DELETE", &format!("/act/{}{query}", enc(&path)), &fx.who.alice, None).await;
            assert_eq!(r.status, StatusCode::NOT_FOUND, "[{n}] {query} {}", r.text);
            assert_eq!(r.json["restact_code"], json!("not-found"), "[{n}] {}", r.text);
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn under_implicit_binding_a_delete_of_an_absent_object_keeps_its_verbs() {
    for b in backends().await {
        let n = b.name;
        let (fx, path, verbs) = absent_with_anchored(&b, "").await;
        let r = send(&fx.imp, "DELETE", &format!("/act/{}", enc(&path)), &fx.who.alice, None).await;
        assert_eq!(r.status, StatusCode::NOT_FOUND, "[{n}] {}", r.text);
        fx.assert_present(n, &verbs).await;
        fx.assert_shared(n, &shared_keys(&path), true);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_verb_anchored_elsewhere_does_not_make_an_absent_object_deletable() {
    for b in backends().await {
        let n = b.name;
        let fx = Fx::new(b.store.clone());
        fx.put(&fx.who.alice, &fx.root, json!({})).await;
        let path = format!("{}/o", fx.root);
        fx.put(&fx.who.alice, &path, content()).await;
        fx.put(&fx.who.alice, &format!("{path}/lit"), content()).await;
        let elsewhere = [
            Verb { route: format!("{path}/lit:deep"), call: format!("{path}/lit:deep"), member: "deep" },
            Verb { route: format!("{}/{{id}}:up", fx.root), call: format!("{}/o:up", fx.root), member: "up" },
        ];
        for v in &elsewhere {
            fx.deploy(&fx.st, &fx.who.alice, v, "").await;
        }
        fx.remove_object_only(&path).await;
        let r = fx.delete(&path).await;
        assert_eq!(r.status, StatusCode::NOT_FOUND, "[{n}] {}", r.text);
        fx.assert_present(n, &elsewhere).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_delete_with_if_match_of_an_absent_object_is_not_found() {
    for b in backends().await {
        let n = b.name;
        let (fx, path, verbs) = absent_with_anchored(&b, "").await;
        for tag in ["\"abc\"", "*"] {
            let uri = format!("/act/{}", enc(&path));
            let headers = [("if-match", tag)];
            let r = send_with(&fx.st, "DELETE", &uri, Some(&fx.who.alice), &headers, None).await;
            assert_eq!(r.status, StatusCode::NOT_FOUND, "[{n}] If-Match {tag}: {}", r.text);
        }
        fx.assert_present(n, &verbs).await;
        fx.assert_shared(n, &shared_keys(&path), true);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_verbs_own_delete_of_an_absent_object_is_not_found_and_removes_nothing() {
    let Some(runner) = crate::tests::anchored_definitions_tests::have_runner() else { return };
    for b in backends().await {
        let n = b.name;
        let (fx, path, verbs) = absent_with_anchored(&b, "").await;
        crate::bootstrap::bootstrap_js_runner(&fx.st, &runner);
        let tool = format!("{}/tool", fx.root);
        fx.put(&fx.who.alice, &tool, json!({})).await;
        let src = format!(r#"function invoke(i){{ obj.deleteAt("{path}"); return "ran"; }}"#);
        let uri = format!(
            "/act/modules?verb={}&kind=action&lang=text/javascript&wall_ms=30000",
            enc(&format!("{tool}:drop"))
        );
        let r = send(&fx.st, "POST", &uri, &fx.who.alice, Some(("text/javascript", src.into_bytes()))).await;
        assert_eq!(r.status, StatusCode::CREATED, "[{n}] setup: {}", r.text);
        let r = send(&fx.st, "POST", &format!("/act/{tool}:drop"), &fx.who.alice, body_json(&json!({}))).await;
        assert_eq!(r.status, StatusCode::NOT_FOUND, "[{n}] {}", r.text);
        assert_eq!(r.json["restact_code"], json!("not-found"), "[{n}] {}", r.text);
        fx.assert_present(n, &verbs).await;
        fx.assert_shared(n, &shared_keys(&path), true);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn an_object_created_again_is_deleted_by_the_rules_for_an_existing_object() {
    for b in backends().await {
        let n = b.name;
        let (fx, path, verbs) = absent_with_anchored(&b, "").await;
        // The ancestor-creation guard, as a server with authentication and strict binding sets it.
        let (guarded, _, _) = node_with(&fx.fault, |e| {
            e.set_ancestry_guard(crate::ancestry_guard::AncestryGuard::from_config(true, true));
        });
        let uri = format!("/act/{}", enc(&path));
        let r = send(&guarded, "PUT", &uri, &fx.who.bob, body_json(&json!({"k": "w"}))).await;
        assert_eq!(r.status, StatusCode::CONFLICT, "[{n}] {}", r.text);
        assert_eq!(r.json["restact_code"], json!("ancestor-claim"), "[{n}] {}", r.text);
        assert!(!fx.exists(&path), "[{n}] a refused create stores nothing");
        // A create under implicit binding, without the guard, leaves the object and the verbs with two owners.
        let body = json!({"k": "w", "$policy": {"read": ["public"], "write": ["owner"], "delete": ["owner"]}});
        let r = send(&fx.imp, "PUT", &uri, &fx.who.bob, body_json(&body)).await;
        assert!(r.status.is_success(), "[{n}] setup create: {} {}", r.status, r.text);
        for (who, tok) in [("alice", &fx.who.alice), ("bob", &fx.who.bob)] {
            let r = send(&guarded, "DELETE", &uri, tok, None).await;
            assert_eq!(r.status, StatusCode::FORBIDDEN, "[{n}, {who}] {}", r.text);
            assert_eq!(r.json["restact_code"], json!("forbidden"), "[{n}, {who}] {}", r.text);
        }
        assert!(fx.exists(&path), "[{n}] the object stays");
        fx.assert_present(n, &verbs).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_reduced_credential_removes_no_verb_of_an_absent_object() {
    use crate::tests::grants_exchange_tests::{ok, xchg, ACCESS_TYPE};
    for b in backends().await {
        let n = b.name;
        let (fx, path, verbs) = absent_with_anchored(&b, "").await;
        let actor = uniq("actor");
        let g = crate::tests::grants_tests::create(&fx.st, &fx.who.alice, &actor, json!({"read_only": true})).await;
        let id = g["id"].as_str().expect("grant id").to_string();
        let exchanged = ok(xchg(&fx.st, &id, &token(&actor), ACCESS_TYPE).await);
        let read_only = exchanged.json["access_token"].as_str().expect("access token").to_string();
        let uri = format!("/act/{}", enc(&path));
        let r = send(&fx.st, "DELETE", &uri, &read_only, None).await;
        assert_eq!(r.status, StatusCode::FORBIDDEN, "[{n}] read-only delegation: {}", r.text);
        let outside = format!("\"{}/elsewhere\"", fx.root);
        for scope in ["none", outside.as_str()] {
            let headers = [("restact-write-scope", scope)];
            let r = send_with(&fx.st, "DELETE", &uri, Some(&fx.who.alice), &headers, None).await;
            assert_eq!(r.status, StatusCode::FORBIDDEN, "[{n}] write scope {scope}: {}", r.text);
        }
        fx.assert_present(n, &verbs).await;
        fx.assert_shared(n, &shared_keys(&path), true);
    }
}

/// Deploy at `route` a hook that counts its runs in the `runs` member of `hits`, which is created here.
async fn deploy_counting_hook(n: &str, fx: &Fx, runner: &str, route: &str, hits: &str) {
    crate::bootstrap::bootstrap_js_runner(&fx.st, runner);
    fx.put(&fx.who.alice, hits, json!({"k": "v"})).await;
    let hook = format!(
        r#"function invoke(i){{ var c; try {{ c = obj.getAt("{hits}", "runs") }} catch (e) {{}}
            var n = parseInt(String(c).replace(/[^0-9]/g, "")) || 0;
            obj.setAt("{hits}", "runs", String(n + 1)); return "ran"; }}"#
    );
    let uri = format!("/act/modules?verb={}&kind=action&lang=text/javascript&wall_ms=30000", enc(route));
    let r = send(&fx.st, "POST", &uri, &fx.who.alice, Some(("text/javascript", hook.into_bytes()))).await;
    assert_eq!(r.status, StatusCode::CREATED, "[{n}] setup hook: {}", r.text);
}

/// How often the counting hook has run.
async fn hook_runs(fx: &Fx, hits: &str) -> String {
    let v = fx.get(&fx.who.alice, hits).await.json["runs"].clone();
    if v.is_null() {
        "0".to_string()
    } else {
        v.to_string().trim_matches('"').to_string()
    }
}

fn on_delete_events(fx: &Fx, path: &str) -> usize {
    fx.exec.event_bus().subscribe(path, 0).0.into_iter().filter(|e| e.name == "onDelete").count()
}

const SLOT_MOUNT: &str = "ws/{ws}/secrets/{name}";

/// A secrets backend that counts its deletes.
#[derive(Default)]
struct CountingBackend {
    deletes: AtomicUsize,
}

impl crate::secrets::SecretsBackend for CountingBackend {
    fn put(&self, _key: &str, _value: &[u8]) -> std::io::Result<crate::secrets::SecretMeta> {
        Ok(crate::secrets::SecretMeta { version: 1, created_at_unix: 1, updated_at_unix: 1 })
    }
    fn meta(&self, _key: &str) -> std::io::Result<Option<crate::secrets::SecretMeta>> {
        Ok(None)
    }
    fn delete(&self, _key: &str) -> std::io::Result<()> {
        self.deletes.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
    fn resolve(&self, _key: &str, _version: &str) -> std::io::Result<Option<zeroize::Zeroizing<Vec<u8>>>> {
        Ok(None)
    }
    fn ping(&self) -> std::io::Result<()> {
        Ok(())
    }
    fn label(&self) -> &'static str {
        "counting (test)"
    }
}

/// [`Fx::new`] with a secrets mount at [`SLOT_MOUNT`] served by `backend`.
fn mounted(store: Arc<dyn Store>, backend: &Arc<CountingBackend>) -> Fx {
    let Fx { fault, who, root, .. } = Fx::new(store);
    let (st, imp, exec) = node_with(&fault, |e| {
        e.set_secrets_mount_pattern(Some(SLOT_MOUNT.to_string()));
        e.set_secrets_backend(backend.clone());
    });
    let st = crate::tests::http_tests::with_secrets(st, SLOT_MOUNT, backend.clone());
    let imp = crate::tests::http_tests::with_secrets(imp, SLOT_MOUNT, backend.clone());
    Fx { st, imp, exec, fault, who, root }
}

/// The four forms of a `DELETE`: a label and the headers it sends.
const SLOT_DELETES: [(&str, &[(&str, &str)]); 4] = [
    ("plain", &[]),
    ("If-None-Match: *", &[("if-none-match", "*")]),
    ("a tag list", &[("if-none-match", "\"a\", \"b\"")]),
    ("If-Match", &[("if-match", "\"abc\"")]),
];

#[tokio::test(flavor = "multi_thread")]
async fn a_delete_of_an_absent_mount_slot_removes_its_verbs_and_calls_no_backend() {
    let runner = crate::tests::anchored_definitions_tests::have_runner();
    for b in backends().await {
        for (label, headers) in SLOT_DELETES {
            let n = &format!("{}, {label}", b.name);
            let backend = Arc::new(CountingBackend::default());
            let fx = mounted(b.store.clone(), &backend);
            let parent = format!("ws/{}/secrets", fx.root);
            let path = format!("{parent}/slot");
            let hits = format!("ws/{}/hits", fx.root);
            fx.put(&fx.who.alice, &parent, json!({})).await;
            if let Some(runner) = &runner {
                deploy_counting_hook(n, &fx, runner, &format!("{parent}/{{id}}:onDelete"), &hits).await;
            }
            fx.put(&fx.who.alice, &path, json!({})).await;
            let verbs = [Verb { route: format!("{path}:probe"), call: format!("{path}:probe"), member: "secret" }];
            fx.deploy(&fx.st, &fx.who.alice, &verbs[0], "").await;
            let uri = format!("/act/{}", enc(&path));
            let refused = label == "a tag list" || label == "If-Match";
            if refused {
                // The answer a present slot gives.
                let r = send_with(&fx.st, "DELETE", &uri, Some(&fx.who.alice), headers, None).await;
                assert_eq!(r.status, StatusCode::BAD_REQUEST, "[{n}] present slot: {}", r.text);
                assert!(fx.exists(&path), "[{n}] the slot stays");
            }
            fx.remove_object_only(&path).await;
            let deletes = backend.deletes.load(Ordering::SeqCst);
            assert_eq!(deletes, 1, "[{n}] premise: the present slot's delete reached the backend");
            let events = on_delete_events(&fx, &path);
            let runs = match &runner {
                Some(_) => hook_runs(&fx, &hits).await,
                None => "0".to_string(),
            };
            assert_eq!(runs != "0", runner.is_some(), "[{n}] premise: the hook ran for the slot's delete");

            // Bob does not manage the verb.
            let r = send_with(&fx.st, "DELETE", &uri, Some(&fx.who.bob), headers, None).await;
            assert_eq!(r.status, StatusCode::NOT_FOUND, "[{n}] bob: {}", r.text);
            fx.assert_present(n, &verbs).await;

            let r = send_with(&fx.st, "DELETE", &uri, Some(&fx.who.alice), headers, None).await;
            if refused {
                assert_eq!(r.status, StatusCode::BAD_REQUEST, "[{n}] {}", r.text);
                fx.assert_present(n, &verbs).await;
            } else {
                assert_eq!(r.status, StatusCode::NO_CONTENT, "[{n}] {}", r.text);
                fx.assert_gone(n, &verbs).await;
            }
            assert_eq!(backend.deletes.load(Ordering::SeqCst), deletes, "[{n}] no backend delete");
            assert_eq!(on_delete_events(&fx, &path), events, "[{n}] no onDelete event");
            if runner.is_some() {
                assert_eq!(hook_runs(&fx, &hits).await, runs, "[{n}] the onDelete hook did not run");
            }
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_refusal_for_an_absent_object_says_to_create_it_again_first() {
    for b in backends().await {
        for (options, query) in [("&runs_as=owner", ""), ("", "?_cascade=refuse")] {
            let n = &format!("{}, {options:?} {query:?}", b.name);
            let (fx, path, verbs) = absent_with_anchored(&b, options).await;
            let uri = format!("/act/{}{query}", enc(&path));
            let r = send(&fx.st, "DELETE", &uri, &fx.who.alice, None).await;
            assert_eq!(r.status, StatusCode::CONFLICT, "[{n}] {}", r.text);
            let detail = r.json["detail"].as_str().expect("detail").to_lowercase();
            let create = detail.find("create the object again");
            let each = detail.find("delete each verb in restact_blocking_verbs");
            let object = detail.find("then delete the object");
            assert!(
                matches!((create, each, object), (Some(c), Some(e), Some(o)) if c < e && e < o),
                "[{n}] create the object again, delete each verb, then delete the object: {detail}"
            );
            let blocking: Vec<String> = r.json["restact_blocking_verbs"]
                .as_array()
                .expect("blocking verbs")
                .iter()
                .map(|v| v.as_str().expect("a route").to_string())
                .collect();
            assert!(!blocking.is_empty(), "[{n}] {}", r.text);

            fx.put(&fx.who.alice, &path, json!({})).await;
            for v in verbs.iter().filter(|v| blocking.contains(&v.route)) {
                fx.open(&v.route, v.member).await;
            }
            for route in &blocking {
                let r = fx.delete_verb(route).await;
                assert_eq!(r.status, StatusCode::NO_CONTENT, "[{n}] DELETE {route}/code: {}", r.text);
            }
            let r = fx.delete(&path).await;
            assert_eq!(r.status, StatusCode::NO_CONTENT, "[{n}] the object: {}", r.text);
            assert!(!fx.exists(&path), "[{n}] the object is gone");
            fx.assert_gone(n, &verbs).await;
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_refusal_for_an_existing_object_says_to_delete_the_verbs_then_the_object() {
    for b in backends().await {
        let n = b.name;
        let fx = Fx::new(b.store.clone());
        let o = fx.fixture().await;
        let uri = format!("/act/{}?_cascade=refuse", enc(&o.path));
        let r = send(&fx.st, "DELETE", &uri, &fx.who.alice, None).await;
        assert_eq!(r.status, StatusCode::CONFLICT, "[{n}] {}", r.text);
        let detail = r.json["detail"].as_str().expect("detail");
        let want = "Delete each verb in restact_blocking_verbs (DELETE /act/<verb>/code), then delete the object.";
        assert!(detail.contains(want), "[{n}] {detail}");
        assert!(!detail.to_lowercase().contains("create the object again"), "[{n}] {detail}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_conditional_delete_of_an_absent_object_removes_its_verbs_for_their_manager() {
    for b in backends().await {
        for (label, headers) in &SLOT_DELETES[1..3] {
            let n = &format!("{}, {label}", b.name);
            let (fx, path, verbs) = absent_with_anchored(&b, "").await;
            let uri = format!("/act/{}", enc(&path));
            let r = send_with(&fx.st, "DELETE", &uri, Some(&fx.who.alice), headers, None).await;
            assert_eq!(r.status, StatusCode::NO_CONTENT, "[{n}] {}", r.text);
            fx.assert_gone(n, &verbs).await;
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_bad_request_for_an_absent_object_is_not_found_without_manage_on_every_verb() {
    for b in backends().await {
        let n = b.name;
        let (fx, path, verbs) = absent_with_two_owners(&b, "").await;
        let requests: [(&str, &[(&str, &str)]); 3] =
            [("", &[("if-match", "unquoted")]), ("?unknown=1", &[]), ("", &[("if-match", "\"abc\"")])];
        // Alice and bob each manage one verb, carol neither.
        for (who, tok) in [("alice", &fx.who.alice), ("bob", &fx.who.bob), ("carol", &fx.who.carol)] {
            for (query, headers) in requests {
                let at = &format!("{n}, {who}");
                let status = assert_as_never_existed_with(at, &fx, &path, Some(tok), query, headers).await;
                assert_eq!(status, StatusCode::NOT_FOUND, "[{at}] {query} {headers:?}");
            }
        }
        assert_nothing_removed(n, &fx, &path, &verbs).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_delete_that_fails_at_a_verb_removal_still_runs_the_on_delete_hook_once() {
    let Some(runner) = crate::tests::anchored_definitions_tests::have_runner() else { return };
    for b in backends().await {
        for nth in [1, 2] {
            let n = &format!("{}, removal {nth}", b.name);
            let fx = Fx::new(b.store.clone());
            fx.put(&fx.who.alice, &fx.root, json!({})).await;
            let hits = format!("{}/hits", fx.root);
            deploy_counting_hook(n, &fx, &runner, &format!("{}/{{id}}:onDelete", fx.root), &hits).await;
            let o = fx.fixture().await;
            fx.fault.fail_delete_deployment_nth(nth);
            let r = fx.delete(&o.path).await;
            assert_eq!(fx.fault.injected(), 1, "[{n}] the fault fired: {} {}", r.status, r.text);
            assert_eq!(r.status, StatusCode::SERVICE_UNAVAILABLE, "[{n}] {}", r.text);
            assert!(!fx.exists(&o.path), "[{n}] premise: the object is gone");
            assert_eq!(on_delete_events(&fx, &o.path), 1, "[{n}] one onDelete event");
            assert_eq!(hook_runs(&fx, &hits).await, "1", "[{n}] the onDelete hook ran");

            let r = fx.delete(&o.path).await;
            assert_eq!(r.status, StatusCode::NO_CONTENT, "[{n}] the repeated delete: {}", r.text);
            assert_eq!(on_delete_events(&fx, &o.path), 1, "[{n}] one onDelete event");
            assert_eq!(hook_runs(&fx, &hits).await, "1", "[{n}] the onDelete hook ran once");
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_delete_of_an_absent_object_is_unavailable_when_the_definitions_cannot_be_read() {
    for b in backends().await {
        let n = b.name;
        let (fx, path, verbs) = absent_with_anchored(&b, "").await;
        fx.fault.fail_deployments();
        let r = fx.delete(&path).await;
        assert!(fx.fault.injected() > 0, "[{n}] the fault fired: {} {}", r.status, r.text);
        assert_eq!(r.status, StatusCode::SERVICE_UNAVAILABLE, "[{n}] {}", r.text);
        fx.fault.heal();
        fx.assert_present(n, &verbs).await;
        fx.assert_shared(n, &shared_keys(&path), true);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_deletes_of_an_absent_object_at_once_both_answer_and_leave_no_verb() {
    for b in backends().await {
        for round in 0..5 {
            let n = &format!("{}, round {round}", b.name);
            let (fx, path, verbs) = absent_with_anchored(&b, "").await;
            let (first, second) = tokio::join!(spawn_delete(&fx, &path), spawn_delete(&fx, &path));
            let mut got = [first.expect("delete task").status, second.expect("delete task").status];
            got.sort();
            assert!(
                got[0] == StatusCode::NO_CONTENT && [StatusCode::NO_CONTENT, StatusCode::NOT_FOUND].contains(&got[1]),
                "[{n}] {got:?}"
            );
            fx.assert_gone(n, &verbs).await;
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_delete_of_an_unreadable_object_is_not_found_to_the_manager_of_its_verbs() {
    for b in backends().await {
        let n = b.name;
        let (fx, path, verbs) = absent_with_anchored(&b, "").await;
        // Bob's object, created under implicit binding, over alice's verbs.
        let body = json!({"k": "w", "$policy": {"read": ["owner"], "write": ["owner"], "delete": ["owner"]}});
        let uri = format!("/act/{}", enc(&path));
        let r = send(&fx.imp, "PUT", &uri, &fx.who.bob, body_json(&body)).await;
        assert!(r.status.is_success(), "[{n}] setup create: {} {}", r.status, r.text);
        let r = fx.get(&fx.who.alice, &path).await;
        assert_eq!(r.status, StatusCode::NOT_FOUND, "[{n}] premise: alice may not read it: {}", r.text);
        let stored = fx.st.store.get_attrs(&path).expect("object read");

        let requests: [(&str, &[(&str, &str)]); 3] =
            [("", &[]), ("?_cascade=refuse", &[]), ("", &[("if-none-match", "*")])];
        for (query, headers) in requests {
            let tok = Some(fx.who.alice.as_str());
            let status = assert_as_never_existed_with(n, &fx, &path, tok, query, headers).await;
            assert_eq!(status, StatusCode::NOT_FOUND, "[{n}] {query} {headers:?}");
            assert_eq!(fx.st.store.get_attrs(&path).expect("object read"), stored, "[{n}] the object stays");
            fx.assert_present(n, &verbs).await;
            fx.assert_shared(n, &shared_keys(&path), true);
        }
    }
}
