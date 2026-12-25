//! ADR-0047: a write that is running when an admin reset wipes the store leaves nothing the reset removes.
//! The reset may wait for the write, or answer `503` and change nothing. Either way the store and the registry
//! agree, on the running host and after a restart.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use serde_json::{json, Value};
use tokio::task::JoinHandle;
use tower::ServiceExt;

use crate::app_state::{AppState, ResetGate};
use crate::process_exec::ProcessExecutor;
use crate::store::{fs_store_root, AttrsExt, FsStore, MemStore, Store};
use crate::tests::compile_deploy_tests::wat_unique;
use crate::tests::fault_store_tests::{FaultStore, Park};
use crate::tests::grants_tests::{backends_own_db, state_on, token, uniq, Backend, SECRET};
use crate::tests::http_tests::{mk_state, with_reown_policy};
use crate::wasm_exec::WasmtimeExecutor;

/// How long a reset may stay unanswered before the held write is let go: it is then waiting for it.
const WAITING_AFTER: Duration = Duration::from_secs(5);
/// Above the reset's own 10 s limit, so a hang fails here.
const HANG: Duration = Duration::from_secs(25);

struct Resp {
    status: StatusCode,
    retry_after: Option<String>,
    json: Value,
    text: String,
}

async fn send(st: Arc<AppState>, who: &str, method: &str, uri: String, ctype: &str, body: Vec<u8>) -> Resp {
    send_with(st, Some(who), method, uri, ctype, &[], body).await
}

/// [`send`] with extra headers, and with no credential when `who` is `None`.
async fn send_with(
    st: Arc<AppState>,
    who: Option<&str>,
    method: &str,
    uri: String,
    ctype: &str,
    extra: &[(&str, &str)],
    body: Vec<u8>,
) -> Resp {
    let mut req = Request::builder().method(method).uri(uri).header(header::CONTENT_TYPE, ctype);
    if let Some(who) = who {
        req = req.header(header::AUTHORIZATION, format!("Bearer {}", token(who)));
    }
    for (name, value) in extra {
        req = req.header(*name, *value);
    }
    let req = req.body(Body::from(body)).expect("request");
    let resp = crate::grants::test_router(&st).oneshot(req).await.expect("response");
    let status = resp.status();
    let retry_after = resp.headers().get(header::RETRY_AFTER).and_then(|v| v.to_str().ok()).map(str::to_string);
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.expect("body");
    let text = String::from_utf8_lossy(&bytes).into_owned();
    Resp { status, retry_after, json: serde_json::from_str(&text).unwrap_or(Value::Null), text }
}

struct Rig {
    st: Arc<AppState>,
    faults: Arc<FaultStore>,
    /// An object path and the route of the verb on it, both bob's.
    obj: String,
    route: String,
}

fn operator_state(store: Arc<dyn Store>) -> Arc<AppState> {
    let st = with_reown_policy(state_on(store), &["sub:op"]);
    let mut st = Arc::try_unwrap(st).unwrap_or_else(|_| panic!("state already shared"));
    st.reset_policy = Some(crate::policy::parse_subjects(&["sub:op".to_string()]));
    Arc::new(st)
}

impl Rig {
    fn new(b: &Backend) -> Rig {
        let faults = FaultStore::new(b.store.clone());
        let st = operator_state(faults.clone());
        let tag: String = uniq("rw").chars().filter(char::is_ascii_alphanumeric).collect();
        let obj = format!("{tag}/o");
        let route = format!("{obj}:act");
        Rig { st, faults, obj, route }
    }

    async fn put_object(&self) {
        let uri = format!("/act/{}", self.obj);
        let r = send(self.st.clone(), "bob", "PUT", uri, "application/json", br#"{"k":"v"}"#.to_vec()).await;
        assert_eq!(r.status, StatusCode::CREATED, "setup, the object: {}", r.text);
    }

    async fn deploy(&self) {
        let uri = format!("/act/modules?verb={}&kind=action&wall_ms=30000", self.route);
        let r = send(self.st.clone(), "bob", "POST", uri, "application/wasm", wat_unique(2400)).await;
        assert_eq!(r.status, StatusCode::CREATED, "setup, the verb: {}", r.text);
    }

    fn reown(&self, path: &str) -> impl Future<Output = Resp> + Send + 'static {
        let body = json!({"from": "bob", "to": "alice", "path": path, "subtree": false, "dryRun": false});
        send(self.st.clone(), "op", "POST", "/admin/reown".into(), "application/json", body.to_string().into_bytes())
    }

