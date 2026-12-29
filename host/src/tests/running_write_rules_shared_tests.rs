//! What a running verb's write to shared state answers when no definition declares the property any more
//! (ADR-0030): the commit asks under the shared lock.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::http::StatusCode;
use serde_json::json;

use super::{
    action_spec, answers, declare, delete_code, deploy_declarer, native_prop, parked, record, refused_at_commit,
    register_writer, request, row, set_props, writer, Seen, NEW,
};
use crate::app_state::AppState;
use crate::coordinator::{Coordinator, InProcessCoordinator};
use crate::policy::{ObjectBinding, PropScope};
use crate::store::{MemStore, RegistrationRecord, Store};
use crate::tests::fault_store_tests::FaultStore;
use crate::tests::grants_tests::{backends, backends_own_db, uniq, SECRET};
use crate::tests::multi_node_mem_tests::SpanningCoord;
use crate::tests::running_read_rules_tests::{open_rules, principal, Cfg, Fx, MEMBER};
use crate::wasm_exec::{InvokeError, NativeCtx, VerbKind, WasmtimeExecutor};

#[derive(Clone, Copy, Debug)]
enum Change {
    DeletedWithItsVerbs,
    CodeDeleted,
    PropsDropped,
    Redeployed,
    ScopeNarrowed,
    DeletedLeavingVerbs,
    AnotherObjectDeleted,
    ANativeDeclares,
    ValueRemoved,
}

impl Change {
    fn refused(self) -> bool {
        use Change::*;
        matches!(self, DeletedWithItsVerbs | CodeDeleted | PropsDropped | Redeployed | ScopeNarrowed)
    }
}

/// A child object of `o`, written by a verb of the pattern under it, whose `keep` declares MEMBER shared.
struct Shared {
    o: String,
    child: String,
    keep: String,
    key: String,
    seen: Seen,
}

async fn shared(fx: &Fx) -> Shared {
    let o = fx.o();
    let (child, def) = (format!("{o}/k"), format!("{o}/{{id}}"));
    fx.put(&o, json!({ "x": "1" })).await;
    fx.put(&child, json!({ "x": "1" })).await;
    let keep = format!("{def}:keep");
    declare(fx, &keep, "shared");
    let seen = register_writer(&fx.exec, &format!("{def}:w"));
    Shared { o, child, keep, key: format!("@shared/{def}"), seen }
}

async fn delete_object(fx: &Fx, path: &str) {
    let (status, body) = fx.send("DELETE", path, "application/json", "").await;
    assert!(status.is_success(), "delete {path}: {status} {body}");
}

