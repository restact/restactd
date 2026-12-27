//! ADR-0175: the blocking-read limiter. A covered read takes a permit before it hops to the blocking
//! pool and the blocking task keeps it until the read ends, so a dropped request cannot start reads
//! faster than they finish. The limiter lives in the parent, above the `Executor` seam, so the
//! process-isolation backend is covered by `scripts/read-limit-test.sh`.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::collections::HashSet;
use std::sync::mpsc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::body::Body;
use axum::http::{header, HeaderMap, Request, StatusCode};
use serde_json::{json, Value};
use tower::ServiceExt;

use crate::app_state::AppState;
use crate::policy::{Policy, Subject};
use crate::read_limiter::{parse_limit, parse_share, ReadLimiter};
use crate::store::{MemStore, Store};
use crate::tests::fault_store_tests::FaultStore;
use crate::wasm_exec::{registrant_principal, DeployOptions, Limits, VerbKind, WasmtimeExecutor};

const SECRET: &[u8] = b"read-limiter-secret";
const PROTOCOL: &str = "2025-11-25";
/// The wait test limiters use: long enough to measure, short enough to keep the suite quick.
const WAIT: Duration = Duration::from_millis(50);

pub(crate) fn mint(sub: &str) -> String {
    crate::auth::mint_hs256(&json!({"sub": sub, "exp": 9_999_999_999u64}), SECRET)
}

