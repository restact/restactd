//! restact#612: a refused write records no provenance, publishes no change event and fires no
//! lifecycle hook. This file covers the bound `object.set` commit when EVERY written name is
//! dropped (the write grant was withdrawn) or refused (a `final` property was set, or a `prop:`
//! list stopped holding, while the verb ran): the stored object, its provenance, the event bus
//! and the hook must all look exactly as they did before the verb committed.
//!
//! The verb is held inside its invocation (it reads a gate object, and the store parks that
//! read), the competing change is made, then the verb is released to commit. Every case has a
//! live control in the same setup: the same verb, held the same way but with nothing changed,
//! DOES stamp, publish and fire, so a broken hold or a renamed topic fails loudly rather than
//! passing vacuously.
//!
//! Process isolation is not covered: the parking store is a parent-process fixture that a
//! worker process cannot see.

use crate::store::AttrsExt;
use std::sync::Arc;

use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use serde_json::{json, Value};
use tower::ServiceExt;

use crate::app_state::AppState;
use crate::store::Store;
use crate::tests::fault_store_tests::FaultStore;
use crate::tests::grants_tests::{backends, token, uniq};
use crate::wasm_exec::WasmtimeExecutor;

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

async fn raw(
    st: &Arc<AppState>,
    method: &str,
    uri: &str,
    tok: &str,
    ctype: Option<&str>,
    body: &str,
) -> (StatusCode, String) {
    let mut b = Request::builder().method(method).uri(uri).header(header::AUTHORIZATION, format!("Bearer {tok}"));
    if let Some(c) = ctype {
        b = b.header(header::CONTENT_TYPE, c);
    }
    let resp = crate::grants::test_router(st)
        .oneshot(b.body(Body::from(body.to_string())).expect("request"))
        .await
        .expect("response");
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.expect("body");
    (status, String::from_utf8_lossy(&bytes).to_string())
}

struct Fx {
    st: Arc<AppState>,
    exec: Arc<WasmtimeExecutor>,
    fault: Arc<FaultStore>,
    root: String,
    alice: String,
    bob: String,
}

/// What an observer can see of one object.
#[derive(Debug, PartialEq)]
struct Seen {
    body: String,
    provenance: Value,
    events: usize,
    hook_runs: u64,
}

impl Fx {
    async fn new(store: Arc<dyn Store>, runner: &str, atomic: bool) -> Fx {
        Fx::new_with(store, runner, atomic, None).await
    }

    async fn new_with(
        store: Arc<dyn Store>,
        runner: &str,
        atomic: bool,
        coord: Option<Arc<dyn crate::coordinator::Coordinator>>,
    ) -> Fx {
        let fault = FaultStore::new(store);
        let dynstore: Arc<dyn Store> = fault.clone();
        let mut exec = match coord {
            Some(c) => WasmtimeExecutor::with_backends(
                dynstore.clone(),
                c,
                Arc::new(crate::quota::Quotas::from_env()),
                crate::wasm_exec::StoreRole::Worker,
            )
            .expect("executor"),
            None => WasmtimeExecutor::new(dynstore.clone()).expect("executor"),
        };
        exec.set_atomic_invocation(atomic);
        let exec = Arc::new(exec);
        let st = crate::tests::http_tests::mk_state(
            exec.clone(),
            Some(crate::tests::grants_tests::SECRET.to_vec()),
            Default::default(),
        );
        let mut st = Arc::try_unwrap(st).unwrap_or_else(|_| panic!("state already shared"));
        st.store = dynstore;
        let st = Arc::new(st);
        crate::bootstrap::bootstrap_js_runner(&st, runner);
        let tag: String = uniq("dw").chars().filter(|c| c.is_ascii_alphanumeric()).collect::<String>().to_lowercase();
        let fx = Fx { st, exec, fault, root: format!("dw{tag}"), alice: token("alice"), bob: token("bob") };
        fx.setup().await;
        fx
    }

    fn gate(&self) -> String {
        format!("{}g", self.root)
    }
    fn hits(&self) -> String {
        format!("mk{}/hits", self.root)
    }

    async fn put(&self, who: &str, path: &str, body: &str) -> StatusCode {
        raw(&self.st, "PUT", &format!("/act/{path}"), who, Some("application/json"), body).await.0
    }

    async fn deploy(&self, who: &str, route: &str, src: &str, props: Option<&str>) {
        let q = format!("verb={route}&kind=action&exec=public&object=allow&lang=text/javascript&wall_ms=30000");
        let (s, b) = raw(&self.st, "POST", &format!("/act/modules?{q}"), who, Some("text/javascript"), src).await;
        assert_eq!(s, StatusCode::CREATED, "deploy {route}: {b}");
        if let Some(p) = props {
            assert_eq!(self.put(who, &format!("{route}/props"), p).await, StatusCode::NO_CONTENT, "props {route}");
        }
    }