#[tokio::test]
async fn a_shared_write_needs_a_definition() {
    use Change::*;
    let mut wrong = Vec::new();
    for b in backends() {
        for change in [
            DeletedWithItsVerbs,
            CodeDeleted,
            PropsDropped,
            Redeployed,
            ScopeNarrowed,
            DeletedLeavingVerbs,
            AnotherObjectDeleted,
            ANativeDeclares,
            ValueRemoved,
        ] {
            for atomic in [false, true] {
                let n = format!("[{}] atomic={atomic} {change:?}", b.name);
                let strict = matches!(change, DeletedWithItsVerbs);
                let fx = Fx::new(b.store.clone(), Cfg { atomic, strict, ..Cfg::default() }).await;
                let s = shared(&fx).await;
                let def = format!("{}/{{id}}", s.o);
                match change {
                    Redeployed => {
                        delete_code(&fx, &s.keep).await;
                        fx.exec.register_native_verb(
                            &s.keep,
                            action_spec(vec![native_prop(PropScope::Shared)]),
                            writer(Seen::default()),
                        );
                    }
                    // Two natives, since an uploaded shared rule beside a native's cannot be opened and removed.
                    ANativeDeclares => {
                        delete_code(&fx, &s.keep).await;
                        for route in [s.keep.clone(), format!("{def}:keepn")] {
                            fx.exec.register_native_verb(
                                &route,
                                action_spec(vec![native_prop(PropScope::Shared)]),
                                writer(Seen::default()),
                            );
                        }
                    }
                    AnotherObjectDeleted => fx.put(&format!("{}/j", s.o), json!({ "x": "1" })).await,
                    ValueRemoved => {
                        let seeded = std::iter::once((MEMBER.to_string(), json!(NEW))).collect();
                        fx.st.store.put_attrs(&s.key, &seeded).expect("seed the shared state");
                    }
                    _ => {}
                }
                let write = match change {
                    ValueRemoved => format!("remove {MEMBER}"),
                    _ => format!("set {MEMBER} {NEW}"),
                };
                let ops = format!("set note n\n{write}\n{}", fx.hold());
                let route = format!("{}:w", s.child);
                let before = row(&fx, &s.child);
                let out = parked(&fx.fault, &fx.exec, &fx.gate(), "alice", &route, &ops, || async {
                    match change {
                        DeletedWithItsVerbs => {
                            open_rules(&fx.exec, &s.keep);
                            delete_object(&fx, &s.o).await;
                        }
                        DeletedLeavingVerbs => delete_object(&fx, &s.o).await,
                        AnotherObjectDeleted => delete_object(&fx, &format!("{}/j", s.o)).await,
                        PropsDropped => set_props(&fx.exec, &s.keep, Vec::new()),
                        ScopeNarrowed => {
                            set_props(&fx.exec, &s.keep, vec![record("instance", &["owner"], &["public"])])
                        }
                        Redeployed | ANativeDeclares => {
                            register_writer(&fx.exec, &s.keep);
                        }
                        CodeDeleted | ValueRemoved => delete_code(&fx, &s.keep).await,
                    }
                })
                .await;
                assert_eq!(answers(&s.seen)[..2], ["ok", "ok"], "{n}: both writes were made before the change");
                let stored = row(&fx, &s.key);
                let ok = if change.refused() {
                    refused_at_commit(&out) && !stored.contains_key(MEMBER) && row(&fx, &s.child) == before
                } else if matches!(change, ValueRemoved) {
                    out.is_ok() && !stored.contains_key(MEMBER)
                } else {
                    out.is_ok() && stored.get(MEMBER) == Some(&json!(NEW))
                };
                if !ok {
                    wrong.push(n);
                }
            }
        }
    }
    assert!(wrong.is_empty(), "wrong answers: {wrong:#?}");
}

/// An in-process coordinator that reports who asks for one key, and the order its bodies run in.
struct Watching {
    inner: InProcessCoordinator,
    key: Mutex<String>,
    asked: Mutex<Sender<()>>,
    bodies: Mutex<Vec<&'static str>>,
}

impl Coordinator for Watching {
    fn lock_for(&self, key: &str) -> Arc<Mutex<()>> {
        self.inner.lock_for(key)
    }
    fn stripe_of(&self, key: &str) -> usize {
        self.inner.stripe_of(key)
    }
    fn snapshot_locks_exclude_writers(&self) -> bool {
        self.inner.snapshot_locks_exclude_writers()
    }
    fn with_locks(&self, keys: &[&str], body: &mut dyn FnMut() -> Result<(), InvokeError>) -> Result<(), InvokeError> {
        let watched = self.key.lock().expect("key").clone();
        if !keys.contains(&watched.as_str()) {
            return self.inner.with_locks(keys, body);
        }
        let _ = self.asked.lock().expect("sender").send(());
        self.inner.with_locks(keys, &mut || {
            self.bodies.lock().expect("bodies").push("in");
            let r = body();
            self.bodies.lock().expect("bodies").push("out");
            r
        })
    }
    fn claim_schedule(&self, rec: &RegistrationRecord, prev: u64) -> std::io::Result<Option<u64>> {
        self.inner.claim_schedule(rec, prev)
    }
    fn claim_subscription_fire(&self, id: &str, seq: u64) -> bool {
        self.inner.claim_subscription_fire(id, seq)
    }
    fn notify_registry_change(&self, route: &str) {
        self.inner.notify_registry_change(route)
    }
    fn notify_registration_change(&self) {
        self.inner.notify_registration_change()
    }
}