/// A host over a recording store, with `doc` and `acl` objects and a deployed `gate:run` verb (owner
/// alice). `authed` configures HS256; otherwise the host is open. The read limiter has `limit` permits
/// and `share` anonymous slots.
pub(crate) fn built(
    authed: bool,
    limit: usize,
    share: Option<usize>,
    wait: Duration,
) -> (Arc<AppState>, Arc<FaultStore>) {
    let store = FaultStore::new(Arc::new(MemStore::new()) as Arc<dyn Store>);
    let exec = WasmtimeExecutor::new(store.clone()).expect("executor");
    let alice = registrant_principal("alice");
    for p in ["acl", "doc"] {
        let attrs = std::collections::BTreeMap::from([
            ("k".to_string(), Value::from("v")),
            ("$policy".to_string(), Value::from(r#"{"read":["public"]}"#)),
        ]);
        exec.object_put(p, &alice, attrs, None).expect("seed object");
    }
    let opts = DeployOptions {
        http: None,
        kind: VerbKind::Action,
        limits: Limits::default(),
        allowed_calls: HashSet::new(),
        source_media_type: "application/wasm".to_string(),
        policy: Policy {
            owner: "alice".into(),
            read: vec![Subject::parse_verb("owner")],
            execute: vec![Subject::parse_verb("readers:acl")],
            write: vec![Subject::parse_verb("owner")],
        },
        grant_compose: false,
        grant_data: false,
        grant_event: false,
        grant_llm: false,
        produces: None,
        description: None,
        requires: Vec::new(),
        schemas: Default::default(),
        runs_as_owner: false,
        invoker_grant: false,
        paused: false,
        deployed_by: None,
        stamp: Default::default(),
    };
    exec.deploy("gate:run", &crate::tests::link_at_deploy_tests::verb_component(""), opts).expect("deploy gate:run");
    // A floor mark is dated in the executor's sequence, so streams number by it too, as a server wires it.
    let bus = exec.event_bus();
    let st = crate::tests::http_tests::mk_state(Arc::new(exec), authed.then(|| SECRET.to_vec()), Default::default());
    let mut st = Arc::try_unwrap(st).unwrap_or_else(|_| panic!("state already shared"));
    st.event_bus = bus;
    st.mcp_enabled = true;
    st.read_limiter = Arc::new(ReadLimiter::new(Some(limit), share, wait));
    (Arc::new(st), store)
}

struct Resp {
    status: StatusCode,
    headers: HeaderMap,
    body: String,
}

impl Resp {
    fn json(&self) -> Value {
        serde_json::from_str(&self.body).unwrap_or(Value::Null)
    }
    fn code(&self) -> String {
        self.json()["restact_code"].as_str().unwrap_or("").to_string()
    }
}

async fn read_resp(resp: axum::response::Response) -> Resp {
    let (status, headers) = (resp.status(), resp.headers().clone());
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    Resp { status, headers, body: String::from_utf8_lossy(&bytes).to_string() }
}

async fn send(st: &Arc<AppState>, method: &str, uri: &str, who: Option<&str>) -> Resp {
    let mut b = Request::builder().method(method).uri(uri).header(header::HOST, "localhost");
    if let Some(w) = who {
        b = b.header(header::AUTHORIZATION, format!("Bearer {}", mint(w)));
    }
    if method == "PUT" {
        b = b.header(header::CONTENT_TYPE, "application/json");
    }
    let body = if method == "PUT" { Body::from(r#"{"k":1}"#) } else { Body::empty() };
    read_resp(crate::build_router(st.clone(), Vec::new()).oneshot(b.body(body).unwrap()).await.unwrap()).await
}

async fn tool(st: &Arc<AppState>, name: &str, arguments: Value) -> Value {
    let body =
        json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": name, "arguments": arguments}});
    let req = Request::builder()
        .method("POST")
        .uri("/mcp")
        .header(header::HOST, "localhost")
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::ACCEPT, "application/json, text/event-stream")
        .header("mcp-protocol-version", PROTOCOL)
        .body(Body::from(serde_json::to_vec(&body).unwrap()))
        .unwrap();
    let r = read_resp(crate::build_router(st.clone(), Vec::new()).oneshot(req).await.unwrap()).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    r.json()
}

/// Take a permit the way a covered read does, as a non-anonymous caller.
async fn hold(st: &Arc<AppState>) -> crate::read_limiter::ReadPermit {
    st.read_limiter.acquire(false, "").await.expect("the test's own permit")
}

fn assert_busy(r: &Resp, elapsed: Duration, what: &str) {
    assert_eq!(r.status, StatusCode::SERVICE_UNAVAILABLE, "{what}: {}", r.body);
    assert_eq!(r.headers.get(header::RETRY_AFTER).map(|v| v.as_bytes()), Some(&b"1"[..]), "{what}: Retry-After");
    assert_eq!(r.code(), "unavailable", "{what}: {}", r.body);
    assert!(elapsed >= WAIT - Duration::from_millis(10), "{what}: refused after {elapsed:?}, before the wait");
}

fn assert_quota(r: &Resp, what: &str) {
    assert_eq!(r.status, StatusCode::TOO_MANY_REQUESTS, "{what}: {}", r.body);
    assert_eq!(r.code(), "quota", "{what}: {}", r.body);
    assert_eq!(r.headers.get(header::RETRY_AFTER).map(|v| v.as_bytes()), Some(&b"1"[..]), "{what}: Retry-After");
}

/// A one-shot park of the next store query, which every collection listing makes.
struct Hold {
    reached: mpsc::Receiver<()>,
    release: mpsc::Sender<()>,
}

fn park_next_query(store: &FaultStore) -> Hold {
    let (reached_tx, reached) = mpsc::channel();
    let (release, release_rx) = mpsc::channel::<()>();
    store.before_query_after(
        0,
        Box::new(move || {
            let _ = reached_tx.send(());
            let _ = release_rx.recv_timeout(Duration::from_secs(30));
        }),
    );
    Hold { reached, release }
}

impl Hold {
    async fn wait_reached(&self) {
        for _ in 0..500 {
            if self.reached.try_recv().is_ok() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("the parked store read was never reached");
    }
    fn release(&self) {
        let _ = self.release.send(());
    }
}

async fn until(what: &str, f: impl Fn() -> bool) {
    for _ in 0..500 {
        if f() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("timed out waiting for {what}");
}

// ---- parse -------------------------------------------------------------------------------------

fn p1_defaults_and_off() {
    assert_eq!(parse_limit(None), Ok(Some(64)));
    assert_eq!(parse_share(None, Some(64)), Ok(Some(32)));
    assert_eq!(parse_share(None, parse_limit(Some("1")).unwrap()), Ok(Some(1)));
    assert_eq!(parse_share(None, parse_limit(Some("7")).unwrap()), Ok(Some(3)));
    assert_eq!(parse_limit(Some("12")), Ok(Some(12)));
    assert_eq!(parse_limit(Some(" 12 ")), Ok(Some(12)), "trimmed like the other limit variables");
    for off in ["off", "0", "000"] {
        assert_eq!(parse_limit(Some(off)), Ok(None), "{off:?}");
        assert_eq!(parse_share(Some(off), Some(64)), Ok(None), "share {off:?}");
    }
    assert_eq!(parse_share(Some("5"), Some(64)), Ok(Some(5)));
    assert_eq!(parse_share(Some("100"), Some(2)), Ok(Some(100)), "a share above the limit is accepted");
}

fn p2_junk_refuses_naming_the_variable_and_the_escaped_value() {
    let junk = ["", " ", "+1", "-1", "64k", "1e3", "OFF", "18446744073709551616", "2305843009213693952", "\u{1b}[31m"];
    for raw in junk {
        let escaped = crate::egress::escape_field(raw);
        let e = parse_limit(Some(raw)).expect_err(&format!("limit {raw:?} must refuse"));
        assert!(e.contains(&format!("RESTACT_MAX_BLOCKING_READS='{escaped}'")), "{e}");
        assert!(e.ends_with("refusing to start"), "{e}");
        assert!(!e.contains('\u{1b}'), "a control character must be escaped, not echoed: {e:?}");
        let e = parse_share(Some(raw), Some(64)).expect_err(&format!("share {raw:?} must refuse"));
        assert!(e.contains(&format!("RESTACT_MAX_BLOCKING_READS_ANONYMOUS='{escaped}'")), "{e}");
        assert!(e.ends_with("refusing to start"), "{e}");
        assert!(!e.contains('\u{1b}'), "{e:?}");
    }
}

fn p3_share_follows_the_limit_but_is_still_checked() {
    assert_eq!(parse_share(None, None), Ok(None));
    assert_eq!(parse_share(Some("5"), None), Ok(None), "no limit, no share, whatever the variable says");
    let e = parse_share(Some("junk"), None).expect_err("junk refuses even with the limit off");
    assert!(e.contains("RESTACT_MAX_BLOCKING_READS_ANONYMOUS") && e.ends_with("refusing to start"), "{e}");
}

#[test]
fn p1_defaults_off_refuses_follows_cases() {
    crate::tests::test_support::run_cases!(
        p1_defaults_and_off,
        p2_junk_refuses_naming_the_variable_and_the_escaped_value,
        p3_share_follows_the_limit_but_is_still_checked,
    );
}

// ---- the limiter -------------------------------------------------------------------------------

async fn l1_a_full_node_answers_503_after_the_wait() {
    let lim = ReadLimiter::new(Some(1), None, WAIT);
    let _held = lim.acquire(false, "").await.expect("first permit");
    let t = Instant::now();
    let resp = lim.acquire(false, "/act/x").await.err().expect("the node is full");
    let elapsed = t.elapsed();
    assert!(elapsed >= WAIT - Duration::from_millis(10), "refused after {elapsed:?}, before the wait");
    let r = read_resp(resp).await;
    assert_eq!(r.status, StatusCode::SERVICE_UNAVAILABLE, "{}", r.body);
    assert_eq!(r.code(), "unavailable");
    assert_eq!(r.headers.get(header::RETRY_AFTER).map(|v| v.as_bytes()), Some(&b"1"[..]));
    let detail = r.json()["detail"].as_str().unwrap_or("").to_string();
    assert_eq!(detail, "too many reads in progress; retry later");
    assert!(!detail.chars().any(|c| c.is_ascii_digit()), "a refusal names no number: {detail}");
}

async fn l2_a_full_share_refuses_at_once_and_leaves_authenticated_callers_alone() {
    let lim = ReadLimiter::new(Some(2), Some(1), Duration::from_secs(5));
    let _anon = lim.acquire(true, "").await.expect("the share's one slot");
    let t = Instant::now();
    let resp = lim.acquire(true, "").await.err().expect("the share is full");
    assert!(t.elapsed() < Duration::from_secs(1), "an anonymous refusal never waits: {:?}", t.elapsed());
    let r = read_resp(resp).await;
    assert_quota(&r, "share full");
    let detail = r.json()["detail"].as_str().unwrap_or("").to_string();
    assert_eq!(detail, "too many reads from unauthenticated callers are in progress; retry later");
    assert!(lim.acquire(false, "").await.is_ok(), "an authenticated read still gets a permit");
}

async fn l3_an_abandoned_anonymous_wait_returns_its_share_slot() {
    let lim = Arc::new(ReadLimiter::new(Some(1), Some(1), Duration::from_secs(10)));
    let held = lim.acquire(false, "").await.expect("the node's one permit");
    assert_eq!(lim.available(), (0, 1));
    let l2 = lim.clone();
    let waiter = tokio::spawn(async move { l2.acquire(true, "").await.is_ok() });
    until("the waiter to take its share slot", || lim.available() == (0, 0)).await;
    waiter.abort();
    let _ = waiter.await;
    assert_eq!(lim.available(), (0, 1), "the abandoned wait returned its share slot and took no permit");
    drop(held);
    assert_eq!(lim.available(), (1, 1));
}

async fn l4_off_never_refuses() {
    for lim in [ReadLimiter::off(), ReadLimiter::new(None, Some(5), WAIT)] {
        let mut held = Vec::new();
        for i in 0..200 {
            held.push(lim.acquire(i % 2 == 0, "").await.expect("off never refuses"));
        }
    }
}

#[test]
fn l1_a_full_share_abandoned_refuses_cases() {
    crate::tests::test_support::run_isolated_async_cases!(
        unpaused;
        l1_a_full_node_answers_503_after_the_wait,
        l2_a_full_share_refuses_at_once_and_leaves_authenticated_callers_alone,
        l3_an_abandoned_anonymous_wait_returns_its_share_slot,
        l4_off_never_refuses,
    );
}

// ---- the covered surfaces ----------------------------------------------------------------------

/// The request answers 200 with a free permit, then 503 + `Retry-After: 1` after the wait while the
/// test holds the only permit, and 200 again once it is returned.
async fn busy_cell(authed: bool, method: &str, uri: &str, who: Option<&str>, what: &str) {
    let (st, _store) = built(authed, 1, None, WAIT);
    let free = send(&st, method, uri, who).await;
    assert_eq!(free.status, StatusCode::OK, "{what} with a free permit: {}", free.body);
    let held = hold(&st).await;
    let t = Instant::now();
    let r = send(&st, method, uri, who).await;
    let elapsed = t.elapsed();
    assert_eq!(r.status, StatusCode::SERVICE_UNAVAILABLE, "{what}: {}", r.body);
    assert_eq!(r.headers.get(header::RETRY_AFTER).map(|v| v.as_bytes()), Some(&b"1"[..]), "{what}: Retry-After");
    if method != "HEAD" {
        assert_eq!(r.code(), "unavailable", "{what}: {}", r.body);
    }
    assert!(elapsed >= WAIT - Duration::from_millis(10), "{what}: refused after {elapsed:?}, before the wait");
    assert_eq!(st.read_limiter.available().0, 0, "{what}: the refusal took no permit");
    drop(held);
    let after = send(&st, method, uri, who).await;
    assert_eq!(after.status, StatusCode::OK, "{what} once the permit is back: {}", after.body);
}

async fn s1_listing_get() {
    busy_cell(true, "GET", "/act", Some("alice"), "GET /act").await;
}

async fn s2_listing_head() {
    busy_cell(true, "HEAD", "/act", Some("alice"), "HEAD /act").await;
}

async fn s3_meta_facet() {
    busy_cell(true, "GET", "/act/doc?meta=policy", Some("alice"), "?meta=policy").await;
}

async fn s4_discovery() {
    busy_cell(true, "GET", "/.well-known/restact", Some("alice"), "discovery").await;
}

#[test]
fn s1_listing_get_head_facet_cases() {
    crate::tests::test_support::run_isolated_async_cases!(
        unpaused;
        s1_listing_get,
        s2_listing_head,
        s3_meta_facet,
        s4_discovery,
    );
}

async fn s5_openapi() {
    busy_cell(true, "GET", "/openapi.json", Some("alice"), "openapi").await;
}

async fn s6_verb_code_read() {
    busy_cell(true, "GET", "/act/gate:run/code", Some("alice"), ":verb/code").await;
}

async fn s7_verb_policy_read() {
    busy_cell(true, "GET", "/act/gate:run/policy", Some("alice"), ":verb/policy").await;
}

/// The facet tool answers a structured tool error carrying the status and code (MCP has no header).
async fn facet_cell(name: &str, free_key: &str) {
    let (st, _store) = built(false, 1, None, WAIT);
    let v = tool(&st, name, json!({})).await;
    assert!(v["result"]["structuredContent"][free_key].is_array(), "{name} with a free permit: {v}");
    let held = hold(&st).await;
    let t = Instant::now();
    let v = tool(&st, name, json!({})).await;
    assert!(t.elapsed() >= WAIT - Duration::from_millis(10), "{name}: refused before the wait");
    assert_eq!(v["result"]["isError"], json!(true), "{name}: {v}");
    assert_eq!(v["result"]["structuredContent"]["status"], json!(503), "{name}: {v}");
    assert_eq!(v["result"]["structuredContent"]["restact_code"], json!("unavailable"), "{name}: {v}");
    assert_eq!(st.read_limiter.available().0, 0);
    drop(held);
    let v = tool(&st, name, json!({})).await;
    assert!(v["result"]["structuredContent"][free_key].is_array(), "{name} once the permit is back: {v}");
}

async fn s8_facet_list_objects() {
    facet_cell("list_objects", "objects").await;
}

#[test]
fn s5_openapi_code_policy_list_cases() {
    crate::tests::test_support::run_isolated_async_cases!(
        unpaused;
        s5_openapi,
        s6_verb_code_read,
        s7_verb_policy_read,
        s8_facet_list_objects,
    );
}

async fn s9_facet_list_verbs() {
    facet_cell("list_verbs", "verbs").await;
}

async fn s10_uncovered_routes_are_not_held_up() {
    let (st, _store) = built(false, 1, None, WAIT);
    let _held = hold(&st).await;
    let t = Instant::now();
    assert_busy(&send(&st, "GET", "/act", None).await, t.elapsed(), "a listing is the covered control");
    for (method, uri) in [("GET", "/act/doc"), ("GET", "/healthz"), ("GET", "/readyz"), ("PUT", "/act/other")] {
        let t = Instant::now();
        let r = send(&st, method, uri, None).await;
        assert!(r.status.is_success(), "{method} {uri} with the read limiter full: {} {}", r.status, r.body);
        assert!(t.elapsed() < Duration::from_secs(5), "{method} {uri} waited for a read permit");
    }
    let v = tool(&st, "get_object", json!({"path": "doc"})).await;
    assert!(v["result"]["isError"].as_bool() != Some(true), "the facet's get_object keeps its wasm permit: {v}");
    assert_eq!(st.read_limiter.available().0, 0, "nothing above took or returned a read permit");
}

// ---- the SSE subscribe gate --------------------------------------------------------------------

async fn subscribe(st: &Arc<AppState>, uri: &str) -> Resp {
    let req = Request::builder()
        .method("GET")
        .uri(uri)
        .header(header::HOST, "localhost")
        .header(header::ACCEPT, "text/event-stream")
        .body(Body::empty())
        .unwrap();
    let resp = crate::build_router(st.clone(), Vec::new()).oneshot(req).await.unwrap();
    // The stream is never polled: only the subscribe gate's answer matters.
    let (status, headers) = (resp.status(), resp.headers().clone());
    drop(resp);
    Resp { status, headers, body: String::new() }
}

/// The subscribe gate's read of the topic's policy must not run on a runtime worker: on PostgreSQL it
/// parks its thread, so a few concurrent anonymous subscribes would stall every route on the listener.
async fn s11_subscribe_gate_reads_the_store_off_the_runtime_thread() {
    let (st, store) = built(false, 64, None, WAIT);
    store.record_reads();
    let r = subscribe(&st, "/act/doc").await;
    assert_eq!(r.status, StatusCode::OK);
    let rt = std::thread::current().id();
    let reads = store.recorded_reads();
    assert!(
        reads.iter().any(|(op, p, _)| *op == "get_attrs" && p == "doc"),
        "the gate's read of `doc` was not recorded: {reads:?}"
    );
    let on_rt: Vec<_> = reads.iter().filter(|(_, _, t)| *t == rt).map(|(op, p, _)| format!("{op}({p})")).collect();
    assert!(on_rt.is_empty(), "subscribe gate reads ran on the runtime thread: {on_rt:?}");
}

async fn s12_subscribe_answers_503_when_the_read_limiter_is_full() {
    let (st, _store) = built(false, 1, None, WAIT);
    let free = subscribe(&st, "/act/doc").await;
    assert_eq!(free.status, StatusCode::OK, "subscribe with a free permit");
    assert_eq!(st.read_limiter.available().0, 1, "the permit is returned once the gate's read ends");
    let held = hold(&st).await;
    let t = Instant::now();
    let r = subscribe(&st, "/act/doc").await;
    assert_eq!(r.status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(r.headers.get(header::RETRY_AFTER).map(|v| v.as_bytes()), Some(&b"1"[..]), "Retry-After");
    assert!(t.elapsed() >= WAIT - Duration::from_millis(10), "refused after {:?}, before the wait", t.elapsed());
    drop(held);
    assert_eq!(subscribe(&st, "/act/doc").await.status, StatusCode::OK);
}

/// [`subscribe`] as `who`; a refusal's body is read, an opened stream is dropped unread.
async fn subscribe_as(st: &Arc<AppState>, uri: &str, who: Option<&str>) -> Resp {
    let mut b = Request::builder()
        .method("GET")
        .uri(uri)
        .header(header::HOST, "localhost")
        .header(header::ACCEPT, "text/event-stream");
    if let Some(w) = who {
        b = b.header(header::AUTHORIZATION, format!("Bearer {}", mint(w)));
    }
    let resp = crate::build_router(st.clone(), Vec::new()).oneshot(b.body(Body::empty()).unwrap()).await.unwrap();
    if resp.status() == StatusCode::OK {
        let (status, headers) = (resp.status(), resp.headers().clone());
        drop(resp);
        return Resp { status, headers, body: String::new() };
    }
    read_resp(resp).await
}

/// A transport that records, per head read, the thread it ran on and how many node read permits were free.
struct HeadProbe {
    limiter: Arc<ReadLimiter>,
    seen: std::sync::Mutex<Vec<(std::thread::ThreadId, usize)>>,
}

impl HeadProbe {
    fn install(st: &Arc<AppState>) -> Arc<HeadProbe> {
        let probe = Arc::new(HeadProbe { limiter: st.read_limiter.clone(), seen: Default::default() });
        st.event_bus.set_transport(probe.clone());
        probe
    }
    fn seen(&self) -> Vec<(std::thread::ThreadId, usize)> {
        self.seen.lock().unwrap().clone()
    }
}

impl crate::events::EventTransport for HeadProbe {
    fn publish(&self, _t: &str, _n: &str, _d: &str, _p: Option<&crate::policy::PreDeleteRead>) -> u64 {
        0
    }
    fn replay(&self, _t: &str, _a: u64, _e: usize, _b: usize) -> (Vec<crate::events::Event>, bool) {
        (Vec::new(), false)
    }
    fn try_head(&self) -> Option<u64> {
        self.seen.lock().unwrap().push((std::thread::current().id(), self.limiter.available().0));
        Some(0)
    }
    fn deleted_since(&self, _t: &[String], _m: u64) -> Option<Vec<String>> {
        Some(Vec::new())
    }
    fn deleted_after(&self, _t: &str, _s: u64) -> bool {
        false
    }
    fn replay_mark(&self) -> Option<(String, u64)> {
        None
    }
    // A transport names its epoch, as the shared log does, so the floor of a marked object can be read.
    fn epoch(&self) -> Option<String> {
        Some("probe".to_string())
    }
}

/// A head read parks its thread on PostgreSQL, so each runs on the blocking pool while the subscribe holds
/// its read permit: the stream's own head and the `?scope=subtree` stream's.
fn assert_head_reads(probe: &HeadProbe, want: usize, what: &str) {
    let rt = std::thread::current().id();
    let seen = probe.seen();
    assert_eq!(seen.len(), want, "{what}: the transport's head reads were not all seen: {seen:?}");
    assert!(seen.iter().all(|(t, _)| *t != rt), "{what}: a head read ran on the runtime thread: {seen:?}");
    assert!(
        seen.iter().all(|(_, free)| *free == 0),
        "{what}: a head read ran without the subscribe's read permit: {seen:?}"
    );
}

async fn s13_subscribe_head_read_runs_on_the_blocking_pool_under_the_permit() {
    let (st, _store) = built(false, 1, None, WAIT);
    let probe = HeadProbe::install(&st);
    assert_eq!(subscribe(&st, "/act/doc").await.status, StatusCode::OK);
    assert_head_reads(&probe, 1, "object topic");
}

#[test]
fn s11_subscribe_gate_head_cases() {
    crate::tests::test_support::run_isolated_async_cases!(
        unpaused;
        s11_subscribe_gate_reads_the_store_off_the_runtime_thread,
        s13_subscribe_head_read_runs_on_the_blocking_pool_under_the_permit,
    );
}

async fn s14_subtree_subscribe_head_reads_run_on_the_blocking_pool_under_the_permit() {
    let (st, _store) = built(false, 1, None, WAIT);
    let probe = HeadProbe::install(&st);
    assert_eq!(subscribe(&st, "/act/doc?scope=subtree").await.status, StatusCode::OK);
    assert_head_reads(&probe, 2, "subtree scope");
    until("the permit to return", || st.read_limiter.available().0 == 1).await;
}

async fn s15_subtree_subscribe_answers_503_without_a_head_read_when_the_limiter_is_full() {
    let (st, _store) = built(false, 1, None, WAIT);
    let probe = HeadProbe::install(&st);
    let held = hold(&st).await;
    let t = Instant::now();
    let r = subscribe_as(&st, "/act/doc?scope=subtree", None).await;
    assert_busy(&r, t.elapsed(), "a subtree subscribe");
    assert!(probe.seen().is_empty(), "a refused subscribe read the log head: {:?}", probe.seen());
    drop(held);
    assert_eq!(subscribe(&st, "/act/doc?scope=subtree").await.status, StatusCode::OK);
}

#[test]
fn s14_subtree_subscribe_answers_cases() {
    crate::tests::test_support::run_isolated_async_cases!(
        unpaused;
        s14_subtree_subscribe_head_reads_run_on_the_blocking_pool_under_the_permit,
        s15_subtree_subscribe_answers_503_without_a_head_read_when_the_limiter_is_full,
    );
}

async fn s16_host_topic_subscribe_takes_a_read_permit_after_its_auth_check() {
    let (st, _store) = built(true, 1, None, WAIT);
    let free = subscribe_as(&st, "/act/@host/probe", Some("alice")).await;
    assert_eq!(free.status, StatusCode::OK, "a host-topic subscribe with a free permit");
    until("the host-topic subscribe's permit to return", || st.read_limiter.available().0 == 1).await;
    let held = hold(&st).await;
    let t = Instant::now();
    let r = subscribe_as(&st, "/act/@host/probe", Some("alice")).await;
    assert_busy(&r, t.elapsed(), "a host-topic subscribe");
    // The 401 comes first: an unauthenticated caller learns nothing about how busy the node is.
    let anon = subscribe_as(&st, "/act/@host/probe", None).await;
    assert_eq!(anon.status, StatusCode::UNAUTHORIZED, "{}", anon.body);
    assert_eq!(st.read_limiter.available().0, 0, "the refusals took no permit");
    drop(held);
    assert_eq!(st.read_limiter.available().0, 1, "the 401 left no waiter queued for the freed permit");
}

#[test]
fn s9_facet_list_routes_answers_topic_cases() {
    crate::tests::test_support::run_isolated_async_cases!(
        unpaused;
        s9_facet_list_verbs,
        s10_uncovered_routes_are_not_held_up,
        s12_subscribe_answers_503_when_the_read_limiter_is_full,
        s16_host_topic_subscribe_takes_a_read_permit_after_its_auth_check,
    );
}

async fn s17_a_full_anonymous_share_answers_an_event_subscribe_429() {
    let (st, _store) = built(true, 2, Some(1), Duration::from_secs(10));
    let Ok(share) = st.read_limiter.acquire(true, "").await else { panic!("the share's one slot") };
    let t = Instant::now();
    let r = subscribe_as(&st, "/act/doc", None).await;
    assert!(t.elapsed() < Duration::from_secs(5), "refused at once, not after the wait: {:?}", t.elapsed());
    assert_quota(&r, "an anonymous subscribe");
    assert_eq!(
        subscribe_as(&st, "/act/doc", Some("alice")).await.status,
        StatusCode::OK,
        "an authenticated subscribe is spared"
    );
    drop(share);
}

async fn facet_share_cell(name: &str) {
    let (st, _store) = built(true, 2, Some(1), Duration::from_secs(10));
    let Ok(share) = st.read_limiter.acquire(true, "").await else { panic!("the share's one slot") };
    let t = Instant::now();
    let v = tool(&st, name, json!({})).await;
    assert!(t.elapsed() < Duration::from_secs(5), "{name}: refused at once, not after the wait: {:?}", t.elapsed());
    assert_eq!(v["result"]["isError"], json!(true), "{name}: {v}");
    assert_eq!(v["result"]["structuredContent"]["status"], json!(429), "{name}: {v}");
    assert_eq!(v["result"]["structuredContent"]["restact_code"], json!("quota"), "{name}: {v}");
    drop(share);
}

async fn s18_a_full_anonymous_share_answers_facet_list_objects_429() {
    facet_share_cell("list_objects").await;
}

async fn s19_a_full_anonymous_share_answers_facet_list_verbs_429() {
    facet_share_cell("list_verbs").await;
}

// ---- parked reads: a full limiter refuses, a dropped request keeps its permit, a waiter takes nothing ----

async fn d1_a_parked_listing_fills_the_limiter_and_the_data_plane_carries_on() {
    let (st, store) = built(false, 1, None, WAIT);
    let park = park_next_query(&store);
    let st2 = st.clone();
    let parked = tokio::spawn(async move { send(&st2, "GET", "/act", None).await });
    park.wait_reached().await;
    let t = Instant::now();
    let r = send(&st, "GET", "/act", None).await;
    assert_busy(&r, t.elapsed(), "a further listing");
    assert!(send(&st, "PUT", "/act/during", None).await.status.is_success(), "a data-plane PUT completes meanwhile");
    park.release();
    assert_eq!(parked.await.unwrap().status, StatusCode::OK);
}

#[test]
fn s17_a_full_anonymous_share_parked_cases() {
    crate::tests::test_support::run_isolated_async_cases!(
        unpaused;
        s17_a_full_anonymous_share_answers_an_event_subscribe_429,
        s18_a_full_anonymous_share_answers_facet_list_objects_429,
        s19_a_full_anonymous_share_answers_facet_list_verbs_429,
        d1_a_parked_listing_fills_the_limiter_and_the_data_plane_carries_on,
    );
}

async fn d2_a_dropped_request_leaves_its_permit_with_the_running_read() {
    let (st, store) = built(false, 1, None, WAIT);
    let park = park_next_query(&store);
    let st2 = st.clone();
    let task = tokio::spawn(async move { send(&st2, "GET", "/act", None).await });
    park.wait_reached().await;
    task.abort();
    let _ = task.await;
    assert_eq!(st.read_limiter.available().0, 0, "the dropped request's permit stays with its read");
    let t = Instant::now();
    assert_busy(&send(&st, "GET", "/act", None).await, t.elapsed(), "a listing after the drop");
    park.release();
    until("the permit to return", || st.read_limiter.available().0 == 1).await;
    assert_eq!(send(&st, "GET", "/act", None).await.status, StatusCode::OK);
}

async fn d3_a_request_dropped_while_waiting_holds_and_reads_nothing() {
    let (st, store) = built(false, 1, None, Duration::from_secs(10));
    let held = hold(&st).await;
    store.record_reads();
    let st2 = st.clone();
    let waiter = tokio::spawn(async move { send(&st2, "GET", "/act", None).await });
    tokio::time::sleep(Duration::from_millis(200)).await;
    waiter.abort();
    let _ = waiter.await;
    drop(held);
    assert_eq!(st.read_limiter.available().0, 1, "the permit is back in full");
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(st.read_limiter.available().0, 1, "the dropped waiter did not take it afterwards");
    let queries = store.recorded_reads().iter().filter(|(op, _, _)| *op == "query").count();
    assert_eq!(queries, 0, "no listing read was started for the dropped request");
}

// ---- the anonymous share -----------------------------------------------------------------------

async fn a1_a_full_anonymous_share_answers_429_and_spares_authenticated_callers() {
    // A wait far longer than the bound below, so a refusal that waited fails the bound on any loaded machine.
    let (st, store) = built(true, 2, Some(1), Duration::from_secs(10));
    let park = park_next_query(&store);
    let st2 = st.clone();
    let parked = tokio::spawn(async move { send(&st2, "GET", "/act", None).await });
    park.wait_reached().await;
    let t = Instant::now();
    let r = send(&st, "GET", "/act", None).await;
    assert!(t.elapsed() < Duration::from_secs(5), "refused at once, not after the wait: {:?}", t.elapsed());
    assert_quota(&r, "a second anonymous listing");
    assert_eq!(
        send(&st, "GET", "/act", Some("alice")).await.status,
        StatusCode::OK,
        "an authenticated listing still runs"
    );
    park.release();
    assert_eq!(parked.await.unwrap().status, StatusCode::OK);
}

#[test]
fn d2_a_dropped_request_full_cases() {
    crate::tests::test_support::run_isolated_async_cases!(
        unpaused;
        d2_a_dropped_request_leaves_its_permit_with_the_running_read,
        d3_a_request_dropped_while_waiting_holds_and_reads_nothing,
        a1_a_full_anonymous_share_answers_429_and_spares_authenticated_callers,
    );
}

async fn a2_a_dropped_anonymous_request_keeps_its_share_slot_until_the_read_ends() {
    let (st, store) = built(true, 2, Some(1), Duration::from_secs(1));
    let park = park_next_query(&store);
    let st2 = st.clone();
    let task = tokio::spawn(async move { send(&st2, "GET", "/act", None).await });
    park.wait_reached().await;
    task.abort();
    let _ = task.await;
    assert_eq!(st.read_limiter.available(), (1, 0), "the permit and the share slot both stay with the read");
    assert_quota(&send(&st, "GET", "/act", None).await, "an anonymous listing after the drop");
    park.release();
    until("the permit and slot to return", || st.read_limiter.available() == (2, 1)).await;
}

async fn a3_an_open_host_has_no_share() {
    let (st, store) = built(false, 2, Some(1), Duration::from_secs(1));
    let park = park_next_query(&store);
    let st2 = st.clone();
    let parked = tokio::spawn(async move { send(&st2, "GET", "/act", None).await });
    park.wait_reached().await;
    let r = send(&st, "GET", "/act", None).await;
    assert_eq!(r.status, StatusCode::OK, "two anonymous listings proceed on an open host: {}", r.body);
    assert_eq!(st.read_limiter.available(), (1, 1), "the parked read holds a permit and no share slot was taken");
    park.release();
    assert_eq!(parked.await.unwrap().status, StatusCode::OK);
}

// ---- facet cancellation (decision 7) -----------------------------------------------------------
//
// A dropped `POST /mcp` cancels the call's token. A waiter that ignores the token stays queued behind a
// full limiter and takes the next permit that frees, so each cell frees the held permit and checks
// SYNCHRONOUSLY that it came back: a queued waiter would have been handed it already (a semaphore hands
// a released permit to the head of its queue), which leaves `available` at 0.

fn built_with_wasm(wasm_permits: usize) -> (Arc<AppState>, Arc<FaultStore>) {
    let (st, store) = built(false, 1, None, Duration::from_secs(10));
    let mut st = Arc::try_unwrap(st).unwrap_or_else(|_| panic!("state already shared"));
    st.wasm_limiter = Arc::new(tokio::sync::Semaphore::new(wasm_permits));
    (Arc::new(st), store)
}

fn spawn_tool(st: &Arc<AppState>, name: &'static str, arguments: Value) -> tokio::task::JoinHandle<Value> {
    let st = st.clone();
    tokio::spawn(async move { tool(&st, name, arguments).await })
}

async fn cancel(task: tokio::task::JoinHandle<Value>) {
    tokio::time::sleep(Duration::from_millis(200)).await;
    task.abort();
    let _ = task.await;
    tokio::time::sleep(Duration::from_millis(100)).await;
}

fn query_reads(store: &FaultStore) -> usize {
    store.recorded_reads().iter().filter(|(op, _, _)| *op == "query").count()
}

fn doc_reads(store: &FaultStore) -> usize {
    store.recorded_reads().iter().filter(|(op, p, _)| *op == "get_attrs" && p == "doc").count()
}

async fn c1_a_cancelled_list_objects_leaves_the_read_queue_and_reads_nothing() {
    let (st, store) = built(false, 1, None, Duration::from_secs(10));
    let held = hold(&st).await;
    store.record_reads();
    cancel(spawn_tool(&st, "list_objects", json!({}))).await;
    drop(held);
    assert_eq!(st.read_limiter.available().0, 1, "the cancelled call was still queued and took the freed permit");
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(st.read_limiter.available().0, 1);
    assert_eq!(query_reads(&store), 0, "a call cancelled before it held a permit started a listing read");
}

#[test]
fn a2_a_dropped_open_cancelled_cases() {
    crate::tests::test_support::run_isolated_async_cases!(
        unpaused;
        a2_a_dropped_anonymous_request_keeps_its_share_slot_until_the_read_ends,
        a3_an_open_host_has_no_share,
        c1_a_cancelled_list_objects_leaves_the_read_queue_and_reads_nothing,
    );
}

async fn c2_a_cancelled_list_verbs_leaves_the_read_queue() {
    let (st, _store) = built(false, 1, None, Duration::from_secs(10));
    let held = hold(&st).await;
    cancel(spawn_tool(&st, "list_verbs", json!({}))).await;
    drop(held);
    assert_eq!(st.read_limiter.available().0, 1, "the cancelled call was still queued and took the freed permit");
}

async fn c3_a_cancelled_get_object_leaves_the_wasm_queue_and_reads_nothing() {
    let (st, store) = built_with_wasm(1);
    let held = st.wasm_limiter.clone().acquire_owned().await.unwrap();
    store.record_reads();
    cancel(spawn_tool(&st, "get_object", json!({"path": "doc"}))).await;
    drop(held);
    assert_eq!(
        st.wasm_limiter.available_permits(),
        1,
        "the cancelled call was still queued and took the freed wasm permit"
    );
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(st.wasm_limiter.available_permits(), 1);
    assert_eq!(doc_reads(&store), 0, "a call cancelled before it held a permit read the object");
}

/// The control for c3: the same call, uncancelled, takes the freed permit and answers.
async fn c3b_an_uncancelled_get_object_waits_for_the_wasm_permit_and_answers() {
    let (st, store) = built_with_wasm(1);
    let held = st.wasm_limiter.clone().acquire_owned().await.unwrap();
    store.record_reads();
    let task = spawn_tool(&st, "get_object", json!({"path": "doc"}));
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(doc_reads(&store), 0, "the call read before it held a permit");
    drop(held);
    let v = task.await.unwrap();
    assert_ne!(v["result"]["isError"], json!(true), "{v}");
    assert!(doc_reads(&store) >= 1, "the intercept did not see the read");
}

#[test]
fn c2_a_cancelled_object_uncancelled_cases() {
    crate::tests::test_support::run_isolated_async_cases!(
        unpaused;
        c2_a_cancelled_list_verbs_leaves_the_read_queue,
        c3_a_cancelled_get_object_leaves_the_wasm_queue_and_reads_nothing,
        c3b_an_uncancelled_get_object_waits_for_the_wasm_permit_and_answers,
    );
}

async fn c4_a_list_objects_cancelled_after_its_permit_runs_to_the_end() {
    let (st, store) = built(false, 1, None, WAIT);
    let park = park_next_query(&store);
    store.record_reads();
    let task = spawn_tool(&st, "list_objects", json!({}));
    park.wait_reached().await;
    task.abort();
    let _ = task.await;
    assert_eq!(st.read_limiter.available().0, 0, "the cancelled call's permit stays with its running read");
    park.release();
    until("the permit to return", || st.read_limiter.available().0 == 1).await;
    assert_eq!(query_reads(&store), 1, "the read ran once and was not repeated");
}

async fn c5_a_get_object_cancelled_after_its_wasm_permit_runs_to_the_end() {
    let (st, store) = built_with_wasm(1);
    let park = store.park_next_get_attrs("doc");
    store.record_reads();
    let task = spawn_tool(&st, "get_object", json!({"path": "doc"}));
    let p = park.clone();
    assert!(
        tokio::task::spawn_blocking(move || p.wait_reached(Duration::from_secs(5))).await.unwrap(),
        "the read never parked"
    );
    task.abort();
    let _ = task.await;
    assert_eq!(st.wasm_limiter.available_permits(), 0, "the cancelled call's wasm permit stays with its running read");
    park.release();
    until("the wasm permit to return", || st.wasm_limiter.available_permits() == 1).await;
    assert_eq!(doc_reads(&store), 1, "the read ran once and was not repeated");
}

/// `call_action` is never raced, not even at its wasm permit wait: a call dropped while queued stays queued,
/// takes the permit when it frees and runs its invocation to the end. A race would hand the permit back
/// (`available_permits() == 1`) and never reach the parked execute check on `gate:run`.
async fn c6_a_call_action_dropped_while_queued_still_takes_the_permit_and_runs() {
    let (st, store) = built_with_wasm(1);
    let held = st.wasm_limiter.clone().acquire_owned().await.unwrap();
    let park = store.park_next_get_attrs("acl");
    let task = spawn_tool(&st, "call_action", json!({"route": "gate:run"}));
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(!park.wait_reached(Duration::from_millis(0)), "the invocation ran before it held a permit");
    task.abort();
    let _ = task.await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    drop(held);
    assert_eq!(
        st.wasm_limiter.available_permits(),
        0,
        "the dropped call left the wasm queue instead of taking the freed permit"
    );
    let p = park.clone();
    assert!(
        tokio::task::spawn_blocking(move || p.wait_reached(Duration::from_secs(5))).await.unwrap(),
        "the invocation never reached its execute check"
    );
    park.release();
    until("the invocation to finish and the wasm permit to be free", || st.wasm_limiter.available_permits() == 1).await;
    let v = tool(&st, "call_action", json!({"route": "gate:run"})).await;
    assert!(v["result"].is_object(), "the verb answers again after the dropped call: {v}");
}

#[test]
fn c4_a_list_object_invoke_cases() {
    crate::tests::test_support::run_isolated_async_cases!(
        unpaused;
        c4_a_list_objects_cancelled_after_its_permit_runs_to_the_end,
        c5_a_get_object_cancelled_after_its_wasm_permit_runs_to_the_end,
        c6_a_call_action_dropped_while_queued_still_takes_the_permit_and_runs,
    );
}
