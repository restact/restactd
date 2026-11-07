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
    fn spans_nodes(&self) -> bool {
        true
    }
    fn with_locks(&self, keys: &[&str], body: &mut dyn FnMut() -> Result<(), InvokeError>) -> Result<(), InvokeError> {
        self.0.with_locks(keys, body)
    }
    fn claim_schedule(&self, rec: &RegistrationRecord, prev: u64) -> std::io::Result<bool> {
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
    let (a, b) = pair();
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
    let rx = send_bg(&b.st, "PUT", policy_uri("mnw:go"), "application/json", PUBLIC.into());
    std::thread::sleep(Duration::from_millis(500));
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