/// The delete holds the shared lock while the call goes on to its commit, and the commit asks for that lock, so
/// the write never lands before the delete.
#[tokio::test]
async fn a_shared_write_that_meets_a_delete_in_progress_is_refused() {
    let mut wrong = Vec::new();
    for b in backends() {
        for atomic in [false, true] {
            let n = format!("[{}] atomic={atomic}", b.name);
            let (asked_tx, asked) = std::sync::mpsc::channel();
            let watching = Arc::new(Watching {
                inner: InProcessCoordinator::new(b.store.clone()).expect("coordinator"),
                key: Mutex::new(String::new()),
                asked: Mutex::new(asked_tx),
                bodies: Mutex::new(Vec::new()),
            });
            let a = node(b.store.clone(), watching.clone(), atomic);
            let root: String =
                uniq("sl").chars().filter(char::is_ascii_alphanumeric).collect::<String>().to_lowercase();
            let (o, gate) = (format!("{root}/o"), format!("{root}g"));
            let (child, def) = (format!("{o}/k"), format!("{o}/{{id}}"));
            a.put(&o);
            a.put(&child);
            let keep = format!("{def}:keep");
            deploy_declarer(&a.exec, &keep);
            set_props(&a.exec, &keep, vec![record("shared", &["owner"], &["public"])]);
            let seen = register_writer(&a.exec, &format!("{def}:w"));
            let park = a.fault.park_next_get_attrs(&gate);
            let (exec, route) = (a.exec.clone(), format!("{child}:w"));
            let input = format!("set {MEMBER} {NEW}\nhold {gate}").into_bytes();
            let th = std::thread::spawn(move || {
                exec.invoke(&route, Some(VerbKind::Action), &principal("alice"), input).map(|_| ())
            });
            assert!(park.wait_reached(Duration::from_secs(60)), "{n}: the gate read never came");
            open_rules(&a.exec, &keep);
            *watching.key.lock().expect("key") = crate::registry::shared_lock_key(&def);
            let held = a.fault.park_next_delete_attrs(&o);
            let delete = request(&a.st, "DELETE", format!("/act/{o}"), String::new(), None);
            assert!(held.wait_reached(Duration::from_secs(60)), "{n}: the delete never reached the object's row");
            assert_eq!(*watching.bodies.lock().expect("bodies"), ["in"], "{n}: the delete holds the shared lock");
            while asked.try_recv().is_ok() {}
            park.release();
            assert!(asked.recv_timeout(Duration::from_secs(60)).is_ok(), "{n}: the commit never asked for the lock");
            assert_eq!(*watching.bodies.lock().expect("bodies"), ["in"], "{n}: the commit waits");
            held.release();
            let (status, body) = delete.join().expect("request thread");
            assert!(status.is_success(), "{n}: delete: {status} {body}");
            let out = th.join().expect("invocation thread");
            assert_eq!(
                *watching.bodies.lock().expect("bodies"),
                ["in", "out", "in", "out"],
                "{n}: one, then the other"
            );
            assert_eq!(answers(&seen)[0], "ok", "{n}: the write was made");
            let left = a.st.store.get_attrs(&format!("@shared/{def}")).expect("read");
            if !refused_at_commit(&out) || left.contains_key(MEMBER) {
                wrong.push(n);
            }
        }
    }
    assert!(wrong.is_empty(), "wrong answers: {wrong:#?}");
}

/// Written first: the delete that follows clears the state.
#[tokio::test]
async fn a_delete_after_the_commit_clears_the_shared_write() {
    for b in backends() {
        for atomic in [false, true] {
            let n = format!("[{}] atomic={atomic}", b.name);
            let fx = Fx::new(b.store.clone(), Cfg { atomic, strict: true, ..Cfg::default() }).await;
            let s = shared(&fx).await;
            let input = format!("set {MEMBER} {NEW}").into_bytes();
            fx.exec
                .invoke(&format!("{}:w", s.child), Some(VerbKind::Action), &principal("alice"), input)
                .unwrap_or_else(|e| panic!("{n}: {e:?}"));
            assert!(row(&fx, &s.key).contains_key(MEMBER), "{n}: stored");
            open_rules(&fx.exec, &s.keep);
            delete_object(&fx, &s.o).await;
            assert!(row(&fx, &s.key).is_empty(), "{n}: cleared");
        }
    }
}

