//! restactd#1796: a keyed call's idempotency claim, and the async-operation bookkeeping, must not
//! park a Tokio runtime thread. On PostgreSQL every `SharedState` call parks its calling thread on
//! the database, and a claim behind an uncommitted conflicting row waits on a row lock, so a few
//! such requests on runtime workers stall every route on the node.
//!
//! Every cell runs on a `current_thread` runtime, where the test thread is the only worker. A
//! wrapper over the in-process `SharedState` records the thread of each idempotency and operation
//! call and can hold a claim at a gate. A claim on the runtime thread never lets the probe run, so
//! the gate sits out its fallback hold and the cell fails naming the stall; off the runtime thread
//! the probe releases it at once. The cells run on the in-memory and the filesystem executor store.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::ThreadId;
use std::time::{Duration, Instant};

use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use tower::ServiceExt;

use crate::app_state::AppState;
use crate::auth::Principal;
use crate::principal_inflight::PrincipalInflight;
use crate::shared_state::{IdemOutcome, InProcessSharedState, OpCreate, OperationView, SharedState};
use crate::store::{FsStore, MemStore, Store};

const SECRET: &[u8] = b"idem-runtime-thread-secret";
const ROUTE: &str = "rt:run";
const LEGS: [&str; 2] = ["mem", "fs"];
/// How long a held claim waits for its probe. Longer than the probe deadlines, short enough that a
/// red run ends quickly.
const HOLD: Duration = Duration::from_secs(4);
/// The deadline for an unrelated request while a claim is held.
const PROBE: Duration = Duration::from_secs(2);
/// The bound on every poll, so a missing event fails the cell instead of hanging it.
const WAIT: Duration = Duration::from_secs(5);

/// The in-process shared state, recording the thread of every idempotency and operation call and
/// holding one armed claim until released.
struct Rec {
    inner: InProcessSharedState,
    calls: Mutex<Vec<(&'static str, ThreadId)>>,
    armed: AtomicBool,
    /// Hold the next webhook replay claim at the gate, as `armed` does for an idempotency claim.
    wh_armed: AtomicBool,
    /// Every webhook start answers that another holder is running the delivery.
    wh_lose_start: AtomicBool,
    /// Every webhook claim or start answers that the guard cannot be read or written.
    wh_claim_down: AtomicBool,
    wh_start_down: AtomicBool,
    /// Claims whose ck starts with this prefix are held until released (`HOLD` at most, once one has timed out).
    hold: Mutex<Option<String>>,
    /// Hold the next operation create at the gate.
    op_armed: AtomicBool,
    /// Hold the next key commit at the gate.
    commit_armed: AtomicBool,
    /// Operation creates by an owner whose label starts with this prefix are held until released.
    op_hold: Mutex<Option<String>>,
    ops_created: AtomicUsize,
    ops_settled: AtomicUsize,
    in_claim: AtomicUsize,
    max_in_claim: AtomicUsize,
    entered: AtomicUsize,
    claims_done: AtomicUsize,
    timed_out: AtomicBool,
    released: Mutex<bool>,
    cv: Condvar,
}

impl Rec {
    fn new() -> Arc<Self> {
        Self::over(InProcessSharedState::new())
    }

    fn over(inner: InProcessSharedState) -> Arc<Self> {
        Arc::new(Rec {
            inner,
            calls: Mutex::new(Vec::new()),
            armed: AtomicBool::new(false),
            wh_armed: AtomicBool::new(false),
            wh_lose_start: AtomicBool::new(false),
            wh_claim_down: AtomicBool::new(false),
            wh_start_down: AtomicBool::new(false),
            hold: Mutex::new(None),
            op_armed: AtomicBool::new(false),
            commit_armed: AtomicBool::new(false),
            op_hold: Mutex::new(None),
            ops_created: AtomicUsize::new(0),
            ops_settled: AtomicUsize::new(0),
            in_claim: AtomicUsize::new(0),
            max_in_claim: AtomicUsize::new(0),
            entered: AtomicUsize::new(0),
            claims_done: AtomicUsize::new(0),
            timed_out: AtomicBool::new(false),
            released: Mutex::new(false),
            cv: Condvar::new(),
        })
    }

    fn note(&self, op: &'static str) {
        self.calls.lock().unwrap().push((op, std::thread::current().id()));
    }

    /// Hold the next claim until `release` (or `HOLD`).
    fn arm(&self) {
        self.armed.store(true, Ordering::SeqCst);
    }

    /// Hold every claim of the principals whose label starts with `prefix`, until released.
    fn hold(&self, prefix: &str) {
        *self.released.lock().unwrap() = false;
        *self.hold.lock().unwrap() = Some(prefix.to_string());
    }

    /// Hold the next operation create until `release` (or `HOLD`).
    fn arm_op(&self) {
        self.reopen_gate();
        self.op_armed.store(true, Ordering::SeqCst);
    }

    /// Hold every operation create of the owners whose label starts with `prefix`, until released.
    fn hold_ops(&self, prefix: &str) {
        self.reopen_gate();
        *self.op_hold.lock().unwrap() = Some(prefix.to_string());
    }

    fn reopen_gate(&self) {
        *self.released.lock().unwrap() = false;
    }

    /// Hold the next webhook replay claim until `release` (or `HOLD`).
    fn arm_webhook(&self) {
        self.wh_armed.store(true, Ordering::SeqCst);
    }

    /// Park the calling thread at the gate until released or `HOLD`; after one stall the rest pass.
    fn park(&self) {
        self.entered.fetch_add(1, Ordering::SeqCst);
        if !self.timed_out() {
            let g = self.released.lock().unwrap();
            let (_g, res) = self.cv.wait_timeout_while(g, HOLD, |released| !*released).unwrap();
            if res.timed_out() {
                self.timed_out.store(true, Ordering::SeqCst);
            }
        }
    }

    fn max_in_claim(&self) -> usize {
        self.max_in_claim.load(Ordering::SeqCst)
    }

    fn release(&self) {
        *self.released.lock().unwrap() = true;
        self.cv.notify_all();
    }

    fn has(&self, op: &str) -> bool {
        self.calls.lock().unwrap().iter().any(|(o, _)| *o == op)
    }

    fn on(&self, rt: ThreadId) -> Vec<&'static str> {
        self.calls.lock().unwrap().iter().filter(|(_, t)| *t == rt).map(|(o, _)| *o).collect()
    }

    fn entered(&self) -> usize {
        self.entered.load(Ordering::SeqCst)
    }

    fn timed_out(&self) -> bool {
        self.timed_out.load(Ordering::SeqCst)
    }
}

/// Releases a held claim on drop, so a failing cell never leaves a thread waiting out `HOLD`.
struct ReleaseOnDrop(Arc<Rec>);
impl Drop for ReleaseOnDrop {
    fn drop(&mut self) {
        self.0.release();
    }
}

struct RecShared(Arc<Rec>);