    fn put_props(&self, route: &str) -> impl Future<Output = Resp> + Send + 'static {
        let body = br#"{"dataProperties":[{"name":"added"}]}"#.to_vec();
        send(self.st.clone(), "bob", "PUT", format!("/act/{route}/props"), "application/json", body)
    }

    fn delete_code(&self, route: &str) -> impl Future<Output = Resp> + Send + 'static {
        send(self.st.clone(), "bob", "DELETE", format!("/act/{route}/code"), "application/json", Vec::new())
    }

    fn reset(&self) -> impl Future<Output = Resp> + Send + 'static {
        send(self.st.clone(), "op", "POST", "/admin/reset".into(), "application/json", Vec::new())
    }

    /// The running host, and one started over what is stored.
    fn views(&self, b: &Backend) -> [(&'static str, Arc<AppState>); 2] {
        let store: Arc<dyn Store> = match b.dir() {
            Some(dir) => Arc::new(FsStore::open(dir).expect("reopen the filesystem store")),
            None => b.store.clone(),
        };
        [("running", self.st.clone()), ("restarted", operator_state(store))]
    }

    /// The object's and the verb's recorded owners, as stored.
    fn owners(&self) -> (Option<String>, Option<String>) {
        let object = self.faults.get_attrs(&self.obj).expect("object read");
        let verb = self.faults.deployment(&self.route).expect("record read");
        (object.str_of("$owner").map(String::from), verb.map(|r| r.owner))
    }
}

type Write = Pin<Box<dyn Future<Output = Resp> + Send>>;

/// The writes that hold no wasm permit.
#[derive(Clone, Copy, Debug)]
enum Kind {
    ObjectMove,
    VerbMove,
    PropertyWrite,
    Removal,
}

const KINDS: [Kind; 4] = [Kind::ObjectMove, Kind::VerbMove, Kind::PropertyWrite, Kind::Removal];

impl Rig {
    /// Sets up what a `kind` write needs and arms the store call it is held at.
    async fn arm(&self, kind: Kind) -> (Arc<Park>, Write) {
        match kind {
            Kind::ObjectMove => {
                self.put_object().await;
                (self.faults.park_next_put_attrs(&self.obj), Box::pin(self.reown(&self.obj)))
            }
            Kind::VerbMove => {
                self.deploy().await;
                (self.faults.park_next_put_deployment(), Box::pin(self.reown(&self.obj)))
            }
            Kind::PropertyWrite => {
                self.deploy().await;
                (self.faults.park_next_put_deployment(), Box::pin(self.put_props(&self.route)))
            }
            Kind::Removal => {
                self.deploy().await;
                (self.faults.park_next_delete_deployment(), Box::pin(self.delete_code(&self.route)))
            }
        }
    }

    fn dry_run_move(&self) -> impl Future<Output = Resp> + Send + 'static {
        let body = json!({"from": "bob", "to": "alice", "path": self.obj, "subtree": false, "dryRun": true});
        send(self.st.clone(), "op", "POST", "/admin/reown".into(), "application/json", body.to_string().into_bytes())
    }
}

/// Starts `write` and returns once it is held at `park`.
async fn start_held(park: &Arc<Park>, write: impl Future<Output = Resp> + Send + 'static) -> JoinHandle<Resp> {
    let write = tokio::spawn(write);
    let p = park.clone();
    let reached = tokio::task::spawn_blocking(move || p.wait_reached(Duration::from_secs(10))).await.expect("wait");
    assert!(reached, "the write reached the held store call");
    write
}

/// What a reset asked for during a held write answered.
struct Raced {
    reset: Resp,
    write: Resp,
    /// The stored owners when the reset answered with the write still held; `None` when it did not answer.
    held: Option<(Option<String>, Option<String>)>,
    /// The wipe started with the write still held.
    wiped_early: bool,
}