/// A definition at the service root, whose shared state is keyed by the empty pattern. Each store is its own,
/// since a root verb covers every object.
#[tokio::test]
async fn a_shared_write_under_a_root_pattern_needs_a_definition() {
    let mut wrong = Vec::new();
    for b in backends_own_db().await {
        for atomic in [false, true] {
            for dropped in [false, true] {
                let n = format!("[{}] atomic={atomic} dropped={dropped}", b.name);
                let fx = Fx::new(b.store.clone(), Cfg { atomic, ..Cfg::default() }).await;
                let (keep, verb) = (format!(":keep{}", fx.root), format!("w{}", fx.root));
                deploy_declarer(&fx.exec, &keep);
                set_props(&fx.exec, &keep, vec![record("shared", &["owner"], &["public"])]);
                let seen = register_writer(&fx.exec, &format!(":{verb}"));
                fx.put(&fx.o(), json!({ "x": "1" })).await;
                fx.st.store.delete_attrs("@shared/").expect("clear");
                let ops = format!("set {MEMBER} {NEW}\n{}", fx.hold());
                let route = format!("{}:{verb}", fx.o());
                let out = parked(&fx.fault, &fx.exec, &fx.gate(), "alice", &route, &ops, || async {
                    if dropped {
                        set_props(&fx.exec, &keep, Vec::new());
                    }
                })
                .await;
                assert_eq!(answers(&seen)[0], "ok", "{n}: the write was made");
                let stored = row(&fx, "@shared/").contains_key(MEMBER);
                // The store serves the next case too, and one pattern takes one declaration of the name.
                set_props(&fx.exec, &keep, Vec::new());
                let ok = if dropped { refused_at_commit(&out) && !stored } else { out.is_ok() && stored };
                if !ok {
                    wrong.push(n);
                }
            }
        }
    }
    assert!(wrong.is_empty(), "wrong answers: {wrong:#?}");
}

/// One node of a host that spans nodes, over its own view of the store. No notice runs between nodes.
pub(super) struct Node {
    pub(super) st: Arc<AppState>,
    pub(super) exec: Arc<WasmtimeExecutor>,
    pub(super) fault: Arc<FaultStore>,
}

fn node(store: Arc<dyn Store>, coord: Arc<dyn Coordinator>, atomic: bool) -> Node {
    let fault = FaultStore::new(store);
    let dynstore: Arc<dyn Store> = fault.clone();
    let mut exec = WasmtimeExecutor::with_backends(
        dynstore.clone(),
        coord.clone(),
        Arc::new(crate::quota::Quotas::from_env()),
        crate::wasm_exec::StoreRole::Server,
    )
    .expect("executor");
    exec.set_atomic_invocation(atomic);
    exec.set_object_binding(ObjectBinding::Strict);
    let exec = Arc::new(exec);
    let st = crate::tests::http_tests::mk_state_bound(
        exec.clone(),
        Some(SECRET.to_vec()),
        Default::default(),
        ObjectBinding::Strict,
    );
    let mut st = Arc::try_unwrap(st).unwrap_or_else(|_| panic!("state already shared"));
    st.store = dynstore;
    st.coordinator = coord;
    Node { st: Arc::new(st), exec, fault }
}

impl Node {
    pub(super) fn request(&self, method: &'static str, path: &str, body: &str) -> (StatusCode, String) {
        request(&self.st, method, format!("/act/{path}"), body.to_string(), None).join().expect("request thread")
    }

    pub(super) fn put(&self, path: &str) {
        let policy = json!({ "read": ["public"], "write": ["owner"], "delete": ["owner"] });
        let (status, body) = self.request("PUT", path, &json!({ "x": "1", "$policy": policy }).to_string());
        assert!(status.is_success(), "setup PUT {path}: {status} {body}");
    }

    pub(super) async fn held<F: FnOnce()>(
        &self,
        gate: &str,
        route: &str,
        ops: &str,
        during: F,
    ) -> Result<(), InvokeError> {
        parked(&self.fault, &self.exec, gate, "alice", route, ops, || async { during() }).await
    }
}