impl SharedState for RecShared {
    fn idem_claim(&self, ck: &str) -> IdemOutcome {
        let r = &self.0;
        r.note("idem_claim");
        let now_in = r.in_claim.fetch_add(1, Ordering::SeqCst) + 1;
        r.max_in_claim.fetch_max(now_in, Ordering::SeqCst);
        let held = r.hold.lock().unwrap().as_deref().is_some_and(|p| ck.starts_with(p));
        if r.armed.swap(false, Ordering::SeqCst) || held {
            // After one stall the rest pass, so a red run ends in one HOLD, not one per claim.
            r.park();
        }
        let out = r.inner.idem_claim(ck);
        r.in_claim.fetch_sub(1, Ordering::SeqCst);
        r.claims_done.fetch_add(1, Ordering::SeqCst);
        out
    }
    fn idem_commit(&self, ck: &str, result: Vec<u8>) {
        self.0.note("idem_commit");
        if self.0.commit_armed.swap(false, Ordering::SeqCst) {
            self.0.park();
        }
        self.0.inner.idem_commit(ck, result)
    }
    fn idem_release(&self, ck: &str) {
        self.0.note("idem_release");
        self.0.inner.idem_release(ck)
    }
    fn idem_forget(&self, ck: &str, result: &[u8]) {
        self.0.note("idem_forget");
        self.0.inner.idem_forget(ck, result)
    }
    fn op_create(&self, owner: &str) -> OpCreate {
        let r = &self.0;
        r.note("op_create");
        let held = r.op_hold.lock().unwrap().as_deref().is_some_and(|p| owner.starts_with(p));
        if r.op_armed.swap(false, Ordering::SeqCst) || held {
            r.park();
        }
        let out = r.inner.op_create(owner);
        if matches!(out, OpCreate::Created(_)) {
            r.ops_created.fetch_add(1, Ordering::SeqCst);
        }
        out
    }
    fn op_get(&self, id: &str, owner: &str) -> Option<OperationView> {
        self.0.inner.op_get(id, owner)
    }
    fn op_settle(&self, id: &str, outcome: crate::shared_state::OpOutcome) {
        self.0.note("op_settle");
        self.0.inner.op_settle(id, outcome);
        self.0.ops_settled.fetch_add(1, Ordering::SeqCst);
    }
    fn op_cancel(&self, id: &str, owner: &str) -> Option<OperationView> {
        self.0.inner.op_cancel(id, owner)
    }
    fn op_list(&self, owner: &str) -> std::io::Result<Vec<(String, OperationView)>> {
        self.0.inner.op_list(owner)
    }
    fn reset(&self) {
        self.0.inner.reset()
    }
    fn webhook_claim(
        &self,
        id: &crate::webhook_replay::ReplayId,
        owner: &crate::webhook_replay::OwnerTag,
        retention: crate::webhook_replay::Retention,
    ) -> crate::webhook_replay::WebhookClaim {
        let r = &self.0;
        r.note("webhook_claim");
        if r.wh_claim_down.load(Ordering::SeqCst) {
            return crate::webhook_replay::WebhookClaim::Unavailable;
        }
        if r.wh_armed.swap(false, Ordering::SeqCst) {
            r.park();
        }
        let out = r.inner.webhook_claim(id, owner, retention);
        r.claims_done.fetch_add(1, Ordering::SeqCst);
        out
    }
    fn webhook_start(
        &self,
        id: &crate::webhook_replay::ReplayId,
        token: &crate::webhook_replay::HolderToken,
    ) -> crate::webhook_replay::WebhookStart {
        self.0.note("webhook_start");
        if self.0.wh_start_down.load(Ordering::SeqCst) {
            return crate::webhook_replay::WebhookStart::Unavailable;
        }
        if self.0.wh_lose_start.load(Ordering::SeqCst) {
            return crate::webhook_replay::WebhookStart::InFlight;
        }
        self.0.inner.webhook_start(id, token)
    }
    fn webhook_accept(&self, id: &crate::webhook_replay::ReplayId, token: &crate::webhook_replay::HolderToken) -> bool {
        self.0.note("webhook_accept");
        self.0.inner.webhook_accept(id, token)
    }
    fn webhook_release(
        &self,
        id: &crate::webhook_replay::ReplayId,
        token: &crate::webhook_replay::HolderToken,
    ) -> bool {
        self.0.note("webhook_release");
        self.0.inner.webhook_release(id, token)
    }
    fn webhook_replay_fill(&self, owner: &crate::webhook_replay::OwnerTag) -> crate::webhook_replay::ReplayFill {
        self.0.inner.webhook_replay_fill(owner)
    }
}

struct Fx {
    st: Arc<AppState>,
    rec: Arc<Rec>,
    runs: Arc<AtomicUsize>,
    _dir: Option<tempfile::TempDir>,
}

/// A host with the native action `rt:run` (counting its runs) over the recording shared state.
/// `slot_cap` is the per-principal in-flight cap and `wasm_cap` the global wasm permit count.
fn host(leg: &str, slot_cap: Option<u32>, wasm_cap: usize) -> Fx {
    let (store, dir): (Arc<dyn Store>, Option<tempfile::TempDir>) = match leg {
        "mem" => (Arc::new(MemStore::new()), None),
        _ => {
            let d = tempfile::tempdir().expect("tempdir");
            (Arc::new(FsStore::open(d.path()).expect("FsStore")), Some(d))
        }
    };
    let exec = crate::wasm_exec::WasmtimeExecutor::new(store).expect("executor");
    let runs = Arc::new(AtomicUsize::new(0));
    let c = runs.clone();
    let spec = crate::wasm_exec::NativeVerbSpec::new(
        crate::wasm_exec::VerbKind::Action,
        crate::policy::Policy::default_for("anonymous"),
    );
    let h: crate::wasm_exec::NativeHandler =
        Arc::new(move |_| Ok(format!("run-{}", c.fetch_add(1, Ordering::SeqCst)).into_bytes()));
    exec.register_native_verb(ROUTE, spec, h);
    let mut st = crate::tests::http_tests::mk_state(Arc::new(exec), Some(SECRET.to_vec()), Default::default());
    let rec = Rec::new();
    {
        let s = Arc::get_mut(&mut st).expect("sole owner");
        s.shared = Arc::new(RecShared(rec.clone()));
        s.principal_inflight = Arc::new(PrincipalInflight::new(slot_cap, None));
        s.wasm_limiter = Arc::new(tokio::sync::Semaphore::new(wasm_cap));
    }
    Fx { st, rec, runs, _dir: dir }
}

fn mint(sub: &str) -> String {
    crate::auth::mint_hs256(&serde_json::json!({"sub": sub, "exp": 9_999_999_999u64}), SECRET)
}

fn request(method: &str, uri: &str, key: Option<&str>, respond_async: bool) -> Request<Body> {
    request_as("alice", method, uri, key, respond_async)
}

fn request_as(who: &str, method: &str, uri: &str, key: Option<&str>, respond_async: bool) -> Request<Body> {
    let mut b = Request::builder()
        .method(method)
        .uri(uri)
        .header(header::HOST, "localhost")
        .header(header::AUTHORIZATION, format!("Bearer {}", mint(who)));
    if let Some(k) = key {
        b = b.header("idempotency-key", k);
    }
    if respond_async {
        b = b.header("prefer", "respond-async");
    }
    b.body(Body::empty()).unwrap()
}

async fn send(st: &Arc<AppState>, req: Request<Body>) -> (StatusCode, String) {
    let resp = crate::build_router(st.clone(), Vec::new()).oneshot(req).await.unwrap();
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    (status, String::from_utf8_lossy(&bytes).to_string())
}

fn keyed_post(
    st: &Arc<AppState>,
    key: &str,
    respond_async: bool,
) -> impl std::future::Future<Output = (StatusCode, String)> {
    let st = st.clone();
    let req = request("POST", &format!("/act/{ROUTE}"), Some(key), respond_async);
    async move { send(&st, req).await }
}

