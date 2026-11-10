//! restact#1177 harness: two nodes over ONE `MemStore` and ONE multi-node coordinator, so the
//! verb section takes the cluster-lock path (`spans_nodes()`) without PostgreSQL.
//!
//! No LISTEN loop runs, so node B's registry is stale on purpose until a test reloads it. Every
//! request runs on its own detached thread (the handlers block) and every wait is bounded, so a
//! red run fails with a message instead of hanging. A thread still blocked on a lock when a test
//! fails is released by the unwinding test: the reconcile mutex is held by a helper thread that
//! drops it when its release channel closes, and the cluster lock frees once that request ends.
//! Detached threads never keep the test process from exiting.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use tower::ServiceExt;

use crate::app_state::AppState;
use crate::coordinator::{Coordinator, InProcessCoordinator};
use crate::grants_tests::token;
use crate::link_at_deploy_tests::verb_component;
use crate::store::{MemStore, RegistrationRecord, Store};
use crate::wasm_exec::{InvokeError, WasmtimeExecutor};

/// `InProcessCoordinator` that claims to span nodes. Both nodes share ONE instance, so its
/// stripes model the cluster lock.
struct SpanningCoord(InProcessCoordinator);

impl Coordinator for SpanningCoord {
    fn lock_for(&self, key: &str) -> Arc<std::sync::Mutex<()>> {
        self.0.lock_for(key)
    }
    fn stripe_of(&self, key: &str) -> usize {
        self.0.stripe_of(key)
    }
    fn spans_nodes(&self) -> bool {
        true
    }
    fn with_locks(&self, keys: &[&str], body: &mut dyn FnMut() -> Result<(), InvokeError>) -> Result<(), InvokeError> {
        self.0.with_locks(keys, body)
    }
    fn claim_schedule(&self, rec: &RegistrationRecord, prev: u64) -> std::io::Result<Option<u64>> {
        self.0.claim_schedule(rec, prev)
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

struct Node {
    st: Arc<AppState>,
    exec: Arc<WasmtimeExecutor>,
}

fn node(store: &Arc<dyn Store>, coord: &Arc<dyn Coordinator>) -> Node {
    let exec = Arc::new(
        WasmtimeExecutor::with_backends(store.clone(), coord.clone(), Arc::new(crate::quota::Quotas::from_env()), crate::wasm_exec::StoreRole::Server)
            .expect("executor"),
    );
    let st = crate::http_tests::mk_state_bound(exec.clone(), Some(crate::grants_tests::SECRET.to_vec()), Default::default(), crate::policy::ObjectBinding::Implicit);
    let mut st = Arc::try_unwrap(st).unwrap_or_else(|_| panic!("state already shared"));
    st.store = store.clone();
    st.coordinator = coord.clone();
    Node { st: Arc::new(st), exec }
}

fn pair() -> (Node, Node) {
    let store: Arc<dyn Store> = Arc::new(MemStore::new());
    let coord: Arc<dyn Coordinator> = Arc::new(SpanningCoord(InProcessCoordinator::new(store.clone())));
    (node(&store, &coord), node(&store, &coord))
}

type Reply = (StatusCode, String);

fn send(st: &Arc<AppState>, method: &str, uri: &str, ctype: &str, body: Vec<u8>) -> Reply {
    send_as(st, "alice", method, uri, ctype, body)
}

fn send_as(st: &Arc<AppState>, who: &str, method: &str, uri: &str, ctype: &str, body: Vec<u8>) -> Reply {
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().expect("runtime");
    rt.block_on(async {
        let req = Request::builder()
            .method(method)
            .uri(uri)
            .header(header::AUTHORIZATION, format!("Bearer {}", token(who)))
            .header(header::CONTENT_TYPE, ctype)
            .body(Body::from(body))
            .expect("request");
        let resp = crate::grants::test_router(st).oneshot(req).await.expect("response");
        let status = resp.status();
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.expect("body");
        (status, String::from_utf8_lossy(&bytes).to_string())
    })
}

/// The request on a detached thread; the reply arrives on the channel.
fn send_bg(st: &Arc<AppState>, method: &'static str, uri: String, ctype: &'static str, body: Vec<u8>) -> Receiver<Reply> {
    let (tx, rx) = channel();
    let st = st.clone();
    std::thread::spawn(move || {
        let _ = tx.send(send(&st, method, &uri, ctype, body));
    });
    rx
}

fn deploy(n: &Node, route: &str) {
    let (s, b) = send(&n.st, "POST", &format!("/v1/modules?verb={route}"), "application/wasm", verb_component(""));
    assert_eq!(s, StatusCode::CREATED, "deploy {route}: {b}");
}

fn policy_uri(route: &str) -> String {
    format!("/v1/{route}/policy")
}

const PUBLIC: &str = r#"{"execute":"public"}"#;

/// A running `reload_all`: a helper thread owns `registry.begin_reconcile()` until `release()` or
/// drop (a failing test unwinds and drops it, which frees every request blocked on the mutex).
struct HeldReconcile {
    release: Option<Sender<()>>,
}

impl HeldReconcile {
    fn on(n: &Node) -> HeldReconcile {
        let (ready_tx, ready_rx) = channel();
        let (release, release_rx) = channel::<()>();
        let reg = n.exec.registry().clone();
        std::thread::spawn(move || {
            let (_guard, _floor) = reg.begin_reconcile();
            let _ = ready_tx.send(());
            let _ = release_rx.recv_timeout(Duration::from_secs(60));
        });
        ready_rx.recv_timeout(Duration::from_secs(5)).expect("the reconcile mutex was taken (intercept fired)");
        HeldReconcile { release: Some(release) }
    }
    fn release(&mut self) {
        self.release.take();
    }
}

/// Control (green before and after): with no reconcile running both nodes' policy writes succeed.
#[test]
fn mn_policy_put_control_without_a_running_reconcile() {
    let (a, b) = pair();
    deploy(&a, "mnc:go");
    deploy(&a, "mnc/{id}:go");
    b.exec.reload_route("mnc:go");
    b.exec.reload_route("mnc/{id}:go");
    assert_eq!(send(&b.st, "PUT", &policy_uri("mnc:go"), "application/json", PUBLIC.into()).0, StatusCode::NO_CONTENT);
    assert_eq!(send(&b.st, "PUT", &policy_uri("mnc/x:go"), "application/json", PUBLIC.into()).0, StatusCode::NO_CONTENT);
    assert_eq!(send(&a.st, "PUT", &policy_uri("mnc/x:go"), "application/json", PUBLIC.into()).0, StatusCode::NO_CONTENT);
}

#[test]
fn mn_policy_put_does_not_wait_for_resync() {
    let (a, b) = pair();
    deploy(&a, "mnp:go");
    b.exec.reload_route("mnp:go");
    assert!(b.exec.verb_registration_at("mnp:go").is_some(), "control: B knows the route");
    let mut hold = HeldReconcile::on(&b);
    let rx = send_bg(&b.st, "PUT", policy_uri("mnp:go"), "application/json", PUBLIC.into());
    let (s, body) = rx
        .recv_timeout(Duration::from_secs(5))
        .expect("B's policy PUT waited on the registry-wide reconcile mutex while holding cluster locks (restact#1177)");
    assert_eq!(s, StatusCode::NO_CONTENT, "{body}");
    hold.release();
}

#[test]
fn mn_instance_write_waiting_on_resync_holds_no_cluster_lock() {
    let (a, b) = pair();
    deploy(&a, "mni/{id}:go");
    b.exec.reload_route("mni/{id}:go");
    assert!(b.exec.verb_info("mni/x:go").is_some(), "control: B resolves the instance path to the pattern");
    let mut hold = HeldReconcile::on(&b);
    let rx_b = send_bg(&b.st, "PUT", policy_uri("mni/x:go"), "application/json", PUBLIC.into());
    // B's write has to be waiting on the mutex (its pattern re-read); otherwise this cell proves nothing.
    std::thread::sleep(Duration::from_millis(500));
    assert!(rx_b.try_recv().is_err(), "B's instance write answered although the reconcile mutex is held (intercept did not fire)");
    let rx_a = send_bg(&a.st, "PUT", policy_uri("mni/x:go"), "application/json", PUBLIC.into());
    let (s, body) = rx_a
        .recv_timeout(Duration::from_secs(5))
        .expect("A's write on the same instance route blocked on the cluster lock held by B's write waiting on a reconcile (restact#1177)");
    assert_eq!(s, StatusCode::NO_CONTENT, "{body}");
    hold.release();
    let (sb, bb) = rx_b.recv_timeout(Duration::from_secs(10)).expect("B's write finishes once the reconcile ends");
    assert!(sb.is_success(), "{sb}: {bb}");
}

// ---- restact#1167: instance-path writes authorize against the store-resolved definition ----

const BOB_WRITES: &str = r#"{"write":["sub:bob"]}"#;

/// A: the generic definition `<o>/{id}:go` that bob may write; B loads it (and nothing else).
fn generic_for_bob(a: &Node, b: &Node, o: &str) {
    let generic = format!("{o}/{{id}}:go");
    deploy(a, &generic);
    assert_eq!(send(&a.st, "PUT", &policy_uri(&generic), "application/json", BOB_WRITES.into()).0, StatusCode::NO_CONTENT);
    b.exec.reload_route(&generic);
}

fn bob_puts_code(b: &Node, o: &str) -> Reply {
    send_as(&b.st, "bob", "PUT", &format!("/v1/{o}/x/b/y:go/code"), "application/wasm", verb_component(""))
}

fn instance_stored(a: &Node, o: &str) -> bool {
    a.st.store.deployment(&format!("{o}/x/b/y:go")).expect("store read").is_some()
}

/// Control (green before and after): no specific definition anywhere, bob's write on the instance path lands.
#[test]
fn mn_instance_write_control() {
    let (a, b) = pair();
    generic_for_bob(&a, &b, "mnk");
    let (s, body) = bob_puts_code(&b, "mnk");
    assert_eq!(s, StatusCode::NO_CONTENT, "control: bob may shadow-create under the generic definition: {body}");
    assert!(instance_stored(&a, "mnk"));
}

#[test]
fn mn_instance_write_sees_peer_specific_definition() {
    let (a, b) = pair();
    generic_for_bob(&a, &b, "mns");
    deploy(&a, "mns/{id}/b/{id}:go"); // owner-only, stored by a peer; B has not loaded it
    assert!(b.exec.verb_registration_at("mns/{id}/b/{id}:go").is_none(), "control: B has not loaded the specific definition");
    let (s, body) = bob_puts_code(&b, "mns");
    assert_eq!(s, StatusCode::FORBIDDEN, "B authorized against its stale generic definition, not the stored specific one: {body}");
    assert!(!instance_stored(&a, "mns"), "a refused write must store nothing");
}

/// Two specific definitions sit between the generic one and the path (`o/{id}/b/{id}` and
/// `o/{id}/b`, both owner-only); a peer deletes both. Refreshing only the most specific one this
/// node resolves leaves the second stale and still refuses bob.
#[test]
fn mn_instance_write_sees_peer_removed_specific_definition() {
    let (a, b) = pair();
    generic_for_bob(&a, &b, "mnr");
    for specific in ["mnr/{id}/b/{id}:go", "mnr/{id}/b:go"] {
        deploy(&a, specific);
        b.exec.reload_route(specific);
        assert!(b.exec.verb_registration_at(specific).is_some(), "control: B holds {specific}");
    }
    for specific in ["mnr/{id}/b/{id}:go", "mnr/{id}/b:go"] {
        let (s, body) = send(&a.st, "DELETE", &format!("/v1/{specific}/code"), "application/json", vec![]);
        assert!(s.is_success(), "A removes {specific}: {s} {body}");
        assert!(a.st.store.deployment(specific).expect("store read").is_none(), "control: the {specific} row is gone");
    }
    let (s, body) = bob_puts_code(&b, "mnr");
    assert_eq!(s, StatusCode::NO_CONTENT, "B still enforced a removed specific definition: {body}");
}

/// A peer deletes the exact key while B's write waits for the cluster lock: B answers 503 and writes nothing.
#[test]
fn mn_exact_key_deleted_during_wait_is_503() {
    let fs = crate::fault_store_tests::FaultStore::new(Arc::new(MemStore::new()));
    let store: Arc<dyn Store> = fs.clone();
    let coord: Arc<dyn Coordinator> = Arc::new(SpanningCoord(InProcessCoordinator::new(store.clone())));
    let (a, b) = (node(&store, &coord), node(&store, &coord));
    deploy(&a, "mnw:go");
    b.exec.reload_route("mnw:go");
    let (held_tx, held_rx) = channel::<()>();
    let (release, release_rx) = channel::<()>();
    let co = a.st.coordinator.clone();
    std::thread::spawn(move || {
        let _ = co.with_locks(&["verb:mnw:go"], &mut || {
            let _ = held_tx.send(());
            let _ = release_rx.recv_timeout(Duration::from_secs(30));
            Ok(())
        });
    });
    held_rx.recv_timeout(Duration::from_secs(5)).expect("the cluster lock verb:mnw:go was taken (intercept fired)");
    let read = fs.signal_on_deployment_read("mnw:go");
    let rx = send_bg(&b.st, "PUT", policy_uri("mnw:go"), "application/json", PUBLIC.into());
    read.recv_timeout(Duration::from_secs(10)).expect("B read the exact key from the store before the row is deleted (intercept did not fire)");
    assert!(rx.try_recv().is_err(), "B's write answered although the cluster lock is held (intercept did not fire)");
    a.st.store.delete_deployment("mnw:go").expect("a peer deletes the row");
    drop(release);
    let (s, body) = rx.recv_timeout(Duration::from_secs(10)).expect("B's write finishes once the lock is released");
    assert_eq!(s, StatusCode::SERVICE_UNAVAILABLE, "the verb changed while the write waited: {body}");
    assert!(a.st.store.deployment("mnw:go").expect("store read").is_none(), "nothing was written");
}

/// B still holds the exact instance key K that a peer deleted, and the wildcard's policy changed on the peer.
/// `refresh_definitions` resolves to K itself and does nothing; the section then drops K and must not decide
/// on a wildcard nobody re-read.
#[test]
fn mn_stale_exact_instance_key_falls_back_to_a_fresh_wildcard() {
    let (a, b) = pair();
    generic_for_bob(&a, &b, "mnf");
    deploy(&a, "mnf/7:go");
    b.exec.reload_route("mnf/7:go");
    assert!(b.exec.verb_registration_at("mnf/7:go").is_some(), "control: B holds K");
    let (s, body) = send(&a.st, "DELETE", "/v1/mnf/7:go/code", "application/json", vec![]);
    assert!(s.is_success(), "a peer deletes K: {s} {body}");
    let (s, body) = send(&a.st, "PUT", &policy_uri("mnf/{id}:go"), "application/json", r#"{"write":["owner"]}"#.into());
    assert_eq!(s, StatusCode::NO_CONTENT, "the peer takes bob's write away on the wildcard: {body}");
    let (s, body) = send_as(&b.st, "bob", "PUT", "/v1/mnf/7:go/code", "application/wasm", verb_component(""));
    assert_eq!(s, StatusCode::FORBIDDEN, "B decided on its stale copy of the wildcard policy: {body}");
    assert!(a.st.store.deployment("mnf/7:go").expect("store read").is_none(), "a refused write stores nothing");
}

// ---- restact#1168: property declarations are checked against the store under a per-pattern lock ----

const COUNT: &str = r#"[{"name":"count"}]"#;

fn props_uri(route: &str) -> String {
    format!("/v1/{route}/props")
}

fn put_props(n: &Node, route: &str, body: &str) -> Reply {
    send(&n.st, "PUT", &props_uri(route), "application/json", body.as_bytes().to_vec())
}

fn stored_props(n: &Node, route: &str) -> usize {
    n.st.store.deployment(route).expect("store read").expect("stored").data_properties.len()
}

/// `o:a` and `o:b` deployed on A, both loaded on B (neither declares anything yet).
fn two_verbs(a: &Node, b: &Node, o: &str) {
    for v in ["a", "b"] {
        deploy(a, &format!("{o}:{v}"));
        b.exec.reload_route(&format!("{o}:{v}"));
        assert!(b.exec.verb_registration_at(&format!("{o}:{v}")).is_some(), "control: B holds {o}:{v}");
    }
}

#[test]
fn mn_props_conflict_with_peer_declaration_is_409() {
    let (a, b) = pair();
    two_verbs(&a, &b, "mpc");
    let (s, body) = put_props(&a, "mpc:a", COUNT);
    assert_eq!(s, StatusCode::NO_CONTENT, "{body}");
    let (s, body) = put_props(&b, "mpc:b", COUNT);
    assert_eq!(s, StatusCode::CONFLICT, "B checked its stale registry, not the stored declarations: {body}");
    assert_eq!(stored_props(&a, "mpc:a"), 1, "control: the store declares count on o:a");
    assert_eq!(stored_props(&a, "mpc:b"), 0, "the refused declaration stores nothing");
}

#[test]
fn mn_props_no_false_conflict_after_peer_removed_it() {
    let (a, b) = pair();
    two_verbs(&a, &b, "mpr");
    assert_eq!(put_props(&a, "mpr:a", COUNT).0, StatusCode::NO_CONTENT);
    b.exec.reload_route("mpr:a");
    assert_eq!(b.exec.verb_props("mpr:a").map(|p| p.len()), Some(1), "control: B's registry holds the declaration");
    assert_eq!(put_props(&a, "mpr:a", "[]").0, StatusCode::NO_CONTENT, "A drops it");
    let (s, body) = put_props(&b, "mpr:b", COUNT);
    assert_eq!(s, StatusCode::NO_CONTENT, "B refused on a declaration the store no longer holds: {body}");
    assert_eq!(stored_props(&a, "mpr:b"), 1);
}

#[test]
fn mn_props_concurrent_declarations_one_wins() {
    let (a, b) = pair();
    for i in 0..8 {
        let o = format!("mpw{i}");
        two_verbs(&a, &b, &o);
        let ra = send_bg(&a.st, "PUT", props_uri(&format!("{o}:a")), "application/json", COUNT.into());
        let rb = send_bg(&b.st, "PUT", props_uri(&format!("{o}:b")), "application/json", COUNT.into());
        let (sa, ba) = ra.recv_timeout(Duration::from_secs(20)).expect("A's declaration answers");
        let (sb, bb) = rb.recv_timeout(Duration::from_secs(20)).expect("B's declaration answers");
        let mut got = [sa, sb];
        got.sort();
        assert_eq!(got, [StatusCode::NO_CONTENT, StatusCode::CONFLICT], "object {o}: exactly one 204 and one 409 ({ba} / {bb})");
        assert_eq!(stored_props(&a, &format!("{o}:a")) + stored_props(&a, &format!("{o}:b")), 1, "object {o}: the store declares count once");
    }
}

#[test]
fn mn_props_conflict_store_error_is_503() {
    let fs = crate::fault_store_tests::FaultStore::new(Arc::new(MemStore::new()));
    let store: Arc<dyn Store> = fs.clone();
    let coord: Arc<dyn Coordinator> = Arc::new(SpanningCoord(InProcessCoordinator::new(store.clone())));
    let (a, b) = (node(&store, &coord), node(&store, &coord));
    two_verbs(&a, &b, "mpe");
    assert_eq!(put_props(&a, "mpe:a", COUNT).0, StatusCode::NO_CONTENT);
    fs.fail_deployment_routes();
    let (s, body) = put_props(&b, "mpe:b", COUNT);
    assert!(fs.injected() > 0, "the stored-declaration read never ran (intercept did not fire)");
    assert_eq!(s, StatusCode::SERVICE_UNAVAILABLE, "an unreadable store must not admit a declaration: {body}");
    assert!(body.contains("declarations could not be read"), "the 503 is the #1168 store check's, not the #1167 refresh's: {body}");
    fs.heal();
    assert_eq!(stored_props(&a, "mpe:b"), 0, "nothing was written");
}

/// Maintainer ruling (2026-11-07): the props: lock is taken on EVERY backend. One in-memory node, no
/// peers: A's declaration is parked between its check and its save; B's declaration of the same
/// name on the sibling verb must wait for the lock and then be refused.
#[test]
fn props_declarations_on_one_object_serialize_on_a_single_node() {
    let fs = crate::fault_store_tests::FaultStore::new(Arc::new(MemStore::new()));
    let store: Arc<dyn Store> = fs.clone();
    let coord: Arc<dyn Coordinator> = Arc::new(InProcessCoordinator::new(store.clone()));
    let n = node(&store, &coord);
    deploy(&n, "mps:a");
    deploy(&n, "mps:b");
    let park = fs.park_next_put_deployment();
    let ra = send_bg(&n.st, "PUT", props_uri("mps:a"), "application/json", COUNT.into());
    if !park.wait_reached(Duration::from_secs(10)) {
        park.release();
        panic!("A's declaration never reached its save (intercept did not fire)");
    }
    let rb = send_bg(&n.st, "PUT", props_uri("mps:b"), "application/json", COUNT.into());
    let early = rb.recv_timeout(Duration::from_millis(700));
    park.release();
    assert!(early.is_err(), "B decided while A's declaration was between its check and its save: {early:?}");
    let (sa, ba) = ra.recv_timeout(Duration::from_secs(10)).expect("A answers once released");
    let (sb, bb) = rb.recv_timeout(Duration::from_secs(10)).expect("B answers once A is done");
    assert_eq!((sa, sb), (StatusCode::NO_CONTENT, StatusCode::CONFLICT), "{ba} / {bb}");
    assert_eq!(n.st.store.deployment("mps:b").unwrap().unwrap().data_properties.len(), 0);
}

/// Store a root-scope definition (an operator-only deploy over HTTP) as a copy of an ordinary one.
fn store_root_scope(a: &Node, route: &str, write: Vec<String>) {
    let seed = format!("seed{}:go", a.st.store.deployments().expect("store read").len());
    deploy(a, &seed);
    let mut rec = a.st.store.deployment(&seed).expect("store read").expect("seed stored");
    rec.route = route.to_string();
    rec.write = write;
    a.st.store.put_deployment(&rec).expect("store write");
}

/// A leading-wildcard definition `{id}:go` a peer stored is found by the `{id}` scan prefix: B holds
/// only the root `:go` (bob may write), the peer's `{id}:go` is owner-only and resolves deeper.
#[test]
fn mn_instance_write_sees_peer_leading_wildcard_definition() {
    let (a, b) = pair();
    store_root_scope(&a, ":go", vec!["sub:bob".into()]);
    b.exec.reload_route(":go");
    store_root_scope(&a, "{id}:go", vec!["owner".into()]);
    assert!(b.exec.verb_registration_at("{id}:go").is_none(), "control: B has not loaded {{id}}:go");
    let (s, body) = send_as(&b.st, "bob", "PUT", "/v1/x:go/code", "application/wasm", verb_component(""));
    assert_eq!(s, StatusCode::FORBIDDEN, "B decided on the root definition, not the stored {{id}}:go: {body}");
    assert!(a.st.store.deployment("x:go").expect("store read").is_none(), "a refused write stores nothing");
}

/// A root verb a peer stored is found by the `:` scan prefix: B holds nothing, the peer's `:go` is owner-only.
#[test]
fn mn_instance_write_sees_peer_root_definition() {
    let (a, b) = pair();
    store_root_scope(&a, ":go", vec!["owner".into()]);
    assert!(b.exec.verb_registration_at(":go").is_none(), "control: B has not loaded :go");
    let (s, body) = send_as(&b.st, "bob", "PUT", "/v1/x:go/code", "application/wasm", verb_component(""));
    assert_eq!(s, StatusCode::FORBIDDEN, "B decided without the stored root definition: {body}");
    assert!(a.st.store.deployment("x:go").expect("store read").is_none(), "a refused write stores nothing");
}

/// The store scan of an instance write fails: 503 and nothing written.
#[test]
fn mn_instance_write_store_scan_error_is_503() {
    let fs = crate::fault_store_tests::FaultStore::new(Arc::new(MemStore::new()));
    let store: Arc<dyn Store> = fs.clone();
    let coord: Arc<dyn Coordinator> = Arc::new(SpanningCoord(InProcessCoordinator::new(store.clone())));
    let (a, b) = (node(&store, &coord), node(&store, &coord));
    generic_for_bob(&a, &b, "mnq");
    fs.fail_deployment_routes();
    let (s, body) = bob_puts_code(&b, "mnq");
    assert!(fs.injected() > 0, "the definition scan never ran (intercept did not fire)");
    assert_eq!(s, StatusCode::SERVICE_UNAVAILABLE, "an unreadable store must not admit the write: {body}");
    assert!(body.contains("retry"), "a transient store error keeps the retry text: {body}");
    fs.heal();
    assert!(!instance_stored(&a, "mnq"), "nothing was written");
}

/// restact#1168 review: a native verb's declaration is never stored, so the store check cannot see
/// it; the registry (identical on every node for natives) must still refuse a clashing upload.
#[test]
fn mn_props_conflict_with_native_declaration_is_409() {
    let (a, b) = pair();
    for n in [&a, &b] {
        let mut spec = crate::wasm_exec::NativeVerbSpec::new(crate::wasm_exec::VerbKind::Function, crate::policy::Policy::default_for("anonymous"));
        spec.data_properties = vec![crate::policy::PropertyDef {
            name: "count".to_string(),
            scope: crate::policy::PropScope::Instance,
            final_: false,
            ty: None,
            default: None,
            inherit: false,
            acl: crate::policy::PropAcl::default_acl(),
        }];
        let handler: crate::wasm_exec::NativeHandler = Arc::new(|_| Ok(Vec::new()));
        n.exec.register_native_verb("mnn:nat", spec, handler);
    }
    deploy(&a, "mnn:a");
    let (s, body) = put_props(&a, "mnn:a", COUNT);
    assert_eq!(s, StatusCode::CONFLICT, "the native's declaration was not checked on a multi-node host: {body}");
    assert_eq!(stored_props(&a, "mnn:a"), 0, "the refused declaration stores nothing");
}

/// restact#1168 review: an instance-path props write with no stored record at the concrete key is
/// 404 on every backend, before any store check.
#[test]
fn mn_props_absent_instance_record_is_404_not_a_conflict() {
    let (a, _b) = pair();
    deploy(&a, "mn3/{id}:b");
    deploy(&a, "mn3/7:x");
    assert_eq!(put_props(&a, "mn3/7:x", COUNT).0, StatusCode::NO_CONTENT);
    let (s, body) = put_props(&a, "mn3/7:b", COUNT);
    assert_eq!(s, StatusCode::NOT_FOUND, "{body}");
}

// ---- review fixes ----

/// A candidate that cannot be loaded and could never be chosen (the root `:go`, whose blob is gone)
/// must not fail a write that the healthy `o/{id}:go` decides.
#[test]
fn mn_unloadable_less_specific_candidate_does_not_fail_the_write() {
    let (a, b) = pair();
    store_root_scope(&a, ":go", vec!["owner".into()]);
    let mut rec = a.st.store.deployment(":go").expect("store read").expect("stored");
    rec.sha256 = "ff".repeat(32); // the code blob is absent
    a.st.store.put_deployment(&rec).expect("store write");
    generic_for_bob(&a, &b, "mnu");
    let (s, body) = bob_puts_code(&b, "mnu");
    assert_eq!(s, StatusCode::NO_CONTENT, "an unloadable root definition failed a write the generic one decides: {body}");
}

/// The unloadable candidate IS the more specific one: the write must still fail closed (503).
#[test]
fn mn_unloadable_more_specific_candidate_still_fails_the_write() {
    let (a, b) = pair();
    generic_for_bob(&a, &b, "mnv");
    deploy(&a, "mnv/{id}/b/{id}:go");
    let mut rec = a.st.store.deployment("mnv/{id}/b/{id}:go").expect("store read").expect("stored");
    rec.sha256 = "ff".repeat(32);
    a.st.store.put_deployment(&rec).expect("store write");
    let (s, body) = bob_puts_code(&b, "mnv");
    assert_eq!(s, StatusCode::SERVICE_UNAVAILABLE, "{body}");
    assert!(body.contains("operator must repair") && !body.contains("retry"), "a permanent fault must not say retry: {body}");
}

/// The reown error paths hold the cluster lock, so they must not wait on a running reconcile (#1177).
#[test]
fn mn_reown_error_path_does_not_wait_for_a_running_reconcile() {
    let fs = crate::fault_store_tests::FaultStore::new(Arc::new(MemStore::new()));
    let store: Arc<dyn Store> = fs.clone();
    let coord: Arc<dyn Coordinator> = Arc::new(SpanningCoord(InProcessCoordinator::new(store.clone())));
    let (a, b) = (node(&store, &coord), node(&store, &coord));
    deploy(&a, "mnz:go");
    b.exec.reload_route("mnz:go");
    fs.fail_put_deployment(); // the record write is attempted and fails: Uncertain
    let _held = HeldReconcile::on(&b);
    let exec = b.exec.clone();
    let (tx, rx) = channel();
    std::thread::spawn(move || {
        let _ = tx.send(exec.reown("mnz:go", "alice", "bob").is_some());
    });
    assert!(rx.recv_timeout(Duration::from_secs(3)).expect("reown waited on the reconcile mutex while holding the lock"));
}

/// A blob READ fault (not an absent blob) is transient: the 503 keeps the retry text.
#[test]
fn mn_blob_read_fault_on_a_candidate_says_retry() {
    let fs = crate::fault_store_tests::FaultStore::new(Arc::new(MemStore::new()));
    let store: Arc<dyn Store> = fs.clone();
    let coord: Arc<dyn Coordinator> = Arc::new(SpanningCoord(InProcessCoordinator::new(store.clone())));
    let (a, b) = (node(&store, &coord), node(&store, &coord));
    generic_for_bob(&a, &b, "mnb");
    deploy(&a, "mnb/{id}/b/{id}:go");
    let sha = a.st.store.deployment("mnb/{id}/b/{id}:go").expect("store read").expect("stored").sha256;
    fs.fail_get_blob(&sha);
    let (s, body) = bob_puts_code(&b, "mnb");
    assert_eq!(s, StatusCode::SERVICE_UNAVAILABLE, "{body}");
    assert!(body.contains("retry") && !body.contains("operator"), "a transient blob read fault must say retry: {body}");
}

// ---- restact#1197 / #1202: the pre-authorization scan, and a store read error on a props write ----

fn fault_pair() -> (Arc<crate::fault_store_tests::FaultStore>, Node, Node) {
    let fs = crate::fault_store_tests::FaultStore::new(Arc::new(MemStore::new()));
    let store: Arc<dyn Store> = fs.clone();
    let coord: Arc<dyn Coordinator> = Arc::new(SpanningCoord(InProcessCoordinator::new(store.clone())));
    let (a, b) = (node(&store, &coord), node(&store, &coord));
    (fs, a, b)
}

/// An instance write whose exact key is absent scans the store for definitions; the scan must not run under
/// this node's reconcile mutex (a LISTEN reload would queue behind it).
#[test]
fn mn_scan_does_not_hold_the_reconcile_mutex() {
    let (fs, a, b) = fault_pair();
    generic_for_bob(&a, &b, "mns");
    let park = fs.park_next_deployment_routes();
    let rx = send_bg(&b.st, "PUT", "/v1/mns/x/b/y:go/code".into(), "application/wasm", verb_component(""));
    assert!(park.wait_reached(Duration::from_secs(10)), "the deployment_routes scan never ran (intercept did not fire)");
    let reg = b.exec.registry().clone();
    let (tx, got) = channel();
    std::thread::spawn(move || {
        let _g = reg.begin_reconcile();
        let _ = tx.send(());
    });
    let free = got.recv_timeout(Duration::from_secs(3)).is_ok();
    park.release();
    let _ = rx.recv_timeout(Duration::from_secs(30));
    assert!(free, "the reconcile mutex was held across the store scan");
}

/// The local candidates are sampled AFTER the mutex: a definition a reconcile inserts during the scan and
/// the peer then deletes is absent from the scan, and must still be re-read and dropped.
#[test]
fn mn_stale_local_entry_inserted_during_the_scan_is_dropped() {
    let (fs, a, b) = fault_pair();
    generic_for_bob(&a, &b, "mnt");
    let park = fs.park_next_deployment_routes();
    let rx = send_bg(&b.st, "PUT", "/v1/mnt/x/b/y:go/code".into(), "application/wasm", verb_component(""));
    assert!(park.wait_reached(Duration::from_secs(10)), "the deployment_routes scan never ran");
    let k = "mnt/{id}/b/{id}:go";
    deploy(&a, k);
    b.exec.reload_route(k); // a reconcile inserts the peer's definition after the scan started
    a.st.store.delete_deployment(k).expect("peer delete");
    park.release();
    let _ = rx.recv_timeout(Duration::from_secs(30));
    assert!(!b.exec.registry().matching_routes("mnt/x/b/y", "go").iter().any(|r| r == k), "the stale local entry survived");
}

fn send_with(st: &Arc<AppState>, bearer: Option<&str>, method: &str, uri: &str, ctype: &str, body: Vec<u8>) -> Reply {
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().expect("runtime");
    rt.block_on(async {
        let mut req = Request::builder().method(method).uri(uri).header(header::CONTENT_TYPE, ctype);
        if let Some(t) = bearer {
            req = req.header(header::AUTHORIZATION, format!("Bearer {t}"));
        }
        let resp = crate::grants::test_router(st).oneshot(req.body(Body::from(body)).expect("request")).await.expect("response");
        let status = resp.status();
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.expect("body");
        (status, String::from_utf8_lossy(&bytes).to_string())
    })
}

/// M3: an anonymous mutation under auth is 401 before any store read or scan.
#[test]
fn mn_anonymous_mutation_under_auth_never_scans() {
    let (fs, a, b) = fault_pair();
    generic_for_bob(&a, &b, "mna");
    let (scans, reads) = (fs.route_scans(), fs.deployment_reads());
    let (s, body) = send_with(&b.st, None, "PUT", "/v1/mna/x/b/y:go/policy", "application/json", PUBLIC.into());
    assert_eq!(s, StatusCode::UNAUTHORIZED, "{body}");
    assert_eq!((fs.route_scans() - scans, fs.deployment_reads() - reads), (0, 0), "the refused anonymous write touched the store");
    assert!(!instance_stored(&a, "mna"), "nothing was written");
}

/// A path-scoped sub-token that excludes the route is refused before any store read or scan.
#[test]
fn mn_out_of_scope_delegation_never_scans() {
    let (fs, a, b) = fault_pair();
    generic_for_bob(&a, &b, "mnd");
    let (s, body) = send(&a.st, "PUT", "/v1/elsewhere", "application/json", br#"{"name":"x"}"#.to_vec());
    assert_eq!(s, StatusCode::CREATED, "{body}");
    let (s, body) = send(&a.st, "POST", "/v1/tokens/sub", "application/json", br#"{"prefix":"elsewhere"}"#.to_vec());
    assert_eq!(s, StatusCode::OK, "{body}");
    let sub = serde_json::from_str::<serde_json::Value>(&body).expect("json")["token"].as_str().expect("token").to_string();
    let (scans, reads) = (fs.route_scans(), fs.deployment_reads());
    let (s, body) = send_with(&b.st, Some(&sub), "PUT", "/v1/mnd/x/b/y:go/policy", "application/json", PUBLIC.into());
    assert!(s.is_client_error(), "an out-of-scope sub-token must be refused: {s} {body}");
    assert_eq!((fs.route_scans() - scans, fs.deployment_reads() - reads), (0, 0), "the refused write touched the store (status {s})");
    assert!(!instance_stored(&a, "mnd"), "nothing was written");
}

/// restact#1202: a store read error while resolving the verb of a props write is 503, not 404.
#[test]
fn props_store_read_error_is_503_not_404() {
    let fs = crate::fault_store_tests::FaultStore::new(Arc::new(MemStore::new()));
    let store: Arc<dyn Store> = fs.clone();
    let coord: Arc<dyn Coordinator> = Arc::new(InProcessCoordinator::new(store.clone()));
    let n = node(&store, &coord);
    deploy(&n, "pe:go");
    fs.fail_deployment_read("pe:go");
    let before = fs.injected();
    let (s, body) = put_props(&n, "pe:go", COUNT);
    assert!(fs.injected() > before, "the deployment read never failed (intercept did not fire)");
    assert_eq!(s, StatusCode::SERVICE_UNAVAILABLE, "a store read error is not an absent verb: {body}");
    fs.heal();
    assert_eq!(stored_props(&n, "pe:go"), 0, "nothing was written");
}