/// A store's name, the handles that keep its pools, and two nodes over it.
type World = (&'static str, Vec<Box<dyn std::any::Any>>, Node, Node);

/// Two nodes of a host that spans nodes, over memory and, where one is given, a PostgreSQL database. The handles
/// keep the pools.
pub(super) fn worlds(atomic: bool) -> Vec<World> {
    let store: Arc<dyn Store> = Arc::new(MemStore::new());
    let coord: Arc<dyn Coordinator> =
        Arc::new(SpanningCoord(InProcessCoordinator::new(store.clone()).expect("coordinator")));
    let (a, b) = (node(store.clone(), coord.clone(), atomic), node(store, coord, atomic));
    #[allow(unused_mut)]
    let mut all = vec![("mem", Vec::new(), a, b)];
    #[cfg(feature = "postgres")]
    if let Some(url) = database_url() {
        let (handles, a, b) = pg_nodes(&url, atomic);
        all.push(("pg", handles, a, b));
    }
    all
}

#[tokio::test]
async fn a_failed_declaration_read_refuses_the_shared_write() {
    for atomic in [false, true] {
        let store: Arc<dyn Store> = Arc::new(MemStore::new());
        let coord: Arc<dyn Coordinator> =
            Arc::new(SpanningCoord(InProcessCoordinator::new(store.clone()).expect("coordinator")));
        let a = node(store, coord, atomic);
        a.put("fr/o");
        a.put("fr/o/k");
        deploy_declarer(&a.exec, "fr/o/{id}:keep");
        set_props(&a.exec, "fr/o/{id}:keep", vec![record("shared", &["owner"], &["public"])]);
        let seen = register_writer(&a.exec, "fr/o/{id}:w");
        let ops = format!("set {MEMBER} {NEW}\nhold frg");
        let out = a.held("frg", "fr/o/k:w", &ops, || a.fault.fail_deployment_routes()).await;
        assert_eq!(answers(&seen)[0], "ok", "atomic={atomic}: the write was made");
        let refused = matches!(out, Err(InvokeError::Unavailable(_)));
        assert!(refused, "atomic={atomic}: the commit answers {out:?}");
        assert!(a.fault.injected() > 0, "atomic={atomic}: the declarations were read");
        a.fault.heal();
        assert!(a.fault.get_attrs("@shared/fr/o/{id}").expect("read").is_empty(), "atomic={atomic}: nothing stored");
    }
}

/// Two nodes over one PostgreSQL database, with the handles that keep their pools.
#[cfg(feature = "postgres")]
fn pg_nodes(url: &str, atomic: bool) -> (Vec<Box<dyn std::any::Any>>, Node, Node) {
    use crate::pg::test_support as ts;
    let mut budget = ts::reserve(2 * ts::POOLS_WEIGHT);
    let one = |budget: ts::Budget| {
        let pg = ts::connect_in(budget, url).expect("connect the PostgreSQL test backend");
        let n = node(pg.store.clone(), pg.coordinator.clone(), atomic);
        (pg, n)
    };
    let (pg_a, a) = one(budget.split(ts::POOLS_WEIGHT));
    let (pg_b, b) = one(budget.split(ts::POOLS_WEIGHT));
    (vec![Box::new(pg_a), Box::new(pg_b)], a, b)
}

#[cfg(feature = "postgres")]
fn database_url() -> Option<String> {
    let url = std::env::var("RESTACT_DATABASE_URL").ok().filter(|u| !u.is_empty());
    assert!(url.is_some() || std::env::var_os("RESTACT_TEST_REQUIRE_PG").is_none(), "no PostgreSQL to test on");
    url
}

/// A path prefix of this run, since the database is shared.
#[cfg(feature = "postgres")]
fn tag(prefix: &str) -> String {
    crate::tests::grants_tests::uniq(prefix)
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .collect::<String>()
        .to_lowercase()
}

#[cfg(feature = "postgres")]
#[tokio::test(flavor = "multi_thread")]
// Held across awaits: it only keeps the tests that reset the database out.
#[allow(clippy::await_holding_lock)]
async fn another_nodes_delete_refuses_the_shared_write() {
    let Some(url) = database_url() else { return };
    let _shared = crate::tests::grants_tests::PG_SHARED.read().unwrap_or_else(|e| e.into_inner());
    for atomic in [false, true] {
        let (_pgs, a, b) = pg_nodes(&url, atomic);
        let root = tag("nd");
        let (o, gate) = (format!("{root}/o"), format!("{root}g"));
        a.put(&o);
        a.put(&format!("{o}/k"));
        let keep = format!("{o}/{{id}}:keep");
        deploy_declarer(&a.exec, &keep);
        set_props(&a.exec, &keep, vec![record("shared", &["owner"], &["public"])]);
        let seen = register_writer(&a.exec, &format!("{o}/{{id}}:w"));
        let ops = format!("set {MEMBER} {NEW}\nhold {gate}");
        let out = a
            .held(&gate, &format!("{o}/k:w"), &ops, || {
                b.exec.refresh_held(&keep).expect("load on the other node");
                open_rules(&b.exec, &keep);
                let (status, body) = b.request("DELETE", &o, "");
                assert!(status.is_success(), "delete on the other node: {status} {body}");
            })
            .await;
        assert_eq!(answers(&seen)[0], "ok", "atomic={atomic}: the write was made");
        assert!(a.st.store.deployment(&keep).expect("read").is_none(), "atomic={atomic}: the delete took the verb");
        assert!(refused_at_commit(&out), "atomic={atomic}: the commit answers {out:?}");
        let left = a.st.store.get_attrs(&format!("@shared/{o}/{{id}}")).expect("read");
        assert!(left.is_empty(), "atomic={atomic}: nothing is stored");
    }
}

#[cfg(feature = "postgres")]
#[tokio::test(flavor = "multi_thread")]
// Held across awaits: it only keeps the tests that reset the database out.
#[allow(clippy::await_holding_lock)]
async fn another_nodes_removal_counts_after_the_notice() {
    let Some(url) = database_url() else { return };
    let _shared = crate::tests::grants_tests::PG_SHARED.read().unwrap_or_else(|e| e.into_inner());
    for atomic in [false, true] {
        let (_pgs, a, b) = pg_nodes(&url, atomic);
        let root = tag("nn");
        let (o, gate) = (format!("{root}/o"), format!("{root}g"));
        // Strict binding asks for the object a verb is anchored at.
        a.put(&root);
        a.put(&o);
        let keep = format!("{root}/{{id}}:keep");
        deploy_declarer(&a.exec, &keep);
        set_props(&a.exec, &keep, vec![record("instance", &["owner"], &["public"])]);
        let seen = register_writer(&a.exec, &format!("{root}/{{id}}:w"));
        let ops = format!("set {MEMBER} {NEW}\nhold {gate}");
        let out = a
            .held(&gate, &format!("{o}:w"), &ops, || {
                b.exec.refresh_held(&keep).expect("load on the other node");
                open_rules(&b.exec, &keep);
                let (status, body) = b.request("DELETE", &format!("{root}/%7Bid%7D:keep/code"), "");
                assert_eq!(status, StatusCode::NO_CONTENT, "remove on the other node: {body}");
                a.exec.refresh_held(&keep).expect("the notice");
            })
            .await;
        assert_eq!(answers(&seen)[0], "ok", "atomic={atomic}: the write was made");
        assert!(refused_at_commit(&out), "atomic={atomic}: the commit answers {out:?}");
        let attrs = a.st.store.get_attrs(&o).expect("read");
        assert!(!attrs.contains_key(MEMBER), "atomic={atomic}: nothing is stored");
    }
}

/// The rules in force answer a caller a shared rule leaves out, as they would a call made after the removal.
#[tokio::test]
async fn a_caller_without_the_grant_gets_the_answer_of_the_rules_in_force_for_shared_state() {
    for b in backends() {
        for atomic in [false, true] {
            let n = format!("[{}] atomic={atomic}", b.name);
            let fx = Fx::new(b.store.clone(), Cfg { atomic, ..Cfg::default() }).await;
            let policy = json!({ "read": ["public"], "write": ["owner"], "delete": ["owner"] });
            let (status, body) =
                fx.send("PUT", &fx.o(), "application/json", &json!({ "x": "1", "$policy": policy }).to_string()).await;
            assert!(status.is_success(), "{n}: setup: {body}");
            let keep = format!("{}/{{id}}:keep", fx.root);
            deploy_declarer(&fx.exec, &keep);
            let seen = register_writer(&fx.exec, &format!("{}/{{id}}:w", fx.root));
            let ops = format!("{}\nset {MEMBER} {NEW}", fx.hold());
            let route = format!("{}:w", fx.o());
            set_props(&fx.exec, &keep, vec![record("shared", &["owner"], &["owner"])]);
            // Each call's answer to the write and how the call ended: a property rule's refusal ends the frame.
            let mut answered = Vec::new();
            // With the declaration standing, removed during the call, and removed before it.
            for remove in [false, true, false] {
                let out = parked(&fx.fault, &fx.exec, &fx.gate(), "bob", &route, &ops, || async {
                    if remove {
                        set_props(&fx.exec, &keep, Vec::new());
                    }
                })
                .await;
                answered.push((answers(&seen)[1].clone(), format!("{out:?}")));
            }
            for (at, (line, _)) in answered.iter().enumerate() {
                assert!(line.starts_with("ERR:forbidden:"), "{n}: call {at}: {line}");
            }
            assert_eq!(answered[1], answered[2], "{n}: removed during the call, and before it");
            let stored = row(&fx, &format!("@shared/{}/{{id}}", fx.root));
            assert!(!stored.contains_key(MEMBER), "{n}: nothing is stored");
        }
    }
}

/// A node that has seen a removal but not a peer's new upload takes the store's word, under the shared lock.
#[tokio::test]
async fn a_peers_upload_this_node_has_not_loaded_still_declares() {
    for atomic in [false, true] {
        let store: Arc<dyn Store> = Arc::new(MemStore::new());
        let coord: Arc<dyn Coordinator> =
            Arc::new(SpanningCoord(InProcessCoordinator::new(store.clone()).expect("coordinator")));
        let (a, b) = (node(store.clone(), coord.clone(), atomic), node(store, coord, atomic));
        a.put("pu/o");
        a.put("pu/o/k");
        let keep = "pu/o/{id}:keep";
        deploy_declarer(&a.exec, keep);
        set_props(&a.exec, keep, vec![record("shared", &["owner"], &["public"])]);
        let seen = register_writer(&a.exec, "pu/o/{id}:w");
        let ops = format!("set {MEMBER} {NEW}\nhold pug");
        let out = a
            .held("pug", "pu/o/k:w", &ops, || {
                open_rules(&a.exec, keep);
                let (status, body) = a.request("DELETE", "pu/o/%7Bid%7D:keep/code", "");
                assert_eq!(status, StatusCode::NO_CONTENT, "remove on this node: {body}");
                deploy_declarer(&b.exec, keep);
                set_props(&b.exec, keep, vec![record("shared", &["owner"], &["public"])]);
            })
            .await;
        assert_eq!(answers(&seen)[0], "ok", "atomic={atomic}: the write was made");
        assert!(out.is_ok(), "atomic={atomic}: the commit answers {out:?}");
        let stored = a.st.store.get_attrs("@shared/pu/o/{id}").expect("read");
        assert_eq!(stored.get(MEMBER), Some(&json!(NEW)), "atomic={atomic}: stored");
    }
}

/// A peer narrowed the name to the instance and this node has not loaded that: the store's scope decides.
#[tokio::test]
async fn a_peers_narrowed_scope_this_node_has_not_loaded_refuses_the_shared_write() {
    for atomic in [false, true] {
        let store: Arc<dyn Store> = Arc::new(MemStore::new());
        let coord: Arc<dyn Coordinator> =
            Arc::new(SpanningCoord(InProcessCoordinator::new(store.clone()).expect("coordinator")));
        let (a, b) = (node(store.clone(), coord.clone(), atomic), node(store, coord, atomic));
        a.put("pn/o");
        a.put("pn/o/k");
        let keep = "pn/o/{id}:keep";
        deploy_declarer(&a.exec, keep);
        set_props(&a.exec, keep, vec![record("shared", &["owner"], &["public"])]);
        let seen = register_writer(&a.exec, "pn/o/{id}:w");
        let ops = format!("set {MEMBER} {NEW}\nhold png");
        let out = a
            .held("png", "pn/o/k:w", &ops, || {
                b.exec.refresh_held(keep).expect("load on the other node");
                set_props(&b.exec, keep, vec![record("instance", &["owner"], &["public"])]);
            })
            .await;
        assert_eq!(answers(&seen)[0], "ok", "atomic={atomic}: the write was made");
        assert!(refused_at_commit(&out), "atomic={atomic}: the commit answers {out:?}");
        for path in ["@shared/pn/o/{id}", "pn/o/k"] {
            let stored = a.st.store.get_attrs(path).expect("read");
            assert!(!stored.contains_key(MEMBER), "atomic={atomic}: nothing is stored at {path}");
        }
    }
}

/// A removal this node made is in neither its registry nor the store, so nothing of the call is stored.
#[tokio::test]
async fn a_removal_on_a_spanning_node_stores_nothing_of_the_call() {
    for delete in [false, true] {
        let n = format!("delete={delete}");
        let store: Arc<dyn Store> = Arc::new(MemStore::new());
        let coord: Arc<dyn Coordinator> =
            Arc::new(SpanningCoord(InProcessCoordinator::new(store.clone()).expect("coordinator")));
        let a = node(store, coord, false);
        a.put("sn/o");
        a.put("sn/o/j");
        a.put("sn/o/k");
        let keep = "sn/o/{id}:keep";
        deploy_declarer(&a.exec, keep);
        set_props(&a.exec, keep, vec![record("shared", &["owner"], &["public"])]);
        let seen = register_writer(&a.exec, "sn/o/{id}:w");
        let hooks = Arc::new(AtomicUsize::new(0));
        for hook in ["onChange", "onDelete"] {
            let count = hooks.clone();
            a.exec.register_native_verb(
                &format!("sn/o/{{id}}:{hook}"),
                action_spec(Vec::new()),
                Arc::new(move |_: &mut NativeCtx| {
                    count.fetch_add(1, Ordering::SeqCst);
                    Ok(Vec::new())
                }),
            );
        }
        let traces = |path: &str| (a.exec.event_bus().subscribe(path, 0).0.len(), hooks.load(Ordering::SeqCst));
        let row = |path: &str| a.st.store.get_attrs(path).expect("read");
        let last = if delete { "delete" } else { "set other n" };
        let ops = format!("set note n\nset {MEMBER} {NEW}\n{last}\nhold sng");

        let before = traces("sn/o/j");
        let out = a.held("sng", "sn/o/j:w", &ops, || {}).await;
        assert!(out.is_ok(), "{n}: control: the call commits while the declaration stands: {out:?}");
        let after = traces("sn/o/j");
        assert!(after.0 > before.0 && after.1 > before.1, "{n}: control: an event and a hook run");
        a.st.store.delete_attrs("@shared/sn/o/{id}").expect("clear the shared state");

        let (stored, before) = (row("sn/o/k"), traces("sn/o/k"));
        let out = a
            .held("sng", "sn/o/k:w", &ops, || {
                open_rules(&a.exec, keep);
                let (status, body) = a.request("DELETE", "sn/o/%7Bid%7D:keep/code", "");
                assert_eq!(status, StatusCode::NO_CONTENT, "remove on this node: {body}");
            })
            .await;
        assert_eq!(answers(&seen)[..3], ["ok", "ok", "ok"], "{n}: the writes were made before the removal");
        assert!(refused_at_commit(&out), "{n}: the commit answers {out:?}");
        assert!(row("sn/o/k") == stored, "{n}: the object is as it was");
        assert_eq!(traces("sn/o/k"), before, "{n}: no event and no hook run");
        assert!(row("@shared/sn/o/{id}").is_empty(), "{n}: no shared state is stored");
    }
}

/// On a spanning node a scope this node narrowed is a redeclaration, and a native's declaration, which no store
/// holds, still counts.
#[tokio::test]
async fn a_spanning_node_judges_the_scope_and_counts_a_native() {
    for atomic in [false, true] {
        for native in [false, true] {
            let n = format!("atomic={atomic} native={native}");
            let store: Arc<dyn Store> = Arc::new(MemStore::new());
            let coord: Arc<dyn Coordinator> =
                Arc::new(SpanningCoord(InProcessCoordinator::new(store.clone()).expect("coordinator")));
            let a = node(store, coord, atomic);
            a.put("sj/o");
            a.put("sj/o/k");
            let keep = "sj/o/{id}:keep";
            if native {
                a.exec.register_native_verb(
                    keep,
                    action_spec(vec![native_prop(PropScope::Shared)]),
                    writer(Seen::default()),
                );
            } else {
                deploy_declarer(&a.exec, keep);
                set_props(&a.exec, keep, vec![record("shared", &["owner"], &["public"])]);
            }
            let seen = register_writer(&a.exec, "sj/o/{id}:w");
            let ops = format!("set {MEMBER} {NEW}\nhold sjg");
            let out = a
                .held("sjg", "sj/o/k:w", &ops, || {
                    if !native {
                        set_props(&a.exec, keep, vec![record("instance", &["owner"], &["public"])]);
                    }
                })
                .await;
            assert_eq!(answers(&seen)[0], "ok", "{n}: the write was made");
            let stored = a.st.store.get_attrs("@shared/sj/o/{id}").expect("read").contains_key(MEMBER);
            if native {
                assert!(out.is_ok() && stored, "{n}: stored: {out:?}");
            } else {
                assert!(refused_at_commit(&out) && !stored, "{n}: refused: {out:?}");
            }
        }
    }
}
