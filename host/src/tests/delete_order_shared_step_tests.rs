//! The values an object delete removes go in the same store step as the object's row, under the locks a shared
//! write takes.

use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::http::StatusCode;
use serde_json::{json, Value};

use super::*;
use crate::policy::{PropAcl, PropScope, PropertyDef, Subject};
use crate::store::{is_batch_rolled_back, is_batch_torn, Attrs, RegistrationRecord};
use crate::tests::kill_on_drop::SpawnOwned as _;
use crate::wasm_exec::InvokeError;

type Hook = (String, Box<dyn FnOnce() + Send>);

/// Records the keys of every lock call, and runs `hook` once at the entry of the first call naming its key, before
/// any lock is taken.
struct Recording {
    inner: InProcessCoordinator,
    calls: Mutex<Vec<Vec<String>>>,
    hook: Mutex<Option<Hook>>,
}

impl Coordinator for Recording {
    fn lock_for(&self, key: &str) -> Arc<Mutex<()>> {
        self.inner.lock_for(key)
    }
    fn stripe_of(&self, key: &str) -> usize {
        self.inner.stripe_of(key)
    }
    fn with_locks(&self, keys: &[&str], body: &mut dyn FnMut() -> Result<(), InvokeError>) -> Result<(), InvokeError> {
        let mut names: Vec<String> = keys.iter().map(|k| k.to_string()).collect();
        names.sort();
        self.calls.lock().unwrap().push(names);
        let hook = self.hook.lock().unwrap().take_if(|(key, _)| keys.contains(&key.as_str()));
        if let Some((_, run)) = hook {
            run()
        }
        self.inner.with_locks(keys, body)
    }
    fn claim_schedule(&self, rec: &RegistrationRecord, prev: u64) -> std::io::Result<Option<u64>> {
        self.inner.claim_schedule(rec, prev)
    }
    fn claim_subscription_fire(&self, sub_id: &str, ev_seq: u64) -> bool {
        self.inner.claim_subscription_fire(sub_id, ev_seq)
    }
    fn notify_registry_change(&self, route: &str) {
        self.inner.notify_registry_change(route)
    }
    fn notify_registration_change(&self) {
        self.inner.notify_registration_change()
    }
}

impl Fx {
    /// A node under a coordinator that records its lock calls.
    fn recorded(store: Arc<dyn Store>, atomic: bool) -> (Fx, Arc<Recording>) {
        let mut fx = Fx::new(store);
        let inner = InProcessCoordinator::new(fx.fault.clone()).expect("coordinator");
        let recording = Arc::new(Recording { inner, calls: Mutex::default(), hook: Mutex::default() });
        (fx.st, fx.imp, fx.exec) = node_over(&fx.fault, recording.clone(), |e| e.set_atomic_invocation(atomic));
        (fx, recording)
    }
}

const HELD: &str = "held-value";

/// Answers what `obj.get("n")` reads, or `none`; an input naming `bump` then sets `n`.
const READ_OR_BUMP: &str = r#"function invoke(i){ var seen = "none";
    try { var v = obj.get("n"); if (v !== undefined && v !== null) seen = String(v) } catch (e) {}
    if (String(JSON.stringify(i)).indexOf("bump") >= 0) obj.set("n", "bumped");
    return seen; }"#;

fn attrs(v: Value) -> Attrs {
    serde_json::from_value(v).expect("an object")
}

fn value_at(fx: &Fx, key: &str) -> Option<Value> {
    fx.st.store.get_attrs(key).expect("read").get("n").cloned()
}

/// Deploy a JavaScript verb at `route` as alice that anyone may call, so what it answers is decided by the read rules.
async fn js_verb(n: &str, fx: &Fx, route: &str, source: &str) {
    let uri = format!("/act/modules?verb={}&kind=action&exec=public&lang=text/javascript&wall_ms=30000", enc(route));
    let body = Some(("text/javascript", source.as_bytes().to_vec()));
    let r = send(&fx.st, "POST", &uri, &fx.who.alice, body).await;
    assert_eq!(r.status, StatusCode::CREATED, "[{n}] setup deploy {route}: {}", r.text);
}

async fn declare_shared(n: &str, fx: &Fx, route: &str) {
    let props = json!({"dataProperties": [{"name": "n", "scope": "shared"}]});
    let uri = format!("/act/{}/props", enc(route));
    let r = send(&fx.st, "PUT", &uri, &fx.who.alice, body_json(&props)).await;
    assert!(r.status.is_success(), "[{n}] setup props {route}: {} {}", r.status, r.text);
}

async fn call(st: &Arc<AppState>, tok: &str, route: &str, input: Value) -> Resp {
    let uri = format!("/act/{}", enc(route));
    let call = send(st, "POST", &uri, tok, body_json(&input));
    tokio::time::timeout(Duration::from_secs(20), call).await.expect("the call returns")
}