/// Poll until `cond` holds, failing after `WAIT`.
async fn wait_for(what: &str, cond: impl Fn() -> bool) {
    let t = Instant::now();
    while !cond() {
        assert!(t.elapsed() < WAIT, "timed out waiting for {what}");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

/// Retry a keyed POST until the key stops answering 409 (a release or run still in flight), returning that answer.
async fn retry_settled(st: &Arc<AppState>, key: &str) -> (StatusCode, String) {
    let t = Instant::now();
    loop {
        let (s, b) = keyed_post(st, key, false).await;
        if s != StatusCode::CONFLICT {
            return (s, b);
        }
        assert!(t.elapsed() < Duration::from_secs(3), "the key stayed claimed 3 s after its request ended: {b}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// Every wanted call was recorded (the intercept fired) and none ran on the runtime thread.
fn assert_off_runtime(rec: &Rec, rt: ThreadId, what: &str, wanted: &[&str]) {
    for op in wanted {
        assert!(rec.has(op), "{what}: expected a recorded `{op}` call, got {:?}", rec.calls.lock().unwrap());
    }
    let on_rt = rec.on(rt);
    assert!(on_rt.is_empty(), "{what}: store calls ran on the runtime thread: {on_rt:?}");
}

fn alice() -> Principal {
    Principal { subject: Some("alice".to_string()), ..Principal::default() }
}

/// T1: a claim held at a gate leaves the node serving, and the keyed call still answers once released.
async fn a_held_claim_leaves_the_runtime_serving_unrelated_requests() {
    for leg in LEGS {
        let fx = host(leg, None, 256);
        let _free = ReleaseOnDrop(fx.rec.clone());
        fx.rec.arm();
        let post = tokio::spawn(keyed_post(&fx.st, "k-t1", false));
        wait_for("the keyed claim to reach the gate", || fx.rec.entered() >= 1).await;

        let t = Instant::now();
        let health = tokio::time::timeout(PROBE, send(&fx.st, request("GET", "/healthz", None, false))).await;
        let data = tokio::time::timeout(PROBE, send(&fx.st, request("GET", "/act/rt/obj", None, false))).await;
        let probed = t.elapsed();
        fx.rec.release();

        assert!(
            !fx.rec.timed_out(),
            "[{leg}] the claim parked the runtime thread until the {HOLD:?} fallback released it: no unrelated request ran while it was held"
        );
        assert!(probed < PROBE * 2, "[{leg}] unrelated requests took {probed:?} with a claim held");
        let (s, _) = health
            .unwrap_or_else(|_| panic!("[{leg}] GET /healthz did not answer within {PROBE:?} while a claim was held"));
        assert_eq!(s, StatusCode::OK, "[{leg}] healthz");
        let (s, b) = data.unwrap_or_else(|_| {
            panic!("[{leg}] a data-plane GET did not answer within {PROBE:?} while a claim was held")
        });
        assert!(s.as_u16() < 500, "[{leg}] the data-plane GET failed: {s} {b}");

        let (s, b) =
            tokio::time::timeout(WAIT, post).await.expect("the keyed POST never answered after release").unwrap();
        assert_eq!(
            (s, b.as_str()),
            (StatusCode::OK, "run-0"),
            "[{leg}] the keyed call answers once the gate is released"
        );
        assert_eq!(fx.runs.load(Ordering::SeqCst), 1, "[{leg}] the action ran once");
    }
}

/// T2, sync keyed action: claim and commit both run off the runtime thread.
async fn a_sync_keyed_action_makes_no_store_call_on_the_runtime_thread() {
    let rt = std::thread::current().id();
    for leg in LEGS {
        let fx = host(leg, None, 256);
        let (s, b) = keyed_post(&fx.st, "k-sync", false).await;
        assert_eq!((s, b.as_str()), (StatusCode::OK, "run-0"), "[{leg}] {b}");
        assert_off_runtime(&fx.rec, rt, &format!("[{leg}] sync keyed action"), &["idem_claim", "idem_commit"]);
    }
}

/// T2, refused at the per-principal cap: the released claim is off the runtime thread and the key runs afterwards.
async fn a_keyed_call_refused_at_the_principal_cap_releases_off_the_runtime_thread() {
    let rt = std::thread::current().id();
    for leg in LEGS {
        let fx = host(leg, Some(1), 256);
        let held = fx
            .st
            .principal_inflight
            .try_acquire(&fx.st, &alice(), ROUTE)
            .expect("first slot")
            .expect("alice is capped");
        let (s, b) = keyed_post(&fx.st, "k-cap", false).await;
        assert_eq!(s, StatusCode::TOO_MANY_REQUESTS, "[{leg}] the cap is live, so the refusal is real: {b}");
        // The release is awaited before the answer, so it is already recorded and an immediate retry meets no stale claim.
        assert!(fx.rec.has("idem_release"), "[{leg}] the 429 came before the claim was released");
        drop(held);

        let (s, b) = keyed_post(&fx.st, "k-cap", false).await;
        assert_eq!((s, b.as_str()), (StatusCode::OK, "run-0"), "[{leg}] the released key runs at once: {b}");
        assert_off_runtime(
            &fx.rec,
            rt,
            &format!("[{leg}] refused at the cap"),
            &["idem_claim", "idem_release", "idem_commit"],
        );
    }
}

/// T2, keyed `respond-async`: the claim, the operation's create and settle and the commit are all off the runtime thread.
async fn a_keyed_async_start_makes_no_store_call_on_the_runtime_thread() {
    let rt = std::thread::current().id();
    for leg in LEGS {
        let fx = host(leg, None, 256);
        let (s, b) = keyed_post(&fx.st, "k-async", true).await;
        assert_eq!(s, StatusCode::ACCEPTED, "[{leg}] {b}");
        wait_for("the operation to settle", || fx.rec.has("op_settle") && fx.rec.has("idem_commit")).await;
        assert_off_runtime(
            &fx.rec,
            rt,
            &format!("[{leg}] keyed respond-async"),
            &["idem_claim", "op_create", "op_settle", "idem_commit"],
        );
    }
}

/// T2, aborted while waiting for the wasm permit: the abandoned claim is released off the runtime thread.
async fn a_keyed_call_aborted_waiting_for_a_wasm_permit_releases_off_the_runtime_thread() {
    let rt = std::thread::current().id();
    for leg in LEGS {
        let fx = host(leg, None, 1);
        let permit = fx.st.wasm_limiter.clone().try_acquire_owned().expect("the one wasm permit");
        let post = tokio::spawn(keyed_post(&fx.st, "k-permit", false));
        wait_for("the claim to be taken", || fx.rec.claims_done.load(Ordering::SeqCst) >= 1).await;
        // Past the claim the request waits on the held permit; give it time to get there.
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(!post.is_finished(), "[{leg}] the request must still be waiting for the permit");
        post.abort();
        assert!(post.await.unwrap_err().is_cancelled(), "[{leg}] the request is dropped while it waits");
        wait_for("the abandoned claim to be released", || fx.rec.has("idem_release")).await;
        drop(permit);

        let (s, b) = retry_settled(&fx.st, "k-permit").await;
        assert_eq!((s, b.as_str()), (StatusCode::OK, "run-0"), "[{leg}] the key is free again: {b}");
        assert_off_runtime(
            &fx.rec,
            rt,
            &format!("[{leg}] aborted at the wasm permit"),
            &["idem_claim", "idem_release", "idem_commit"],
        );
    }
}

/// T2, aborted mid-claim: the key is not left claimed, and its release is off the runtime thread.
async fn a_keyed_call_aborted_mid_claim_leaves_its_key_free() {
    let rt = std::thread::current().id();
    for leg in LEGS {
        let fx = host(leg, None, 256);
        let _free = ReleaseOnDrop(fx.rec.clone());
        fx.rec.arm();
        let post = tokio::spawn(keyed_post(&fx.st, "k-mid", false));
        wait_for("the keyed claim to reach the gate", || fx.rec.entered() >= 1).await;
        post.abort();
        let _ = post.await;
        fx.rec.release();
        assert!(
            !fx.rec.timed_out(),
            "[{leg}] the claim parked the runtime thread until the {HOLD:?} fallback released it, so the abort could not run"
        );
        wait_for("the abandoned claim to complete", || fx.rec.claims_done.load(Ordering::SeqCst) >= 1).await;
        wait_for("the abandoned claim to be released", || fx.rec.has("idem_release")).await;

        let (s, b) = retry_settled(&fx.st, "k-mid").await;
        assert_eq!(s, StatusCode::OK, "[{leg}] a retry after an abort mid-claim must run: {b}");
        assert_off_runtime(
            &fx.rec,
            rt,
            &format!("[{leg}] aborted mid-claim"),
            &["idem_claim", "idem_release", "idem_commit"],
        );
    }
}

// ---- the claim limiter and its per-principal share (ADR-0183 D2, D3) ----

/// The claim limiter's size on the in-process stores.
const LIMITER: usize = 16;
/// One principal's share of it.
const SHARE: usize = LIMITER / 4;

async fn send_h(st: &Arc<AppState>, req: Request<Body>) -> (StatusCode, axum::http::HeaderMap, String) {
    let resp = crate::build_router(st.clone(), Vec::new()).oneshot(req).await.unwrap();
    let (status, headers) = (resp.status(), resp.headers().clone());
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    (status, headers, String::from_utf8_lossy(&bytes).to_string())
}

fn post_as(
    st: &Arc<AppState>,
    who: &str,
    key: &str,
) -> impl std::future::Future<Output = (StatusCode, axum::http::HeaderMap, String)> {
    let st = st.clone();
    let req = request_as(who, "POST", &format!("/act/{ROUTE}"), Some(key), false);
    async move { send_h(&st, req).await }
}

fn assert_refused(r: &(StatusCode, axum::http::HeaderMap, String), status: StatusCode, code: &str, what: &str) {
    assert_eq!(r.0, status, "{what}: {}", r.2);
    assert_eq!(r.1.get("retry-after").and_then(|v| v.to_str().ok()), Some("1"), "{what}: Retry-After");
    assert!(r.2.contains(code), "{what}: problem code {code}: {}", r.2);
}

/// Hold `n` claims, one per principal `<prefix>0..n`, and return their request tasks once every claim is at the gate.
async fn hold_claims(
    fx: &Fx,
    prefix: &str,
    n: usize,
    tag: &str,
) -> Vec<tokio::task::JoinHandle<(StatusCode, axum::http::HeaderMap, String)>> {
    let base = fx.rec.entered();
    let tasks: Vec<_> =
        (0..n).map(|i| tokio::spawn(post_as(&fx.st, &format!("{prefix}{i}"), &format!("{tag}-{i}")))).collect();
    wait_for("every claim to reach the gate", || fx.rec.entered() >= base + n).await;
    assert!(
        !fx.rec.timed_out(),
        "a claim parked the runtime thread until the {HOLD:?} fallback released it, so the other claims could not start"
    );
    tasks
}

/// T6: the limiter bounds claims in flight, orphaned ones included, and refuses the next with 503.
async fn the_claim_limiter_bounds_claims_in_flight_and_refuses_the_next_with_503() {
    let fx = host("mem", None, 256);
    let _free = ReleaseOnDrop(fx.rec.clone());
    fx.rec.hold("u");
    let held = hold_claims(&fx, "u", LIMITER, "k-a").await;

    let t = Instant::now();
    let r = tokio::time::timeout(PROBE, post_as(&fx.st, "u-extra", "k-17"))
        .await
        .expect("call 17 must be refused within 2 s, not wait on the full limiter");
    assert_refused(&r, StatusCode::SERVICE_UNAVAILABLE, "unavailable", "call 17 with the limiter full");
    assert!(t.elapsed() < PROBE, "the refusal took {:?}", t.elapsed());

    // Abort every held request: its claim hop still runs and keeps its permit, so the bound holds.
    for h in &held {
        h.abort();
    }
    for h in held {
        let _ = h.await;
    }
    let fresh: Vec<_> =
        (0..LIMITER).map(|i| tokio::spawn(post_as(&fx.st, &format!("u-new{i}"), &format!("k-b-{i}")))).collect();
    for (i, h) in fresh.into_iter().enumerate() {
        let r = tokio::time::timeout(PROBE + Duration::from_secs(1), h)
            .await
            .expect("a call over the bound must be refused, not wait")
            .unwrap();
        assert_refused(
            &r,
            StatusCode::SERVICE_UNAVAILABLE,
            "unavailable",
            &format!("fresh call {i} while the aborted claims still hold their permits"),
        );
    }
    fx.rec.release();
    assert!(
        fx.rec.max_in_claim() <= LIMITER,
        "{} claims ran at once, over the limiter of {LIMITER}",
        fx.rec.max_in_claim()
    );
    wait_for("the limiter to drain", || fx.rec.in_claim.load(Ordering::SeqCst) == 0).await;

    // Armed again: the bound is the same.
    fx.rec.hold("v");
    let again = hold_claims(&fx, "v", LIMITER, "k-c").await;
    fx.rec.release();
    for h in again {
        let (s, _, b) = tokio::time::timeout(WAIT, h).await.expect("a held call must answer after release").unwrap();
        assert_eq!(s, StatusCode::OK, "{b}");
    }
    assert!(
        fx.rec.max_in_claim() <= LIMITER,
        "{} claims ran at once, over the limiter of {LIMITER}",
        fx.rec.max_in_claim()
    );
}

/// T7: a principal past its share waits about 1 s on its own slots and gets 429; others are unaffected; a healthy burst is served.
async fn a_principal_past_its_claim_share_gets_429_and_others_are_unaffected() {
    let fx = host("mem", None, 256);
    let _free = ReleaseOnDrop(fx.rec.clone());
    fx.rec.hold("pa\u{0}");
    let base = fx.rec.entered();
    let a: Vec<_> = (0..SHARE).map(|i| tokio::spawn(post_as(&fx.st, "pa", &format!("k-a{i}")))).collect();
    wait_for("principal A's claims to reach the gate", || fx.rec.entered() >= base + SHARE).await;
    assert!(!fx.rec.timed_out(), "a claim parked the runtime thread until the {HOLD:?} fallback released it");

    let t = Instant::now();
    let r = tokio::time::timeout(Duration::from_millis(2500), post_as(&fx.st, "pa", "k-a-over"))
        .await
        .expect("A's call past its share must be refused within 2.5 s");
    let waited = t.elapsed();
    assert_refused(&r, StatusCode::TOO_MANY_REQUESTS, "quota", "A's call past its share");
    assert!(
        waited >= Duration::from_millis(900),
        "the share waits for the principal's own slots before refusing, got {waited:?}"
    );

    let r = tokio::time::timeout(PROBE, post_as(&fx.st, "pb", "k-b"))
        .await
        .expect("principal B must be served while A's claims are held");
    assert_eq!(r.0, StatusCode::OK, "B is unaffected by A's held claims: {}", r.2);

    fx.rec.release();
    for h in a {
        let (s, _, b) = tokio::time::timeout(WAIT, h).await.expect("a held call must answer after release").unwrap();
        assert_eq!(s, StatusCode::OK, "{b}");
    }

    // A healthy burst from one principal against an ungated store is served, not refused.
    let burst: Vec<_> = (0..10).map(|i| tokio::spawn(post_as(&fx.st, "pc", &format!("k-c{i}")))).collect();
    for (i, h) in burst.into_iter().enumerate() {
        let (s, _, b) = tokio::time::timeout(WAIT, h).await.expect("a burst call must answer").unwrap();
        assert_eq!(s, StatusCode::OK, "burst call {i} must wait for its share, not be refused: {b}");
    }
}

// ---- the asynchronous start's store calls (ADR-0183 D2, D3, D5, D6, D7) ----

fn async_post(
    st: &Arc<AppState>,
    who: &str,
    key: Option<&str>,
) -> impl std::future::Future<Output = (StatusCode, axum::http::HeaderMap, String)> {
    let st = st.clone();
    let req = request_as(who, "POST", &format!("/act/{ROUTE}"), key, true);
    async move { send_h(&st, req).await }
}

/// Poll the operation a 202 body names, as `who`, until it is done, failing after `WAIT`.
async fn wait_op_done(st: &Arc<AppState>, who: &str, accepted_body: &str, what: &str) {
    let v: serde_json::Value =
        serde_json::from_str(accepted_body).unwrap_or_else(|_| panic!("{what}: a 202 body is JSON: {accepted_body}"));
    let name = v["name"]
        .as_str()
        .unwrap_or_else(|| panic!("{what}: the 202 body names its operation: {accepted_body}"))
        .to_string();
    let t = Instant::now();
    loop {
        let (s, b) = send(st, request_as(who, "GET", &format!("/{name}"), None, false)).await;
        if s == StatusCode::OK && b.contains("\"done\":true") {
            return;
        }
        assert!(t.elapsed() < WAIT, "{what}: the operation never settled: {s} {b}");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// (e) An unkeyed `respond-async` start's operation create and settle run off the runtime thread.
async fn an_unkeyed_async_start_makes_no_operation_store_call_on_the_runtime_thread() {
    let rt = std::thread::current().id();
    for leg in LEGS {
        let fx = host(leg, None, 256);
        let (s, _, b) = async_post(&fx.st, "alice", None).await;
        assert_eq!(s, StatusCode::ACCEPTED, "[{leg}] {b}");
        wait_for("the operation to settle", || fx.rec.has("op_settle")).await;
        assert_off_runtime(&fx.rec, rt, &format!("[{leg}] unkeyed respond-async"), &["op_create", "op_settle"]);
        assert!(!fx.rec.has("idem_claim"), "[{leg}] an unkeyed start claims no key");
    }
}

/// (f) A parked operation create leaves the node serving, and the start still answers 202 and settles.
async fn a_parked_operation_create_leaves_the_runtime_serving() {
    for leg in LEGS {
        let fx = host(leg, None, 256);
        let _free = ReleaseOnDrop(fx.rec.clone());
        fx.rec.arm_op();
        let post = tokio::spawn(async_post(&fx.st, "alice", None));
        wait_for("the operation create to reach the gate", || fx.rec.entered() >= 1).await;

        let t = Instant::now();
        let health = tokio::time::timeout(PROBE, send(&fx.st, request("GET", "/healthz", None, false))).await;
        let data = tokio::time::timeout(PROBE, send(&fx.st, request("GET", "/act/rt/obj", None, false))).await;
        let probed = t.elapsed();
        fx.rec.release();

        assert!(
            !fx.rec.timed_out(),
            "[{leg}] the operation create parked the runtime thread until the {HOLD:?} fallback released it: no unrelated request ran while it was held"
        );
        assert!(probed < PROBE * 2, "[{leg}] unrelated requests took {probed:?} with an operation create held");
        let (s, _) = health.unwrap_or_else(|_| {
            panic!("[{leg}] GET /healthz did not answer within {PROBE:?} while an operation create was held")
        });
        assert_eq!(s, StatusCode::OK, "[{leg}] healthz");
        let (s, b) = data.unwrap_or_else(|_| {
            panic!("[{leg}] a data-plane GET did not answer within {PROBE:?} while an operation create was held")
        });
        assert!(s.as_u16() < 500, "[{leg}] the data-plane GET failed: {s} {b}");

        let (s, _, b) =
            tokio::time::timeout(WAIT, post).await.expect("the start never answered after release").unwrap();
        assert_eq!(s, StatusCode::ACCEPTED, "[{leg}] the start answers 202 once the gate is released: {b}");
        wait_op_done(&fx.st, "alice", &b, &format!("[{leg}]")).await;
    }
}

/// (g) A keyed start aborted at its operation create never strands an operation or its key: either nothing was
/// created and the resend is a fresh 202, or the operation ran and the resend replays its 202.
async fn a_start_aborted_at_its_operation_create_strands_neither_operation_nor_key() {
    for leg in LEGS {
        let fx = host(leg, None, 256);
        let _free = ReleaseOnDrop(fx.rec.clone());
        fx.rec.arm_op();
        let post = tokio::spawn(async_post(&fx.st, "alice", Some("k-g")));
        wait_for("the operation create to reach the gate", || fx.rec.entered() >= 1).await;
        post.abort();
        let _ = post.await;
        fx.rec.release();
        assert!(
            !fx.rec.timed_out(),
            "[{leg}] the operation create parked the runtime thread until the {HOLD:?} fallback released it, so the abort could not run"
        );

        // The key is free or its operation committed within a deadline, never 409 for longer.
        let t = Instant::now();
        let first = loop {
            let r = async_post(&fx.st, "alice", Some("k-g")).await;
            if r.0 != StatusCode::CONFLICT {
                break r;
            }
            assert!(
                t.elapsed() < Duration::from_secs(3),
                "[{leg}] the key stayed claimed 3 s after its request was aborted: {}",
                r.2
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        };
        assert_eq!(
            first.0,
            StatusCode::ACCEPTED,
            "[{leg}] a resend after an abort at the operation create answers 202: {}",
            first.2
        );
        let loc = first
            .1
            .get("location")
            .and_then(|v| v.to_str().ok())
            .map(str::to_string)
            .expect("a 202 carries a Location");

        // Every operation that was created runs and settles.
        wait_for("every created operation to settle", || {
            fx.rec.ops_created.load(Ordering::SeqCst) == fx.rec.ops_settled.load(Ordering::SeqCst)
                && fx.rec.has("op_settle")
        })
        .await;
        let created = fx.rec.ops_created.load(Ordering::SeqCst);
        assert_eq!(
            created, 1,
            "[{leg}] either the aborted start's operation or the resend's exists, not both: {created} created"
        );

        let again = async_post(&fx.st, "alice", Some("k-g")).await;
        assert_eq!(again.0, StatusCode::ACCEPTED, "[{leg}] the key replays its 202: {}", again.2);
        assert_eq!(
            again.1.get("location").and_then(|v| v.to_str().ok()),
            Some(loc.as_str()),
            "[{leg}] the replay names the same operation"
        );
    }
}

/// (h) The per-principal share covers the start: A's slots held at the operation create make A's next start 429,
/// and another principal's start is served.
async fn a_principal_past_its_share_of_held_async_starts_gets_429_and_others_are_served() {
    let fx = host("mem", None, 256);
    let _free = ReleaseOnDrop(fx.rec.clone());
    fx.rec.hold_ops("pa");
    let base = fx.rec.entered();
    let a: Vec<_> = (0..SHARE).map(|_| tokio::spawn(async_post(&fx.st, "pa", None))).collect();
    wait_for("principal A's operation creates to reach the gate", || fx.rec.entered() >= base + SHARE).await;
    assert!(
        !fx.rec.timed_out(),
        "an operation create parked the runtime thread until the {HOLD:?} fallback released it"
    );

    let t = Instant::now();
    let r = tokio::time::timeout(Duration::from_millis(2500), async_post(&fx.st, "pa", None))
        .await
        .expect("A's start past its share must be refused within 2.5 s");
    let waited = t.elapsed();
    assert_refused(&r, StatusCode::TOO_MANY_REQUESTS, "quota", "A's start past its share");
    assert!(
        waited >= Duration::from_millis(900),
        "the share waits for the principal's own slots before refusing, got {waited:?}"
    );

    let r = tokio::time::timeout(PROBE, async_post(&fx.st, "pb", None))
        .await
        .expect("principal B must be served while A's starts are held");
    assert_eq!(r.0, StatusCode::ACCEPTED, "B is unaffected by A's held starts: {}", r.2);

    fx.rec.release();
    for h in a {
        let (s, _, b) = tokio::time::timeout(WAIT, h).await.expect("a held start must answer after release").unwrap();
        assert_eq!(s, StatusCode::ACCEPTED, "{b}");
    }
}

/// A keyed start refused at its start hop's permit, after its claim hop succeeded, releases its key and waits for
/// that release before it answers 503, so a retry never meets the caller's own stale claim (ADR-0183 D5).
async fn a_keyed_start_refused_at_its_start_permit_releases_its_key_before_the_503() {
    let mut fx = host("mem", None, 256);
    let _free = ReleaseOnDrop(fx.rec.clone());
    // One permit: the claim hop holds it at the gate, and a finishing waiter queued behind it takes it next
    // and keeps it past the starting deadline, so the start hop's permit never comes.
    Arc::get_mut(&mut fx.st).expect("sole owner").claim_limiter = Arc::new(crate::claim_limiter::ClaimLimiter::new(1));
    fx.rec.arm();
    let post = tokio::spawn(async_post(&fx.st, "alice", Some("k-m6")));
    wait_for("the claim to reach the gate", || fx.rec.entered() >= 1).await;
    let taker = {
        let st = fx.st.clone();
        tokio::spawn(async move {
            let permit = st.claim_limiter.finish().await;
            tokio::time::sleep(Duration::from_millis(1500)).await;
            drop(permit);
        })
    };
    // Let the waiter queue before the gate opens.
    tokio::time::sleep(Duration::from_millis(100)).await;
    fx.rec.release();

    let r = tokio::time::timeout(WAIT, post).await.expect("the start never answered").unwrap();
    assert_refused(&r, StatusCode::SERVICE_UNAVAILABLE, "unavailable", "a start with no permit for its start hop");
    assert!(fx.rec.has("idem_release"), "the 503 came before the key was released");
    assert!(!fx.rec.has("op_create"), "nothing was created");
    let (s, _, b) = async_post(&fx.st, "alice", Some("k-m6")).await;
    assert_eq!(s, StatusCode::ACCEPTED, "an immediate retry meets no stale claim: {b}");
    taker.await.unwrap();
}

// ---- the webhook claim path (ADR-0183 D2 to D5, D7) ----

use crate::http_verb::webhook::account::CostAccount;
use crate::tests::webhook_verify_tests::{deliver, gated, github, runner, Be, Gated, Opts, Rig, KEY, R, RUN};
use crate::webhook_replay::{ReplayCaps, ReplayConfig, SystemClock};

const OWNER: &str = "alice";

/// A verified-delivery host over the recording shared state (its replay guard on a real log), with `slot_cap` as the
/// per-account in-flight cap. `None` when the JS runner is not built.
async fn wh_host(be: Be, slot_cap: Option<u32>) -> Option<(Rig, Arc<Rec>, Gated)> {
    let js = runner()?;
    let dir = tempfile::tempdir().expect("tempdir");
    let store: Arc<dyn Store> = Arc::new(FsStore::open(crate::store::fs_store_root(dir.path())).expect("store"));
    let inner = InProcessSharedState::with_replay_fs(
        dir.path(),
        ReplayConfig { caps: ReplayCaps { host: 10_000, per_owner: None }, lease_secs: 95, count_refresh_secs: 0 },
        Arc::new(SystemClock),
    )
    .expect("the replay log opens");
    let rec = Rec::over(inner);
    let mut rig = Rig::assemble(Opts::new(be), js, dir, store, Arc::new(RecShared(rec.clone())), Vec::new());
    if slot_cap.is_some() {
        let s = Arc::get_mut(&mut rig.st).expect("sole owner");
        s.principal_inflight = Arc::new(PrincipalInflight::new(slot_cap, None));
    }
    let g = gated(&rig.st, OWNER, "github", RUN, "&runs_as=owner").await;
    Some((rig, rec, g))
}

fn body_of(tag: &str) -> Vec<u8> {
    format!(r#"{{"d":"{tag}"}}"#).into_bytes()
}

async fn wh_deliver(st: &Arc<AppState>, g: &Gated, tag: &str) -> R {
    wh_deliver_to(st, &g.route, tag).await
}

async fn wh_deliver_to(st: &Arc<AppState>, route: &str, tag: &str) -> R {
    let body = body_of(tag);
    deliver(st, route, &body, &github(KEY, &body)).await
}

/// A resend of one delivery until it stops answering 409, so a release still in flight is waited for.
async fn wh_resend_settled(st: &Arc<AppState>, g: &Gated, tag: &str) -> R {
    let t = Instant::now();
    loop {
        let r = wh_deliver(st, g, tag).await;
        if r.status != StatusCode::CONFLICT {
            return r;
        }
        assert!(
            t.elapsed() < Duration::from_secs(3),
            "the delivery stayed claimed 3 s after its request ended: {}",
            r.text
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

fn assert_wh_refused(r: &R, status: StatusCode, code: &str, what: &str) {
    assert_eq!(r.status, status, "{what}: {}", r.text);
    assert_eq!(r.code(), code, "{what}: {}", r.text);
    assert_eq!(r.header("retry-after"), Some("1"), "{what}: Retry-After: {:?}", r.headers);
}

/// A verified delivery's replay claim, start and accept make no store call on the runtime thread.
async fn a_verified_delivery_makes_no_webhook_store_call_on_the_runtime_thread() {
    let rt = std::thread::current().id();
    for be in [Be::InProc, Be::Proc] {
        let Some((rig, rec, g)) = wh_host(be, None).await else { return };
        let r = wh_deliver(&rig.st, &g, "a").await;
        assert_eq!(r.status, StatusCode::OK, "[{be:?}] {}", r.text);
        assert!(r.text.contains("ran:1"), "[{be:?}] {}", r.text);
        assert_off_runtime(
            &rec,
            rt,
            &format!("[{be:?}] a verified delivery"),
            &["webhook_claim", "webhook_start", "webhook_accept"],
        );
    }
}

/// A delivery dropped while its claim hop is parked leaves the identity claimable: the guard built in the hop
/// releases when its result is dropped.
async fn a_delivery_aborted_mid_claim_leaves_its_identity_claimable() {
    let rt = std::thread::current().id();
    for be in [Be::InProc, Be::Proc] {
        let Some((rig, rec, g)) = wh_host(be, None).await else { return };
        let _free = ReleaseOnDrop(rec.clone());
        rec.arm_webhook();
        let post = {
            let (st, route) = (rig.st.clone(), g.route.clone());
            tokio::spawn(async move { wh_deliver_to(&st, &route, "b").await })
        };
        wait_for("the webhook claim to reach the gate", || rec.entered() >= 1).await;
        post.abort();
        let _ = post.await;
        rec.release();
        assert!(
            !rec.timed_out(),
            "[{be:?}] the claim parked the runtime thread until the {HOLD:?} fallback released it"
        );
        wait_for("the abandoned claim to complete", || rec.claims_done.load(Ordering::SeqCst) >= 1).await;

        let r = wh_resend_settled(&rig.st, &g, "b").await;
        assert_eq!(
            r.status,
            StatusCode::OK,
            "[{be:?}] a resend after an abort mid-claim must run, not answer 409: {}",
            r.text
        );
        assert!(r.text.contains("ran:1"), "[{be:?}] {}", r.text);
        assert!(
            rec.has("webhook_release"),
            "[{be:?}] the abandoned claim was released: {:?}",
            rec.calls.lock().unwrap()
        );
        assert_off_runtime(
            &rec,
            rt,
            &format!("[{be:?}] aborted mid-claim"),
            &["webhook_claim", "webhook_release", "webhook_accept"],
        );
    }
}

/// A delivery past its owner account's claim share is refused 429 `quota`, and one that holds its share but finds
/// the limiter full 503 `unavailable`, each with `Retry-After: 1` and nothing claimed.
async fn a_delivery_the_claim_limiter_cannot_admit_is_refused_and_claims_nothing() {
    for be in [Be::InProc, Be::Proc] {
        let Some((rig, rec, g)) = wh_host(be, None).await else { return };
        let st = &rig.st;

        // The owner's account holds its whole share of the limiter.
        let mut held = Vec::new();
        for _ in 0..SHARE {
            held.push(
                st.claim_limiter
                    .admit_account(&CostAccount::webhook(OWNER))
                    .await
                    .unwrap_or_else(|_| panic!("[{be:?}] setup: a free share slot")),
            );
        }
        let t = Instant::now();
        let r = tokio::time::timeout(Duration::from_millis(2500), wh_deliver(st, &g, "c1"))
            .await
            .expect("a delivery past its share is refused within 2.5 s");
        assert_wh_refused(&r, StatusCode::TOO_MANY_REQUESTS, "quota", &format!("[{be:?}] past the account's share"));
        assert!(
            t.elapsed() >= Duration::from_millis(900),
            "[{be:?}] the share waits for the account's own slots, got {:?}",
            t.elapsed()
        );
        assert!(!rec.has("webhook_claim"), "[{be:?}] a refused delivery claimed nothing");
        drop(held);

        // Other principals hold every permit; the owner's account slots are free.
        let mut full = Vec::new();
        for p in 0..LIMITER / SHARE {
            for _ in 0..SHARE {
                full.push(
                    st.claim_limiter
                        .admit(st, &Principal { subject: Some(format!("filler{p}")), ..Principal::default() })
                        .await
                        .unwrap_or_else(|_| panic!("[{be:?}] setup: a free permit")),
                );
            }
        }
        let t = Instant::now();
        let r = tokio::time::timeout(Duration::from_millis(2500), wh_deliver(st, &g, "c2"))
            .await
            .expect("a delivery finding the limiter full is refused within 2.5 s");
        assert_wh_refused(
            &r,
            StatusCode::SERVICE_UNAVAILABLE,
            "unavailable",
            &format!("[{be:?}] with the limiter full"),
        );
        assert!(
            t.elapsed() >= Duration::from_millis(900),
            "[{be:?}] the claim waits for a permit before refusing, got {:?}",
            t.elapsed()
        );
        assert!(!rec.has("webhook_claim"), "[{be:?}] a refused delivery claimed nothing");
        drop(full);

        let r = wh_resend_settled(st, &g, "c2").await;
        assert_eq!(r.status, StatusCode::OK, "[{be:?}] the delivery runs once the limiter has room: {}", r.text);
    }
}

/// A refusal at step 8, after the claim, releases before it answers, so an immediate resend is not 409.
async fn a_delivery_refused_after_its_claim_has_released_it_before_it_answers() {
    for be in [Be::InProc, Be::Proc] {
        let Some((rig, rec, g)) = wh_host(be, Some(1)).await else { return };
        let busy = rig
            .st
            .principal_inflight
            .try_slot_account(&CostAccount::webhook(OWNER))
            .expect("the owner's account has a free slot")
            .expect("the account is capped");
        let r = wh_deliver(&rig.st, &g, "d").await;
        assert_eq!(
            r.status,
            StatusCode::TOO_MANY_REQUESTS,
            "[{be:?}] the account is at its cap, so the refusal is real: {}",
            r.text
        );
        assert!(rec.has("webhook_claim"), "[{be:?}] the refusal came after the claim: {:?}", rec.calls.lock().unwrap());
        assert!(
            rec.has("webhook_release"),
            "[{be:?}] the claim was released before the refusal was answered: {:?}",
            rec.calls.lock().unwrap()
        );
        drop(busy);

        // No retry loop: the release already happened.
        let r = wh_deliver(&rig.st, &g, "d").await;
        assert_eq!(r.status, StatusCode::OK, "[{be:?}] an immediate resend must run, not answer 409: {}", r.text);
        assert!(r.text.contains("ran:1"), "[{be:?}] {}", r.text);
    }
}

#[test]
fn keyed_action_and_claim_limiter_off_runtime_thread_cases() {
    crate::tests::test_support::run_isolated_async_cases!(
        unpaused;
        a_held_claim_leaves_the_runtime_serving_unrelated_requests,
        a_sync_keyed_action_makes_no_store_call_on_the_runtime_thread,
        a_keyed_call_refused_at_the_principal_cap_releases_off_the_runtime_thread,
        a_keyed_async_start_makes_no_store_call_on_the_runtime_thread,
        a_keyed_call_aborted_waiting_for_a_wasm_permit_releases_off_the_runtime_thread,
        a_keyed_call_aborted_mid_claim_leaves_its_key_free,
        the_claim_limiter_bounds_claims_in_flight_and_refuses_the_next_with_503,
        a_principal_past_its_claim_share_gets_429_and_others_are_unaffected,
    );
}

fn op_name(body: &str) -> String {
    let v: serde_json::Value = serde_json::from_str(body).unwrap_or_else(|_| panic!("a 202 body is JSON: {body}"));
    v["name"].as_str().unwrap_or_else(|| panic!("the 202 body names its operation: {body}")).to_string()
}

/// The stop's wait as the server runs it, with the last start `window` after the signal.
fn stop(st: &Arc<AppState>, window: Duration) -> tokio::task::JoinHandle<usize> {
    let ops = st.accepted_ops.clone();
    let until = tokio::time::Instant::now() + window;
    tokio::spawn(async move {
        let mut unstarted = None;
        ops.drain(until, std::future::pending(), std::future::ready(()), |n| unstarted = Some(n)).await;
        unstarted.expect("the count is told")
    })
}

/// ADR-0166: an operation the stop came before never runs, ends as failed, and its key is new again.
async fn an_operation_the_stop_came_before_is_settled_and_its_key_is_new_again() {
    let rt = std::thread::current().id();
    for leg in LEGS {
        let fx = host(leg, None, 1);
        let held = fx.st.wasm_limiter.clone().try_acquire_owned().expect("the only permit");
        let (s, _, b) = async_post(&fx.st, "alice", Some("k-stop")).await;
        assert_eq!(s, StatusCode::ACCEPTED, "[{leg}] {b}");
        let (s, _, replay) = async_post(&fx.st, "alice", Some("k-stop")).await;
        assert_eq!((s, &replay), (StatusCode::ACCEPTED, &b), "[{leg}] the key replays while the operation waits");

        let unstarted = tokio::time::timeout(WAIT, stop(&fx.st, Duration::ZERO)).await.expect("the stop ends").unwrap();
        assert_eq!(unstarted, 1, "[{leg}]");
        // Settled by the time the wait returns: nothing after it keeps the process alive.
        let (s, op) = send(&fx.st, request_as("alice", "GET", &format!("/{}", op_name(&b)), None, false)).await;
        assert_eq!(s, StatusCode::OK, "[{leg}] {op}");
        assert!(op.contains("\"done\":true") && op.contains("\"unavailable\"") && op.contains("503"), "[{leg}] {op}");
        assert_off_runtime(&fx.rec, rt, leg, &["idem_commit", "idem_forget", "op_settle"]);

        drop(held);
        // Another node on the same shared state, so a retry there runs.
        let mut next = host(leg, None, 1);
        Arc::get_mut(&mut next.st).expect("sole owner").shared = Arc::new(RecShared(fx.rec.clone()));
        let (s, _, again) = async_post(&next.st, "alice", Some("k-stop")).await;
        assert_eq!(s, StatusCode::ACCEPTED, "[{leg}] {again}");
        assert_ne!(op_name(&again), op_name(&b), "[{leg}] the retry replayed a 202 for a run that never happened");
        wait_op_done(&next.st, "alice", &again, "the retry").await;
        let runs = (fx.runs.load(Ordering::SeqCst), next.runs.load(Ordering::SeqCst));
        assert_eq!(runs, (0, 1), "[{leg}] only the retry ran");
    }
}

/// An operation that has not started at the signal still gets its turn, and the stop waits for it.
async fn an_operation_waiting_at_the_signal_runs_before_the_stop_ends() {
    for leg in LEGS {
        let fx = host(leg, None, 1);
        let held = fx.st.wasm_limiter.clone().try_acquire_owned().expect("the only permit");
        let (s, _, b) = async_post(&fx.st, "alice", None).await;
        assert_eq!(s, StatusCode::ACCEPTED, "[{leg}] {b}");
        let stopping = stop(&fx.st, Duration::from_secs(60));
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(!stopping.is_finished(), "[{leg}] the stop ended with an accepted operation waiting");
        drop(held);
        assert_eq!(tokio::time::timeout(WAIT, stopping).await.expect("the stop ends").unwrap(), 0, "[{leg}]");
        assert_eq!(fx.runs.load(Ordering::SeqCst), 1, "[{leg}]");
        let (_, op) = send(&fx.st, request_as("alice", "GET", &format!("/{}", op_name(&b)), None, false)).await;
        assert!(op.contains("\"done\":true") && op.contains("run-0"), "[{leg}] {op}");
    }
}

/// Once the stop has closed the door a start is refused before an operation exists, and its key is free.
async fn a_start_after_the_door_closed_is_refused_and_creates_nothing() {
    for leg in LEGS {
        let fx = host(leg, None, 256);
        assert_eq!(stop(&fx.st, Duration::ZERO).await.unwrap(), 0);
        let (s, h, b) = async_post(&fx.st, "alice", Some("k-late")).await;
        assert_eq!(s, StatusCode::SERVICE_UNAVAILABLE, "[{leg}] {b}");
        assert!(b.contains("\"unavailable\"") && h.contains_key("retry-after"), "[{leg}] {b}");
        assert!(!fx.rec.has("op_create"), "[{leg}] an operation was created");
        assert!(fx.rec.has("idem_release"), "[{leg}] the key stayed claimed");
        assert_eq!(fx.runs.load(Ordering::SeqCst), 0, "[{leg}]");
    }
}

/// A start holds its key as pending while it commits, so an operation closed out in that moment waits for the commit
/// before it takes the key back. A key given back too early would then be committed, for a run that never happens.
async fn an_operation_closed_out_during_its_starts_commit_still_frees_the_key() {
    let fx = host("mem", None, 1);
    let _free = ReleaseOnDrop(fx.rec.clone());
    let _held = fx.st.wasm_limiter.clone().try_acquire_owned().expect("the only permit");
    fx.rec.commit_armed.store(true, Ordering::SeqCst);
    let start = tokio::spawn(async_post(&fx.st, "alice", Some("k-commit")));
    wait_for("the commit to reach the gate", || fx.rec.entered() >= 1).await;
    let stopping = stop(&fx.st, Duration::ZERO);
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(!fx.rec.timed_out(), "the machine stalled: the gate opened by itself");
    assert!(!fx.rec.has("idem_forget"), "the key was given back before its start committed it");
    assert!(!stopping.is_finished(), "the stop ended before the operation was settled");
    fx.rec.release();
    let (s, _, b) = start.await.unwrap();
    assert_eq!(s, StatusCode::ACCEPTED, "{b}");
    assert_eq!(tokio::time::timeout(WAIT, stopping).await.expect("the stop ends").unwrap(), 1);
    assert_key_is_new_again(&fx, "k-commit", &b).await;
}

/// The retry on another node of the same shared state starts a second operation, and only that one runs.
async fn assert_key_is_new_again(fx: &Fx, key: &str, first: &str) {
    let mut next = host("mem", None, 1);
    Arc::get_mut(&mut next.st).expect("sole owner").shared = Arc::new(RecShared(fx.rec.clone()));
    let (s, _, again) = async_post(&next.st, "alice", Some(key)).await;
    assert_eq!(s, StatusCode::ACCEPTED, "{again}");
    assert_ne!(op_name(&again), op_name(first), "the retry replayed a 202 for a run that never happened");
    wait_op_done(&next.st, "alice", &again, "the retry").await;
    assert_eq!((fx.runs.load(Ordering::SeqCst), next.runs.load(Ordering::SeqCst)), (0, 1), "only the retry runs");
}

/// An operation that has its permit and waits for a blocking thread when the door closes does not run. The one blocking
/// thread is held by its own start's commit, so the run is queued behind it.
#[test]
fn an_operation_that_gets_its_thread_after_the_door_closed_does_not_run() {
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().max_blocking_threads(1).build().unwrap();
    rt.block_on(async {
        let fx = host("mem", None, 1);
        let _free = ReleaseOnDrop(fx.rec.clone());
        fx.rec.commit_armed.store(true, Ordering::SeqCst);
        let start = tokio::spawn(async_post(&fx.st, "alice", Some("k-queued")));
        wait_for("the commit to reach the gate", || fx.rec.entered() >= 1).await;
        wait_for("the operation to take the permit", || fx.st.wasm_limiter.available_permits() == 0).await;
        let stopping = stop(&fx.st, Duration::ZERO);
        wait_for("the door to close", || fx.st.accepted_ops.accept().is_none()).await;
        assert!(!fx.rec.timed_out(), "the machine stalled: the gate opened by itself");
        fx.rec.release();
        let (s, _, b) = start.await.unwrap();
        assert_eq!(s, StatusCode::ACCEPTED, "{b}");
        assert_eq!(tokio::time::timeout(WAIT, stopping).await.expect("the stop ends").unwrap(), 1);
        assert_eq!(fx.runs.load(Ordering::SeqCst), 0, "it ran after the door closed");
        assert_key_is_new_again(&fx, "k-queued", &b).await;
    });
}

#[test]
fn accepted_operations_at_a_stop_cases() {
    crate::tests::test_support::run_isolated_async_cases!(
        unpaused;
        an_operation_the_stop_came_before_is_settled_and_its_key_is_new_again,
        an_operation_closed_out_during_its_starts_commit_still_frees_the_key,
        an_operation_waiting_at_the_signal_runs_before_the_stop_ends,
        a_start_after_the_door_closed_is_refused_and_creates_nothing,
    );
}

#[test]
fn async_start_and_operation_create_off_runtime_thread_cases() {
    crate::tests::test_support::run_isolated_async_cases!(
        unpaused;
        an_unkeyed_async_start_makes_no_operation_store_call_on_the_runtime_thread,
        a_parked_operation_create_leaves_the_runtime_serving,
        a_start_aborted_at_its_operation_create_strands_neither_operation_nor_key,
        a_principal_past_its_share_of_held_async_starts_gets_429_and_others_are_served,
        a_keyed_start_refused_at_its_start_permit_releases_its_key_before_the_503,
    );
}

/// A replay guard that cannot be written at the claim, or at the start, refuses the delivery 503 with the audit
/// reason, runs nothing and keeps no claim, so a resend runs once the store is back.
async fn a_delivery_the_replay_guard_cannot_record_is_unavailable_and_its_resend_runs() {
    use tracing_subscriber::layer::SubscriberExt as _;
    let layer = crate::telemetry::test_capture::CaptureLayer::new();
    let _guard = tracing::subscriber::set_default(tracing_subscriber::registry().with(layer.clone()));
    tracing::callsite::rebuild_interest_cache();
    for be in [Be::InProc, Be::Proc] {
        for at_start in [false, true] {
            let at = if at_start { "start" } else { "claim" };
            let Some((rig, rec, g)) = wh_host(be, None).await else { return };
            let down = if at_start { &rec.wh_start_down } else { &rec.wh_claim_down };
            down.store(true, Ordering::SeqCst);

            let r = wh_deliver(&rig.st, &g, at).await;
            assert_wh_refused(&r, StatusCode::SERVICE_UNAVAILABLE, "unavailable", &format!("[{be:?}] {at}"));
            assert_eq!(rec.has("webhook_start"), at_start, "[{be:?}] {at}");
            let want = format!("webhook-audit: reason=guard-full scheme=github route={}", g.route);
            let lines: Vec<String> = layer
                .events()
                .iter()
                .filter(|e| e.target == crate::telemetry::facade::TARGET_WEBHOOK_AUDIT)
                .filter_map(|e| e.fields.get("message").cloned())
                .filter(|l| l.ends_with(&g.route))
                .collect();
            assert_eq!(lines.last(), Some(&want), "[{be:?}] {at}: {lines:?}");

            down.store(false, Ordering::SeqCst);
            let r = wh_deliver(&rig.st, &g, at).await;
            assert_eq!(r.status, StatusCode::OK, "[{be:?}] {at}: {}", r.text);
            // The verb counts its runs on the object, so the refused delivery ran nothing.
            assert!(r.text.contains("ran:1"), "[{be:?}] {at}: {}", r.text);
        }
    }
}

#[test]
fn webhook_delivery_off_runtime_thread_cases() {
    crate::tests::test_support::run_isolated_async_cases!(
        unpaused;
        a_delivery_the_replay_guard_cannot_record_is_unavailable_and_its_resend_runs,
        a_verified_delivery_makes_no_webhook_store_call_on_the_runtime_thread,
        a_delivery_aborted_mid_claim_leaves_its_identity_claimable,
        a_delivery_the_claim_limiter_cannot_admit_is_refused_and_claims_nothing,
        a_delivery_refused_after_its_claim_has_released_it_before_it_answers,
    );
}

/// A delivery whose claim another holder took before the verb started is the in-flight answer too.
#[tokio::test(flavor = "multi_thread")]
async fn a_delivery_whose_claim_is_taken_before_its_start_is_request_in_flight() {
    let Some((rig, rec, g)) = wh_host(Be::InProc, None).await else { return };
    rec.wh_lose_start.store(true, Ordering::SeqCst);
    let r = wh_deliver(&rig.st, &g, "lost").await;
    assert!(rec.has("webhook_start"), "the start never reached the replay guard");
    assert_wh_refused(&r, StatusCode::CONFLICT, "request-in-flight", "a delivery that lost its claim at the start");
}
