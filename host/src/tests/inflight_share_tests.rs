//! The anonymous share of the `RESTACT_MAX_INFLIGHT` permits (ADR-0170 D6): the slot step that classifies
//! a request before it takes a permit, and the parse of `RESTACT_MAX_INFLIGHT_ANONYMOUS`.
//!
//! Seam used (illustrative; rename in one place): `server::inflight::{layer, InflightLimits, CallerClass,
//! parse_anonymous_slots}`. `layer(state, limits, grants_live)` returns a clonable tower layer with
//! `available() -> (permits, slots)` that reports the free permits and anonymous slots, so a test can
//! assert nothing leaked. The slot step is wrapped around a small router whose handler waits on a gate the
//! test holds; N8, N10 and N11 use the real router. `without_waiting` proves an answer that must not
//! wait by its first poll, not by a clock. `LIMIT` only ends a test whose request hangs.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use crate::app_state::AppState;
use crate::server::inflight::{self, CallerClass, InflightLimits};
use crate::store::MemStore;
use crate::store::{
    Attrs, Cursor, DeploymentRecord, GrantPatch, GrantRecord, Query, QueryRow, RegistrationRecord, SecretRotation,
    Store,
};
use crate::tests::grants_exchange_tests::{xchg, ACCESS_TYPE};
use crate::tests::grants_tests::{create, state_on, token};
use crate::tests::sec_principal_tests::{build, Cfg};
use axum::body::Body;
use axum::extract::{Request, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{any, get};
use axum::Router;
use futures_util::FutureExt as _;
use serde_json::json;
use std::io;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;
use tokio::sync::Semaphore;
use tokio::task::JoinHandle;
use tower::ServiceExt;

/// The limit of every wait for something that must happen: long, so a loaded machine does not reach it.
const LIMIT: Duration = Duration::from_secs(60);
const STILL_WAITING: Duration = Duration::from_millis(300);
const SLOT_DETAIL: &str = "too many requests from unauthenticated callers are in progress; retry later";
const SLOT_VAR: &str = "RESTACT_MAX_INFLIGHT_ANONYMOUS";

// ---- the parse (U8, U9) -----------------------------------------------------------------

fn slots(raw: Option<&str>, permits: usize) -> Result<Option<usize>, String> {
    inflight::parse_anonymous_slots(raw, permits)
}

#[test]
fn u8_the_slot_share_defaults_to_half_the_permits_and_at_least_one() {
    assert_eq!(slots(None, 256), Ok(Some(128)));
    assert_eq!(slots(None, 3), Ok(Some(1)));
    assert_eq!(slots(None, 1), Ok(Some(1)));
    assert_eq!(slots(None, 0), Ok(None), "no permits, so no share");
    assert_eq!(slots(Some("300"), 256), Ok(Some(300)), "a set share is fixed, even above the parent");
}

#[test]
fn u9_the_slot_share_is_off_for_zeros_and_every_malformed_value_refuses() {
    for raw in ["off", "0", " 00 "] {
        assert_eq!(slots(Some(raw), 256), Ok(None), "{raw:?}");
    }
    for raw in ["", " ", "-1", "+5", "1e3", "12x", "0x10", "OFF"] {
        let e = slots(Some(raw), 256).expect_err(raw);
        assert!(e.contains(SLOT_VAR), "{raw:?}: {e}");
        assert!(e.contains("is not a whole number of requests"), "{raw:?}: {e}");
        assert!(e.ends_with("refusing to start"), "{raw:?}: {e}");
    }
    let over = (tokio::sync::Semaphore::MAX_PERMITS as u64 + 1).to_string();
    assert_eq!(over, "2305843009213693952", "the ceiling the text below names");
    let e = slots(Some(&over), 256).expect_err("above the ceiling");
    assert!(
        e.contains(SLOT_VAR) && e.contains("the most permits a limit can hold") && e.ends_with("refusing to start"),
        "{e}"
    );
}

// ---- the harness --------------------------------------------------------------------------

/// What the handler does: count the request, record the class it was given, and wait for the test.
/// Requests that carry a credential wait on `auth`, the others on `anon`, so a test can free one
/// kind at a time.
struct Gate {
    reached: AtomicUsize,
    anon: Semaphore,
    auth: Semaphore,
    seen: Mutex<Vec<(String, Option<Option<String>>)>>,
}

impl Gate {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            reached: AtomicUsize::new(0),
            anon: Semaphore::new(0),
            auth: Semaphore::new(0),
            seen: Mutex::new(Vec::new()),
        })
    }
    fn release_all(&self) {
        self.anon.add_permits(10_000);
        self.auth.add_permits(10_000);
    }
}

async fn hold(State(g): State<Arc<Gate>>, req: Request) -> Response {
    let credentialed = req.headers().contains_key(header::AUTHORIZATION);
    let class = req.extensions().get::<CallerClass>().map(|c| c.0.as_ref().map(|v| v.subject.clone()));
    g.seen.lock().unwrap().push((req.uri().path().to_string(), class));
    g.reached.fetch_add(1, Ordering::SeqCst);
    let sem = if credentialed { &g.auth } else { &g.anon };
    sem.acquire().await.expect("gate").forget();
    (StatusCode::OK, "held").into_response()
}