    async fn setup(&self) {
        let open = r#"{"$policy":{"read":["public"],"write":["public"],"delete":["owner"]}}"#;
        assert_eq!(
            self.put(
                &self.alice,
                &self.gate(),
                r#"{"x":"1","$policy":{"read":["public"],"write":["owner"],"delete":["owner"]}}"#
            )
            .await,
            StatusCode::CREATED
        );
        assert_eq!(self.put(&self.alice, &self.hits(), open).await, StatusCode::CREATED);
        let r = &self.root;
        let g = self.gate();
        // Each verb reads the gate mid-run: the store parks that read.
        self.deploy(
            &self.alice,
            &format!("{r}/{{id}}:go"),
            &format!(r#"function invoke(i){{ obj.set("k","by-bob"); obj.getAt("{g}","x"); return "ok"; }}"#),
            None,
        )
        .await;
        self.deploy(
            &self.alice,
            &format!("{r}/{{id}}:once"),
            &format!(r#"function invoke(i){{ obj.set("once","by-bob"); obj.getAt("{g}","x"); return "ok"; }}"#),
            Some(r#"{"dataProperties":[{"name":"once","final":true,"acl":{"read":["public"],"write":["public"]}}]}"#),
        )
        .await;
        // Bob's onChange hook counts its runs per object.
        let h = self.hits();
        self.deploy(
            &self.bob,
            &format!("{r}/{{id}}:onChange"),
            &format!(
                r#"function invoke(i){{ var e={{}}; try{{e=JSON.parse(i);}}catch(x){{}} var k="h_"+String(e.object||"direct").replace(/[^A-Za-z0-9]/g,"_"); var n=Number(obj.getAt("{h}",k)||"0")+1; obj.setAt("{h}",k,String(n)); return "ran"; }}"#
            ),
            None,
        )
        .await;
        self.deploy(
            &self.bob,
            &format!("{r}/{{id}}:onCreate"),
            &format!(
                r#"function invoke(i){{ var e={{}}; try{{e=JSON.parse(i);}}catch(x){{}} var k="h_"+String(e.object||"direct").replace(/[^A-Za-z0-9]/g,"_"); var n=Number(obj.getAt("{h}",k)||"0")+1; obj.setAt("{h}",k,String(n)); return "ran"; }}"#
            ),
            None,
        )
        .await;
        self.deploy(
            &self.alice,
            &format!("{r}/{{id}}:assign"),
            &format!(r#"function invoke(i){{ obj.set("slot","by-bob"); obj.getAt("{g}","x"); return "ok"; }}"#),
            Some(r#"{"dataProperties":[{"name":"slot","acl":{"read":["public"],"write":["prop:assignee"]}}]}"#),
        )
        .await;
    }

    /// A fresh object bob may write (`write` lists the extra writers), with a settled hook run
    /// count so later counts are deltas of the verb's commit alone.
    async fn seed(&self, name: &str, write: &str) -> String {
        let path = format!("{}/{name}", self.root);
        let body =
            json!({"k":"v0","$policy":{"read":["public"],"write":["owner", write],"delete":["owner"]}}).to_string();
        assert_eq!(self.put(&self.alice, &path, &body).await, StatusCode::CREATED);
        path
    }

    /// Events and hook runs for `path` whether or not the object exists.
    fn activity(&self, path: &str) -> (usize, u64) {
        let (replay, _rx) = self.exec.event_bus().subscribe(path, 0);
        let events = replay
            .iter()
            .filter_map(|e| serde_json::from_str::<Value>(&e.data).ok())
            .filter(|p| matches!(p["event"].as_str(), Some("onChange" | "onCreate")))
            .count();
        let h = self.st.store.get_attrs(&self.hits()).unwrap_or_default();
        let key = format!("h_{}", path.replace(|c: char| !c.is_ascii_alphanumeric(), "_"));
        (events, h.str_of(&key).and_then(|n| n.parse().ok()).unwrap_or(0))
    }

    async fn status_of(&self, path: &str) -> StatusCode {
        raw(&self.st, "GET", &format!("/act/{path}"), &self.alice, None, "").await.0
    }

    async fn seen(&self, path: &str) -> Seen {
        let (s, body) = raw(&self.st, "GET", &format!("/act/{path}"), &self.alice, None, "").await;
        assert_eq!(s, StatusCode::OK, "GET {path}: {body}");
        let (s, p) = raw(&self.st, "GET", &format!("/act/{path}?meta=provenance"), &self.alice, None, "").await;
        assert_eq!(s, StatusCode::OK, "provenance {path}: {p}");
        let (replay, _rx) = self.exec.event_bus().subscribe(path, 0);
        let events = replay
            .iter()
            .filter_map(|e| serde_json::from_str::<Value>(&e.data).ok())
            .filter(|p| matches!(p["event"].as_str(), Some("onChange" | "onCreate")))
            .count();
        let (_, h) = raw(&self.st, "GET", &format!("/act/{}", self.hits()), &self.alice, None, "").await;
        let key = format!("h_{}", path.replace(|c: char| !c.is_ascii_alphanumeric(), "_"));
        let hook_runs = serde_json::from_str::<Value>(&h)
            .ok()
            .and_then(|v| v[&key].as_str().and_then(|n| n.parse().ok()))
            .unwrap_or(0);
        Seen { body, provenance: serde_json::from_str(&p).expect("provenance json"), events, hook_runs }
    }

    /// Bob invokes `verb` on `path`, held inside the invocation while `during` runs; returns
    /// the object as seen immediately before the release and after the invocation finished.
    async fn held_invoke<F, Fut>(&self, verb: &str, path: &str, during: F) -> (Seen, Seen, StatusCode)
    where
        F: FnOnce() -> Fut,
        Fut: std::future::Future<Output = ()>,
    {
        let park = self.fault.park_next_get_attrs(&self.gate());
        let (st, bob, uri) = (self.st.clone(), self.bob.clone(), format!("/act/{path}:{verb}"));
        let call = tokio::spawn(async move { raw(&st, "POST", &uri, &bob, None, "").await });
        let p = park.clone();
        let reached =
            tokio::task::spawn_blocking(move || p.wait_reached(std::time::Duration::from_secs(60))).await.unwrap();
        assert!(reached, "the verb never reached its gate read: the hold did not fire, so the case is vacuous");
        during().await;
        let before = self.seen(path).await;
        park.release();
        let (status, _b) = call.await.unwrap();
        (before, self.seen(path).await, status)
    }
}

/// The rule, for a dropped write: nothing an observer can see has moved.
fn assert_no_trace(case: &str, before: &Seen, after: &Seen) {
    let mut bad: Vec<String> = Vec::new();
    if after.body != before.body {
        bad.push(format!("{case}: the stored object must be unchanged"));
    }
    if after.provenance != before.provenance {
        bad.push(format!(
            "{case}: a dropped write records no provenance (subject and time unchanged): {} -> {}",
            before.provenance, after.provenance
        ));
    }
    if after.events != before.events {
        bad.push(format!("{case}: a dropped write publishes no change event ({} -> {})", before.events, after.events));
    }
    if after.hook_runs != before.hook_runs {
        bad.push(format!(
            "{case}: a dropped write fires no onChange hook ({} -> {} runs)",
            before.hook_runs, after.hook_runs
        ));
    }
    assert!(bad.is_empty(), "{}", bad.join("\n"));
}

/// Status of the invocation whose write the object's `$policy` dropped. Both modes answer 200: the
/// drop is not reported to the caller. Pinned so a change to that is a deliberate one.
fn assert_dropped_status(case: &str, status: StatusCode) {
    assert_eq!(status, StatusCode::OK, "{case}: a commit-time drop is silent to the caller");
}

/// The live control: an admitted write is stamped by its writer, published and hooked.
fn assert_traced(case: &str, before: &Seen, after: &Seen, member: &str, who: &str) {
    assert_ne!(after.body, before.body, "{case}: control: the admitted write must change the object");
    assert_eq!(
        after.provenance["updated"]["subject"], who,
        "{case}: control: admitted write stamps its writer: {}",
        after.provenance
    );
    assert_eq!(after.events, before.events + 1, "{case}: control: an admitted write publishes one change event");
    assert_eq!(after.hook_runs, before.hook_runs + 1, "{case}: control: an admitted write fires the onChange hook");
    assert!(after.body.contains(&format!("\"{member}\":\"by-{who}\"")), "{case}: control: {}", after.body);
}

fn narrowed(extra: &str) -> String {
    json!({"k":"v0","$policy":{"read":["public"],"write":["owner", extra],"delete":["owner"]}}).to_string()
}

async fn grant_withdrawn(atomic: bool) {
    let Some(runner) = have_runner() else { return };
    for b in backends() {
        let case = format!("grant-withdrawn atomic={atomic} backend={}", b.name);
        let fx = Fx::new(b.store.clone(), &runner, atomic).await;
        // Control: bob holds the grant for the whole run.
        let ok = fx.seed("ok", "sub:bob").await;
        let (before, after, status) = fx.held_invoke("go", &ok, || async {}).await;
        assert_eq!(status, StatusCode::OK, "{case}: control status");
        assert_traced(&case, &before, &after, "k", "bob");
        // Rule: alice withdraws bob's write grant while the verb runs.
        let gone = fx.seed("gone", "sub:bob").await;
        let (a, g) = (fx.alice.clone(), narrowed("sub:nobody"));
        let (before, after, status) = fx
            .held_invoke("go", &gone, || async {
                assert_eq!(fx.put(&a, &gone, &g).await, StatusCode::NO_CONTENT, "withdraw bob's grant");
            })
            .await;
        assert_eq!(before.provenance["updated"]["subject"], "alice", "{case}: the withdrawal is alice's own write");
        assert_dropped_status(&case, status);
        assert_no_trace(&case, &before, &after);
    }
}

async fn final_already_set(atomic: bool) {
    let Some(runner) = have_runner() else { return };
    for b in backends() {
        let case = format!("final-already-set atomic={atomic} backend={}", b.name);
        let fx = Fx::new(b.store.clone(), &runner, atomic).await;
        // Control: nobody else sets the property, so bob's write is admitted.
        let ok = fx.seed("ok", "sub:bob").await;
        let (before, after, status) = fx.held_invoke("once", &ok, || async {}).await;
        assert_eq!(status, StatusCode::OK, "{case}: control status");
        assert_traced(&case, &before, &after, "once", "bob");
        // Rule: the write-once property is set by someone else while the verb runs.
        let raced = fx.seed("raced", "sub:bob").await;
        let (a, body) = (fx.alice.clone(), json!({"k":"v0","once":"by-alice","$policy":{"read":["public"],"write":["owner","sub:bob"],"delete":["owner"]}}).to_string());
        let (before, after, status) = fx
            .held_invoke("once", &raced, || async {
                assert_eq!(fx.put(&a, &raced, &body).await, StatusCode::NO_CONTENT, "alice sets the final property");
            })
            .await;
        assert!(before.body.contains("by-alice"), "{case}: setup: {}", before.body);
        assert_eq!(status, StatusCode::CONFLICT, "{case}: a final refusal at commit is the answer");
        assert_no_trace(&case, &before, &after);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn r5_a_write_dropped_for_a_withdrawn_grant_leaves_no_trace() {
    grant_withdrawn(false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn r5_a_write_refused_for_an_already_set_final_property_leaves_no_trace() {
    final_already_set(false).await;
}

/// Guard: atomic consistency refuses the whole invocation, so the same rule already holds.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn r5_atomic_a_write_dropped_for_a_withdrawn_grant_leaves_no_trace() {
    grant_withdrawn(true).await;
}

/// Guard: as above, for the write-once property.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn r5_atomic_a_write_refused_for_an_already_set_final_property_leaves_no_trace() {
    final_already_set(true).await;
}

/// The object is deleted while the verb runs. `verb` writes one member; the commit then sees
/// an absent object. Returns (status, exists afterwards, events and hook runs gained by the
/// verb's commit).
async fn creating_commit(fx: &Fx, verb: &str, name: &str, body: &str) -> (StatusCode, StatusCode, usize, u64) {
    let path = format!("{}/{name}", fx.root);
    assert_eq!(fx.put(&fx.alice, &path, body).await, StatusCode::CREATED);
    let park = fx.fault.park_next_get_attrs(&fx.gate());
    let (st, bob, uri) = (fx.st.clone(), fx.bob.clone(), format!("/act/{path}:{verb}"));
    let call = tokio::spawn(async move { raw(&st, "POST", &uri, &bob, None, "").await });
    let p = park.clone();
    assert!(
        tokio::task::spawn_blocking(move || p.wait_reached(std::time::Duration::from_secs(60))).await.unwrap(),
        "the verb never reached its gate read: the hold did not fire, so the case is vacuous"
    );
    assert_eq!(
        raw(&fx.st, "DELETE", &format!("/act/{path}"), &fx.alice, None, "").await.0,
        StatusCode::NO_CONTENT,
        "delete mid-run"
    );
    assert_eq!(fx.status_of(&path).await, StatusCode::NOT_FOUND, "setup: the object is gone while the verb runs");
    let (e0, h0) = fx.activity(&path);
    park.release();
    let (status, _) = call.await.unwrap();
    let (e1, h1) = fx.activity(&path);
    // Bob creates it, so bob owns it and is the one who reads it.
    let exists = raw(&fx.st, "GET", &format!("/act/{path}"), &fx.bob, None, "").await.0;
    (status, exists, e1 - e0, h1 - h0)
}

async fn creating_write(atomic: bool) {
    let Some(runner) = have_runner() else { return };
    let seed = || {
        json!({"assignee":"bob","k":"v0","$policy":{"read":["public"],"write":["owner","sub:bob"],"delete":["owner"]}})
            .to_string()
    };
    for b in backends() {
        let case = format!("creating-write atomic={atomic} backend={}", b.name);
        let fx = Fx::new(b.store.clone(), &runner, atomic).await;
        // Control: a member bob may write at creation is admitted, so the object is created,
        // published and hooked.
        let (status, exists, events, hooks) = creating_commit(&fx, "go", "ctl", &seed()).await;
        if atomic {
            // atomic mode commits through its own path; the control proves the write is live
            // there too, so the refused case below is not vacuous
            assert_eq!(
                (status, exists),
                (StatusCode::OK, StatusCode::OK),
                "{case}: control: an admitted creating write creates (events {events}, hooks {hooks})"
            );
        } else {
            assert_eq!(
                (status, exists, events, hooks),
                (StatusCode::OK, StatusCode::OK, 1, 1),
                "{case}: control: an admitted creating write creates, publishes and fires"
            );
        }
        // Rule: the only member's ACL (`prop:assignee`) no longer holds at commit.
        let (status, exists, events, hooks) = creating_commit(&fx, "assign", "drop", &seed()).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{case}: a list refusal at commit is the answer");
        let mut bad: Vec<String> = Vec::new();
        if exists != StatusCode::NOT_FOUND {
            bad.push(format!("{case}: a refused creating write must leave the object absent, got {exists}"));
        }
        if events != 0 {
            bad.push(format!("{case}: no onCreate event is published ({events})"));
        }
        if hooks != 0 {
            bad.push(format!("{case}: no onCreate hook fires ({hooks} runs)"));
        }
        assert!(bad.is_empty(), "{}", bad.join("\n"));
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn r5_a_creating_write_refused_at_commit_leaves_no_object() {
    creating_write(false).await;
}

/// Guard: atomic mode already refuses the whole invocation.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn r5_atomic_a_creating_write_refused_at_commit_leaves_no_object() {
    creating_write(true).await;
}

// ---- restact#947: a store failure AT COMMIT fails the invocation ---------------------------
//
// The cells above cover a write the host REFUSES at commit (policy, `final`): silent by design.
// A store fault is different: the write was admitted and did not happen, so the caller must not
// see success. Best-effort commits answer 503 `unavailable`, and leave no provenance stamp, no
// change event and no hook run. The atomic commit answers 503 too and stores nothing of the set. Each cell first runs the same verb unfaulted (a live
// control: the write lands) so a broken hold or a renamed route fails loudly.

#[derive(Clone, Copy, Debug)]
enum Fault {
    /// the bound instance's `put_attrs` fails
    BoundPut,
    /// the bound instance's commit-time reload fails
    BoundReload,
    /// the `@shared/<def>` scope's `put_attrs` fails
    SharedPut,
    /// the `@shared/<def>` scope's commit-time reload fails
    SharedReload,
    /// a foreign `set-at` target's `put_attrs` fails
    ForeignPut,
    /// a foreign `set-at` target's commit-time reload fails
    ForeignReload,
}

impl Fx {
    async fn deploy_fault_verbs(&self) {
        let (r, g) = (&self.root, self.gate());
        self.deploy(
            &self.alice,
            &format!("{r}/{{id}}:shr"),
            &format!(r#"function invoke(i){{ obj.set("cnt","by-bob"); obj.getAt("{g}","x"); return "ok"; }}"#),
            Some(
                r#"{"dataProperties":[{"name":"cnt","scope":"shared","acl":{"read":["public"],"write":["public"]}}]}"#,
            ),
        )
        .await;
        // `fgn` buffers the foreign write and then parks (atomic consistency commits it on return).
        // `fgw` parks first: a conditional-consistency `set-at` writes through at the call, so the
        // fault must be armed during the hold, before the write runs.
        self.deploy(
            &self.alice,
            &format!("{r}/{{id}}:fgn"),
            &format!(
                r#"function invoke(i){{ obj.setAt("{r}/foreign","k","by-bob"); obj.getAt("{g}","x"); return "ok"; }}"#
            ),
            None,
        )
        .await;
        self.deploy(
            &self.alice,
            &format!("{r}/{{id}}:fgw"),
            &format!(
                r#"function invoke(i){{ obj.getAt("{g}","x"); obj.setAt("{r}/foreign","k","by-bob"); return "ok"; }}"#
            ),
            None,
        )
        .await;
    }

    /// Hold `verb` on `path` inside its invocation; `arm` injects the fault once it is held;
    /// the fault is healed before the final observation. Returns what an observer saw of
    /// `watch` before the release and after, plus the invocation's status and body.
    async fn held_fault(
        &self,
        verb: &str,
        path: &str,
        watch: &str,
        arm: impl FnOnce(&FaultStore),
    ) -> (Seen, Seen, StatusCode, String) {
        let park = self.fault.park_next_get_attrs(&self.gate());
        let (st, bob, uri) = (self.st.clone(), self.bob.clone(), format!("/act/{path}:{verb}"));
        let call = tokio::spawn(async move { raw(&st, "POST", &uri, &bob, None, "").await });
        let p = park.clone();
        let reached =
            tokio::task::spawn_blocking(move || p.wait_reached(std::time::Duration::from_secs(60))).await.unwrap();
        assert!(reached, "the verb never reached its gate read: the hold did not fire, so the case is vacuous");
        let before = self.seen(watch).await;
        let injected0 = self.fault.injected();
        arm(&self.fault);
        park.release();
        let (status, body) = call.await.unwrap();
        let injected = self.fault.injected() - injected0;
        self.fault.heal();
        (before, self.seen(watch).await, status, format!("{body} [fault hits during commit: {injected}]"))
    }
}

/// Checks that nothing an observer can see moved, and that the invocation answers 503.
async fn commit_fault(fault: Fault, atomic: bool) {
    let Some(runner) = have_runner() else { return };
    for b in backends() {
        let case = format!("{fault:?} atomic={atomic} backend={}", b.name);
        let fx = Fx::new(b.store.clone(), &runner, atomic).await;
        fx.deploy_fault_verbs().await;
        let obj = fx.seed("bnd", "sub:bob").await;
        let foreign = fx.seed("foreign", "public").await;
        let shared_key = format!("@shared/{}/{{id}}", fx.root);
        let (verb, watch) = match fault {
            Fault::BoundPut | Fault::BoundReload => ("go", obj.clone()),
            Fault::SharedPut | Fault::SharedReload => ("shr", obj.clone()),
            // Pins under `conditional`: a write-through `set-at` already answered 503 at the call.
            Fault::ForeignPut | Fault::ForeignReload => (if atomic { "fgn" } else { "fgw" }, foreign.clone()),
        };
        let shared_cnt = || fx.st.store.get_attrs(&shared_key).ok().and_then(|a| a.str_of("cnt").map(str::to_string));
        // Live control: unfaulted, the same verb's write lands.
        let (before, after, status, body) = fx.held_fault(verb, &obj, &watch, |_| {}).await;
        assert_eq!(status, StatusCode::OK, "{case}: control status: {body}");
        match fault {
            Fault::BoundPut | Fault::BoundReload => assert_traced(&case, &before, &after, "k", "bob"),
            Fault::SharedPut | Fault::SharedReload => {
                assert_eq!(shared_cnt().as_deref(), Some("by-bob"), "{case}: control: the shared write lands")
            }
            Fault::ForeignPut | Fault::ForeignReload => {
                assert!(
                    after.body.contains("\"k\":\"by-bob\""),
                    "{case}: control: the foreign write lands: {}",
                    after.body
                );
            }
        }
        // Reset the shared scope to a sentinel the verb would not write, so a write that lands
        // despite the fault changes it and the "unchanged" check below can fail.
        if matches!(fault, Fault::SharedPut | Fault::SharedReload) {
            let mut sentinel = std::collections::BTreeMap::new();
            sentinel.insert("cnt".to_string(), "sentinel".into());
            fx.st.store.put_attrs(&shared_key, &sentinel).unwrap();
        }
        let shared_before = shared_cnt();
        // The fault.
        let target = match fault {
            Fault::BoundPut | Fault::BoundReload => obj.clone(),
            Fault::SharedPut | Fault::SharedReload => shared_key.clone(),
            Fault::ForeignPut | Fault::ForeignReload => foreign.clone(),
        };
        let reload = matches!(fault, Fault::BoundReload | Fault::SharedReload | Fault::ForeignReload);
        let t = target.clone();
        let (before, after, status, body) = fx
            .held_fault(verb, &obj, &watch, move |f| if reload { f.fail_get_attrs(&t) } else { f.fail_put_attrs(&t) })
            .await;
        assert_no_trace(&case, &before, &after);
        if matches!(fault, Fault::SharedPut | Fault::SharedReload) {
            assert_eq!(shared_cnt(), shared_before, "{case}: the shared value is unchanged");
        }
        assert_eq!(
            status,
            StatusCode::SERVICE_UNAVAILABLE,
            "{case}: a store failure at commit must answer 503, observed {status}: {body}"
        );
        assert!(body.contains("unavailable"), "{case}: the problem code is `unavailable`: {body}");
    }
}

macro_rules! fault_cells {
    ($($name:ident, $atomic_status:ident => $fault:expr;)*) => {$(
        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        async fn $name() {
            commit_fault($fault, false).await;
        }
        /// Atomic consistency discards the whole write set (nothing moves) and answers 503 too.
        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        async fn $atomic_status() {
            commit_fault($fault, true).await;
        }
    )*};
}

fault_cells! {
    r947_bound_put_failure_at_commit_fails_the_call, r947_atomic_bound_put_failure_at_commit_answers_unavailable => Fault::BoundPut;
    r947_bound_reload_failure_at_commit_fails_the_call, r947_atomic_bound_reload_failure_at_commit_answers_unavailable => Fault::BoundReload;
    r947_shared_put_failure_at_commit_fails_the_call, r947_atomic_shared_put_failure_at_commit_answers_unavailable => Fault::SharedPut;
    r947_shared_reload_failure_at_commit_fails_the_call, r947_atomic_shared_reload_failure_at_commit_answers_unavailable => Fault::SharedReload;
    r947_foreign_put_failure_at_commit_fails_the_call, r947_atomic_foreign_put_failure_at_commit_answers_unavailable => Fault::ForeignPut;
    r947_foreign_reload_failure_at_commit_fails_the_call, r947_atomic_foreign_reload_failure_at_commit_answers_unavailable => Fault::ForeignReload;
}

/// A native verb's buffered `set-at` meets the same commit failure: `unavailable`, not success.
fn native_commit_fault(atomic: bool) -> Result<Vec<u8>, crate::wasm_exec::InvokeError> {
    use crate::wasm_exec::{NativeCtx, NativeHandler, NativeVerbSpec, VerbKind};
    let mem: Arc<dyn Store> = Arc::new(crate::store::MemStore::new());
    let fault = FaultStore::new(mem);
    let store: Arc<dyn Store> = fault.clone();
    let mut m = std::collections::BTreeMap::new();
    m.insert("k".to_string(), "v0".into());
    store.put_attrs("nat947/target", &m).unwrap();
    let mut exec = WasmtimeExecutor::new(store.clone()).expect("executor");
    exec.set_atomic_invocation(atomic);
    let handler: NativeHandler = Arc::new(|ctx: &mut NativeCtx| {
        ctx.set_at("nat947/target", "k", "v1")?;
        Ok(b"ok".to_vec())
    });
    let mut spec = NativeVerbSpec::new(VerbKind::Action, crate::policy::Policy::default_for("anonymous"));
    spec.granted_data = true;
    exec.register_native_verb("nat947/{id}:go", spec, handler);
    let call = |exec: &WasmtimeExecutor| {
        exec.invoke("nat947/{id}:go", Some(VerbKind::Action), &crate::auth::Principal::anonymous(), Vec::new())
    };
    // Live control: unfaulted, the write lands.
    call(&exec).expect("control: the native verb runs");
    assert_eq!(store.get_attrs("nat947/target").unwrap().str_of("k"), Some("v1"), "control: the native write lands");
    let mut back = std::collections::BTreeMap::new();
    back.insert("k".to_string(), "v0".into());
    store.put_attrs("nat947/target", &back).unwrap();
    fault.fail_put_attrs("nat947/target");
    let r = call(&exec);
    assert!(fault.injected() >= 1, "the injected put failure never fired: the cell is vacuous");
    fault.heal();
    assert_eq!(store.get_attrs("nat947/target").unwrap().str_of("k"), Some("v0"), "the failed write stored nothing");
    r
}

fn is_unavailable(e: &crate::wasm_exec::InvokeError) -> bool {
    use crate::wasm_exec::InvokeError::*;
    matches!(e, Unavailable(_))
}

#[test]
fn r947_native_verb_put_failure_at_commit_answers_unavailable() {
    // Conditional: the `set-at` writes through inside the handler, so the handler's error reaches
    // the caller as a guest error; its HTTP shape is what matters.
    let ok = match native_commit_fault(false) {
        Err(e) => {
            let guest_unavailable =
                matches!(&e, crate::wasm_exec::InvokeError::Guest { code, .. } if code == "unavailable");
            guest_unavailable && crate::http_util::invoke_error_parts(e).0 == StatusCode::SERVICE_UNAVAILABLE
        }
        Ok(_) => false,
    };
    assert!(ok, "a store failure at commit must fail the native verb with `unavailable` (503)");
}

/// Atomic consistency: the commit's own failure, typed `Unavailable`.
#[test]
fn r947_atomic_native_verb_put_failure_at_commit_answers_unavailable() {
    match native_commit_fault(true) {
        Err(e) if is_unavailable(&e) => {}
        other => {
            panic!("atomic: a store failure at commit must fail the native verb with `unavailable`, observed {other:?}")
        }
    }
}

/// A worker process reports a failure as (status, code, detail), which the parent honours
/// verbatim: `unavailable` must keep its 503 across that encoding.
#[test]
fn r947_unavailable_survives_the_worker_reply_encoding() {
    use crate::http_util::invoke_error_parts;
    use crate::wasm_exec::InvokeError;
    let (status, code, detail) = invoke_error_parts(InvokeError::Unavailable("store down".into()));
    assert_eq!((status, code.as_str()), (StatusCode::SERVICE_UNAVAILABLE, "unavailable"));
    let (s2, c2, d2) =
        invoke_error_parts(InvokeError::Remote { status: status.as_u16(), code, detail, over_limit: false });
    assert_eq!((s2, c2.as_str(), d2.as_str()), (StatusCode::SERVICE_UNAVAILABLE, "unavailable", "store down"));
}

// ---- restact#947: a write lock the coordinator cannot take (a PostgreSQL outage, a failed lock
// file) is a store failure at commit too: the body never runs, and the call must not answer 200.

pub(crate) struct LockFailCoordinator(
    pub(crate) crate::coordinator::InProcessCoordinator,
    pub(crate) Arc<std::sync::atomic::AtomicU8>,
);

impl crate::coordinator::Coordinator for LockFailCoordinator {
    fn lock_for(&self, key: &str) -> Arc<std::sync::Mutex<()>> {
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
        // Mode 0 delegates, 1 refuses every lock, 2 refuses only the verb's shared-scope key (so the
        // bound step before it succeeds).
        let mode = self.1.load(std::sync::atomic::Ordering::SeqCst);
        if mode == 0 || (mode == 2 && !keys.iter().any(|k| k.starts_with("@shared/"))) {
            return self.0.with_locks(keys, body);
        }
        Err(crate::wasm_exec::InvokeError::Trap("advisory lock acquire failed: connection refused".into()))
    }
    fn claim_schedule(&self, rec: &crate::store::RegistrationRecord, prev: u64) -> std::io::Result<Option<u64>> {
        self.0.claim_schedule(rec, prev)
    }
    fn claim_subscription_fire(&self, sub_id: &str, ev_seq: u64) -> bool {
        self.0.claim_subscription_fire(sub_id, ev_seq)
    }
    fn notify_registry_change(&self, route: &str) {
        self.0.notify_registry_change(route)
    }
    fn notify_registration_change(&self) {
        self.0.notify_registration_change()
    }
}

fn lock_failure_at_commit(atomic: bool) {
    use crate::wasm_exec::{NativeCtx, NativeHandler, NativeVerbSpec, VerbKind};
    let store: Arc<dyn Store> = Arc::new(crate::store::MemStore::new());
    let coord = Arc::new(LockFailCoordinator(
        crate::coordinator::InProcessCoordinator::new(store.clone()).expect("coordinator"),
        Arc::new(std::sync::atomic::AtomicU8::new(1)),
    ));
    let mut exec = WasmtimeExecutor::with_backends(
        store.clone(),
        coord,
        Arc::new(crate::quota::Quotas::from_env()),
        crate::wasm_exec::StoreRole::Worker,
    )
    .expect("executor");
    exec.set_atomic_invocation(atomic);
    let handler: NativeHandler = Arc::new(|ctx: &mut NativeCtx| {
        ctx.set("k", "v1")?;
        Ok(b"ok".to_vec())
    });
    let mut spec = NativeVerbSpec::new(VerbKind::Action, crate::policy::Policy::default_for("anonymous"));
    spec.granted_data = true;
    exec.register_native_verb("nat947l/{id}:go", spec, handler);
    let r = exec.invoke("nat947l/a:go", Some(VerbKind::Action), &crate::auth::Principal::anonymous(), Vec::new());
    assert!(
        matches!(r, Err(crate::wasm_exec::InvokeError::Unavailable(_))),
        "atomic={atomic}: a lock that cannot be taken must fail the call as `unavailable`, observed {r:?}"
    );
    assert!(store.get_attrs("nat947l/a").map(|a| a.is_empty()).unwrap_or(true), "atomic={atomic}: nothing was stored");
}

#[test]
fn r947_lock_failure_at_commit_answers_unavailable() {
    lock_failure_at_commit(false);
}

#[test]
fn r947_atomic_lock_failure_at_commit_answers_unavailable() {
    lock_failure_at_commit(true);
}

/// The shared-scope commit step takes its own lock: a refusal there answers 503 as well, after the
/// bound step before it succeeded.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn r947_shared_scope_lock_failure_at_commit_answers_unavailable() {
    let Some(runner) = have_runner() else { return };
    let mem: Arc<dyn Store> = Arc::new(crate::store::MemStore::new());
    let armed = Arc::new(std::sync::atomic::AtomicU8::new(0));
    let coord = Arc::new(LockFailCoordinator(
        crate::coordinator::InProcessCoordinator::new(mem.clone()).expect("coordinator"),
        armed.clone(),
    ));
    let fx = Fx::new_with(mem, &runner, false, Some(coord)).await;
    fx.deploy_fault_verbs().await;
    let obj = fx.seed("bnd", "sub:bob").await;
    armed.store(2, std::sync::atomic::Ordering::SeqCst);
    let (status, body) = raw(&fx.st, "POST", &format!("/act/{obj}:shr"), &fx.bob, None, "").await;
    armed.store(0, std::sync::atomic::Ordering::SeqCst);
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "a shared-scope lock failure must answer 503: {body}");
    let shared_key = format!("@shared/{}/{{id}}", fx.root);
    assert!(
        fx.st.store.get_attrs(&shared_key).map(|a| a.str_of("cnt").is_none()).unwrap_or(true),
        "the shared write did not land"
    );
}