/// What the delete answered; a delete that never ends fails the test instead of hanging it.
async fn finished(delete: tokio::task::JoinHandle<Resp>) -> Resp {
    tokio::time::timeout(Duration::from_secs(60), delete).await.expect("the delete returns").expect("delete task")
}

fn spawn_bump(fx: &Fx, route: &str) -> tokio::task::JoinHandle<Resp> {
    let (st, tok, route) = (fx.st.clone(), fx.who.alice.clone(), route.to_string());
    tokio::spawn(async move { call(&st, &tok, &route, json!({"op": "bump"})).await })
}

/// Alice's `{root}/o`, readable by her alone, with a verb that reads and sets a shared member holding [`HELD`],
/// and a verb on another object that reads that member by path.
struct Held {
    path: String,
    reader: String,
    peek: String,
    shared: String,
}

impl Held {
    async fn new(n: &str, fx: &Fx, runner: &str) -> Held {
        crate::bootstrap::bootstrap_js_runner(&fx.st, runner);
        let path = format!("{}/o", fx.root);
        let policy = json!({"read": ["owner"], "write": ["owner"], "delete": ["owner"]});
        fx.put(&fx.who.alice, &path, json!({"k": "v", "$policy": policy})).await;
        let reader = format!("{path}:n");
        js_verb(n, fx, &reader, READ_OR_BUMP).await;
        declare_shared(n, fx, &reader).await;
        let other = format!("{}/peek", fx.root);
        fx.put(&fx.who.alice, &other, json!({})).await;
        let peek = format!("{other}:look");
        let source = format!(
            r#"function invoke(i){{ try {{ var v = obj.getAt("{path}", "n");
                if (v !== undefined && v !== null) return String(v) }} catch (e) {{}} return "none" }}"#
        );
        js_verb(n, fx, &peek, &source).await;
        let shared = format!("@shared/{path}");
        fx.st.store.put_attrs(&shared, &attrs(json!({"n": HELD}))).expect("seed the value");
        let held = Held { path, reader, peek, shared };
        held.assert_reads(n, fx, &fx.who.alice, HELD).await;
        held.assert_reads(n, fx, &fx.who.carol, "none").await;
        held
    }

    /// What `tok` is answered by `get` on the bound object and by `get-at` from the other one.
    async fn assert_reads(&self, n: &str, fx: &Fx, tok: &str, want: &str) {
        for route in [&self.reader, &self.peek] {
            let r = call(&fx.st, tok, route, json!({})).await;
            assert_eq!(r.status, StatusCode::OK, "[{n}] {route}: {}", r.text);
            assert!(r.text.contains(want), "[{n}] {route} answers {want}: {}", r.text);
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn after_a_failed_verb_removal_no_value_of_the_deleted_object_is_read() {
    let Some(runner) = crate::tests::anchored_definitions_tests::have_runner() else { return };
    for b in backends().await {
        for restart in [false, true] {
            let n = &format!("{}, restart {restart}", b.name);
            let fx = Fx::new(b.store.clone());
            let held = Held::new(n, &fx, &runner).await;
            fx.fault.fail_delete_deployment_nth(1);
            let r = fx.delete(&held.path).await;
            assert_eq!(fx.fault.injected(), 1, "[{n}] the fault fired: {} {}", r.status, r.text);
            assert_eq!(r.status, StatusCode::SERVICE_UNAVAILABLE, "[{n}] {}", r.text);
            assert!(!fx.exists(&held.path), "[{n}] premise: the object is gone");

            let fx = if restart {
                let fx = fx.restart();
                crate::bootstrap::bootstrap_js_runner(&fx.st, &runner);
                fx
            } else {
                fx
            };
            assert!(fx.stored(&held.reader), "[{n}] premise: the verb is still there");
            held.assert_reads(n, &fx, &fx.who.carol, "none").await;
            assert_eq!(value_at(&fx, &held.shared), None, "[{n}] the value went with the object");

            // The verb's own set starts from an empty state.
            let r = call(&fx.st, &fx.who.alice, &held.reader, json!({"op": "bump"})).await;
            assert_eq!(r.status, StatusCode::OK, "[{n}] bump: {}", r.text);
            assert!(r.text.contains("none"), "[{n}] the set starts from nothing: {}", r.text);
            assert_eq!(value_at(&fx, &held.shared), Some(json!("bumped")), "[{n}] and stores its own value");

            let r = fx.delete(&held.path).await;
            assert_eq!(r.status, StatusCode::NO_CONTENT, "[{n}] the repeated delete: {}", r.text);
            assert!(!fx.stored(&held.reader), "[{n}] the verb is gone");
            assert_eq!(value_at(&fx, &held.shared), None, "[{n}] and so is its value");
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_values_are_gone_once_the_step_landed() {
    let Some(runner) = crate::tests::anchored_definitions_tests::have_runner() else { return };
    for b in backends().await {
        let n = b.name;
        let fx = Fx::new(b.store.clone());
        let held = Held::new(n, &fx, &runner).await;
        let park = fx.fault.park_after_next_delete_attrs(&held.path);
        let delete = spawn_delete(&fx, &held.path);
        assert!(reached(&park), "[{n}] the delete passed the row removal");
        assert!(fx.stored(&held.reader), "[{n}] premise: the verb is still there");
        assert!(!fx.exists(&held.path), "[{n}] the object is gone");
        assert_eq!(value_at(&fx, &held.shared), None, "[{n}] and so is its value");
        // The verbs at the object wait for the delete. `peek` does too where its object shares a lock stripe, and
        // where the store reads a value and its object under the object's lock.
        let stripe = |k: &str| fx.st.coordinator.stripe_of(k);
        let peek_at = stripe(&format!("{}/peek", fx.root));
        let free = fx.st.store.reads_pairs_whole() && ![stripe(&held.path), stripe(&held.shared)].contains(&peek_at);
        let (st, tok, route) = (fx.st.clone(), fx.who.alice.clone(), held.peek.clone());
        let mut peek = tokio::spawn(async move { call(&st, &tok, &route, json!({})).await });
        let early = if free {
            Some((&mut peek).await)
        } else {
            let waits = tokio::time::timeout(Duration::from_millis(300), &mut peek).await.is_err();
            assert!(waits, "[{n}] the read waits while the delete runs");
            None
        };
        park.release();
        let r = match early {
            Some(r) => r,
            None => peek.await,
        }
        .expect("the read returns");
        assert!(r.status == StatusCode::OK && r.text.contains("none"), "[{n}] {} {}", r.status, r.text);
        let r = finished(delete).await;
        assert_eq!(r.status, StatusCode::NO_CONTENT, "[{n}] {}", r.text);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_failed_step_leaves_object_verbs_and_values_and_runs_no_hook() {
    let Some(runner) = crate::tests::anchored_definitions_tests::have_runner() else { return };
    for b in backends().await {
        for failing_value in [false, true] {
            let n = &format!("{}, value key {failing_value}", b.name);
            let fx = Fx::new(b.store.clone());
            fx.put(&fx.who.alice, &fx.root, json!({})).await;
            let hits = format!("{}/hits", fx.root);
            deploy_counting_hook(n, &fx, &runner, &format!("{}/{{id}}:onDelete", fx.root), &hits).await;
            let o = fx.fixture().await;
            let shared = format!("@shared/{}", o.path);
            fx.st.store.put_attrs(&shared, &attrs(json!({"n": HELD}))).expect("seed the value");

            fx.fault.fail_delete_attrs(if failing_value { &shared } else { &o.path });
            let r = fx.delete(&o.path).await;
            assert_eq!(fx.fault.injected(), 1, "[{n}] the fault fired: {} {}", r.status, r.text);
            assert_eq!(r.status, StatusCode::SERVICE_UNAVAILABLE, "[{n}] {}", r.text);
            fx.assert_whole(n, &o).await;
            assert_eq!(value_at(&fx, &shared), Some(json!(HELD)), "[{n}] the value is unchanged");
            // The delete records its boundary event before the store step (ADR-0143), so a failed step leaves that one.
            assert_eq!(on_delete_events(&fx, &o.path), 1, "[{n}] only the boundary event");
            assert_eq!(hook_runs(&fx, &hits).await, "0", "[{n}] no hook");

            fx.fault.heal();
            let r = fx.delete(&o.path).await;
            assert_eq!(r.status, StatusCode::NO_CONTENT, "[{n}] the repeated delete: {}", r.text);
            assert_eq!(value_at(&fx, &shared), None, "[{n}] the value is gone");
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_repeated_delete_removes_the_values_before_the_verbs() {
    for b in backends().await {
        let n = b.name;
        let (fx, path, verbs) = absent_with_anchored(&b, "").await;
        fx.fault.fail_delete_attrs(&shared_keys(&path)[1]);
        let r = fx.delete(&path).await;
        assert_eq!(r.status, StatusCode::SERVICE_UNAVAILABLE, "[{n}] a failed step: {}", r.text);
        fx.assert_present(n, &verbs).await;
        fx.assert_shared(n, &shared_keys(&path), true);
        fx.fault.heal();

        fx.fault.fail_delete_deployment_nth(1);
        let r = fx.delete(&path).await;
        assert_eq!(r.status, StatusCode::SERVICE_UNAVAILABLE, "[{n}] a refused verb removal: {}", r.text);
        fx.assert_present(n, &verbs).await;
        fx.assert_shared(n, &shared_keys(&path), false);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_step_removes_the_values_with_the_object() {
    for b in backends().await {
        let n = b.name;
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
        let park = fx.fault.park_after_next_delete_attrs(&path);
        let delete = spawn_delete(&fx, &path);
        assert!(reached(&park), "[{n}] the delete passed the row removal");
        let there: Vec<bool> = shared_keys(&path).iter().map(|k| fx.exists(k)).collect();
        let stored = verbs.iter().all(|v| fx.stored(&v.route));
        park.release();
        let r = finished(delete).await;
        assert_eq!(there, [false, false], "[{n}] both values went with the row");
        assert!(stored, "[{n}] before any verb");
        assert_eq!(r.status, StatusCode::NO_CONTENT, "[{n}] {}", r.text);
        fx.assert_gone(n, &verbs).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_set_in_flight_at_its_write_ends_before_the_step() {
    let Some(runner) = crate::tests::anchored_definitions_tests::have_runner() else { return };
    for b in backends().await {
        let n = b.name;
        let fx = Fx::new(b.store.clone());
        let held = Held::new(n, &fx, &runner).await;
        let park = fx.fault.park_next_put_attrs(&held.shared);
        let set = spawn_bump(&fx, &held.reader);
        assert!(reached(&park), "[{n}] the set reached its write");
        let delete = spawn_delete(&fx, &held.path);
        tokio::time::sleep(Duration::from_millis(500)).await;
        let waits = !delete.is_finished() && fx.exists(&held.path);
        park.release();
        let set = set.await.expect("set task");
        let r = finished(delete).await;
        assert!(waits, "[{n}] the delete waits for the write and has removed nothing");
        assert_eq!(set.status, StatusCode::OK, "[{n}] {}", set.text);
        assert_eq!(r.status, StatusCode::NO_CONTENT, "[{n}] {}", r.text);
        assert_eq!(value_at(&fx, &held.shared), None, "[{n}] the delete removed what the set wrote");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_set_from_below_that_arrives_during_the_step_ends_after_the_delete() {
    let Some(runner) = crate::tests::anchored_definitions_tests::have_runner() else { return };
    for b in backends().await {
        let n = b.name;
        let fx = Fx::new(b.store.clone());
        let held = Held::new(n, &fx, &runner).await;
        // Bound below the object, so the set takes no lock on the object itself.
        let pattern = format!("{}/{{id}}:n", held.path);
        js_verb(n, &fx, &pattern, READ_OR_BUMP).await;
        declare_shared(n, &fx, &pattern).await;
        let key = format!("@shared/{}/{{id}}", held.path);
        fx.st.store.put_attrs(&key, &attrs(json!({"n": HELD}))).expect("seed the value");
        let park = fx.fault.park_after_next_delete_attrs(&held.path);
        let delete = spawn_delete(&fx, &held.path);
        assert!(reached(&park), "[{n}] the delete passed the row removal");
        let set = spawn_bump(&fx, &format!("{}/child:n", held.path));
        tokio::time::sleep(Duration::from_millis(500)).await;
        let waits = !set.is_finished();
        park.release();
        let r = finished(delete).await;
        let set = set.await.expect("set task");
        assert!(waits, "[{n}] the set's write waits for the delete");
        assert_eq!(r.status, StatusCode::NO_CONTENT, "[{n}] {}", r.text);
        // The verb and its declaration are gone by then, so the value has no place to go.
        assert_eq!(set.status, StatusCode::SERVICE_UNAVAILABLE, "[{n}] {}", set.text);
        assert!(set.text.contains("declaration changed"), "[{n}] the refusal names its cause: {}", set.text);
        assert!(!set.text.contains(HELD), "[{n}] it says nothing of the deleted object: {}", set.text);
        assert_eq!(value_at(&fx, &key), None, "[{n}] no state is left for the removed verb");
        assert!(!fx.exists(&format!("{}/child", held.path)), "[{n}] and none is stored on the child");
    }
}

/// The lock holds across nodes: a delete on one waits for a shared write on another, and the write for the delete.
#[cfg(feature = "postgres")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn pg_two_nodes_a_delete_and_a_shared_write_from_below_wait_for_each_other() {
    use crate::pg::test_support as ts;
    let Some(runner) = crate::tests::anchored_definitions_tests::have_runner() else { return };
    let url = match std::env::var("RESTACT_DATABASE_URL") {
        Ok(u) if !u.is_empty() => u,
        _ => {
            assert!(std::env::var("RESTACT_TEST_REQUIRE_PG").is_err(), "RESTACT_DATABASE_URL is not set");
            return;
        }
    };
    let n = "two nodes";
    let mut all = ts::reserve(2 * ts::POOLS_WEIGHT + 2);
    let (drop_unit, admin_unit) = (all.split(1), all.split(1));
    let (own_url, _own) = {
        let _admin = ts::scope(admin_unit);
        ts::scratch_database(&url, "pg_delete_order_", drop_unit).await
    };
    let pg_a = ts::connect_in(all.split(ts::POOLS_WEIGHT), &own_url).expect("connect node A");
    let pg_b = ts::connect_in(all, &own_url).expect("connect node B");

    let mut a = Fx::new(pg_a.store.clone());
    (a.st, a.imp, a.exec) = node_over(&a.fault, pg_a.coordinator.clone(), |_| {});
    crate::bootstrap::bootstrap_js_runner(&a.st, &runner);
    let paths = ["write-first", "delete-first"].map(|name| format!("{}/{name}", a.root));
    for path in &paths {
        a.put(&a.who.alice, path, content()).await;
        let pattern = format!("{path}/{{id}}:n");
        js_verb(n, &a, &pattern, READ_OR_BUMP).await;
        declare_shared(n, &a, &pattern).await;
    }
    // Built last, so that its registry holds the verbs.
    let fault_b = FaultStore::new(pg_b.store.clone());
    let (st, imp, exec) = node_over(&fault_b, pg_b.coordinator.clone(), |_| {});
    let b = Fx { st, imp, exec, fault: fault_b, who: a.who.clone(), root: a.root.clone() };
    crate::bootstrap::bootstrap_js_runner(&b.st, &runner);

    let [path, _] = &paths;
    let key = format!("@shared/{path}/{{id}}");
    let park = b.fault.park_next_put_attrs(&key);
    let set = spawn_bump(&b, &format!("{path}/child:n"));
    assert!(reached(&park), "[{n}] the set on node B reached its write");
    let delete = spawn_delete(&a, path);
    tokio::time::sleep(Duration::from_millis(500)).await;
    let waits = !delete.is_finished() && a.exists(path);
    park.release();
    let set = set.await.expect("set task");
    let r = finished(delete).await;
    assert!(waits, "[{n}] the delete on node A waits for the write and has removed nothing");
    assert_eq!(set.status, StatusCode::OK, "[{n}] {}", set.text);
    assert_eq!(r.status, StatusCode::NO_CONTENT, "[{n}] {}", r.text);
    assert_eq!(value_at(&a, &key), None, "[{n}] the delete removed what the set wrote");

    let [_, path] = &paths;
    let park = a.fault.park_after_next_delete_attrs(path);
    let delete = spawn_delete(&a, path);
    assert!(reached(&park), "[{n}] the delete on node A passed the row removal");
    let set = spawn_bump(&b, &format!("{path}/child:n"));
    tokio::time::sleep(Duration::from_millis(500)).await;
    let waits = !set.is_finished();
    park.release();
    let r = finished(delete).await;
    set.await.expect("set task");
    assert!(waits, "[{n}] the write on node B waits for the delete");
    assert_eq!(r.status, StatusCode::NO_CONTENT, "[{n}] {}", r.text);
}

#[tokio::test(flavor = "multi_thread")]
async fn the_step_keeps_values_the_delete_does_not_own() {
    for b in backends().await {
        let n = b.name;
        let fx = Fx::new(b.store.clone());
        fx.put(&fx.who.alice, &fx.root, json!({})).await;
        let row = attrs(json!({"n": HELD}));

        // A native verb shares a value at the object's path.
        let shared_native = format!("{}/native", fx.root);
        fx.put(&fx.who.alice, &shared_native, content()).await;
        fx.verb(&format!("{shared_native}:first"), "secret").await;
        let owner = crate::tests::grants_tests::uniq("native");
        let mut spec = crate::wasm_exec::NativeVerbSpec::new(
            crate::wasm_exec::VerbKind::Function,
            crate::policy::Policy::default_for(&owner),
        );
        spec.data_properties = vec![PropertyDef {
            name: "m".to_string(),
            scope: PropScope::Shared,
            final_: false,
            ty: None,
            default: None,
            max_bytes: None,
            inherit: false,
            acl: PropAcl { read: vec![Subject::Public], write: vec![Subject::Public] },
        }];
        fx.exec.register_native_verb(&format!("{shared_native}:nat"), spec, Arc::new(|_| Ok(Vec::new())));
        let native_key = format!("@shared/{shared_native}");
        fx.st.store.put_attrs(&native_key, &row).expect("seed");

        // Definitions anchored at other objects: a pattern above, and a literal below.
        let path = format!("{}/o", fx.root);
        fx.put(&fx.who.alice, &path, content()).await;
        let below = format!("{path}/c");
        fx.put(&fx.who.alice, &below, json!({})).await;
        fx.verb(&format!("{}/{{id}}:above", fx.root), "other").await;
        fx.verb(&format!("{below}:under"), "other").await;
        let elsewhere = [format!("@shared/{}/{{id}}", fx.root), format!("@shared/{below}")];
        for k in &elsewhere {
            fx.st.store.put_attrs(k, &row).expect("seed");
        }

        for p in [&shared_native, &path] {
            let r = fx.delete(p).await;
            assert_eq!(r.status, StatusCode::NO_CONTENT, "[{n}] {p}: {}", r.text);
        }
        assert_eq!(value_at(&fx, &native_key), Some(json!(HELD)), "[{n}] the native's value stays");
        fx.assert_shared(n, &elsewhere, true);

        // Implicit binding removes the row alone.
        let implicit = format!("{}/implicit", fx.root);
        fx.put(&fx.who.alice, &implicit, content()).await;
        fx.verb(&format!("{implicit}:first"), "secret").await;
        let key = format!("@shared/{implicit}");
        fx.st.store.put_attrs(&key, &row).expect("seed");
        fx.remove_object_only(&implicit).await;
        assert_eq!(value_at(&fx, &key), Some(json!(HELD)), "[{n}] implicit binding keeps the value");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_verb_deployed_before_the_locks_are_taken_is_part_of_the_delete() {
    for b in backends().await {
        for query in ["", "?_cascade=refuse"] {
            let n = &format!("{}, {query:?}", b.name);
            let (fx, recording) = Fx::recorded(b.store.clone(), false);
            let path = format!("{}/o", fx.root);
            fx.put(&fx.who.alice, &path, content()).await;
            let (at_lock, locking) = mpsc::channel::<()>();
            let (resume, resumed) = mpsc::channel::<()>();
            let hook = move || {
                let _ = at_lock.send(());
                let _ = resumed.recv_timeout(Duration::from_secs(30));
            };
            *recording.hook.lock().unwrap() = Some((path.clone(), Box::new(hook)));
            let (st, tok, uri) = (fx.st.clone(), fx.who.alice.clone(), format!("/act/{}{query}", enc(&path)));
            let delete = tokio::spawn(async move { send(&st, "DELETE", &uri, &tok, None).await });
            tokio::task::block_in_place(|| locking.recv_timeout(Duration::from_secs(10)))
                .expect("the delete reached its locks");

            let late = [Verb { route: format!("{path}:late"), call: format!("{path}:late"), member: "secret" }];
            let deploy = fx.deploy(&fx.st, &fx.who.alice, &late[0], "");
            tokio::time::timeout(Duration::from_secs(10), deploy)
                .await
                .expect("nothing is locked yet, so the deploy completes");
            let key = format!("@shared/{path}");
            fx.seed_shared(&key);
            resume.send(()).expect("resume");
            let r = finished(delete).await;

            if query.is_empty() {
                assert_eq!(r.status, StatusCode::NO_CONTENT, "[{n}] {}", r.text);
                assert!(!fx.exists(&path), "[{n}] the object is gone");
                fx.assert_gone(n, &late).await;
                assert!(!fx.exists(&key), "[{n}] and the late verb's value");
            } else {
                assert_eq!(r.status, StatusCode::CONFLICT, "[{n}] {}", r.text);
                assert!(r.text.contains(&late[0].route), "[{n}] the refusal names it: {}", r.text);
                assert!(fx.exists(&path) && fx.exists(&key), "[{n}] nothing is removed");
                fx.assert_present(n, &late).await;
            }
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_delete_takes_one_lock_for_the_shared_state_of_every_pattern() {
    for b in backends().await {
        let n = b.name;
        let (fx, recording) = Fx::recorded(b.store.clone(), false);
        let path = format!("{}/o", fx.root);
        fx.put(&fx.who.alice, &path, content()).await;
        let patterns = [("", "a"), ("/{id}", "b"), ("/{id}/{id}", "c"), ("/{id}/x", "d"), ("/{id}/x/{id}", "e")];
        for (pattern, member) in patterns {
            let route = format!("{path}{pattern}:{member}");
            let call = route.replace("{id}", "1");
            fx.deploy(&fx.st, &fx.who.alice, &Verb { route, call, member }, "").await;
        }
        let keys = patterns.map(|(p, _)| format!("@shared/{path}{p}"));
        for key in &keys {
            fx.seed_shared(key);
        }
        recording.calls.lock().unwrap().clear();

        let r = fx.delete(&path).await;
        assert_eq!(r.status, StatusCode::NO_CONTENT, "[{n}] {}", r.text);
        fx.assert_shared(n, &keys, false);
        let mut calls = recording.calls.lock().unwrap().clone();
        calls.retain(|c| c.contains(&path));
        assert_eq!(calls, [vec![format!("@shared/{path}"), path.clone()]], "[{n}] the object and one shared lock");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_shared_write_takes_the_lock_of_the_object_its_verb_is_anchored_at() {
    let Some(runner) = crate::tests::anchored_definitions_tests::have_runner() else { return };
    for b in backends().await {
        for atomic in [false, true] {
            let n = &format!("{}, atomic {atomic}", b.name);
            let (fx, recording) = Fx::recorded(b.store.clone(), atomic);
            crate::bootstrap::bootstrap_js_runner(&fx.st, &runner);
            let path = format!("{}/o", fx.root);
            fx.put(&fx.who.alice, &path, content()).await;
            let pattern = format!("{path}/{{id}}:n");
            js_verb(n, &fx, &pattern, READ_OR_BUMP).await;
            declare_shared(n, &fx, &pattern).await;
            recording.calls.lock().unwrap().clear();

            let r = call(&fx.st, &fx.who.alice, &format!("{path}/child:n"), json!({"op": "bump"})).await;
            assert_eq!(r.status, StatusCode::OK, "[{n}] {}", r.text);
            let stored = format!("@shared/{path}/{{id}}");
            assert_eq!(value_at(&fx, &stored), Some(json!("bumped")), "[{n}] premise: the write is stored");
            let calls = recording.calls.lock().unwrap().clone();
            let shared: Vec<&String> = calls.iter().flatten().filter(|k| k.starts_with("@shared/")).collect();
            assert!(!shared.is_empty(), "[{n}] the write takes a shared lock: {calls:?}");
            assert!(shared.iter().all(|k| **k == format!("@shared/{path}")), "[{n}] its object's one: {calls:?}");
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_commit_of_a_shared_value_waits_for_a_holder_of_the_shared_lock() {
    for b in backends().await {
        for atomic in [false, true] {
            let n = &format!("{}, atomic {atomic}", b.name);
            let (fx, recording) = Fx::recorded(b.store.clone(), atomic);
            let path = format!("{}/o", fx.root);
            fx.put(&fx.who.alice, &path, content()).await;
            let def = format!("{path}/{{id}}");
            let lock = crate::registry::shared_lock_key(&def);
            let (held, holding) = mpsc::channel::<()>();
            let (release, released) = mpsc::channel::<()>();
            // The call takes the holder's lock itself, after its frame has loaded: only its commit is left to wait.
            let taking = Mutex::new(Some((held, holding, released)));
            let (coord, key) = (recording.clone(), lock.clone());
            let handler = move |ctx: &mut crate::wasm_exec::NativeCtx| {
                ctx.set("n", "stored").expect("set");
                let (held, holding, released) = taking.lock().unwrap().take().expect("one call");
                let (coord, key) = (coord.clone(), key.clone());
                std::thread::spawn(move || {
                    coord.with_locks(&[&key], &mut || {
                        let _ = held.send(());
                        let _ = released.recv_timeout(Duration::from_secs(30));
                        Ok(())
                    })
                });
                holding.recv_timeout(Duration::from_secs(10)).expect("the holder has the lock");
                Ok(Vec::new())
            };
            let mut spec = crate::wasm_exec::NativeVerbSpec::new(
                crate::wasm_exec::VerbKind::Action,
                crate::policy::Policy::default_for(&uniq("native")),
            );
            spec.policy.execute = vec![Subject::Public];
            spec.granted_data = true;
            spec.data_properties = vec![PropertyDef {
                name: "n".to_string(),
                scope: PropScope::Shared,
                final_: false,
                ty: None,
                default: None,
                max_bytes: None,
                inherit: false,
                acl: PropAcl { read: vec![Subject::Public], write: vec![Subject::Public] },
            }];
            fx.exec.register_native_verb(&format!("{def}:w"), spec, Arc::new(handler));

            let child = format!("{path}/child");
            let (st, tok, route) = (fx.st.clone(), fx.who.alice.clone(), format!("{child}:w"));
            let writing = tokio::spawn(async move { call(&st, &tok, &route, json!({})).await });
            let asked = |calls: &[Vec<String>]| calls.iter().any(|c| c.contains(&lock) && c.contains(&child));
            let by = std::time::Instant::now() + Duration::from_secs(10);
            while !asked(&recording.calls.lock().unwrap()) {
                assert!(std::time::Instant::now() < by, "[{n}] the commit asks for the shared lock");
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            let stored = format!("@shared/{def}");
            tokio::time::sleep(Duration::from_millis(300)).await;
            assert!(!writing.is_finished(), "[{n}] the commit waits for the holder");
            assert_eq!(value_at(&fx, &stored), None, "[{n}] and has stored nothing");
            let none_taken = recording.calls.lock().unwrap().iter().all(|c| !c.contains(&stored));
            assert!(none_taken, "[{n}] the storage key is never a lock");
            release.send(()).expect("release");
            let r = finished(writing).await;
            assert_eq!(r.status, StatusCode::OK, "[{n}] {}", r.text);
            assert_eq!(value_at(&fx, &stored), Some(json!("stored")), "[{n}] stored once the lock is free");
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_caller_without_rights_is_refused_before_any_definition_is_listed() {
    for b in backends().await {
        let n = b.name;
        let fx = Fx::new(b.store.clone());
        for read in ["owner", "public"] {
            let path = format!("{}/{read}", fx.root);
            let policy = json!({"read": [read], "write": ["owner"], "delete": ["owner"]});
            fx.put(&fx.who.alice, &path, json!({"k": "v", "$policy": policy})).await;
            fx.verb(&format!("{path}:first"), "secret").await;
            for query in ["", "?_cascade=refuse"] {
                let uri = format!("/act/{}{query}", enc(&path));
                let listing = send(&fx.st, "DELETE", &uri, &fx.who.carol, None).await;
                assert!(
                    matches!(listing.status, StatusCode::FORBIDDEN | StatusCode::NOT_FOUND),
                    "[{n}] {read} {query:?}: {} {}",
                    listing.status,
                    listing.text
                );
                let injected = fx.fault.injected();
                fx.fault.fail_deployments();
                let r = send(&fx.st, "DELETE", &uri, &fx.who.carol, None).await;
                assert_eq!(fx.fault.injected(), injected, "[{n}] {read} {query:?}: nothing was listed");
                fx.fault.heal();
                assert_eq!(shape(&r, &path), shape(&listing, &path), "[{n}] {read} {query:?}");
                assert!(fx.exists(&path), "[{n}] nothing is removed");
            }
        }
    }
}

const CRASH_DIR: &str = "RESTACT_TEST_DELETE_CRASH_DIR";

/// The body of [`a_crash_inside_the_step_never_leaves_a_value_without_its_object`]'s child process.
#[tokio::test(flavor = "multi_thread")]
async fn crash_child() {
    let Some(dir) = std::env::var_os(CRASH_DIR).map(std::path::PathBuf::from) else { return };
    let fx = Fx::new(Arc::new(FsStore::open(dir.join("store")).expect("open FsStore")));
    let path = format!("{}/o", fx.root);
    fx.put(&fx.who.alice, &path, content()).await;
    fx.verb(&format!("{path}:first"), "secret").await;
    fx.seed_shared(&format!("@shared/{path}"));
    let fixture = json!({"root": fx.root, "alice": fx.who.alice});
    std::fs::write(dir.join("fixture.json"), fixture.to_string()).expect("write the fixture");
    fx.delete(&path).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_crash_inside_the_step_never_leaves_a_value_without_its_object() {
    let dir = tempfile::tempdir().expect("tempdir");
    let pause = dir.path().join("pause");
    std::fs::create_dir(&pause).expect("pause dir");
    let mut child = std::process::Command::new(std::env::current_exe().expect("test binary"))
        .args(["--exact", "tests::delete_order_tests::shared_step::crash_child", "--nocapture", "--test-threads=1"])
        .env(CRASH_DIR, dir.path())
        .env("RESTACT_TEST_FS_BATCH_PAUSE_DIR", &pause)
        .spawn_owned()
        .expect("spawn the child");
    let give_up = std::time::Instant::now() + Duration::from_secs(40);
    while !pause.join("reached").exists() {
        let exited = child.try_wait().expect("child state");
        if exited.is_some() || std::time::Instant::now() > give_up {
            let _ = child.kill();
            let finished = exited.is_some_and(|s| s.success());
            panic!("the delete never stopped inside a batch (it ran to its end: {finished}): {exited:?}");
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    child.kill().expect("kill the child");
    child.wait().expect("reap the child");

    let fixture: Value =
        serde_json::from_slice(&std::fs::read(dir.path().join("fixture.json")).expect("fixture")).expect("JSON");
    let text = |k: &str| fixture[k].as_str().expect("a string").to_string();
    let fault = FaultStore::new(Arc::new(FsStore::open(dir.path().join("store")).expect("reopen")));
    let (st, imp, exec) = node(&fault);
    let who = Who { alice: text("alice"), bob: String::new(), carol: String::new() };
    let fx = Fx { st, imp, exec, fault, who, root: text("root") };
    let path = format!("{}/o", fx.root);
    let key = format!("@shared/{path}");
    assert!(fx.exists(&path), "the object is still there");
    assert!(!fx.exists(&key), "its value went first");
    assert!(fx.stored(&format!("{path}:first")), "the verb is still there");

    let r = fx.delete(&path).await;
    assert_eq!(r.status, StatusCode::NO_CONTENT, "the repeated delete: {}", r.text);
    assert!(!fx.exists(&path) && !fx.exists(&key) && !fx.stored(&format!("{path}:first")));
}

#[test]
fn a_rollback_that_cannot_restore_the_object_puts_no_value_back() {
    let dir = tempfile::tempdir().expect("tempdir");
    let fs = FsStore::open(dir.path()).expect("open FsStore");
    let (object, shared) = ("e/o".to_string(), "@shared/e/o".to_string());
    let row = attrs(json!({"n": HELD}));
    let keys = [object.clone(), shared.clone()];
    let batch = |fail_undo: Option<&String>| {
        fs.put_attrs(&object, &row).expect("seed the object");
        fs.put_attrs(&shared, &row).expect("seed the value");
        fs.set_fail_index_write(true);
        fs.set_fail_undo_for(fail_undo.cloned());
        let e = fs.put_delete_batch(&[], &keys).expect_err("the batch is refused");
        fs.set_fail_index_write(false);
        fs.set_fail_undo_for(None);
        e
    };
    let there = |k: &str| !fs.get_attrs(k).expect("read").is_empty();

    let e = batch(None);
    assert!(is_batch_rolled_back(&e), "got {e}");
    assert!(there(&object) && there(&shared), "a whole rollback puts both back");

    let e = batch(Some(&object));
    assert!(is_batch_torn(&e), "got {e}");
    assert!(!there(&object), "premise: the object could not be put back");
    assert!(!there(&shared), "so its value is not put back");

    let e = batch(Some(&shared));
    assert!(is_batch_torn(&e), "got {e}");
    assert!(there(&object), "the object is put back first");
    assert!(!there(&shared), "premise: the value could not be put back");
}