async fn boom() -> &'static str {
    panic!("handler panic")
}

fn small_app(gate: &Arc<Gate>) -> Router {
    Router::new().route("/panic", get(boom)).fallback(hold).with_state(gate.clone())
}

/// The real router, plus a `/hold` route that waits on the gate, so the share can be filled.
fn real_app(st: &Arc<AppState>, gate: &Arc<Gate>) -> Router {
    Router::new()
        .route("/hold", any(hold))
        .with_state(gate.clone())
        .merge(crate::build_router_with(st.clone(), Vec::new()))
}

fn limits(permits: usize, anonymous: Option<usize>) -> InflightLimits {
    InflightLimits { permits, anonymous }
}

/// `app` behind the slot step, and a probe for its free `(permits, slots)`.
fn guard(
    app: Router,
    st: &Arc<AppState>,
    l: InflightLimits,
    grants_live: bool,
) -> (Router, impl Fn() -> (usize, usize) + Clone) {
    let layer = inflight::layer(st.clone(), l, grants_live);
    let probe = layer.clone();
    (app.layer(layer), move || probe.available())
}

fn authed() -> Arc<AppState> {
    build(Arc::new(MemStore::new()), Cfg::default())
}

#[derive(Debug)]
struct Resp {
    status: StatusCode,
    headers: HeaderMap,
    body: String,
}

fn get_req(path: &str, tok: Option<&str>) -> axum::http::Request<Body> {
    let mut b = axum::http::Request::builder().method("GET").uri(path);
    if let Some(t) = tok {
        b = b.header(header::AUTHORIZATION, format!("Bearer {t}"));
    }
    b.body(Body::empty()).expect("request")
}

async fn answer(app: Router, rq: axum::http::Request<Body>) -> Resp {
    let resp = app.oneshot(rq).await.expect("response");
    let (status, headers) = (resp.status(), resp.headers().clone());
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.expect("body");
    Resp { status, headers, body: String::from_utf8_lossy(&bytes).to_string() }
}

fn spawn(app: &Router, rq: axum::http::Request<Body>) -> JoinHandle<Resp> {
    tokio::spawn(answer(app.clone(), rq))
}

/// The answer of a request that must not wait for anything: its first poll has it, so a short wait fails too.
fn without_waiting(app: &Router, rq: axum::http::Request<Body>, what: &str) -> Resp {
    answer(app.clone(), rq).now_or_never().unwrap_or_else(|| panic!("{what}: it waited before its answer"))
}

async fn answered(h: JoinHandle<Resp>, what: &str) -> Resp {
    tokio::time::timeout(LIMIT, h).await.unwrap_or_else(|_| panic!("{what}: not answered in {LIMIT:?}")).expect("task")
}

async fn assert_still_waiting(h: &mut JoinHandle<Resp>, what: &str) {
    assert!(tokio::time::timeout(STILL_WAITING, &mut *h).await.is_err(), "{what}: answered, but it should wait");
}

