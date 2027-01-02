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
use crate::store::{MemStore, RegistrationRecord, Store};
use crate::tests::grants_tests::token;
use crate::tests::link_at_deploy_tests::verb_component;
use crate::wasm_exec::{InvokeError, WasmtimeExecutor};

/// `InProcessCoordinator` that claims to span nodes. Both nodes share ONE instance, so its
/// stripes model the cluster lock.
pub(crate) struct SpanningCoord(pub(crate) InProcessCoordinator);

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

pub(crate) struct Node {
    pub(crate) st: Arc<AppState>,
    pub(crate) exec: Arc<WasmtimeExecutor>,
}

pub(crate) fn node(store: &Arc<dyn Store>, coord: &Arc<dyn Coordinator>) -> Node {
    let exec = Arc::new(
        WasmtimeExecutor::with_backends(
            store.clone(),
            coord.clone(),
            Arc::new(crate::quota::Quotas::from_env()),
            crate::wasm_exec::StoreRole::Server,
        )
        .expect("executor"),
    );
    let st = crate::tests::http_tests::mk_state_bound(
        exec.clone(),
        Some(crate::tests::grants_tests::SECRET.to_vec()),
        Default::default(),
        crate::policy::ObjectBinding::Implicit,
    );
    let mut st = Arc::try_unwrap(st).unwrap_or_else(|_| panic!("state already shared"));
    st.store = store.clone();
    st.coordinator = coord.clone();
    Node { st: Arc::new(st), exec }
}

fn pair() -> (Node, Node) {
    let store: Arc<dyn Store> = Arc::new(MemStore::new());
    pair_on(store.clone(), store)
}