/// Holds `write` at `park`, asks for a reset, and lets the write go once the reset has answered or is waiting.
async fn reset_during(rig: &Rig, park: Arc<Park>, write: impl Future<Output = Resp> + Send + 'static) -> Raced {
    let (wiping, mut wiped) = tokio::sync::oneshot::channel::<()>();
    rig.faults.before_next_wipe(Box::new(move || {
        let _ = wiping.send(());
    }));
    let write = start_held(&park, write).await;
    let mut reset = tokio::spawn(rig.reset());
    let mut wiped_early = false;
    let early = tokio::select! {
        r = &mut reset => Some(r.expect("reset task")),
        // A wipe under way while the write is held: its answer comes first.
        Ok(()) = &mut wiped => {
            wiped_early = true;
            tokio::time::timeout(WAITING_AFTER, &mut reset).await.ok().map(|r| r.expect("reset task"))
        }
        () = tokio::time::sleep(WAITING_AFTER) => None,
    };
    let wiped_early = wiped_early || wiped.try_recv().is_ok();
    let held = early.as_ref().map(|_| rig.owners());
    park.release();
    let write = ended(write).await;
    let reset = match early {
        Some(r) => r,
        None => ended(reset).await,
    };
    Raced { reset, write, held, wiped_early }
}

async fn ended(task: JoinHandle<Resp>) -> Resp {
    tokio::time::timeout(HANG, task).await.expect("the request ends").expect("request task")
}

fn check(failures: &mut Vec<String>, ok: bool, what: String) {
    if !ok {
        failures.push(what);
    }
}

/// Nothing stored, and no verb or object served, on the running host and after a restart.
async fn check_wiped(failures: &mut Vec<String>, b: &Backend, rig: &Rig) {
    check_views_wiped(failures, b.name, rig, rig.views(b)).await;
}

async fn check_views_wiped(failures: &mut Vec<String>, name: &str, rig: &Rig, views: [(&str, Arc<AppState>); 2]) {
    for (view, st) in views {
        let at = format!("[{name} {view}]");
        let objects = st.store.list_objects().expect("list objects");
        check(failures, objects.is_empty(), format!("{at} objects stored after the reset: {objects:?}"));
        let row = st.store.get_attrs(&rig.obj).expect("object read");
        check(failures, row.is_empty(), format!("{at} the object is stored after the reset"));
        let records: Vec<String> = st.store.deployments().expect("records").into_iter().map(|r| r.route).collect();
        check(failures, records.is_empty(), format!("{at} verbs stored after the reset: {records:?}"));
        let listed = st.exec.verb_info(&rig.route).is_some();
        check(failures, !listed, format!("{at} the registry lists the verb after the reset"));
        let uri = format!("/act/{}", rig.obj);
        let got = send(st.clone(), "bob", "GET", uri, "application/json", Vec::new()).await;
        check(failures, got.status == StatusCode::NOT_FOUND, format!("{at} GET of the object: {}", got.status));
    }
}