/// Whether `done` came true within the limit.
async fn wait_until(done: impl Fn() -> bool) -> bool {
    let end = tokio::time::Instant::now() + LIMIT;
    while !done() {
        if tokio::time::Instant::now() >= end {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    true
}

async fn wait_reached(g: &Gate, n: usize) {
    let reached = || g.reached.load(Ordering::SeqCst);
    assert!(wait_until(|| reached() >= n).await, "only {} requests reached the handler, wanted {n}", reached());
}

fn assert_slot_quota(r: &Resp, what: &str) {
    assert_eq!(r.status, StatusCode::TOO_MANY_REQUESTS, "{what}: {}", r.body);
    assert!(r.body.contains("\"restact_code\":\"quota\""), "{what}: {}", r.body);
    assert!(r.body.contains(SLOT_DETAIL), "{what}: {}", r.body);
    assert_eq!(r.headers.get(header::RETRY_AFTER).map(|v| v.as_bytes()), Some(&b"1"[..]), "{what}: Retry-After");
}

async fn finish(hs: Vec<JoinHandle<Resp>>, what: &str) {
    for h in hs {
        let r = tokio::time::timeout(LIMIT, h)
            .await
            .unwrap_or_else(|_| panic!("{what}: a released request never answered"))
            .expect("task");
        assert_eq!(r.status, StatusCode::OK, "{what}: {}", r.body);
    }
}

// ---- N1-N7: the slot step ---------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread")]
async fn n1_a_third_anonymous_request_is_refused_at_once_while_an_authenticated_one_runs() {
    let (st, gate) = (authed(), Gate::new());
    let (app, _) = guard(small_app(&gate), &st, limits(4, Some(2)), false);
    let held = vec![spawn(&app, get_req("/a", None)), spawn(&app, get_req("/b", None))];
    wait_reached(&gate, 2).await;
    let third = without_waiting(&app, get_req("/c", None), "the third anonymous request");
    assert_slot_quota(&third, "the third anonymous request");
    let alice = spawn(&app, get_req("/d", Some(&token("alice"))));
    wait_reached(&gate, 3).await;
    gate.release_all();
    finish(held, "held anonymous").await;
    finish(vec![alice], "alice").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn n2_a_bad_credential_does_not_escape_the_share() {
    let (st, gate) = (authed(), Gate::new());
    let (app, _) = guard(small_app(&gate), &st, limits(4, Some(2)), false);
    let held = vec![spawn(&app, get_req("/a", None)), spawn(&app, get_req("/b", None))];
    wait_reached(&gate, 2).await;
    let junk = without_waiting(&app, get_req("/c", Some("junk")), "a junk bearer");
    assert_slot_quota(&junk, "a junk bearer is anonymous");
    assert_eq!(gate.reached.load(Ordering::SeqCst), 2, "the refused request never reached the handler");
    gate.release_all();
    finish(held, "held").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn n3_an_anonymous_request_cannot_take_the_last_permit_from_an_authenticated_caller() {
    let (st, gate) = (authed(), Gate::new());
    let (app, _) = guard(small_app(&gate), &st, limits(4, Some(2)), false);
    let mut held = vec![spawn(&app, get_req("/a", None)), spawn(&app, get_req("/b", None))];
    held.push(spawn(&app, get_req("/c", Some(&token("alice")))));
    wait_reached(&gate, 3).await;
    let third = without_waiting(&app, get_req("/d", None), "a third anonymous request with one permit free");
    assert_slot_quota(&third, "the third anonymous request");
    let bob = spawn(&app, get_req("/e", Some(&token("bob"))));
    wait_reached(&gate, 4).await;
    gate.release_all();
    held.push(bob);
    finish(held, "everything held").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn n4_authenticated_callers_still_queue_for_permits_in_arrival_order() {
    let (st, gate) = (authed(), Gate::new());
    let (app, _) = guard(small_app(&gate), &st, limits(4, Some(2)), false);
    let mut held = vec![spawn(&app, get_req("/a", None)), spawn(&app, get_req("/b", None))];
    held.push(spawn(&app, get_req("/c", Some(&token("alice")))));
    held.push(spawn(&app, get_req("/d", Some(&token("alice")))));
    wait_reached(&gate, 4).await;
    let mut bob = spawn(&app, get_req("/e", Some(&token("bob"))));
    assert_still_waiting(&mut bob, "bob with every permit taken").await;
    assert_eq!(gate.reached.load(Ordering::SeqCst), 4, "bob waits for a permit and is not refused");
    gate.auth.add_permits(1);
    wait_reached(&gate, 5).await;
    gate.release_all();
    held.push(bob);
    finish(held, "everything held").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn n5_the_slot_step_classifies_with_the_routers_delegation_answer() {
    let st = state_on(Arc::new(MemStore::new()));
    let grants_live = crate::grants::delegation_live(&st);
    assert!(grants_live, "delegation is live on this state");
    let g = create(&st, &token("ops"), "bob", json!({"read_only": true})).await;
    let id = g["id"].as_str().expect("grant id").to_string();
    let x = xchg(&st, &id, &token("bob"), ACCESS_TYPE).await;
    assert_eq!(x.status, StatusCode::OK, "exchange: {}", x.text);
    let delegated = x.json["access_token"].as_str().expect("access_token").to_string();

    let gate = Gate::new();
    let (app, _) = guard(small_app(&gate), &st, limits(4, Some(2)), grants_live);
    let held = vec![spawn(&app, get_req("/a", None)), spawn(&app, get_req("/b", None))];
    wait_reached(&gate, 2).await;
    let d = spawn(&app, get_req("/c", Some(&delegated)));
    wait_reached(&gate, 3).await;
    let client = without_waiting(&app, get_req("/d", Some(&token("client:x"))), "an HS256 token for client:x");
    assert_slot_quota(&client, "client: is reserved while delegation is live, so the token is anonymous");
    gate.release_all();
    finish(held, "held").await;
    finish(vec![d], "delegated").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn n6_an_open_host_and_an_off_share_keep_the_single_queue() {
    async fn fifth_waits_instead_of_being_refused(st: Arc<AppState>, l: InflightLimits, what: &str) {
        let gate = Gate::new();
        let (app, _) = guard(small_app(&gate), &st, l, false);
        let mut held: Vec<_> = (0..4).map(|i| spawn(&app, get_req(&format!("/{i}"), None))).collect();
        wait_reached(&gate, 4).await;
        let mut fifth = spawn(&app, get_req("/5", None));
        assert_still_waiting(&mut fifth, what).await;
        assert_eq!(gate.reached.load(Ordering::SeqCst), 4, "{what}: the fifth waits for a permit");
        gate.anon.add_permits(1);
        wait_reached(&gate, 5).await;
        gate.release_all();
        held.push(fifth);
        finish(held, what).await;
    }
    let open = build(Arc::new(MemStore::new()), Cfg { no_secret: true, ..Cfg::default() });
    fifth_waits_instead_of_being_refused(open, limits(4, Some(2)), "open host, share configured").await;
    fifth_waits_instead_of_being_refused(authed(), limits(4, None), "authentication on, share off").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn n7_the_handler_sees_the_class_and_the_slots_come_back_at_the_response_head() {
    let (st, gate) = (authed(), Gate::new());
    let (app, available) = guard(small_app(&gate), &st, limits(4, Some(2)), false);
    let both = vec![spawn(&app, get_req("/alice", Some(&token("alice")))), spawn(&app, get_req("/anon", None))];
    wait_reached(&gate, 2).await;
    gate.release_all();
    finish(both, "the first pair").await;
    {
        let seen = gate.seen.lock().unwrap();
        let class_of = |p: &str| seen.iter().find(|(path, _)| path == p).map(|(_, c)| c.clone());
        assert_eq!(class_of("/alice"), Some(Some(Some("alice".to_string()))), "alice's class");
        assert_eq!(class_of("/anon"), Some(Some(None)), "an anonymous request carries CallerClass(None)");
    }
    assert_eq!(available(), (4, 2), "everything is returned after the responses");
    let gate2 = Gate::new();
    let (app2, _) = guard(small_app(&gate2), &st, limits(4, Some(2)), false);
    let again = vec![spawn(&app2, get_req("/a", None)), spawn(&app2, get_req("/b", None))];
    wait_reached(&gate2, 2).await;
    gate2.release_all();
    finish(again, "two new anonymous requests").await;
}

// ---- N8: the probes ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread")]
async fn n8_the_health_probes_skip_the_share_and_the_permit_but_look_alike_paths_do_not() {
    let (st, gate) = (authed(), Gate::new());
    let (app, _) = guard(real_app(&st, &gate), &st, limits(4, Some(2)), false);
    let mut held = vec![spawn(&app, get_req("/hold", None)), spawn(&app, get_req("/hold", None))];
    held.push(spawn(&app, get_req("/hold", Some(&token("alice")))));
    held.push(spawn(&app, get_req("/hold", Some(&token("alice")))));
    wait_reached(&gate, 4).await;
    let r = without_waiting(&app, get_req("/healthz", None), "/healthz");
    assert_eq!(r.status, StatusCode::OK, "/healthz: {}", r.body);
    // The readiness probe waits for its store ping, so only a held permit could keep it from an answer.
    let r = answered(spawn(&app, get_req("/readyz", None)), "/readyz").await;
    assert_eq!(r.status, StatusCode::OK, "/readyz: {}", r.body);
    for lookalike in ["/healthzx", "/act/healthz", "/healthz/"] {
        let r = without_waiting(&app, get_req(lookalike, None), lookalike);
        assert_slot_quota(&r, lookalike);
    }
    gate.release_all();
    finish(held, "held").await;
}

// ---- N9: nothing leaks ------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread")]
async fn n9_a_dropped_or_panicking_request_returns_its_slot_and_its_permit() {
    let (st, gate) = (authed(), Gate::new());
    let (app, available) = guard(small_app(&gate), &st, limits(4, Some(2)), false);

    // Every permit is held by authenticated callers, so an anonymous request waits for one.
    let mut blockers: Vec<_> = (0..4)
        .map(|i| spawn(&app, get_req(&format!("/blocker{i}"), Some(&token(if i % 2 == 0 { "alice" } else { "bob" })))))
        .collect();
    wait_reached(&gate, 4).await;
    for i in 0..25 {
        let h = spawn(&app, get_req(&format!("/waiting{i}"), None));
        tokio::time::sleep(Duration::from_millis(30)).await;
        assert!(!h.is_finished(), "request {i} should be waiting for a permit, not refused");
        h.abort();
        let _ = h.await;
    }
    gate.auth.add_permits(10_000);
    finish(std::mem::take(&mut blockers), "the blockers").await;
    wait_until(|| available() == (4, 2)).await;
    assert_eq!(available(), (4, 2), "the waiting requests and the blockers returned everything");

    // Dropped while held in the handler.
    for i in 0..25 {
        let before = gate.reached.load(Ordering::SeqCst);
        let h = spawn(&app, get_req(&format!("/held{i}"), None));
        wait_reached(&gate, before + 1).await;
        h.abort();
        let _ = h.await;
    }
    // A handler that panics unwinds through the slot step.
    let panicked = tokio::time::timeout(LIMIT, spawn(&app, get_req("/panic", None))).await.expect("it ends");
    assert!(panicked.expect_err("the handler panics").is_panic(), "the task panicked, it was not cancelled");

    assert_eq!(available(), (4, 2), "no permit or slot leaked on drop or unwind");
    let base = gate.reached.load(Ordering::SeqCst);
    let first = spawn(&app, get_req("/n1", None));
    let second = spawn(&app, get_req("/n2", None));
    wait_reached(&gate, base + 2).await;
    let third = without_waiting(&app, get_req("/n3", None), "a third anonymous request");
    assert_slot_quota(&third, "the share is exactly two, not fewer");
    gate.release_all();
    finish(vec![first, second], "the two new requests").await;
}

// ---- N10: one shared readiness ping -----------------------------------------------------------

/// A store whose `ping` blocks until the test releases it, and counts the pings that ran and the most
/// that ran at once.
struct PingStore {
    inner: Arc<dyn Store>,
    calls: AtomicUsize,
    active: AtomicUsize,
    max_active: AtomicUsize,
    panic_in_ping: std::sync::atomic::AtomicBool,
    open: Mutex<bool>,
    cv: Condvar,
}

impl PingStore {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            inner: Arc::new(MemStore::new()),
            calls: AtomicUsize::new(0),
            active: AtomicUsize::new(0),
            max_active: AtomicUsize::new(0),
            panic_in_ping: std::sync::atomic::AtomicBool::new(false),
            open: Mutex::new(false),
            cv: Condvar::new(),
        })
    }
    fn set_open(&self, open: bool) {
        *self.open.lock().unwrap() = open;
        self.cv.notify_all();
    }
    fn block_in_ping(&self) -> io::Result<()> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        if self.panic_in_ping.load(Ordering::SeqCst) {
            panic!("ping panic");
        }
        let now = self.active.fetch_add(1, Ordering::SeqCst) + 1;
        self.max_active.fetch_max(now, Ordering::SeqCst);
        let g = self.open.lock().unwrap();
        let (guard, waited) = self.cv.wait_timeout_while(g, LIMIT, |open| !*open).unwrap();
        drop(guard);
        self.active.fetch_sub(1, Ordering::SeqCst);
        if waited.timed_out() {
            return Err(io::Error::other("the test never released this ping"));
        }
        Ok(())
    }
}

impl Store for PingStore {
    fn put_blob(&self, a: &str, b: &[u8]) -> io::Result<()> {
        self.inner.put_blob(a, b)
    }
    fn put_data_blob(&self, a: &str, b: &[u8], pin: &crate::store::BlobPin) -> io::Result<()> {
        self.inner.put_data_blob(a, b, pin)
    }
    fn release_blob_pins(&self, scope: &str, tree: Option<&str>) -> io::Result<crate::store::Reclaimed> {
        self.inner.release_blob_pins(scope, tree)
    }
    fn discard_writer_temp(&self, pid: u32) -> io::Result<()> {
        self.inner.discard_writer_temp(pid)
    }
    fn recount_blob_refs(&self) -> io::Result<()> {
        self.inner.recount_blob_refs()
    }
    fn reclaim_unreferenced_blobs(&self) -> io::Result<crate::store::Reclaimed> {
        self.inner.reclaim_unreferenced_blobs()
    }
    fn get_blob_bounded(&self, a: &str, max: u64) -> io::Result<crate::store::BlobRead> {
        self.inner.get_blob_bounded(a, max)
    }
    fn put_deployment(&self, r: &DeploymentRecord) -> io::Result<()> {
        self.inner.put_deployment(r)
    }
    fn deployments(&self) -> io::Result<Vec<DeploymentRecord>> {
        self.inner.deployments()
    }
    fn deployment(&self, route: &str) -> io::Result<Option<DeploymentRecord>> {
        self.inner.deployment(route)
    }
    fn delete_deployment(&self, r: &str) -> io::Result<()> {
        self.inner.delete_deployment(r)
    }
    fn label(&self) -> &'static str {
        self.inner.label()
    }
    fn backend_tag(&self) -> &'static str {
        self.inner.backend_tag()
    }
    fn ping(&self) -> io::Result<()> {
        self.block_in_ping()
    }
    fn get_attrs(&self, p: &str) -> io::Result<Attrs> {
        self.inner.get_attrs(p)
    }
    fn put_attrs(&self, p: &str, a: &Attrs) -> io::Result<()> {
        self.inner.put_attrs(p, a)
    }
    fn put_attrs_batch(&self, w: &[(String, Attrs)]) -> io::Result<()> {
        self.inner.put_attrs_batch(w)
    }
    fn put_delete_batch(&self, w: &[(String, Attrs)], d: &[String]) -> io::Result<()> {
        self.inner.put_delete_batch(w, d)
    }
    fn delete_attrs(&self, p: &str) -> io::Result<()> {
        self.inner.delete_attrs(p)
    }
    fn object_cap(&self) -> Option<u64> {
        self.inner.object_cap()
    }
    fn owner_object_count(&self, o: &str) -> io::Result<u64> {
        self.inner.owner_object_count(o)
    }
    fn storage_cap(&self) -> Option<u64> {
        self.inner.storage_cap()
    }
    fn owner_stored_bytes(&self, o: &str) -> std::io::Result<u64> {
        self.inner.owner_stored_bytes(o)
    }
    fn put_attrs_owner_move(&self, p: &str, a: &Attrs) -> io::Result<()> {
        self.inner.put_attrs_owner_move(p, a)
    }
    fn recount_owner_objects(&self) -> io::Result<()> {
        self.inner.recount_owner_objects()
    }
    fn list_objects(&self) -> io::Result<Vec<String>> {
        self.inner.list_objects()
    }
    fn object_children(
        &self,
        parent: &str,
        after: Option<&str>,
        limit: usize,
    ) -> std::io::Result<(Vec<String>, Option<String>)> {
        self.inner.object_children(parent, after, limit)
    }
    fn probe_foreign_descendant(
        &self,
        prefix: &str,
        owner: Option<&str>,
        bound: usize,
    ) -> io::Result<crate::store::Probe> {
        self.inner.probe_foreign_descendant(prefix, owner, bound)
    }
    fn note_foreign_write(&self) {
        self.inner.note_foreign_write()
    }
    fn ordered_query_scans_prefix(&self) -> bool {
        self.inner.ordered_query_scans_prefix()
    }
    fn query(&self, q: &Query) -> io::Result<(Vec<QueryRow>, Option<Cursor>)> {
        self.inner.query(q)
    }
    fn put_registration(&self, r: &RegistrationRecord) -> io::Result<()> {
        self.inner.put_registration(r)
    }
    fn create_registration(&self, r: &RegistrationRecord, cap: usize) -> io::Result<bool> {
        self.inner.create_registration(r, cap)
    }
    fn registrations(&self) -> io::Result<Vec<RegistrationRecord>> {
        self.inner.registrations()
    }
    fn delete_registration(&self, id: &str) -> io::Result<()> {
        self.inner.delete_registration(id)
    }
    fn registration_present_shared(&self, id: &str) -> io::Result<Option<bool>> {
        self.inner.registration_present_shared(id)
    }
    fn put_grant(&self, r: &GrantRecord) -> io::Result<()> {
        self.inner.put_grant(r)
    }
    fn create_grant_record(&self, r: &GrantRecord, now: u64, prune: usize, cap: usize) -> io::Result<Option<usize>> {
        self.inner.create_grant_record(r, now, prune, cap)
    }
    fn record_exchange(&self, id: &str, now: u64, r: Option<&SecretRotation>) -> io::Result<Option<GrantRecord>> {
        self.inner.record_exchange(id, now, r)
    }
    fn consume_client_code(&self, h: &str) -> io::Result<Option<GrantRecord>> {
        self.inner.consume_client_code(h)
    }
    fn set_initial_secret(&self, id: &str, now: u64, h: &str) -> io::Result<bool> {
        self.inner.set_initial_secret(id, now, h)
    }
    fn patch_grant_fields(&self, id: &str, subject: &str, now: u64, p: &GrantPatch) -> io::Result<Option<GrantRecord>> {
        self.inner.patch_grant_fields(id, subject, now, p)
    }
    fn grants(&self) -> io::Result<Vec<GrantRecord>> {
        self.inner.grants()
    }
    fn delete_grant(&self, id: &str) -> io::Result<()> {
        self.inner.delete_grant(id)
    }
    fn grants_of_subject(&self, s: &str) -> io::Result<Vec<GrantRecord>> {
        self.inner.grants_of_subject(s)
    }
    fn exchanged_grants_for_actor(&self, a: &str) -> io::Result<Vec<GrantRecord>> {
        self.inner.exchanged_grants_for_actor(a)
    }
    fn grants_for_actor(&self, a: &str) -> io::Result<Vec<GrantRecord>> {
        self.inner.grants_for_actor(a)
    }
    fn wipe_all(&self) -> io::Result<()> {
        self.inner.wipe_all()
    }
    fn page_token_key(&self, fresh: &[u8; 32]) -> io::Result<zeroize::Zeroizing<[u8; 32]>> {
        self.inner.page_token_key(fresh)
    }
    fn load_page_token_key(&self) -> io::Result<Option<zeroize::Zeroizing<[u8; 32]>>> {
        self.inner.load_page_token_key()
    }
    fn load_identity_key(&self) -> std::io::Result<Option<zeroize::Zeroizing<[u8; 32]>>> {
        self.inner.load_identity_key()
    }
    fn put_identity_key(&self, key: &[u8; 32], replace: bool) -> std::io::Result<zeroize::Zeroizing<[u8; 32]>> {
        self.inner.put_identity_key(key, replace)
    }
    fn identity_key_id(&self) -> std::io::Result<Option<[u8; 32]>> {
        self.inner.identity_key_id()
    }
    fn put_identity_key_id(&self, id: &[u8; 32]) -> std::io::Result<()> {
        self.inner.put_identity_key_id(id)
    }
    fn identity_mode(&self) -> std::io::Result<Option<crate::identity::IdentityMode>> {
        self.inner.identity_mode()
    }
    fn put_identity_mode(&self, mode: crate::identity::IdentityMode) -> std::io::Result<()> {
        self.inner.put_identity_mode(mode)
    }
    fn checkpoint(&self, dest: &std::path::Path) -> io::Result<()> {
        self.inner.checkpoint(dest)
    }
}

async fn wait_calls(s: &PingStore, n: usize) {
    let calls = || s.calls.load(Ordering::SeqCst);
    assert!(wait_until(|| calls() >= n).await, "only {} pings started, wanted {n}", calls());
}

/// Waits until `n` probes wait for the newest ping. The slot itself holds one more clone of its result.
async fn wait_joined(st: &AppState, n: usize) {
    let joined = || {
        let slot = st.ready_ping.lock().unwrap();
        slot.as_ref().and_then(|p| p.result.strong_count()).map_or(0, |clones| clones - 1)
    };
    assert!(wait_until(|| joined() == n).await, "{} probes wait for the newest ping, wanted {n}", joined());
}

#[tokio::test(flavor = "multi_thread")]
async fn n10_concurrent_readiness_probes_share_one_store_ping() {
    let store = PingStore::new();
    let st = build(store.clone(), Cfg::default());
    let app = crate::build_router_with(st.clone(), Vec::new());

    // Fifty probes while the ping is blocked run one ping and answer alike once it returns.
    let probes: Vec<_> = (0..50).map(|_| spawn(&app, get_req("/readyz", None))).collect();
    wait_joined(&st, 50).await;
    wait_calls(&store, 1).await;
    tokio::time::sleep(STILL_WAITING).await;
    assert_eq!(store.calls.load(Ordering::SeqCst), 1, "fifty concurrent probes started more than one ping");
    assert!(probes.iter().all(|p| !p.is_finished()), "the probes wait for the ping");
    store.set_open(true);
    for p in probes {
        let r = answered(p, "a probe after the ping returned").await;
        assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    }
    assert_eq!(store.calls.load(Ordering::SeqCst), 1, "every probe shared that one ping");

    // Dropping 49 of 50 waiters does not cancel the ping for the last one.
    store.set_open(false);
    let mut probes: Vec<_> = (0..50).map(|_| spawn(&app, get_req("/readyz", None))).collect();
    wait_joined(&st, 50).await;
    wait_calls(&store, 2).await;
    let last = probes.pop().unwrap();
    for p in probes {
        p.abort();
        let _ = p.await;
    }
    tokio::time::sleep(STILL_WAITING).await;
    assert!(!last.is_finished(), "the last waiter still waits for the ping");
    store.set_open(true);
    let r = answered(last, "the last waiter").await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    assert_eq!(store.calls.load(Ordering::SeqCst), 2);

    // A connect-and-close loop while a ping is blocked must not pile up blocking pings. The design
    // bounds the probes to one blocking ping at a time; it does not say whether a probe that arrives
    // after every waiter has left joins the abandoned ping, so only the bound is asserted.
    store.set_open(false);
    store.max_active.store(0, Ordering::SeqCst);
    for _ in 0..40 {
        let p = spawn(&app, get_req("/readyz", None));
        wait_joined(&st, 1).await;
        p.abort();
        let _ = p.await;
    }
    assert!(wait_until(|| store.max_active.load(Ordering::SeqCst) > 0).await, "the probe loop started no ping");
    tokio::time::sleep(STILL_WAITING).await;
    assert_eq!(store.max_active.load(Ordering::SeqCst), 1, "a probe loop ran more than one ping at once");
    store.set_open(true);
    let done = || st.ready_ping.lock().unwrap().as_ref().is_some_and(|p| p.done.load(Ordering::SeqCst));
    assert!(wait_until(done).await, "a released ping never returned");

    // A probe after the ping returned runs a new one.
    let before = store.calls.load(Ordering::SeqCst);
    let r = answered(spawn(&app, get_req("/readyz", None)), "a probe after the pings returned").await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    assert_eq!(store.calls.load(Ordering::SeqCst), before + 1, "the first probe after a ping runs a fresh one");
}

// ---- N11: CORS preflights ---------------------------------------------------------------------

fn preflight(path: &str) -> axum::http::Request<Body> {
    axum::http::Request::builder()
        .method("OPTIONS")
        .uri(path)
        .header("origin", "https://app.example")
        .header("access-control-request-method", "POST")
        .header("access-control-request-headers", "authorization")
        .body(Body::empty())
        .expect("request")
}

#[tokio::test(flavor = "multi_thread")]
async fn n11_with_cors_a_preflight_skips_the_share_and_without_it_the_options_request_is_anonymous() {
    // CORS configured: the CORS layer sits outside the slot step and answers a preflight itself.
    let (st, gate) = (authed(), Gate::new());
    let origins = crate::origin_guard::CorsOrigins::parse(Some("https://app.example"));
    let cors = crate::cors_layer(
        &origins,
        Some(crate::tests::grants_tests::SECRET.to_vec()),
        Default::default(),
        None,
        &crate::tests::cors_registry_tests::every_token(),
        &Default::default(),
    )
    .expect("a CORS layer");
    let (app, _) = guard(real_app(&st, &gate), &st, limits(4, Some(2)), false);
    let app = app.layer(cors);
    let held = vec![spawn(&app, get_req("/hold", None)), spawn(&app, get_req("/hold", None))];
    wait_reached(&gate, 2).await;
    let r = without_waiting(&app, preflight("/act/x:act"), "the preflight with the share full");
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    assert!(r.headers.contains_key("access-control-allow-origin"), "the CORS layer answered it: {:?}", r.headers);
    let anon_get = without_waiting(&app, get_req("/act/x", None), "an anonymous GET with the share full");
    assert_slot_quota(&anon_get, "only a preflight skips the share");
    gate.release_all();
    finish(held, "held").await;

    // CORS not configured: OPTIONS reaches the router, so it is an ordinary anonymous request.
    let (st, gate) = (authed(), Gate::new());
    let (app, _) = guard(real_app(&st, &gate), &st, limits(4, Some(2)), false);
    let held = vec![spawn(&app, get_req("/hold", None)), spawn(&app, get_req("/hold", None))];
    wait_reached(&gate, 2).await;
    let rq = axum::http::Request::builder().method("OPTIONS").uri("/act/x").body(Body::empty()).expect("request");
    let r = without_waiting(&app, rq, "an OPTIONS request with CORS off and the share full");
    assert_slot_quota(&r, "OPTIONS with CORS off");
    gate.release_all();
    finish(held, "held").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn n12_a_ping_that_panics_does_not_wedge_the_probe() {
    let store = PingStore::new();
    store.set_open(true);
    let st = build(store.clone(), Cfg::default());
    let app = crate::build_router_with(st, Vec::new());
    store.panic_in_ping.store(true, Ordering::SeqCst);
    let r = answered(spawn(&app, get_req("/readyz", None)), "the probe whose ping panicked").await;
    assert_eq!(r.status, StatusCode::SERVICE_UNAVAILABLE, "{}", r.body);
    assert!(r.body.contains("readiness check failed"), "{}", r.body);
    store.panic_in_ping.store(false, Ordering::SeqCst);
    let r = answered(spawn(&app, get_req("/readyz", None)), "the next probe").await;
    assert_eq!(r.status, StatusCode::OK, "the next probe pings again: {}", r.body);
}

// ---- the drain: no request starts once the host is stopping (ADR-0166) --------------------------

/// The state with a stop signal the test holds.
fn with_stop_signal(st: Arc<AppState>) -> (Arc<AppState>, tokio::sync::watch::Sender<bool>) {
    let (tx, rx) = tokio::sync::watch::channel(false);
    let mut st = Arc::try_unwrap(st).unwrap_or_else(|_| panic!("state already shared"));
    st.draining = rx;
    (Arc::new(st), tx)
}

fn open_host() -> Arc<AppState> {
    build(Arc::new(MemStore::new()), Cfg { no_secret: true, ..Cfg::default() })
}

fn assert_stopping(r: &Resp, what: &str) {
    assert_eq!(r.status, StatusCode::SERVICE_UNAVAILABLE, "{what}: {}", r.body);
    assert!(r.body.contains(r#""restact_code":"unavailable""#), "{what}: {}", r.body);
    assert!(r.body.contains("did not start this request"), "{what}: {}", r.body);
    assert_eq!(r.headers.get(header::RETRY_AFTER).map(|v| v.to_str().unwrap()), Some("1"), "{what}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_request_waiting_for_a_permit_at_the_stop_is_refused_and_never_runs() {
    let (st, stop) = with_stop_signal(open_host());
    let gate = Gate::new();
    let (app, available) = guard(small_app(&gate), &st, limits(1, None), false);
    let holder = spawn(&app, get_req("/a", None));
    wait_reached(&gate, 1).await;
    let mut queued = spawn(&app, get_req("/b", None));
    assert_still_waiting(&mut queued, "the second request with the only permit taken").await;
    stop.send(true).unwrap();
    let r = answered(queued, "the waiting request once the stop begins").await;
    assert_stopping(&r, "the waiting request");
    gate.release_all();
    finish(vec![holder], "the request that held a permit").await;
    assert_eq!(gate.reached.load(Ordering::SeqCst), 1, "the refused request never ran");
    assert_eq!(available().0, 1, "no permit leaked");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_request_after_the_stop_is_refused_although_a_permit_is_free() {
    let (st, stop) = with_stop_signal(open_host());
    let gate = Gate::new();
    gate.release_all();
    let (app, available) = guard(small_app(&gate), &st, limits(4, None), false);
    stop.send(true).unwrap();
    let r = without_waiting(&app, get_req("/a", None), "a request after the stop");
    assert_stopping(&r, "a request after the stop");
    assert_eq!(gate.reached.load(Ordering::SeqCst), 0, "it never ran");
    assert_eq!(available().0, 4, "no permit leaked");
}

#[tokio::test(flavor = "multi_thread")]
async fn the_stop_refuses_waiting_requests_behind_the_anonymous_share_too() {
    let (st, stop) = with_stop_signal(authed());
    let gate = Gate::new();
    let (app, available) = guard(small_app(&gate), &st, limits(2, Some(1)), false);
    let anon = spawn(&app, get_req("/a", None));
    wait_reached(&gate, 1).await;
    let alice = spawn(&app, get_req("/b", Some(&token("alice"))));
    wait_reached(&gate, 2).await;
    let mut bob = spawn(&app, get_req("/c", Some(&token("bob"))));
    assert_still_waiting(&mut bob, "bob with every permit taken").await;
    stop.send(true).unwrap();
    assert_stopping(&answered(bob, "bob once the stop begins").await, "bob");
    let late = without_waiting(&app, get_req("/d", Some(&token("carol"))), "an authenticated latecomer");
    assert_stopping(&late, "an authenticated latecomer");
    let probe = without_waiting(&app, get_req("/healthz", None), "a probe after the stop");
    assert_stopping(&probe, "a probe after the stop, as without a share");
    gate.release_all();
    finish(vec![anon, alice], "the requests that held permits").await;
    assert_eq!(gate.reached.load(Ordering::SeqCst), 2, "no refused request ran");
    assert_eq!(available(), (2, 1), "nothing leaked");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_host_with_the_cap_off_refuses_the_same_way() {
    let (stop, rx) = tokio::sync::watch::channel(false);
    let gate = Gate::new();
    gate.release_all();
    let app = small_app(&gate).layer(axum::middleware::from_fn_with_state(rx, inflight::refuse_while_draining));
    finish(vec![spawn(&app, get_req("/a", None))], "before the stop").await;
    stop.send(true).unwrap();
    let r = without_waiting(&app, get_req("/b", None), "after the stop");
    assert_stopping(&r, "after the stop, cap off");
    assert_eq!(gate.reached.load(Ordering::SeqCst), 1, "only the first ran");
}