/// As [`pair`], with node B reading through `b`, a view of node A's store.
pub(crate) fn pair_on(a: Arc<dyn Store>, b: Arc<dyn Store>) -> (Node, Node) {
    let coord: Arc<dyn Coordinator> =
        Arc::new(SpanningCoord(InProcessCoordinator::new(a.clone()).expect("coordinator")));
    (node(&a, &coord), node(&b, &coord))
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
fn send_bg(
    st: &Arc<AppState>,
    method: &'static str,
    uri: String,
    ctype: &'static str,
    body: Vec<u8>,
) -> Receiver<Reply> {
    let (tx, rx) = channel();
    let st = st.clone();
    std::thread::spawn(move || {
        let _ = tx.send(send(&st, method, &uri, ctype, body));
    });
    rx
}

fn deploy(n: &Node, route: &str) {
    let (s, b) =
        send(&n.st, "POST", &format!("/act/modules?verb={route}&kind=action"), "application/wasm", verb_component(""));
    assert_eq!(s, StatusCode::CREATED, "deploy {route}: {b}");
}

fn policy_uri(route: &str) -> String {
    format!("/act/{route}/policy")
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

/// Control: with no reconcile running both nodes' writes succeed, at an exact route and at an instance path.
fn mn_policy_put_control_without_a_running_reconcile() {
    let (a, b) = pair();
    deploy(&a, "mnc:go");
    deploy(&a, "mnc/{id}:go");
    b.exec.reload_route("mnc:go");
    b.exec.reload_route("mnc/{id}:go");
    assert_eq!(send(&b.st, "PUT", &policy_uri("mnc:go"), "application/json", PUBLIC.into()).0, StatusCode::NO_CONTENT);
    assert_eq!(
        send(&b.st, "PUT", &policy_uri("mnc/x:go"), "application/json", PUBLIC.into()).0,
        StatusCode::NOT_FOUND,
        "nothing is defined at the instance path yet"
    );
    assert_eq!(put_code(&b, "mnc/x:go").0, StatusCode::CREATED);
    assert_eq!(
        send(&a.st, "PUT", &policy_uri("mnc/x:go"), "application/json", PUBLIC.into()).0,
        StatusCode::NO_CONTENT
    );
}

fn put_code(n: &Node, route: &str) -> Reply {
    send(&n.st, "PUT", &format!("/act/{route}/code"), "application/wasm", verb_component(""))
}

fn mn_policy_put_does_not_wait_for_resync() {
    let (a, b) = pair();
    deploy(&a, "mnp:go");
    b.exec.reload_route("mnp:go");
    assert!(b.exec.verb_registration_at("mnp:go").is_some(), "control: B knows the route");
    let mut hold = HeldReconcile::on(&b);
    let rx = send_bg(&b.st, "PUT", policy_uri("mnp:go"), "application/json", PUBLIC.into());
    let (s, body) = rx.recv_timeout(Duration::from_secs(5)).expect(
        "B's policy PUT waited on the registry-wide reconcile mutex while holding cluster locks (restact#1177)",
    );
    assert_eq!(s, StatusCode::NO_CONTENT, "{body}");
    hold.release();
}

fn mn_instance_write_waiting_on_resync_holds_no_cluster_lock() {
    let (a, b) = pair();
    deploy(&a, "mni/{id}:go");
    b.exec.reload_route("mni/{id}:go");
    assert!(b.exec.verb_info("mni/x:go").is_some(), "control: B resolves the instance path to the pattern");
    let mut hold = HeldReconcile::on(&b);
    let code_uri = || "/act/mni/x:go/code".to_string();
    let rx_b = send_bg(&b.st, "PUT", code_uri(), "application/wasm", verb_component(""));
    // B's write has to be waiting on the mutex (its pattern re-read); otherwise this cell proves nothing.
    std::thread::sleep(Duration::from_millis(500));
    assert!(
        rx_b.try_recv().is_err(),
        "B's instance write answered although the reconcile mutex is held (intercept did not fire)"
    );
    let rx_a = send_bg(&a.st, "PUT", code_uri(), "application/wasm", verb_component(""));
    let (s, body) = rx_a
        .recv_timeout(Duration::from_secs(5))
        .expect("A's write on the same instance route blocked on the cluster lock held by B's write waiting on a reconcile (restact#1177)");
    assert_eq!(s, StatusCode::CREATED, "{body}");
    hold.release();
    let (sb, bb) = rx_b.recv_timeout(Duration::from_secs(10)).expect("B's write finishes once the reconcile ends");
    assert_eq!(sb, StatusCode::NO_CONTENT, "B edits the definition A created: {bb}");
}

#[test]
fn mn_policy_control_wait_write_cases() {
    crate::tests::test_support::run_cases!(
        mn_policy_put_control_without_a_running_reconcile,
        mn_policy_put_does_not_wait_for_resync,
        mn_instance_write_waiting_on_resync_holds_no_cluster_lock,
    );
}

// ---- restact#1167: instance-path writes authorize against the store-resolved definition ----

// `read` is what lets bob save code at an instance path; `write` is not needed there.
const BOB_WRITES: &str = r#"{"read":["public"],"write":["sub:bob"]}"#;

/// A: the generic definition `<o>/{id}:go` that bob may write; B loads it (and nothing else).
fn generic_for_bob(a: &Node, b: &Node, o: &str) {
    let generic = format!("{o}/{{id}}:go");
    deploy(a, &generic);
    assert_eq!(
        send(&a.st, "PUT", &policy_uri(&generic), "application/json", BOB_WRITES.into()).0,
        StatusCode::NO_CONTENT
    );
    b.exec.reload_route(&generic);
}

fn bob_puts_code(b: &Node, o: &str) -> Reply {
    send_as(&b.st, "bob", "PUT", &format!("/act/{o}/x/b/y:go/code"), "application/wasm", verb_component(""))
}

fn instance_stored(a: &Node, o: &str) -> bool {
    a.st.store.deployment(&format!("{o}/x/b/y:go")).expect("store read").is_some()
}

/// Control (green before and after): no specific definition anywhere, bob's write on the instance path lands.
fn mn_instance_write_control() {
    let (a, b) = pair();
    generic_for_bob(&a, &b, "mnk");
    let (s, body) = bob_puts_code(&b, "mnk");
    assert_eq!(s, StatusCode::CREATED, "control: bob may override under the generic definition: {body}");
    assert!(instance_stored(&a, "mnk"));
}

fn mn_instance_write_sees_peer_specific_definition() {
    let (a, b) = pair();
    generic_for_bob(&a, &b, "mns");
    deploy(&a, "mns/{id}/b/{id}:go"); // owner-only, stored by a peer; B has not loaded it
    assert!(
        b.exec.verb_registration_at("mns/{id}/b/{id}:go").is_none(),
        "control: B has not loaded the specific definition"
    );
    let (s, body) = bob_puts_code(&b, "mns");
    assert_eq!(
        s,
        StatusCode::FORBIDDEN,
        "B authorized against its stale generic definition, not the stored specific one: {body}"
    );
    assert!(!instance_stored(&a, "mns"), "a refused write must store nothing");
}

/// Two specific definitions sit between the generic one and the path (`o/{id}/b/{id}` and
/// `o/{id}/b`, both owner-only); a peer deletes both. Refreshing only the most specific one this
/// node resolves leaves the second stale and still refuses bob.
fn mn_instance_write_sees_peer_removed_specific_definition() {
    let (a, b) = pair();
    generic_for_bob(&a, &b, "mnr");
    for specific in ["mnr/{id}/b/{id}:go", "mnr/{id}/b:go"] {
        deploy(&a, specific);
        b.exec.reload_route(specific);
        assert!(b.exec.verb_registration_at(specific).is_some(), "control: B holds {specific}");
    }
    for specific in ["mnr/{id}/b/{id}:go", "mnr/{id}/b:go"] {
        let (s, body) = send(&a.st, "DELETE", &format!("/act/{specific}/code"), "application/json", vec![]);
        assert!(s.is_success(), "A removes {specific}: {s} {body}");
        assert!(a.st.store.deployment(specific).expect("store read").is_none(), "control: the {specific} row is gone");
    }
    let (s, body) = bob_puts_code(&b, "mnr");
    assert_eq!(s, StatusCode::CREATED, "B still enforced a removed specific definition: {body}");
}

/// Node B has loaded neither definition: it overrides the one the store holds, and edits (here: refuses bob)
/// an exact record a peer stored.
fn mn_override_reads_the_store_not_the_stale_registry() {
    let (a, b) = pair();
    generic_for_bob(&a, &b, "mnw1");
    let generic = "mnw2/{id}:go";
    deploy(&a, generic);
    assert_eq!(
        send(&a.st, "PUT", &policy_uri(generic), "application/json", BOB_WRITES.into()).0,
        StatusCode::NO_CONTENT
    );
    assert!(b.exec.verb_registration_at(generic).is_none(), "control: B has not loaded {generic}");
    let (s, body) = bob_puts_code(&b, "mnw2");
    assert_eq!(s, StatusCode::CREATED, "B missed the stored definition: {body}");
    deploy(&a, "mnw1/x/b/y:go");
    let (s, body) = bob_puts_code(&b, "mnw1");
    assert_eq!(s, StatusCode::FORBIDDEN, "B overrode a definition a peer stored at the exact route: {body}");
}

#[test]
fn mn_instance_write_control_sees_peer_cases() {
    crate::tests::test_support::run_cases!(
        mn_override_reads_the_store_not_the_stale_registry,
        mn_instance_write_control,
        mn_instance_write_sees_peer_specific_definition,
        mn_instance_write_sees_peer_removed_specific_definition,
    );
}

/// A peer deletes the exact key while B's write waits for the cluster lock: B answers 503 and writes nothing.
fn mn_exact_key_deleted_during_wait_is_503() {
    let fs = crate::tests::fault_store_tests::FaultStore::new(Arc::new(MemStore::new()));
    let store: Arc<dyn Store> = fs.clone();
    let coord: Arc<dyn Coordinator> =
        Arc::new(SpanningCoord(InProcessCoordinator::new(store.clone()).expect("coordinator")));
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
    let (tx, rx) = channel();
    let st = b.st.clone();
    std::thread::spawn(move || {
        let ct = Some("application/json");
        let _ = tx.send(send_full(&st, "alice", "PUT", &policy_uri("mnw:go"), ct, &[], PUBLIC.into()));
    });
    read.recv_timeout(Duration::from_secs(10))
        .expect("B read the exact key from the store before the row is deleted (intercept did not fire)");
    assert!(rx.try_recv().is_err(), "B's write answered although the cluster lock is held (intercept did not fire)");
    a.st.store.delete_deployment("mnw:go").expect("a peer deletes the row");
    drop(release);
    let (s, h, body) = rx.recv_timeout(Duration::from_secs(10)).expect("B's write finishes once the lock is released");
    assert_eq!(s, StatusCode::SERVICE_UNAVAILABLE, "the verb changed while the write waited: {body}");
    assert_eq!(h.get(header::RETRY_AFTER).and_then(|v| v.to_str().ok()), Some("1"), "{body}");
    assert!(a.st.store.deployment("mnw:go").expect("store read").is_none(), "nothing was written");
}

/// B still holds the exact instance key K that a peer deleted, and the wildcard's policy changed on the peer.
/// `refresh_definitions` resolves to K itself and does nothing; the section then drops K and must not decide
/// on a wildcard nobody re-read.
fn mn_stale_exact_instance_key_falls_back_to_a_fresh_wildcard() {
    let (a, b) = pair();
    generic_for_bob(&a, &b, "mnf");
    deploy(&a, "mnf/7:go");
    b.exec.reload_route("mnf/7:go");
    assert!(b.exec.verb_registration_at("mnf/7:go").is_some(), "control: B holds K");
    let (s, body) = send(&a.st, "DELETE", "/act/mnf/7:go/code", "application/json", vec![]);
    assert!(s.is_success(), "a peer deletes K: {s} {body}");
    let (s, body) = send(
        &a.st,
        "PUT",
        &policy_uri("mnf/{id}:go"),
        "application/json",
        r#"{"write":["owner"],"read":["owner"]}"#.into(),
    );
    assert_eq!(s, StatusCode::NO_CONTENT, "the peer closes the wildcard to bob: {body}");
    let (s, body) = send_as(&b.st, "bob", "PUT", "/act/mnf/7:go/code", "application/wasm", verb_component(""));
    assert_eq!(s, StatusCode::FORBIDDEN, "B decided on its stale copy of the wildcard policy: {body}");
    assert!(a.st.store.deployment("mnf/7:go").expect("store read").is_none(), "a refused write stores nothing");
}

// ---- restact#1168: property declarations are checked against the store under a per-pattern lock ----

const COUNT: &str = r#"{"dataProperties":[{"name":"count"}]}"#;

fn props_uri(route: &str) -> String {
    format!("/act/{route}/props")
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
fn mn_exact_deleted_instance_conflict_cases() {
    crate::tests::test_support::run_cases!(
        mn_exact_key_deleted_during_wait_is_503,
        mn_stale_exact_instance_key_falls_back_to_a_fresh_wildcard,
        mn_props_conflict_with_peer_declaration_is_409,
    );
}

fn mn_props_no_false_conflict_after_peer_removed_it() {
    let (a, b) = pair();
    two_verbs(&a, &b, "mpr");
    assert_eq!(put_props(&a, "mpr:a", COUNT).0, StatusCode::NO_CONTENT);
    b.exec.reload_route("mpr:a");
    assert_eq!(b.exec.verb_props("mpr:a").map(|p| p.len()), Some(1), "control: B's registry holds the declaration");
    assert_eq!(put_props(&a, "mpr:a", r#"{"dataProperties":[]}"#).0, StatusCode::NO_CONTENT, "A drops it");
    let (s, body) = put_props(&b, "mpr:b", COUNT);
    assert_eq!(s, StatusCode::NO_CONTENT, "B refused on a declaration the store no longer holds: {body}");
    assert_eq!(stored_props(&a, "mpr:b"), 1);
}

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
        assert_eq!(
            got,
            [StatusCode::NO_CONTENT, StatusCode::CONFLICT],
            "object {o}: exactly one 204 and one 409 ({ba} / {bb})"
        );
        assert_eq!(
            stored_props(&a, &format!("{o}:a")) + stored_props(&a, &format!("{o}:b")),
            1,
            "object {o}: the store declares count once"
        );
    }
}

fn mn_props_conflict_store_error_is_503() {
    let fs = crate::tests::fault_store_tests::FaultStore::new(Arc::new(MemStore::new()));
    let store: Arc<dyn Store> = fs.clone();
    let coord: Arc<dyn Coordinator> =
        Arc::new(SpanningCoord(InProcessCoordinator::new(store.clone()).expect("coordinator")));
    let (a, b) = (node(&store, &coord), node(&store, &coord));
    two_verbs(&a, &b, "mpe");
    assert_eq!(put_props(&a, "mpe:a", COUNT).0, StatusCode::NO_CONTENT);
    fs.fail_deployment_routes();
    let (s, body) = put_props(&b, "mpe:b", COUNT);
    assert!(fs.injected() > 0, "the stored-declaration read never ran (intercept did not fire)");
    assert_eq!(s, StatusCode::SERVICE_UNAVAILABLE, "an unreadable store must not admit a declaration: {body}");
    assert!(
        body.contains("declarations could not be read"),
        "the 503 is the #1168 store check's, not the #1167 refresh's: {body}"
    );
    fs.heal();
    assert_eq!(stored_props(&a, "mpe:b"), 0, "nothing was written");
}

#[test]
fn mn_props_false_concurrent_conflict_cases() {
    crate::tests::test_support::run_cases!(
        mn_props_no_false_conflict_after_peer_removed_it,
        mn_props_concurrent_declarations_one_wins,
        mn_props_conflict_store_error_is_503,
    );
}

// ---- ADR-0047: a write the reset refuses, past the request refusal and before its re-read of the record

/// The write waits for the verb's cluster lock while the reset clears the registry and stops before its
/// wipe. Refused, it loads nothing: the registry ends with no verb the store does not hold.
fn refused_write_loads_nothing(method: &'static str, prop: &str, body: &str) {
    let fs = FaultStore::new(Arc::new(MemStore::new()));
    let store: Arc<dyn Store> = fs.clone();
    let (a, _b) = pair_on(store.clone(), store);
    deploy(&a, "mrs:go");
    let rt = tokio::runtime::Builder::new_current_thread().build().expect("runtime");
    let gate = rt.block_on(a.st.reset_gate.hold());

    let (held_tx, held_rx) = channel::<()>();
    let (release, release_rx) = channel::<()>();
    let co = a.st.coordinator.clone();
    std::thread::spawn(move || {
        let _ = co.with_locks(&["verb:mrs:go"], &mut || {
            let _ = held_tx.send(());
            let _ = release_rx.recv_timeout(Duration::from_secs(30));
            Ok(())
        });
    });
    held_rx.recv_timeout(Duration::from_secs(5)).expect("the cluster lock verb:mrs:go was taken");
    let read = fs.signal_on_deployment_read("mrs:go");
    let (tx, rx) = channel();
    let st = a.st.clone();
    let (uri, body) = (format!("/act/mrs:go/{prop}"), body.as_bytes().to_vec());
    std::thread::spawn(move || {
        let _ = tx.send(send_full(&st, "alice", method, &uri, Some("application/json"), &[], body));
    });
    read.recv_timeout(Duration::from_secs(10)).expect("the write read the record before the reset");

    let (at_wipe_tx, at_wipe) = channel::<()>();
    let (go, go_rx) = channel::<()>();
    fs.before_next_wipe(Box::new(move || {
        let _ = at_wipe_tx.send(());
        let _ = go_rx.recv_timeout(Duration::from_secs(30));
    }));
    let exec = a.exec.clone();
    let reset = std::thread::spawn(move || exec.reset().is_ok());
    at_wipe.recv_timeout(Duration::from_secs(5)).expect("the reset reached its wipe");
    drop(release);
    let (s, h, reply) = rx.recv_timeout(Duration::from_secs(10)).expect("the write answers while the reset runs");
    drop(go);
    assert!(reset.join().expect("reset thread"), "the reset completes");
    drop(gate);

    assert_eq!(s, StatusCode::SERVICE_UNAVAILABLE, "{method}: {reply}");
    assert_eq!(h.get(header::RETRY_AFTER).and_then(|v| v.to_str().ok()), Some("1"), "{method}: {reply}");
    assert!(reply.contains("the host is being reset; retry"), "{method}: {reply}");
    assert!(a.st.store.deployment("mrs:go").expect("store read").is_none(), "control: the store is wiped");
    assert!(a.exec.verb_registration_at("mrs:go").is_none(), "{method}: the registry holds a verb the store does not");
}

fn mn_props_write_refused_by_a_reset_loads_nothing() {
    refused_write_loads_nothing("PUT", "props", COUNT);
}

fn mn_verb_removal_refused_by_a_reset_loads_nothing() {
    refused_write_loads_nothing("DELETE", "code", "");
}

#[test]
fn mn_reset_refused_write_cases() {
    crate::tests::test_support::run_cases!(
        mn_props_write_refused_by_a_reset_loads_nothing,
        mn_verb_removal_refused_by_a_reset_loads_nothing,
    );
}

/// Maintainer ruling (2026-11-07): the props: lock is taken on EVERY backend. One in-memory node, no
/// peers: A's declaration is parked between its check and its save; B's declaration of the same
/// name on the sibling verb must wait for the lock and then be refused.
fn props_declarations_on_one_object_serialize_on_a_single_node() {
    let fs = crate::tests::fault_store_tests::FaultStore::new(Arc::new(MemStore::new()));
    let store: Arc<dyn Store> = fs.clone();
    let coord: Arc<dyn Coordinator> = Arc::new(InProcessCoordinator::new(store.clone()).expect("coordinator"));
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

/// A request with no credential.
fn send_open(st: &Arc<AppState>, method: &str, uri: &str, ctype: &str, body: Vec<u8>) -> Reply {
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().expect("runtime");
    rt.block_on(async {
        let req = Request::builder()
            .method(method)
            .uri(uri)
            .header(header::CONTENT_TYPE, ctype)
            .body(Body::from(body))
            .expect("request");
        let resp = crate::grants::test_router(st).oneshot(req).await.expect("response");
        let status = resp.status();
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.expect("body");
        (status, String::from_utf8_lossy(&bytes).to_string())
    })
}

/// [`send_open`] on a detached thread; the reply arrives on the channel.
fn send_open_bg(st: &Arc<AppState>, uri: String, body: String) -> Receiver<Reply> {
    let (tx, rx) = channel();
    let st = st.clone();
    std::thread::spawn(move || {
        let _ = tx.send(send_open(&st, "PUT", &uri, "application/json", body.into_bytes()));
    });
    rx
}

fn deploy_open(n: &Node, route: &str) {
    let uri = format!("/act/modules?verb={route}&kind=action");
    let (s, b) = send_open(&n.st, "POST", &uri, "application/wasm", verb_component(""));
    assert_eq!(s, StatusCode::CREATED, "deploy {route}: {b}");
}

fn put_props_open(n: &Node, route: &str, body: &str) -> Reply {
    send_open(&n.st, "PUT", &props_uri(route), "application/json", body.as_bytes().to_vec())
}

/// A node with no authentication configured.
fn open_node(store: &Arc<dyn Store>, coord: &Arc<dyn Coordinator>) -> Node {
    let mut n = node(store, coord);
    let mut st = Arc::try_unwrap(n.st).unwrap_or_else(|_| panic!("state already shared"));
    st.jwt_secret = None;
    n.st = Arc::new(st);
    n
}

fn shared_count() -> String {
    r#"{"dataProperties":[{"name":"count","scope":"shared"}]}"#.to_string()
}

/// A's declaration on `first` is parked between its check and its save; B's on `second` must wait.
fn assert_second_waits_for_first(first: &str, second: &str, declaration: &str, want: StatusCode) {
    let fs = crate::tests::fault_store_tests::FaultStore::new(Arc::new(MemStore::new()));
    let store: Arc<dyn Store> = fs.clone();
    let coord: Arc<dyn Coordinator> = Arc::new(InProcessCoordinator::new(store.clone()).expect("coordinator"));
    let n = open_node(&store, &coord);
    deploy_open(&n, &first.replace('{', "%7B").replace('}', "%7D"));
    deploy_open(&n, &second.replace('{', "%7B").replace('}', "%7D"));
    let uri = |r: &str| props_uri(&r.replace('{', "%7B").replace('}', "%7D"));
    let park = fs.park_next_put_deployment();
    let ra = send_open_bg(&n.st, uri(first), declaration.into());
    if !park.wait_reached(Duration::from_secs(10)) {
        park.release();
        panic!("{first}: the declaration never reached its save (intercept did not fire)");
    }
    let rb = send_open_bg(&n.st, uri(second), declaration.into());
    let early = rb.recv_timeout(Duration::from_millis(700));
    park.release();
    assert!(early.is_err(), "{second} was decided while {first} was between its check and its save: {early:?}");
    let (sa, ba) = ra.recv_timeout(Duration::from_secs(10)).expect("A answers once released");
    let (sb, bb) = rb.recv_timeout(Duration::from_secs(10)).expect("B answers once A is done");
    assert_eq!((sa, sb), (StatusCode::NO_CONTENT, want), "{first} then {second}: {ba} / {bb}");
}

fn overlapping_patterns_with_wildcard_first_segments_serialize() {
    assert_second_waits_for_first("{a}/b:x", "p/{c}:y", &shared_count(), StatusCode::CONFLICT);
    assert_second_waits_for_first("p/{c}:y", "{a}/b:x", &shared_count(), StatusCode::CONFLICT);
}

fn patterns_with_as_many_segments_and_other_first_segments_serialize() {
    assert_second_waits_for_first("q/r:x", "s/t:y", COUNT, StatusCode::NO_CONTENT);
}

/// B's registry does not hold the peer's declaration: the overlap is found in the store.
fn a_peers_overlapping_declaration_is_found_in_the_store() {
    let store: Arc<dyn Store> = Arc::new(MemStore::new());
    let coord: Arc<dyn Coordinator> =
        Arc::new(SpanningCoord(InProcessCoordinator::new(store.clone()).expect("coordinator")));
    let (a, b) = (open_node(&store, &coord), open_node(&store, &coord));
    let (first, second) = ("%7Ba%7D/b:x", "p/%7Bc%7D:y");
    deploy_open(&a, first);
    deploy_open(&a, second);
    b.exec.reload_route("{id}/b:x");
    b.exec.reload_route("p/{id}:y");
    let (s, body) = put_props_open(&a, first, &shared_count());
    assert_eq!(s, StatusCode::NO_CONTENT, "{body}");
    assert_eq!(b.exec.verb_props("{id}/b:x").map(|p| p.len()), Some(0), "control: B has not loaded it");
    let (s, body) = put_props_open(&b, second, &shared_count());
    assert_eq!(s, StatusCode::CONFLICT, "B did not check the stored declarations: {body}");
    assert_eq!(stored_props(&a, "p/{id}:y"), 0, "the refused declaration stores nothing");
}

#[test]
fn overlapping_declaration_lock_cases() {
    crate::tests::test_support::run_cases!(
        overlapping_patterns_with_wildcard_first_segments_serialize,
        patterns_with_as_many_segments_and_other_first_segments_serialize,
        a_peers_overlapping_declaration_is_found_in_the_store,
    );
}

/// Store a root-scope definition (an operator-only deploy over HTTP) as a copy of an ordinary one.
pub(crate) fn store_root_scope(a: &Node, route: &str, write: Vec<String>) {
    let seed = format!("seed{}:go", a.st.store.deployments().expect("store read").len());
    deploy(a, &seed);
    let mut rec = a.st.store.deployment(&seed).expect("store read").expect("seed stored");
    rec.route = route.to_string();
    rec.write = write;
    a.st.store.put_deployment(&rec).expect("store write");
}

/// A leading-wildcard definition `{id}:go` a peer stored is found by the `{id}` scan prefix: B holds
/// only the root `:go` (bob may write), the peer's `{id}:go` is owner-only and resolves deeper.
fn mn_instance_write_sees_peer_leading_wildcard_definition() {
    let (a, b) = pair();
    store_root_scope(&a, ":go", vec!["sub:bob".into()]);
    b.exec.reload_route(":go");
    store_root_scope(&a, "{id}:go", vec!["owner".into()]);
    assert!(b.exec.verb_registration_at("{id}:go").is_none(), "control: B has not loaded {{id}}:go");
    let (s, body) = send_as(&b.st, "bob", "PUT", "/act/x:go/code", "application/wasm", verb_component(""));
    assert_eq!(s, StatusCode::FORBIDDEN, "B decided on the root definition, not the stored {{id}}:go: {body}");
    assert!(a.st.store.deployment("x:go").expect("store read").is_none(), "a refused write stores nothing");
}

/// A root verb a peer stored is found by the `:` scan prefix: B holds nothing, the peer's `:go` is owner-only.
fn mn_instance_write_sees_peer_root_definition() {
    let (a, b) = pair();
    store_root_scope(&a, ":go", vec!["owner".into()]);
    assert!(b.exec.verb_registration_at(":go").is_none(), "control: B has not loaded :go");
    let (s, body) = send_as(&b.st, "bob", "PUT", "/act/x:go/code", "application/wasm", verb_component(""));
    assert_eq!(s, StatusCode::FORBIDDEN, "B decided without the stored root definition: {body}");
    assert!(a.st.store.deployment("x:go").expect("store read").is_none(), "a refused write stores nothing");
}

#[test]
fn props_declarations_object_write_sees_cases() {
    crate::tests::test_support::run_cases!(
        props_declarations_on_one_object_serialize_on_a_single_node,
        mn_instance_write_sees_peer_leading_wildcard_definition,
        mn_instance_write_sees_peer_root_definition,
    );
}

/// The store scan of an instance write fails: 503 and nothing written.
fn mn_instance_write_store_scan_error_is_503() {
    let fs = crate::tests::fault_store_tests::FaultStore::new(Arc::new(MemStore::new()));
    let store: Arc<dyn Store> = fs.clone();
    let coord: Arc<dyn Coordinator> =
        Arc::new(SpanningCoord(InProcessCoordinator::new(store.clone()).expect("coordinator")));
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
fn mn_props_conflict_with_native_declaration_is_409() {
    let (a, b) = pair();
    for n in [&a, &b] {
        let mut spec = crate::wasm_exec::NativeVerbSpec::new(
            crate::wasm_exec::VerbKind::Function,
            crate::policy::Policy::default_for("anonymous"),
        );
        spec.data_properties = vec![crate::policy::PropertyDef {
            name: "count".to_string(),
            scope: crate::policy::PropScope::Instance,
            final_: false,
            ty: None,
            default: None,
            max_bytes: None,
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

/// Deploy as bob.
fn deploy_bob(n: &Node, route: &str) {
    let uri = format!("/act/modules?verb={route}&kind=action");
    let (s, b) = send_as(&n.st, "bob", "POST", &uri, "application/wasm", verb_component(""));
    assert_eq!(s, StatusCode::CREATED, "deploy {route}: {b}");
}

fn history(n: &Node, route: &str) -> Reply {
    send(&n.st, "GET", &format!("/act/{route}/history"), "application/json", Vec::new())
}

fn mn_history_list_reads_a_declaration_the_node_has_not_loaded() {
    let (a, b) = pair();
    for v in ["mph/x:a", "mph/%7Bid%7D:b"] {
        deploy(&a, v);
    }
    b.exec.reload_route("mph/x:a");
    b.exec.reload_route("mph/{id}:b");
    assert_eq!(put_props(&a, "mph/x:a", COUNT).0, StatusCode::NO_CONTENT);
    assert_eq!(put_props(&a, "mph/%7Bid%7D:b", COUNT).0, StatusCode::NO_CONTENT);
    assert_eq!(b.exec.verb_props("mph/{id}:b").map(|p| p.len()), Some(0), "control: B has not loaded it");
    let (s, body) = history(&b, "mph/x:a");
    assert_eq!(s, StatusCode::OK, "{body}");
    let got: serde_json::Value = serde_json::from_str(&body).expect("json");
    assert_eq!(
        got["propertyOverlaps"],
        serde_json::json!([{"name": "count", "kind": "same-level", "route": "mph/{id}:b"}]),
        "{body}"
    );
}

/// The other verb's record failing to read, whichever way the store is asked, is 503 and not an empty list.
fn mn_history_list_store_error_is_503() {
    // A leading wildcard is deployed by the operator only, so that leg runs without authentication.
    for (open, own, other, other_stored) in
        [(false, "mpi/x:a", "mpi/%7Bid%7D:b", "mpi/{id}:b"), (true, "%7Ba%7D/mpj:a", "mpk/%7Bc%7D:b", "mpk/{id}:b")]
    {
        let fs = crate::tests::fault_store_tests::FaultStore::new(Arc::new(MemStore::new()));
        let store: Arc<dyn Store> = fs.clone();
        let coord: Arc<dyn Coordinator> =
            Arc::new(SpanningCoord(InProcessCoordinator::new(store.clone()).expect("coordinator")));
        let n = if open { open_node(&store, &coord) } else { node(&store, &coord) };
        let ask: fn(&Arc<AppState>, &str, &str, &str, Vec<u8>) -> Reply = if open { send_open } else { send };
        for route in [own, other] {
            let uri = format!("/act/modules?verb={route}&kind=action");
            let (s, body) = ask(&n.st, "POST", &uri, "application/wasm", verb_component(""));
            assert_eq!(s, StatusCode::CREATED, "deploy {route}: {body}");
        }
        assert_eq!(ask(&n.st, "PUT", &props_uri(own), "application/json", COUNT.into()).0, StatusCode::NO_CONTENT);
        let history = || ask(&n.st, "GET", &format!("/act/{own}/history"), "application/json", Vec::new());
        assert_eq!(history().0, StatusCode::OK, "control: {own}");
        fs.fail_deployment_read(other_stored);
        let (s, body) = history();
        assert!(fs.injected() > 0, "{own}: the other record was never read on its own");
        assert_eq!(s, StatusCode::SERVICE_UNAVAILABLE, "{own}: {body}");
        assert!(body.contains("declarations could not be read"), "{own}: {body}");
    }
}

/// The routes listing failing is 503 as well.
fn mn_history_list_route_listing_error_is_503() {
    let fs = crate::tests::fault_store_tests::FaultStore::new(Arc::new(MemStore::new()));
    let store: Arc<dyn Store> = fs.clone();
    let coord: Arc<dyn Coordinator> =
        Arc::new(SpanningCoord(InProcessCoordinator::new(store.clone()).expect("coordinator")));
    let n = node(&store, &coord);
    deploy(&n, "mpl/x:a");
    assert_eq!(put_props(&n, "mpl/x:a", COUNT).0, StatusCode::NO_CONTENT);
    fs.fail_deployment_routes();
    let (s, body) = history(&n, "mpl/x:a");
    assert!(fs.injected() > 0, "the route listing never ran");
    assert_eq!(s, StatusCode::SERVICE_UNAVAILABLE, "{body}");
    assert!(body.contains("declarations could not be read"), "{body}");
}

/// Describing a refusal reads the policies of the verbs it may name, after the declaration locks are
/// released: another declaration under the same lock is decided meanwhile.
fn another_declaration_is_decided_while_a_refusal_is_described() {
    let fs = crate::tests::fault_store_tests::FaultStore::new(Arc::new(MemStore::new()));
    let store: Arc<dyn Store> = fs.clone();
    let coord: Arc<dyn Coordinator> = Arc::new(InProcessCoordinator::new(store.clone()).expect("coordinator"));
    let n = node(&store, &coord);
    deploy(&n, "mpd/%7Bid%7D:a");
    deploy(&n, "mpd/y:c");
    deploy_bob(&n, "mpd/x:b");
    let readers = br#"{"read":["owner","readers:mpdgate"]}"#.to_vec();
    let (s, body) = send(&n.st, "PUT", "/act/mpd/%7Bid%7D:a/policy", "application/json", readers);
    assert!(s.is_success(), "setup policy: {s} {body}");
    assert_eq!(put_props(&n, "mpd/%7Bid%7D:a", COUNT).0, StatusCode::NO_CONTENT);
    let park = fs.park_next_get_attrs("mpdgate");
    let (tx, ra) = channel();
    let st = n.st.clone();
    std::thread::spawn(move || {
        let _ = tx.send(send_as(&st, "bob", "PUT", &props_uri("mpd/x:b"), "application/json", COUNT.into()));
    });
    if !park.wait_reached(Duration::from_secs(10)) {
        park.release();
        panic!("the refusal never read the object its policy names (intercept did not fire)");
    }
    let other = r#"{"dataProperties":[{"name":"other"}]}"#;
    let rb = send_bg(&n.st, "PUT", props_uri("mpd/y:c"), "application/json", other.into());
    let early = rb.recv_timeout(Duration::from_secs(5));
    park.release();
    assert!(
        matches!(early, Ok((StatusCode::NO_CONTENT, _))),
        "the other declaration waited for the refusal to be described: {early:?}"
    );
    let (s, body) = ra.recv_timeout(Duration::from_secs(10)).expect("the refusal answers");
    assert_eq!(s, StatusCode::CONFLICT, "{body}");
}

#[test]
fn declaration_history_and_refusal_cases() {
    crate::tests::test_support::run_cases!(
        mn_history_list_reads_a_declaration_the_node_has_not_loaded,
        mn_history_list_store_error_is_503,
        mn_history_list_route_listing_error_is_503,
        another_declaration_is_decided_while_a_refusal_is_described,
    );
}

/// restact#1168 review: an instance-path props write with no stored record at the concrete key is
/// 404 on every backend, before any store check.
fn mn_props_absent_instance_record_is_404_not_a_conflict() {
    let (a, _b) = pair();
    deploy(&a, "mn3/{id}:b");
    deploy(&a, "mn3/7:x");
    assert_eq!(put_props(&a, "mn3/7:x", COUNT).0, StatusCode::NO_CONTENT);
    let (s, body) = put_props(&a, "mn3/7:b", COUNT);
    assert_eq!(s, StatusCode::NOT_FOUND, "{body}");
}

#[test]
fn mn_instance_write_conflict_absent_cases() {
    crate::tests::test_support::run_cases!(
        mn_instance_write_store_scan_error_is_503,
        mn_props_conflict_with_native_declaration_is_409,
        mn_props_absent_instance_record_is_404_not_a_conflict,
    );
}

// ---- review fixes ----

/// A candidate that cannot be loaded and could never be chosen (the root `:go`, whose blob is gone)
/// must not fail a write that the healthy `o/{id}:go` decides.
fn mn_unloadable_less_specific_candidate_does_not_fail_the_write() {
    let (a, b) = pair();
    store_root_scope(&a, ":go", vec!["owner".into()]);
    let mut rec = a.st.store.deployment(":go").expect("store read").expect("stored");
    rec.sha256 = "ff".repeat(32); // the code blob is absent
    a.st.store.put_deployment(&rec).expect("store write");
    generic_for_bob(&a, &b, "mnu");
    let (s, body) = bob_puts_code(&b, "mnu");
    assert_eq!(s, StatusCode::CREATED, "an unloadable root definition failed a write the generic one decides: {body}");
}

/// The unloadable candidate IS the more specific one: the write must still fail closed (503).
fn mn_unloadable_more_specific_candidate_still_fails_the_write() {
    let (a, b) = pair();
    generic_for_bob(&a, &b, "mnv");
    deploy(&a, "mnv/{id}/b/{id}:go");
    let mut rec = a.st.store.deployment("mnv/{id}/b/{id}:go").expect("store read").expect("stored");
    rec.sha256 = "ff".repeat(32);
    a.st.store.put_deployment(&rec).expect("store write");
    let (s, body) = bob_puts_code(&b, "mnv");
    assert_eq!(s, StatusCode::SERVICE_UNAVAILABLE, "{body}");
    assert!(
        body.contains("operator must repair") && !body.contains("retry"),
        "a permanent fault must not say retry: {body}"
    );
}

/// The reown error paths hold the cluster lock, so they must not wait on a running reconcile (#1177).
fn mn_reown_error_path_does_not_wait_for_a_running_reconcile() {
    let fs = crate::tests::fault_store_tests::FaultStore::new(Arc::new(MemStore::new()));
    let store: Arc<dyn Store> = fs.clone();
    let coord: Arc<dyn Coordinator> =
        Arc::new(SpanningCoord(InProcessCoordinator::new(store.clone()).expect("coordinator")));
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
    assert!(rx
        .recv_timeout(Duration::from_secs(3))
        .expect("reown waited on the reconcile mutex while holding the lock"));
}

#[test]
fn mn_unloadable_less_more_error_cases() {
    crate::tests::test_support::run_cases!(
        mn_unloadable_less_specific_candidate_does_not_fail_the_write,
        mn_unloadable_more_specific_candidate_still_fails_the_write,
        mn_reown_error_path_does_not_wait_for_a_running_reconcile,
    );
}

/// A blob READ fault (not an absent blob) is transient: the 503 keeps the retry text.
fn mn_blob_read_fault_on_a_candidate_says_retry() {
    let fs = crate::tests::fault_store_tests::FaultStore::new(Arc::new(MemStore::new()));
    let store: Arc<dyn Store> = fs.clone();
    let coord: Arc<dyn Coordinator> =
        Arc::new(SpanningCoord(InProcessCoordinator::new(store.clone()).expect("coordinator")));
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

fn fault_pair() -> (Arc<crate::tests::fault_store_tests::FaultStore>, Node, Node) {
    let fs = crate::tests::fault_store_tests::FaultStore::new(Arc::new(MemStore::new()));
    let store: Arc<dyn Store> = fs.clone();
    let coord: Arc<dyn Coordinator> =
        Arc::new(SpanningCoord(InProcessCoordinator::new(store.clone()).expect("coordinator")));
    let (a, b) = (node(&store, &coord), node(&store, &coord));
    (fs, a, b)
}

/// An instance write whose exact key is absent scans the store for definitions; the scan must not run under
/// this node's reconcile mutex (a LISTEN reload would queue behind it).
fn mn_scan_does_not_hold_the_reconcile_mutex() {
    let (fs, a, b) = fault_pair();
    generic_for_bob(&a, &b, "mns");
    let park = fs.park_next_deployment_routes();
    let rx = send_bg(&b.st, "PUT", "/act/mns/x/b/y:go/code".into(), "application/wasm", verb_component(""));
    assert!(
        park.wait_reached(Duration::from_secs(10)),
        "the deployment_routes scan never ran (intercept did not fire)"
    );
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
fn mn_stale_local_entry_inserted_during_the_scan_is_dropped() {
    let (fs, a, b) = fault_pair();
    generic_for_bob(&a, &b, "mnt");
    let park = fs.park_next_deployment_routes();
    let rx = send_bg(&b.st, "PUT", "/act/mnt/x/b/y:go/code".into(), "application/wasm", verb_component(""));
    assert!(park.wait_reached(Duration::from_secs(10)), "the deployment_routes scan never ran");
    let k = "mnt/{id}/b/{id}:go";
    deploy(&a, k);
    b.exec.reload_route(k); // a reconcile inserts the peer's definition after the scan started
    a.st.store.delete_deployment(k).expect("peer delete");
    park.release();
    let _ = rx.recv_timeout(Duration::from_secs(30));
    assert!(
        !b.exec.registry().matching_routes("mnt/x/b/y", "go").iter().any(|r| r == k),
        "the stale local entry survived"
    );
}

#[test]
fn mn_blob_read_hold_local_cases() {
    crate::tests::test_support::run_cases!(
        mn_blob_read_fault_on_a_candidate_says_retry,
        mn_scan_does_not_hold_the_reconcile_mutex,
        mn_stale_local_entry_inserted_during_the_scan_is_dropped,
    );
}

fn send_with(st: &Arc<AppState>, bearer: Option<&str>, method: &str, uri: &str, ctype: &str, body: Vec<u8>) -> Reply {
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().expect("runtime");
    rt.block_on(async {
        let mut req = Request::builder().method(method).uri(uri).header(header::CONTENT_TYPE, ctype);
        if let Some(t) = bearer {
            req = req.header(header::AUTHORIZATION, format!("Bearer {t}"));
        }
        let resp = crate::grants::test_router(st)
            .oneshot(req.body(Body::from(body)).expect("request"))
            .await
            .expect("response");
        let status = resp.status();
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.expect("body");
        (status, String::from_utf8_lossy(&bytes).to_string())
    })
}

/// M3: an anonymous mutation under auth is 401 before any store read or scan.
fn mn_anonymous_mutation_under_auth_never_scans() {
    let (fs, a, b) = fault_pair();
    generic_for_bob(&a, &b, "mna");
    let (scans, reads) = (fs.route_scans(), fs.deployment_reads());
    let (s, body) = send_with(&b.st, None, "PUT", "/act/mna/x/b/y:go/policy", "application/json", PUBLIC.into());
    assert_eq!(s, StatusCode::UNAUTHORIZED, "{body}");
    assert_eq!(
        (fs.route_scans() - scans, fs.deployment_reads() - reads),
        (0, 0),
        "the refused anonymous write touched the store"
    );
    assert!(!instance_stored(&a, "mna"), "nothing was written");
}

/// A path-scoped sub-token that excludes the route is refused before any store read or scan.
fn mn_out_of_scope_delegation_never_scans() {
    let (fs, a, b) = fault_pair();
    generic_for_bob(&a, &b, "mnd");
    let (s, body) = send(&a.st, "PUT", "/act/elsewhere", "application/json", br#"{"name":"x"}"#.to_vec());
    assert_eq!(s, StatusCode::CREATED, "{body}");
    let (s, body) = send(&a.st, "POST", "/act/tokens/sub", "application/json", br#"{"prefix":"elsewhere"}"#.to_vec());
    assert_eq!(s, StatusCode::OK, "{body}");
    let sub =
        serde_json::from_str::<serde_json::Value>(&body).expect("json")["token"].as_str().expect("token").to_string();
    let (scans, reads) = (fs.route_scans(), fs.deployment_reads());
    let (s, body) = send_with(&b.st, Some(&sub), "PUT", "/act/mnd/x/b/y:go/policy", "application/json", PUBLIC.into());
    assert!(s.is_client_error(), "an out-of-scope sub-token must be refused: {s} {body}");
    assert_eq!(
        (fs.route_scans() - scans, fs.deployment_reads() - reads),
        (0, 0),
        "the refused write touched the store (status {s})"
    );
    assert!(!instance_stored(&a, "mnd"), "nothing was written");
}

/// restact#1202: a store read error while resolving the verb of a props write is 503, not 404.
fn props_store_read_error_is_503_not_404() {
    let fs = crate::tests::fault_store_tests::FaultStore::new(Arc::new(MemStore::new()));
    let store: Arc<dyn Store> = fs.clone();
    let coord: Arc<dyn Coordinator> = Arc::new(InProcessCoordinator::new(store.clone()).expect("coordinator"));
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

#[test]
fn mn_anonymous_mutation_scope_read_cases() {
    crate::tests::test_support::run_cases!(
        mn_anonymous_mutation_under_auth_never_scans,
        mn_out_of_scope_delegation_never_scans,
        props_store_read_error_is_503_not_404,
    );
}

// ---- restact#204: a management write on a peer that missed an update is decided on the STORED
// registration, never on this node's cached one. B stays stale until a request or `reload_route`
// brings it up to date.

use axum::http::HeaderMap;
use serde_json::{json, Value};

use crate::tests::fault_store_tests::FaultStore;

pub(crate) fn send_full(
    st: &Arc<AppState>,
    who: &str,
    method: &str,
    uri: &str,
    ctype: Option<&str>,
    extra: &[(&str, &str)],
    body: Vec<u8>,
) -> (StatusCode, HeaderMap, String) {
    send_bearer(st, &token(who), method, uri, ctype, extra, body)
}

/// As [`send_full`], with the bearer itself.
pub(crate) fn send_bearer(
    st: &Arc<AppState>,
    bearer: &str,
    method: &str,
    uri: &str,
    ctype: Option<&str>,
    extra: &[(&str, &str)],
    body: Vec<u8>,
) -> (StatusCode, HeaderMap, String) {
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().expect("runtime");
    rt.block_on(async {
        let mut req =
            Request::builder().method(method).uri(uri).header(header::AUTHORIZATION, format!("Bearer {bearer}"));
        if let Some(c) = ctype {
            req = req.header(header::CONTENT_TYPE, c);
        }
        for (k, v) in extra {
            req = req.header(*k, *v);
        }
        let resp = crate::grants::test_router(st)
            .oneshot(req.body(Body::from(body)).expect("request"))
            .await
            .expect("response");
        let (status, headers) = (resp.status(), resp.headers().clone());
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.expect("body");
        (status, headers, String::from_utf8_lossy(&bytes).to_string())
    })
}

/// A valid component, distinct per `i`.
pub(crate) fn comp(i: usize) -> Vec<u8> {
    verb_component(&format!(r#"(core module (func (export "f{i}")))"#))
}

fn post_module_full(
    n: &Node,
    who: &str,
    route: &str,
    query: &str,
    create_only: bool,
    c: &[u8],
) -> (StatusCode, HeaderMap, String) {
    let hdrs: &[(&str, &str)] = if create_only { &[("if-none-match", "*")] } else { &[] };
    let q = if query.is_empty() { String::new() } else { format!("&{query}") };
    send_full(&n.st, who, "POST", &format!("/act/modules?verb={route}{q}"), Some("application/wasm"), hdrs, c.to_vec())
}

pub(crate) fn post_module(n: &Node, who: &str, route: &str, query: &str, create_only: bool, c: &[u8]) -> Reply {
    let (s, _, b) = post_module_full(n, who, route, query, create_only, c);
    (s, b)
}

fn put_facet(
    n: &Node,
    who: &str,
    route: &str,
    facet: &str,
    ctype: &str,
    if_match: Option<&str>,
    body: &[u8],
) -> (StatusCode, HeaderMap, String) {
    let hdrs: Vec<(&str, &str)> = if_match.map(|t| ("if-match", t)).into_iter().collect();
    let uri = format!("/act/{}/{facet}", route.replace('{', "%7B").replace('}', "%7D"));
    send_full(&n.st, who, "PUT", &uri, Some(ctype), &hdrs, body.to_vec())
}

pub(crate) fn put_policy_as(n: &Node, who: &str, route: &str, body: Value) -> (StatusCode, HeaderMap, String) {
    put_facet(n, who, route, "policy", "application/json", None, body.to_string().as_bytes())
}

fn get_policy_as(n: &Node, who: &str, route: &str) -> (StatusCode, HeaderMap, String) {
    send_full(&n.st, who, "GET", &format!("/act/{route}/policy"), None, &[], Vec::new())
}

fn etag_of(h: &HeaderMap) -> String {
    h.get(header::ETAG).and_then(|v| v.to_str().ok()).unwrap_or("").to_string()
}

pub(crate) fn stored_row(n: &Node, route: &str) -> Option<crate::store::DeploymentRecord> {
    n.st.store.deployment(&crate::registry::canonical_route(route)).expect("store read")
}

pub(crate) fn row_json(n: &Node, route: &str) -> Value {
    serde_json::to_value(stored_row(n, route)).expect("record json")
}

/// alice deploys `route` on A (optionally with extra query), then B loads it.
fn alice_deploys_b_learns(a: &Node, b: &Node, route: &str, query: &str) {
    let (s, body) = post_module(a, "alice", route, query, false, &comp(1));
    assert_eq!(s, StatusCode::CREATED, "setup deploy of {route}: {body}");
    b.exec.reload_route(route);
}

pub(crate) const PROPS_BODY: &str =
    r#"{"dataProperties":[{"name":"note","acl":{"read":["public"],"write":["owner"]}}]}"#;

/// Create-only on a stale peer: the owner gets 412, a non-writer 403 (authorization comes first),
/// and neither touches the stored row.
fn stale_peer_create_only_is_412_for_the_owner_and_403_for_a_non_writer() {
    let (a, b) = pair();
    let route = "sp1:go";
    assert_eq!(post_module(&a, "alice", route, "kind=action", true, &comp(1)).0, StatusCode::CREATED);
    let before = row_json(&a, route);

    let (s, body) = post_module(&b, "alice", route, "kind=action", true, &comp(2));
    assert_eq!(s, StatusCode::PRECONDITION_FAILED, "create-only on a stale peer: {body}");
    let (s, body) = post_module(&b, "bob", route, "kind=action", true, &comp(2));
    assert_eq!(s, StatusCode::FORBIDDEN, "authorization comes before 412: {body}");
    assert_eq!(row_json(&a, route), before, "the refused create-only writes changed the row");
}

/// A plain deploy by another subject on a peer that never saw the route cannot take it over, and
/// the refusal leaves B with the stored owner.
fn stale_peer_plain_deploy_cannot_hijack_and_heals_the_node() {
    let (a, b) = pair();
    let route = "sp2:go";
    assert_eq!(post_module(&a, "alice", route, "kind=action", false, &comp(1)).0, StatusCode::CREATED);
    let before = row_json(&a, route);

    let (s, body) = post_module(&b, "bob", route, "kind=action", false, &comp(2));
    assert_eq!(s, StatusCode::FORBIDDEN, "bob replaced alice's verb from a stale node: {body}");
    assert_eq!(row_json(&a, route), before);
    let (s, _, body) = get_policy_as(&b, "alice", route);
    assert_eq!(s, StatusCode::OK, "{body}");
    assert_eq!(
        serde_json::from_str::<Value>(&body).unwrap()["owner"],
        json!("alice"),
        "B was not healed by the refusal: {body}"
    );
}

/// The owner's re-upload on a node that still lists the old policy keeps the policy a peer narrowed.
fn stale_peer_owner_reupload_keeps_the_narrowed_policy() {
    let (a, b) = pair();
    let route = "sp3:go";
    alice_deploys_b_learns(&a, &b, route, "kind=action&exec=public");
    assert_eq!(put_policy_as(&a, "alice", route, json!({"execute": "owner"})).0, StatusCode::NO_CONTENT);

    let (s, body) = post_module(&b, "alice", route, "kind=action", false, &comp(2));
    assert!(s.is_success(), "the owner's re-upload on B: {s} {body}");
    assert_eq!(
        stored_row(&a, route).unwrap().execute,
        vec!["owner".to_string()],
        "the narrowing did not survive the re-upload"
    );
}

#[test]
fn stale_peer_create_plain_owner_cases() {
    crate::tests::test_support::run_cases!(
        stale_peer_create_only_is_412_for_the_owner_and_403_for_a_non_writer,
        stale_peer_plain_deploy_cannot_hijack_and_heals_the_node,
        stale_peer_owner_reupload_keeps_the_narrowed_policy,
    );
}

/// A writer revoked on A cannot replace the code from B, by `PUT code`, `POST /act/modules`, or an
/// instance-path write against the revoked wildcard definition.
fn stale_peer_revoked_writer_cannot_replace_code() {
    let (a, b) = pair();
    let route = "sp4:go";
    let def = "sp4w/{id}:go";
    for r in [route, def] {
        alice_deploys_b_learns(&a, &b, r, "kind=action");
        assert_eq!(put_policy_as(&a, "alice", r, json!({"write": ["owner", "sub:bob"]})).0, StatusCode::NO_CONTENT);
        b.exec.reload_route(r);
        assert_eq!(put_policy_as(&a, "alice", r, json!({"write": ["owner"]})).0, StatusCode::NO_CONTENT, "revoke on A");
    }
    let (before, before_def) = (row_json(&a, route), row_json(&a, def));

    let (s, _, body) = put_facet(&b, "bob", route, "code", "application/wasm", None, &comp(2));
    assert_eq!(s, StatusCode::FORBIDDEN, "PUT code after the revocation: {body}");
    let (s, body) = post_module(&b, "bob", route, "kind=action", false, &comp(3));
    assert_eq!(s, StatusCode::FORBIDDEN, "POST after the revocation: {body}");
    let (s, _, body) = put_facet(&b, "bob", "sp4w/7:go", "code", "application/wasm", None, &comp(2));
    assert_eq!(s, StatusCode::FORBIDDEN, "instance write against the revoked definition: {body}");
    assert_eq!((row_json(&a, route), row_json(&a, def)), (before, before_def), "a refused write changed a row");
    assert!(stored_row(&a, "sp4w/7:go").is_none(), "no instance row may appear");
}

/// A stale `If-Match` is 412 and the refusal heals B: its next GET serves the committed tag, which
/// a retry then matches.
fn stale_peer_if_match_is_412_heals_and_returns_the_committed_tag() {
    let (a, b) = pair();
    let route = "sp5:go";
    alice_deploys_b_learns(&a, &b, route, "kind=action");
    let t0 = etag_of(&get_policy_as(&b, "alice", route).1);
    assert!(!t0.is_empty(), "B serves a policy ETag");
    let (s, h, body) = put_policy_as(&a, "alice", route, json!({"execute": ["owner", "sub:bob"]}));
    assert_eq!(s, StatusCode::NO_CONTENT, "{body}");
    let t_a = etag_of(&h);
    assert_ne!(t_a, t0, "the change moved the tag");

    let next = br#"{"execute":["owner","sub:carol"]}"#;
    let (s, _, body) = put_facet(&b, "alice", route, "policy", "application/json", Some(&t0), next);
    assert_eq!(s, StatusCode::PRECONDITION_FAILED, "the stale tag on B: {body}");
    let t1 = etag_of(&get_policy_as(&b, "alice", route).1);
    assert_eq!(t1, t_a, "B healed: its next GET serves the current tag");
    let (s, h, body) = put_facet(&b, "alice", route, "policy", "application/json", Some(&t1), next);
    assert_eq!(s, StatusCode::NO_CONTENT, "the current tag: {body}");
    let c = node(&a.st.store, &a.st.coordinator); // a node that has loaded the committed row
    assert_eq!(etag_of(&h), etag_of(&get_policy_as(&c, "alice", route).1), "the returned tag is the committed row's");
}

/// A verb deleted on A is not brought back by a policy, props, rollback or code write on B.
fn stale_peer_writes_do_not_resurrect_a_deleted_verb() {
    let (a, b) = pair();
    for op in ["policy", "props", "rollback", "code"] {
        let route = format!("sp6{op}:go");
        alice_deploys_b_learns(&a, &b, &route, "kind=action");
        if op == "props" {
            let (s, _, body) = put_facet(&a, "alice", &route, "props", "application/json", None, PROPS_BODY.as_bytes());
            assert_eq!(s, StatusCode::NO_CONTENT, "control: the props body is valid on a live verb: {body}");
        }
        let sha = stored_row(&a, &route).expect("stored").sha256;
        let (s, _, body) = send_full(&a.st, "alice", "DELETE", &format!("/act/{route}/code"), None, &[], Vec::new());
        assert_eq!(s, StatusCode::NO_CONTENT, "[{op}] delete on A: {body}");
        assert!(stored_row(&a, &route).is_none(), "[{op}] precondition: deleted");

        let (s, _, body) = match op {
            "policy" => put_policy_as(&b, "alice", &route, json!({"execute": "owner"})),
            "props" => put_facet(&b, "alice", &route, "props", "application/json", None, PROPS_BODY.as_bytes()),
            "rollback" => send_full(
                &b.st,
                "alice",
                "POST",
                &format!("/act/{route}/rollback"),
                Some("application/json"),
                &[],
                json!({"sha256": sha}).to_string().into_bytes(),
            ),
            _ => put_facet(&b, "alice", &route, "code", "application/wasm", None, &comp(2)),
        };
        assert_eq!(s, StatusCode::NOT_FOUND, "[{op}] on the peer after the delete: {body}");
        assert!(stored_row(&a, &route).is_none(), "[{op}] the deleted verb was resurrected");
        assert!(b.exec.verb_registration_at(&route).is_none(), "[{op}] the peer dropped its stale entry");
    }
}

#[test]
fn stale_peer_revoked_match_writes_cases() {
    crate::tests::test_support::run_cases!(
        stale_peer_revoked_writer_cannot_replace_code,
        stale_peer_if_match_is_412_heals_and_returns_the_committed_tag,
        stale_peer_writes_do_not_resurrect_a_deleted_verb,
    );
}

/// After A reowns a verb, its former owner's writes on B are refused and the new owner's succeed.
fn stale_peer_former_owner_cannot_undo_a_reown() {
    let (a, b) = pair();
    let route = "sp7:go";
    alice_deploys_b_learns(&a, &b, route, "kind=action");
    assert!(a.exec.reown(route, "alice", "carol").is_some_and(|r| r.is_ok()), "reown on A");
    assert_eq!(stored_row(&a, route).unwrap().owner, "carol", "precondition: reowned on A");

    let (s, _, body) = put_policy_as(&b, "alice", route, json!({"execute": "public"}));
    assert_eq!(s, StatusCode::FORBIDDEN, "the old owner's policy write on B: {body}");
    let (s, _, body) = send_full(&b.st, "alice", "DELETE", &format!("/act/{route}/code"), None, &[], Vec::new());
    assert_eq!(s, StatusCode::FORBIDDEN, "the old owner's DELETE on B: {body}");
    assert_eq!(stored_row(&a, route).map(|r| r.owner), Some("carol".to_string()), "the reown stands");
    let (s, _, body) = put_policy_as(&b, "carol", route, json!({"execute": "public"}));
    assert_eq!(s, StatusCode::NO_CONTENT, "the new owner on B: {body}");
    assert_eq!(stored_row(&a, route).unwrap().owner, "carol");
}

/// When the stored row cannot be read, every verb write on a peer answers 503 `unavailable` and
/// writes nothing.
fn stale_peer_store_read_failure_fails_closed_on_every_verb_write() {
    let (fs, a, b) = fault_pair();
    let route = "sp8:go";
    alice_deploys_b_learns(&a, &b, route, "kind=action");
    let sha = stored_row(&a, route).expect("stored").sha256;
    let before = row_json(&a, route);
    fs.fail_deployment_read(route);

    let cases: Vec<(&str, (StatusCode, HeaderMap, String))> = vec![
        ("create-only POST", post_module_full(&b, "alice", route, "kind=action", true, &comp(2))),
        ("plain POST", post_module_full(&b, "alice", route, "kind=action", false, &comp(2))),
        ("PUT code", put_facet(&b, "alice", route, "code", "application/wasm", None, &comp(3))),
        ("PUT policy", put_policy_as(&b, "alice", route, json!({"execute": "owner"}))),
        ("PUT props", put_facet(&b, "alice", route, "props", "application/json", None, PROPS_BODY.as_bytes())),
        (
            "POST rollback",
            send_full(
                &b.st,
                "alice",
                "POST",
                &format!("/act/{route}/rollback"),
                Some("application/json"),
                &[],
                json!({"sha256": sha}).to_string().into_bytes(),
            ),
        ),
        ("DELETE code", send_full(&b.st, "alice", "DELETE", &format!("/act/{route}/code"), None, &[], Vec::new())),
    ];
    let injected = fs.injected();
    fs.heal();
    assert!(injected > 0, "the read fault never fired (intercept did not fire)");
    for (what, (s, h, body)) in &cases {
        assert_eq!(h.get(header::RETRY_AFTER).and_then(|v| v.to_str().ok()), Some("1"), "{what}: {body}");
        assert_eq!(
            *s,
            StatusCode::SERVICE_UNAVAILABLE,
            "{what} must fail closed when the stored row cannot be read: {body}"
        );
        assert!(body.contains("unavailable"), "{what}: {body}");
    }
    assert_eq!(row_json(&a, route), before, "a refused write changed the row");
}

/// A process-isolation node syncs from the store before deciding, like an in-process node.
fn stale_peer_process_isolation_node_syncs_too() {
    use crate::process_exec::ProcessExecutor;
    let (a, _unused) = pair();
    let store = a.st.store.clone();
    let coord = a.st.coordinator.clone();
    // Built before the deploy, so its registry is stale.
    let inner = WasmtimeExecutor::with_backends(
        store.clone(),
        coord.clone(),
        Arc::new(crate::quota::Quotas::from_env()),
        crate::wasm_exec::StoreRole::Server,
    )
    .expect("executor");
    let dir = tempfile::tempdir().expect("tempdir");
    crate::store::FsStore::open(crate::store::fs_store_root(dir.path()))
        .expect("worker store")
        .page_token_key(&[7u8; 32])
        .expect("page-token key");
    let mut pe = ProcessExecutor::new(inner, Some(dir.path().to_str().unwrap().to_string())).expect("process executor");
    pe.set_confinement(None);
    let st = crate::tests::http_tests::mk_state_bound(
        Arc::new(pe),
        Some(crate::tests::grants_tests::SECRET.to_vec()),
        Default::default(),
        crate::policy::ObjectBinding::Implicit,
    );
    let mut st = Arc::try_unwrap(st).unwrap_or_else(|_| panic!("state already shared"));
    st.store = store;
    st.coordinator = coord;
    st.process_isolation = true;
    let st = Arc::new(st);

    let route = "sp9:go";
    assert_eq!(post_module(&a, "alice", route, "kind=action", false, &comp(1)).0, StatusCode::CREATED);
    let before = row_json(&a, route);

    let (s, _, body) = send_full(
        &st,
        "bob",
        "POST",
        &format!("/act/modules?verb={route}&kind=action"),
        Some("application/wasm"),
        &[],
        comp(2),
    );
    assert_eq!(s, StatusCode::FORBIDDEN, "bob through a process-isolation node: {body}");
    assert_eq!(row_json(&a, route), before);
    let (s, _, body) = send_full(&st, "alice", "GET", &format!("/act/{route}/policy"), None, &[], Vec::new());
    assert_eq!(s, StatusCode::OK, "{body}");
    assert_eq!(serde_json::from_str::<Value>(&body).unwrap()["owner"], json!("alice"), "{body}");
}

#[test]
fn stale_peer_former_store_process_cases() {
    crate::tests::test_support::run_cases!(
        stale_peer_former_owner_cannot_undo_a_reown,
        stale_peer_store_read_failure_fails_closed_on_every_verb_write,
        stale_peer_process_isolation_node_syncs_too,
    );
}

/// A node whose coordinator does not span nodes adds no store read: one `PUT policy` costs exactly
/// the one `deployment()` read the handler itself makes.
fn single_node_verb_write_adds_no_store_read() {
    let fs = FaultStore::new(Arc::new(MemStore::new()));
    let store: Arc<dyn Store> = fs.clone();
    let coord: Arc<dyn Coordinator> = Arc::new(InProcessCoordinator::new(store.clone()).expect("coordinator"));
    let n = node(&store, &coord);
    deploy(&n, "sp10:go");
    let before = fs.deployment_reads();
    assert_eq!(put_policy_as(&n, "alice", "sp10:go", json!({"execute": "owner"})).0, StatusCode::NO_CONTENT);
    assert_eq!(fs.deployment_reads() - before, 1, "a single-node PUT policy costs exactly one deployment read");
}

/// Rewrite `route`'s stored row so it cannot load on any node: its code is a retired core module.
pub(crate) fn make_unloadable(n: &Node, route: &str) {
    let core = b"\0asm\x01\0\0\0".to_vec();
    let sha = crate::store::sha256_hex(&core);
    n.st.store.put_blob(&sha, &core).expect("put blob");
    let mut rec = stored_row(n, route).expect("stored");
    rec.sha256 = sha;
    rec.source_sha256 = None;
    n.st.store.put_deployment(&rec).expect("put row");
}

/// A write on a peer whose stored row cannot load is refused, not judged on the entry the peer held
/// before (which lets bob write): 503 telling the operator to repair it. The peer keeps the entry
/// it could not refresh; only the write is refused.
fn stale_peer_unloadable_row_refuses_the_write_instead_of_judging_the_old_entry() {
    let (a, b) = pair();
    let route = "sp11:go";
    alice_deploys_b_learns(&a, &b, route, "kind=action");
    assert_eq!(put_policy_as(&a, "alice", route, json!({"write": ["owner", "sub:bob"]})).0, StatusCode::NO_CONTENT);
    b.exec.reload_route(route);
    let stale = b.exec.verb_registration_at(route).expect("B runs the verb");
    assert!(
        stale.policy.write.iter().any(|m| format!("{m:?}").contains("bob")),
        "B's entry lets bob write: {:?}",
        stale.policy
    );
    make_unloadable(&a, route);
    let before = row_json(&a, route);

    let (s, h, body) = put_policy_as(&b, "bob", route, json!({"execute": "public"}));
    assert_eq!(s, StatusCode::SERVICE_UNAVAILABLE, "bob's write against a row that cannot load: {body}");
    assert!(body.contains("an operator must repair it"), "{body}");
    assert!(h.get(header::RETRY_AFTER).is_none(), "a retry cannot clear it: {body}");
    assert_eq!(row_json(&a, route), before, "the refused write changed the row");
    assert!(b.exec.verb_registration_at(route).is_some(), "a failed refresh keeps the entry the peer held");

    // A redeploy takes the same section: the same lasting refusal.
    let uri = format!("/act/modules?verb={route}&kind=action");
    let (s, h, body) = send_full(&b.st, "bob", "POST", &uri, Some("application/wasm"), &[], comp(2));
    assert_eq!(s, StatusCode::SERVICE_UNAVAILABLE, "bob's redeploy against a row that cannot load: {body}");
    assert!(body.contains("an operator must repair it"), "{body}");
    assert!(h.get(header::RETRY_AFTER).is_none(), "a retry cannot clear it: {body}");
}

/// Capture every tracing event on this thread until the guard drops.
fn capture() -> (crate::telemetry::test_capture::CaptureLayer, tracing::subscriber::DefaultGuard) {
    use tracing_subscriber::layer::SubscriberExt;
    let layer = crate::telemetry::test_capture::CaptureLayer::new();
    let guard = tracing::subscriber::set_default(tracing_subscriber::registry().with(layer.clone()));
    tracing::callsite::rebuild_interest_cache();
    (layer, guard)
}

fn messages(layer: &crate::telemetry::test_capture::CaptureLayer) -> Vec<String> {
    layer.events().iter().filter_map(|e| e.fields.get("message").cloned()).collect()
}

/// The deployment listener's reload of a row that cannot load logs the one skip warning and does
/// not call it a store read failure.
fn listener_reload_of_an_unloadable_row_logs_one_skip_warning() {
    let (a, b) = pair();
    let route = "sp12:go";
    alice_deploys_b_learns(&a, &b, route, "kind=action");
    make_unloadable(&a, route);

    let (layer, _g) = capture();
    b.exec.reload_route(route);
    assert!(b.exec.verb_registration_at(route).is_some(), "the listener keeps the entry the peer already runs");
    let all = messages(&layer);
    assert_eq!(all.iter().filter(|m| m.contains("retired core-module")).count(), 1, "one skip warning: {all:?}");
    assert!(
        !all.iter().any(|m| m.contains("failed to read store")),
        "a row that cannot load is not a store read failure: {all:?}"
    );
}

#[test]
fn single_node_verb_unloadable_logs_cases() {
    crate::tests::test_support::run_cases!(
        single_node_verb_write_adds_no_store_read,
        stale_peer_unloadable_row_refuses_the_write_instead_of_judging_the_old_entry,
        listener_reload_of_an_unloadable_row_logs_one_skip_warning,
    );
}

// ---- the failure-detail test reads another node's change (ADR-0214) ----------------------------

const CAROL_WRITES: &str = r#"{"write":["owner","sub:carol"],"execute":["public"]}"#;
const OWNER_WRITES: &str = r#"{"write":["owner"],"execute":["public"]}"#;

/// A failing JavaScript verb on node A in which carol holds `write`, loaded on node B, where carol's
/// failed call shows the member.
fn carol_reads_on_b(a: &Node, b: &Node, js: &str, route: &str) {
    crate::bootstrap::bootstrap_js_runner(&a.st, js);
    crate::bootstrap::bootstrap_js_runner(&b.st, js);
    let uri = format!("/act/modules?verb={route}&kind=action&lang=text/javascript&wall_ms=30000");
    let src = b"function invoke(i){ throw new Error('leak-7f3a'); }".to_vec();
    let (s, body) = send(&a.st, "POST", &uri, "text/javascript", src);
    assert_eq!(s, StatusCode::CREATED, "deploy {route}: {body}");
    let (s, body) = send(&a.st, "PUT", &policy_uri(route), "application/json", CAROL_WRITES.into());
    assert_eq!(s, StatusCode::NO_CONTENT, "{body}");
    b.exec.reload_route(route);
    let body = carol_runs(b, route);
    assert!(body.contains("restact_failure") && body.contains("leak-7f3a"), "setup: carol reads it on B: {body}");
}

fn carol_runs(n: &Node, route: &str) -> String {
    let (_, body) = send_as(&n.st, "carol", "POST", &format!("/act/{route}"), "application/json", b"{}".to_vec());
    assert!(body.contains("script-error"), "the verb ran and failed: {body}");
    body
}

#[track_caller]
fn assert_no_member(what: &str, body: &str) {
    assert!(!body.contains("restact_failure") && !body.contains("leak-7f3a"), "{what}: {body}");
}

/// Mutant: drop the refresh in `may_replace_code`.
#[test]
fn a_write_removed_on_another_node_is_withheld_before_this_node_reloads() {
    let Some(js) = crate::tests::failure_detail_tests::js_runner() else { return };
    let (a, b) = pair();
    carol_reads_on_b(&a, &b, &js, "mnf:run");
    let (s, body) = send(&a.st, "PUT", &policy_uri("mnf:run"), "application/json", OWNER_WRITES.into());
    assert_eq!(s, StatusCode::NO_CONTENT, "{body}");
    let writes = b.exec.verb_registration_at("mnf:run").expect("loaded on B").policy.write.len();
    assert_eq!(writes, 2, "setup: node B still holds carol's write");
    assert_no_member("after node A removed the write", &carol_runs(&b, "mnf:run"));
}

/// A definition this node cannot re-read is not trusted. Mutant: drop the refresh, or ignore its error.
#[test]
fn a_failed_reread_of_the_definition_withholds() {
    let Some(js) = crate::tests::failure_detail_tests::js_runner() else { return };
    let base: Arc<dyn Store> = Arc::new(MemStore::new());
    let fault = crate::tests::fault_store_tests::FaultStore::new(base.clone());
    let (a, b) = pair_on(base, fault.clone());
    carol_reads_on_b(&a, &b, &js, "mne:run");
    fault.fail_deployment_routes();
    let body = carol_runs(&b, "mne:run");
    assert!(fault.injected() > 0, "the definition was never re-read");
    assert_no_member("the re-read failed", &body);
}