/// The two right outcomes of a reset asked for during a write.
async fn check_raced(
    failures: &mut Vec<String>,
    b: &Backend,
    rig: &Rig,
    raced: Raced,
    before: (Option<String>, Option<String>),
) {
    check(failures, !raced.wiped_early, format!("[{}] the wipe started with the write held", b.name));
    match raced.reset.status {
        StatusCode::OK => check_wiped(failures, b, rig).await,
        StatusCode::SERVICE_UNAVAILABLE => {
            if let Some(held) = raced.held {
                let what = format!("[{}] a refused reset changed the stored owners: {before:?} to {held:?}", b.name);
                check(failures, held == before, what);
            }
            for (view, st) in rig.views(b) {
                let stored = st.store.deployment(&rig.route).expect("record read").is_some();
                let listed = st.exec.verb_info(&rig.route).is_some();
                let what = format!("[{} {view}] stored verb: {stored}, listed verb: {listed}", b.name);
                check(failures, stored == listed, what);
                let row = st.store.get_attrs(&rig.obj).expect("object read");
                let kept = before.0.is_none() || !row.is_empty();
                check(failures, kept, format!("[{} {view}] a refused reset removed the object", b.name));
            }
        }
        other => failures.push(format!("[{}] the reset answered {other}: {}", b.name, raced.reset.text)),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_object_ownership_move_running_at_a_reset_leaves_no_object() {
    let mut failures = Vec::new();
    for b in backends_own_db().await {
        let rig = Rig::new(&b);
        rig.put_object().await;
        let before = rig.owners();
        let park = rig.faults.park_next_put_attrs(&rig.obj);
        let raced = reset_during(&rig, park, rig.reown(&rig.obj)).await;
        check_raced(&mut failures, &b, &rig, raced, before).await;
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_verb_ownership_move_running_at_a_reset_leaves_store_and_registry_empty_alike() {
    let mut failures = Vec::new();
    for b in backends_own_db().await {
        let rig = Rig::new(&b);
        rig.deploy().await;
        let before = rig.owners();
        let park = rig.faults.park_next_put_deployment();
        let raced = reset_during(&rig, park, rig.reown(&rig.obj)).await;
        check_raced(&mut failures, &b, &rig, raced, before).await;
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_property_write_running_at_a_reset_leaves_store_and_registry_empty_alike() {
    let mut failures = Vec::new();
    for b in backends_own_db().await {
        let rig = Rig::new(&b);
        rig.deploy().await;
        let before = rig.owners();
        let park = rig.faults.park_next_put_deployment();
        let raced = reset_during(&rig, park, rig.put_props(&rig.route)).await;
        check_raced(&mut failures, &b, &rig, raced, before).await;
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_verb_removal_running_at_a_reset_leaves_store_and_registry_empty_alike() {
    let mut failures = Vec::new();
    for b in backends_own_db().await {
        let rig = Rig::new(&b);
        rig.deploy().await;
        let before = rig.owners();
        let park = rig.faults.park_next_delete_deployment();
        let raced = reset_during(&rig, park, rig.delete_code(&rig.route)).await;
        check_raced(&mut failures, &b, &rig, raced, before).await;
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_ownership_move_that_ended_before_a_reset_leaves_nothing() {
    let mut failures = Vec::new();
    for b in backends_own_db().await {
        let rig = Rig::new(&b);
        rig.put_object().await;
        rig.deploy().await;
        let moved = rig.reown(&rig.obj).await;
        assert_eq!(moved.status, StatusCode::OK, "[{}] the move: {}", b.name, moved.text);
        assert_eq!(moved.json["objects"], 1, "[{}] the object moved: {}", b.name, moved.text);
        assert_eq!(moved.json["verbs"][0]["route"], rig.route.as_str(), "[{}] the verb moved: {}", b.name, moved.text);
        let reset = rig.reset().await;
        assert_eq!(reset.status, StatusCode::OK, "[{}] the reset: {}", b.name, reset.text);
        check_wiped(&mut failures, &b, &rig).await;
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_write_sent_after_a_reset_answers_as_for_a_missing_target() {
    let mut failures = Vec::new();
    for b in backends_own_db().await {
        let rig = Rig::new(&b);
        rig.put_object().await;
        rig.deploy().await;
        let reset = rig.reset().await;
        assert_eq!(reset.status, StatusCode::OK, "[{}] the reset: {}", b.name, reset.text);

        let never = format!("{}never", rig.obj);
        let never_route = format!("{never}:act");
        let (after, missing) = (rig.reown(&rig.obj).await, rig.reown(&never).await);
        assert_eq!(after.status, missing.status, "[{}] move: {} / {}", b.name, after.text, missing.text);
        for member in ["verbs", "objects", "skipped"] {
            assert_eq!(after.json[member], missing.json[member], "[{}] move, {member}: {}", b.name, after.text);
        }
        let (after, missing) = (rig.put_props(&rig.route).await, rig.put_props(&never_route).await);
        assert_eq!(missing.status, StatusCode::NOT_FOUND, "[{}] control: {}", b.name, missing.text);
        assert_eq!(after.status, missing.status, "[{}] property write: {}", b.name, after.text);
        let (after, missing) = (rig.delete_code(&rig.route).await, rig.delete_code(&never_route).await);
        assert_eq!(missing.status, StatusCode::NOT_FOUND, "[{}] control: {}", b.name, missing.text);
        assert_eq!(after.status, missing.status, "[{}] verb removal: {}", b.name, after.text);
        check_wiped(&mut failures, &b, &rig).await;
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_reset_waits_for_a_running_write_and_then_leaves_nothing() {
    let mut failures = Vec::new();
    for b in backends_own_db().await {
        for kind in KINDS {
            let rig = Rig::new(&b);
            let (park, write) = rig.arm(kind).await;
            let raced = reset_during(&rig, park, write).await;
            let at = format!("[{} {kind:?}]", b.name);
            check(&mut failures, !raced.wiped_early, format!("{at} the wipe started with the write held"));
            check(&mut failures, raced.held.is_none(), format!("{at} the reset answered while the write was held"));
            check(&mut failures, raced.write.status.is_success(), format!("{at} the write: {}", raced.write.text));
            check(&mut failures, raced.reset.status == StatusCode::OK, format!("{at} the reset: {}", raced.reset.text));
            check_wiped(&mut failures, &b, &rig).await;
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_reset_that_cannot_wait_long_enough_changes_nothing() {
    let mut failures = Vec::new();
    for b in backends_own_db().await {
        for kind in [Kind::ObjectMove, Kind::PropertyWrite] {
            let rig = Rig::new(&b);
            let (park, write) = rig.arm(kind).await;
            let before = rig.owners();
            let write = start_held(&park, write).await;
            let reset = tokio::time::timeout(HANG, rig.reset()).await.expect("the reset answers");
            let held = rig.owners();
            park.release();
            let written = ended(write).await;
            let at = format!("[{} {kind:?}]", b.name);
            let refused = reset.status == StatusCode::SERVICE_UNAVAILABLE && reset.text.contains("changed nothing");
            check(&mut failures, refused, format!("{at} the reset: {} {}", reset.status, reset.text));
            check(&mut failures, reset.retry_after.as_deref() == Some("1"), format!("{at} Retry-After"));
            check(&mut failures, held == before, format!("{at} stored owners: {before:?} to {held:?}"));
            check(&mut failures, written.status.is_success(), format!("{at} the write: {}", written.text));

            // Nothing of the refused reset is still held.
            let again = rig.reset().await;
            check(&mut failures, again.status == StatusCode::OK, format!("{at} the next reset: {}", again.text));
            check_wiped(&mut failures, &b, &rig).await;
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[tokio::test]
async fn a_waiting_reset_takes_no_new_share_of_the_gate() {
    let gate = ResetGate::default();
    let share = gate.try_share().expect("a free gate");
    let waiter = gate.clone();
    let hold = tokio::spawn(async move { drop(waiter.hold().await) });
    let until = tokio::time::Instant::now() + Duration::from_secs(5);
    while gate.try_share().is_some() {
        assert!(tokio::time::Instant::now() < until, "a new share is taken while a reset waits");
        tokio::task::yield_now().await;
    }
    drop(share);
    tokio::time::timeout(HANG, hold).await.expect("the waiting side gets the gate").expect("task");
    assert!(gate.try_share().is_some(), "the gate is free again");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_write_is_refused_while_a_reset_holds_the_gate_and_other_answers_are_unchanged() {
    let mut failures = Vec::new();
    for b in backends_own_db().await {
        let rig = Rig::new(&b);
        rig.put_object().await;
        rig.deploy().await;
        let before = rig.owners();
        let gate = rig.st.reset_gate.hold().await;

        let refused = [
            ("property write", rig.put_props(&rig.route).await),
            ("verb removal", rig.delete_code(&rig.route).await),
            ("ownership move", rig.reown(&rig.obj).await),
        ];
        for (what, r) in refused {
            let right = r.status == StatusCode::SERVICE_UNAVAILABLE
                && r.retry_after.as_deref() == Some("1")
                && r.json["detail"] == "the host is being reset; retry";
            check(&mut failures, right, format!("[{}] {what}: {} {}", b.name, r.status, r.text));
        }

        let never = format!("{}never:act", rig.obj);
        let props = format!("/act/{}/props", rig.route);
        let code = format!("/act/{}/code", rig.route);
        let empty = br#"{"dataProperties":[]}"#.to_vec();
        let json = "application/json";
        let stale: &[(&str, &str)] = &[("if-match", "\"stale\"")];
        let unchanged = [
            (
                "another caller",
                send(rig.st.clone(), "carol", "PUT", props.clone(), json, empty.clone()).await,
                StatusCode::FORBIDDEN,
            ),
            (
                "no credential",
                send_with(rig.st.clone(), None, "PUT", props.clone(), json, &[], empty.clone()).await,
                StatusCode::UNAUTHORIZED,
            ),
            (
                "a body that is not JSON",
                send(rig.st.clone(), "bob", "PUT", props.clone(), json, b"no".to_vec()).await,
                StatusCode::BAD_REQUEST,
            ),
            (
                "property write, stale If-Match",
                send_with(rig.st.clone(), Some("bob"), "PUT", props, json, stale, empty).await,
                StatusCode::PRECONDITION_FAILED,
            ),
            (
                "verb removal, stale If-Match",
                send_with(rig.st.clone(), Some("bob"), "DELETE", code, json, stale, Vec::new()).await,
                StatusCode::PRECONDITION_FAILED,
            ),
            ("property write, no verb", rig.put_props(&never).await, StatusCode::NOT_FOUND),
            ("verb removal, no verb", rig.delete_code(&never).await, StatusCode::NOT_FOUND),
            ("dry run", rig.dry_run_move().await, StatusCode::OK),
        ];
        for (what, r, expected) in unchanged {
            check(&mut failures, r.status == expected, format!("[{}] {what}: {} {}", b.name, r.status, r.text));
        }
        let kept = rig.owners() == before;
        check(&mut failures, kept, format!("[{}] a refused write changed the owners", b.name));

        drop(gate);
        let written = rig.put_props(&rig.route).await;
        check(&mut failures, written.status.is_success(), format!("[{}] after the gate: {}", b.name, written.text));
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_reset_waits_for_a_write_whose_client_has_gone() {
    let mut failures = Vec::new();
    for b in backends_own_db().await {
        for kind in [Kind::ObjectMove, Kind::PropertyWrite] {
            let rig = Rig::new(&b);
            let (park, write) = rig.arm(kind).await;
            let write = start_held(&park, write).await;
            // Dropping the request leaves its blocking work running.
            write.abort();
            assert!(write.await.is_err_and(|e| e.is_cancelled()), "the request was dropped");
            let mut reset = tokio::spawn(rig.reset());
            let early = tokio::time::timeout(Duration::from_secs(3), &mut reset).await;
            let at = format!("[{} {kind:?}]", b.name);
            let waited = early.is_err();
            check(&mut failures, waited, format!("{at} the reset answered while the write was running"));
            park.release();
            let reset = match early {
                Ok(r) => r.expect("reset task"),
                Err(_) => ended(reset).await,
            };
            check(&mut failures, reset.status == StatusCode::OK, format!("{at} the reset: {}", reset.text));
            check_wiped(&mut failures, &b, &rig).await;
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// A rig on a process-isolation host, over a filesystem store in `dir`.
fn isolated_rig(dir: &std::path::Path) -> Rig {
    let store: Arc<dyn Store> = Arc::new(FsStore::open(fs_store_root(dir)).expect("open the filesystem store"));
    store.page_token_key(&[7u8; 32]).expect("page token key");
    let faults = FaultStore::new(store);
    let exec = WasmtimeExecutor::new(faults.clone()).expect("executor");
    let data_dir = dir.to_str().expect("utf-8 path").to_string();
    let mut pe = ProcessExecutor::new(exec, Some(data_dir)).expect("process executor");
    pe.set_confinement(None);
    pe.with_test_compile_child();
    pe.set_exe(crate::tests::delegation_stamp_tests::host_binary().expect("restactd binary"));
    let st = mk_state(Arc::new(pe), Some(SECRET.to_vec()), Default::default());
    let mut st = Arc::try_unwrap(st).unwrap_or_else(|_| panic!("state already shared"));
    st.store = faults.clone();
    st.process_isolation = true;
    let operator = ["sub:op".to_string()];
    st.reset_policy = Some(crate::policy::parse_subjects(&operator));
    st.reown_policy = Some(crate::policy::parse_subjects(&operator));
    let tag: String = uniq("rw").chars().filter(char::is_ascii_alphanumeric).collect();
    let obj = format!("{tag}/o");
    let route = format!("{obj}:act");
    Rig { st: Arc::new(st), faults, obj, route }
}

/// Under process isolation these writes run in the parent, and the reset waits for them there.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_reset_waits_for_a_write_the_parent_runs_under_process_isolation() {
    let mut failures = Vec::new();
    for kind in KINDS {
        let dir = tempfile::tempdir().expect("tempdir");
        let rig = isolated_rig(dir.path());
        let (park, write) = rig.arm(kind).await;
        let raced = reset_during(&rig, park, write).await;
        let at = format!("[proc {kind:?}]");
        check(&mut failures, !raced.wiped_early, format!("{at} the wipe started with the write held"));
        check(&mut failures, raced.held.is_none(), format!("{at} the reset answered while the write was held"));
        check(&mut failures, raced.write.status.is_success(), format!("{at} the write: {}", raced.write.text));
        check(&mut failures, raced.reset.status == StatusCode::OK, format!("{at} the reset: {}", raced.reset.text));
        let reopened = FsStore::open(fs_store_root(dir.path())).expect("reopen the filesystem store");
        let views = [("running", rig.st.clone()), ("restarted", operator_state(Arc::new(reopened)))];
        check_views_wiped(&mut failures, "proc", &rig, views).await;
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// The reset has one limit for the permits and the gate: time spent waiting for a permit leaves less for the gate.
#[tokio::test(start_paused = true)]
async fn the_reset_limit_covers_the_permits_and_the_gate_together() {
    let st = operator_state(Arc::new(MemStore::new()));
    let permit = st.wasm_limiter.clone().acquire_owned().await.expect("a free permit");
    let share = st.reset_gate.try_share().expect("a free gate");
    let start = tokio::time::Instant::now();
    let reset = tokio::spawn(send(st.clone(), "op", "POST", "/admin/reset".into(), "application/json", Vec::new()));
    tokio::time::sleep(Duration::from_secs(8)).await;
    assert!(!reset.is_finished(), "the reset waits for the permit");
    drop(permit);
    let r = reset.await.expect("request task");
    let took = start.elapsed();
    assert_eq!(r.status, StatusCode::SERVICE_UNAVAILABLE, "{}", r.text);
    assert!(r.text.contains("running writes did not finish in time"), "{}", r.text);
    assert!(took < Duration::from_secs(12), "the reset answered after {took:?}");
    drop(share);
}

// ---- a reset that reseeds ------------------------------------------------------------------------

const SEED_CHILD: &str = "RESTACT_TEST_RESET_GATE_SEED_CHILD";
const SEED_DONE: &str = "RESET-GATE-SEED-MARK";

/// `RESTACT_SEED_DIRS` is read from the process environment, so the reset runs in a child of this test binary.
#[test]
fn a_write_sent_during_the_reseed_is_refused() {
    let dir = tempfile::tempdir().expect("tempdir");
    let manifest = json!({"restact_seed": 1, "entries": [
        {"object": "seeded/1", "members": {"note": "one"}},
        {"object": "seeded/2", "members": {"note": "two"}},
    ]});
    std::fs::write(dir.path().join("restact-seed.json"), manifest.to_string()).expect("write the manifest");
    let out = std::process::Command::new(std::env::current_exe().expect("test binary"))
        .args(["--exact", "tests::reset_in_flight_write_tests::reseed_child", "--nocapture", "--test-threads=1"])
        .env(SEED_CHILD, "1")
        .env("RESTACT_SEED_DIRS", dir.path())
        .output()
        .expect("run the child");
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success(), "child: {:?}\n{text}\n{}", out.status, String::from_utf8_lossy(&out.stderr));
    assert!(text.contains(SEED_DONE), "the child ran its body: {text}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn reseed_child() {
    if std::env::var_os(SEED_CHILD).is_none() {
        return;
    }
    let faults = FaultStore::new(Arc::new(MemStore::new()));
    let st = operator_state(faults.clone());
    // The reseed is held at its second object, with the first one written.
    let park = faults.park_next_put_attrs("seeded/2");
    let reset = send(st.clone(), "op", "POST", "/admin/reset".into(), "application/json", Vec::new());
    let reset = start_held(&park, reset).await;

    let body = json!({"from": "anonymous", "to": "alice", "path": "seeded/1", "subtree": false, "dryRun": false});
    let body = body.to_string().into_bytes();
    let moved = tokio::spawn(send(st.clone(), "op", "POST", "/admin/reown".into(), "application/json", body));
    let moved = tokio::time::timeout(WAITING_AFTER, moved).await;
    park.release();
    let reset = ended(reset).await;
    let moved = moved.expect("the move answers while the reseed is held").expect("request task");

    assert_eq!(moved.status, StatusCode::SERVICE_UNAVAILABLE, "the move: {}", moved.text);
    assert_eq!(moved.json["detail"], "the host is being reset; retry", "{}", moved.text);
    assert_eq!(reset.status, StatusCode::OK, "the reset: {}", reset.text);
    let mut stored = st.store.list_objects().expect("list objects");
    stored.sort();
    assert_eq!(stored, ["seeded/1", "seeded/2"]);
    for path in stored {
        let row = st.store.get_attrs(&path).expect("object read");
        assert_eq!(row.str_of("$owner"), Some("anonymous"), "{path}");
    }
    assert!(st.store.deployments().expect("records").is_empty(), "the seed plan holds no verb");
    println!("{SEED_DONE}");
}
