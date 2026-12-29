//! restact#1026: one principal cannot hold every `RESTACT_MAX_WASM_INFLIGHT` permit, by invocations, data-plane object reads or writes.
//!
//! The sleepers are `examples/clock-probe-sdk` in its `sleep:<ms>` mode (restact#976): they hold
//! a slot for a known wall time while burning no fuel. Every cell here but the `route_executor_invoke`
//! module goes through the real router; the cap is configured on the state (`with_caps`), not through the environment.
//! The gate sits above the `Executor` seam, so the process-isolation backend is covered by the
//! black-box section of `scripts/quota-test.sh`, not duplicated here.
use crate::app_state::AppState;
use crate::auth::Principal;
use crate::principal_inflight::PrincipalInflight;
use axum::body::Body;
use axum::http::{header, HeaderMap, Request, StatusCode};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tower::ServiceExt;

const SECRET: &[u8] = b"pi-http-secret";
const CLOCK: &str = "examples/clock-probe-sdk/target/wasm32-wasip2/release/clock_probe_sdk.wasm";
const WC: &str = "examples/word-count-sdk/target/wasm32-wasip2/release/word_count_sdk.wasm";
const SUM: &str = "examples/summarize-sdk/target/wasm32-wasip2/release/summarize_sdk.wasm";
/// How long a sleeper holds its slot.
const HOLD_MS: u64 = 2_500;
/// Time for the first sleepers to be admitted and parked.
const SETTLE: Duration = Duration::from_millis(500);

fn read(rel: &str) -> Option<Vec<u8>> {
    let p = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("..").join(rel);
    match std::fs::read(p) {
        Ok(v) => Some(v),
        Err(_) if std::env::var("RESTACT_REQUIRE_SDK").as_deref() == Ok("1") => {
            panic!("RESTACT_REQUIRE_SDK=1 but {rel} is not built")
        }
        Err(_) => {
            crate::tests::require_artifact::missing(crate::tests::require_artifact::Artifact::Demo, rel);
            None
        }
    }
}

macro_rules! need {
    ($rel:expr) => {
        match read($rel) {
            Some(v) => v,
            None => return,
        }
    };
}

fn mint(sub: &str) -> String {
    crate::auth::mint_hs256(&serde_json::json!({"sub": sub, "exp": 9_999_999_999u64}), SECRET)
}

/// A state with the given caps. `authed`: HS256 configured (M3 posture); otherwise an open host.
fn with_caps(authed: bool, cap: Option<u32>, anon: Option<u32>) -> Arc<AppState> {
    let exec = crate::wasm_exec::WasmtimeExecutor::new(Arc::new(crate::store::MemStore::new())).expect("exec");
    let st = crate::tests::http_tests::mk_state(Arc::new(exec), authed.then(|| SECRET.to_vec()), Default::default());
    let mut st = Arc::try_unwrap(st).unwrap_or_else(|_| panic!("state already shared"));
    st.principal_inflight = Arc::new(PrincipalInflight::new(cap, anon));
    Arc::new(st)
}

fn principal(sub: &str) -> Principal {
    Principal { subject: Some(sub.to_string()), ..Principal::default() }
}

struct Resp {
    status: StatusCode,
    headers: HeaderMap,
    body: String,
}

async fn send(st: &Arc<AppState>, method: &str, uri: &str, who: Option<&str>, ct: Option<&str>, body: Vec<u8>) -> Resp {
    let mut b = Request::builder().method(method).uri(uri);
    if let Some(w) = who {
        b = b.header(header::AUTHORIZATION, format!("Bearer {}", mint(w)));
    }
    if let Some(ct) = ct {
        b = b.header(header::CONTENT_TYPE, ct);
    }
    let resp = crate::build_router(st.clone(), Vec::new()).oneshot(b.body(Body::from(body)).unwrap()).await.unwrap();
    let status = resp.status();
    let headers = resp.headers().clone();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    Resp { status, headers, body: String::from_utf8_lossy(&bytes).to_string() }
}

async fn deploy(st: &Arc<AppState>, who: Option<&str>, query: &str, wasm: &[u8]) -> Resp {
    send(st, "POST", &format!("/act/modules?{query}&wall_ms=30000"), who, Some("application/wasm"), wasm.to_vec()).await
}

async fn deploy_ok(st: &Arc<AppState>, who: Option<&str>, query: &str, wasm: &[u8]) {
    let r = deploy(st, who, query, wasm).await;
    assert_eq!(r.status, StatusCode::CREATED, "deploy {query}: {}", r.body);
}

/// Start a call as a task so several can run concurrently.
fn spawn_call(
    st: &Arc<AppState>,
    verb: &str,
    who: Option<&str>,
    input: String,
) -> tokio::task::JoinHandle<(Resp, Duration)> {
    let (st, uri, who) = (st.clone(), format!("/act/{verb}"), who.map(str::to_string));
    tokio::spawn(async move {
        let t = Instant::now();
        let r = send(&st, "POST", &uri, who.as_deref(), None, input.into_bytes()).await;
        (r, t.elapsed())
    })
}

fn assert_quota_429(r: &Resp, what: &str) {
    assert_eq!(r.status, StatusCode::TOO_MANY_REQUESTS, "{what}: {}", r.body);
    assert!(r.body.contains("\"restact_code\":\"quota\""), "{what}: {}", r.body);
    assert_eq!(r.headers.get(header::RETRY_AFTER).map(|v| v.as_bytes()), Some(&b"1"[..]), "{what}: Retry-After");
}

/// Park `n` sleepers (as `who`) on `verb`, wait for them to be admitted, and return the handles.
async fn park(
    st: &Arc<AppState>,
    verb: &str,
    who: Option<&str>,
    n: usize,
) -> Vec<tokio::task::JoinHandle<(Resp, Duration)>> {
    let hs: Vec<_> = (0..n).map(|_| spawn_call(st, verb, who, format!("sleep:{HOLD_MS}"))).collect();
    tokio::time::sleep(SETTLE).await;
    hs
}

async fn finish_ok(hs: Vec<tokio::task::JoinHandle<(Resp, Duration)>>, what: &str) {
    for h in hs {
        let (r, _) = h.await.unwrap();
        assert_eq!(r.status, StatusCode::OK, "{what}: a call under the cap must complete: {}", r.body);
        assert_eq!(r.body, format!("slept:{HOLD_MS}"), "{what}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn third_concurrent_sleeper_is_refused_while_another_principal_runs() {
    let clock = need!(CLOCK);
    let st = with_caps(true, Some(2), Some(2));
    deploy_ok(&st, Some("alice"), "verb=pi:sleep&kind=action&exec=public", &clock).await;

    let held = park(&st, "pi:sleep", Some("alice"), 2).await;

    let t = Instant::now();
    let third = send(&st, "POST", "/act/pi:sleep", Some("alice"), None, b"sleep:10".to_vec()).await;
    assert_quota_429(&third, "alice's third concurrent call");
    assert!(t.elapsed() < Duration::from_secs(1), "the refusal is immediate, not queued: {:?}", t.elapsed());

    let t = Instant::now();
    let bob = send(&st, "POST", "/act/pi:sleep", Some("bob"), None, b"sleep:10".to_vec()).await;
    assert_eq!((bob.status, bob.body.as_str()), (StatusCode::OK, "slept:10"), "bob is not affected by alice's slots");
    assert!(t.elapsed() < Duration::from_secs(1), "bob answers promptly: {:?}", t.elapsed());

    finish_ok(held, "alice's first two").await;
    let after = send(&st, "POST", "/act/pi:sleep", Some("alice"), None, b"sleep:10".to_vec()).await;
    assert_eq!(
        (after.status, after.body.as_str()),
        (StatusCode::OK, "slept:10"),
        "slots are released when the wasm finishes"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn runs_as_owner_counts_the_requester_not_the_owner() {
    let clock = need!(CLOCK);
    let st = with_caps(true, Some(1), Some(1));
    deploy_ok(&st, Some("alice"), "verb=pi:own&kind=action&exec=public&runs_as=owner", &clock).await;

    // Bob holds his single slot in alice's owner-run verb.
    let held = park(&st, "pi:own", Some("bob"), 1).await;
    let again = send(&st, "POST", "/act/pi:own", Some("bob"), None, b"sleep:10".to_vec()).await;
    assert_quota_429(&again, "bob's second concurrent call is charged to bob");
    // Alice (the owner) and carol are untouched: bob's call did not consume the OWNER's slot.
    for who in ["alice", "carol"] {
        let r = send(&st, "POST", "/act/pi:own", Some(who), None, b"sleep:10".to_vec()).await;
        assert_eq!(
            (r.status, r.body.as_str()),
            (StatusCode::OK, "slept:10"),
            "{who} must not be charged for bob's call: {}",
            r.body
        );
    }
    finish_ok(held, "bob's held call").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn anonymous_under_auth_is_limited_by_the_anonymous_cap() {
    let clock = need!(CLOCK);
    // Authenticated cap 1; anonymous cap 2: the anonymous bucket is its own setting.
    let st = with_caps(true, Some(1), Some(2));
    deploy_ok(&st, Some("alice"), "verb=pi:pub&kind=action&exec=public", &clock).await;
    // Precondition: anonymous invocation of the public action works at all.
    let r = send(&st, "POST", "/act/pi:pub", None, None, b"sleep:10".to_vec()).await;
    assert_eq!(
        (r.status, r.body.as_str()),
        (StatusCode::OK, "slept:10"),
        "anonymous may invoke a public action: {}",
        r.body
    );

    let held = park(&st, "pi:pub", None, 2).await;
    let third = send(&st, "POST", "/act/pi:pub", None, None, b"sleep:10".to_vec()).await;
    assert_quota_429(&third, "the third anonymous call (anonymous cap 2)");
    // An authenticated principal still has her own bucket.
    let alice = send(&st, "POST", "/act/pi:pub", Some("alice"), None, b"sleep:10".to_vec()).await;
    assert_eq!(
        alice.status,
        StatusCode::OK,
        "authenticated callers are not charged to the anonymous bucket: {}",
        alice.body
    );
    finish_ok(held, "the two anonymous calls").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn anonymous_cap_is_not_the_per_principal_cap() {
    let clock = need!(CLOCK);
    // Per-principal cap 1 would refuse a second concurrent call if it applied to anonymous callers.
    let st = with_caps(true, Some(1), Some(3));
    deploy_ok(&st, Some("alice"), "verb=pi:pub2&kind=action&exec=public", &clock).await;
    let held = park(&st, "pi:pub2", None, 3).await;
    let fourth = send(&st, "POST", "/act/pi:pub2", None, None, b"sleep:10".to_vec()).await;
    assert_quota_429(&fourth, "the fourth anonymous call (anonymous cap 3)");
    finish_ok(held, "three anonymous calls under an anonymous cap of 3").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn anonymous_on_an_open_host_is_not_capped() {
    let clock = need!(CLOCK);
    let st = with_caps(false, Some(1), Some(1));
    deploy_ok(&st, None, "verb=pi:open&kind=action&exec=public", &clock).await;
    let held = park(&st, "pi:open", None, 3).await;
    let fourth = send(&st, "POST", "/act/pi:open", None, None, b"sleep:10".to_vec()).await;
    assert_eq!(
        (fourth.status, fourth.body.as_str()),
        (StatusCode::OK, "slept:10"),
        "an open host does not cap anonymous callers: {}",
        fourth.body
    );
    finish_ok(held, "anonymous callers on an open host").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_composed_child_takes_no_second_slot() {
    let (wc, sum) = (need!(WC), need!(SUM));
    let st = with_caps(true, Some(1), Some(1));
    deploy_ok(&st, Some("alice"), "verb=wcsdk:count&kind=function", &wc).await;
    deploy_ok(&st, Some("alice"), "verb=ssdk:run&kind=action&exec=public&calls=wcsdk:count", &sum).await;
    // Cap 1: the root takes the one slot; its child must not need another.
    let r = send(&st, "POST", "/act/ssdk:run", Some("alice"), None, b"alpha beta gamma".to_vec()).await;
    assert_eq!((r.status, r.body.trim()), (StatusCode::OK, "words=3"), "depth-2 compose at cap 1: {}", r.body);

    // Pin that the cap is live in this same state, so the success above is not vacuous.
    let held = st
        .principal_inflight
        .try_acquire(&st, &principal("alice"), "pi:q")
        .expect("first slot")
        .expect("alice is capped");
    let refused = send(&st, "POST", "/act/ssdk:run", Some("alice"), None, b"alpha".to_vec()).await;
    assert_quota_429(&refused, "alice holding her only slot");
    drop(held);
    let ok = send(&st, "POST", "/act/ssdk:run", Some("alice"), None, b"alpha".to_vec()).await;
    assert_eq!(ok.status, StatusCode::OK, "released: {}", ok.body);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn data_plane_get_and_write_both_take_a_slot() {
    let st = with_caps(true, Some(1), Some(1));
    let put = send(&st, "PUT", "/act/pi/obj", Some("alice"), Some("application/json"), br#"{"a":1}"#.to_vec()).await;
    assert!(put.status.is_success(), "seed write: {} {}", put.status, put.body);

    let held = st
        .principal_inflight
        .try_acquire(&st, &principal("alice"), "pi:q")
        .expect("first slot")
        .expect("alice is capped");
    // A write can fire a lifecycle hook (guest code), so it needs a slot.
    let blocked =
        send(&st, "PUT", "/act/pi/obj", Some("alice"), Some("application/json"), br#"{"a":2}"#.to_vec()).await;
    assert_quota_429(&blocked, "a data-plane PUT at the cap");
    // A GET holds a wasm permit too, so it is charged like a write.
    let get = send(&st, "GET", "/act/pi/obj", Some("alice"), None, Vec::new()).await;
    assert_quota_429(&get, "a data-plane GET at the cap");
    drop(held);
    let put = send(&st, "PUT", "/act/pi/obj", Some("alice"), Some("application/json"), br#"{"a":3}"#.to_vec()).await;
    assert!(put.status.is_success(), "released: {} {}", put.status, put.body);
    // And the GET itself did not leak a slot: another hold-and-release cycle is still possible.
    let _ = send(&st, "GET", "/act/pi/obj", Some("alice"), None, Vec::new()).await;
    assert_eq!(st.principal_inflight.live_keys(), 0, "a GET leaves no live entry");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn deploy_and_async_start_at_the_cap_are_refused_cleanly() {
    let clock = need!(CLOCK);
    let st = with_caps(true, Some(1), Some(1));
    deploy_ok(&st, Some("alice"), "verb=pi:q&kind=action&exec=public", &clock).await;
    let held = st
        .principal_inflight
        .try_acquire(&st, &principal("alice"), "pi:q")
        .expect("first slot")
        .expect("alice is capped");

    // Upload (compiles and may run the validation guest): 429 quota, not 503.
    let up = deploy(&st, Some("alice"), "verb=pi:q2&kind=action&exec=public", &clock).await;
    assert_quota_429(&up, "a module upload at the cap");

    // respond-async: refused before any operation exists.
    let req = |who: &str| {
        Request::builder()
            .method("POST")
            .uri("/act/pi:q")
            .header("prefer", "respond-async")
            .header(header::AUTHORIZATION, format!("Bearer {}", mint(who)))
            .body(Body::from("sleep:10"))
            .unwrap()
    };
    let resp = crate::build_router(st.clone(), Vec::new()).oneshot(req("alice")).await.unwrap();
    assert_eq!(resp.status(), StatusCode::TOO_MANY_REQUESTS, "async start at the cap");
    let ops = send(&st, "GET", "/operations", Some("alice"), None, Vec::new()).await;
    assert_eq!(ops.status, StatusCode::OK, "the operations list is readable: {}", ops.body);
    assert!(!ops.body.contains("\"op-"), "no operation was registered: {}", ops.body);
    drop(held);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_slot_is_held_until_the_wasm_finishes_even_if_the_client_disconnects() {
    let clock = need!(CLOCK);
    let st = with_caps(true, Some(1), Some(1));
    deploy_ok(&st, Some("alice"), "verb=pi:dc&kind=action&exec=public", &clock).await;

    let h = spawn_call(&st, "pi:dc", Some("alice"), "sleep:1500".to_string());
    tokio::time::sleep(SETTLE).await;
    h.abort(); // the client goes away; the blocking wasm keeps running
    let _ = h.await;

    let r = send(&st, "POST", "/act/pi:dc", Some("alice"), None, b"sleep:10".to_vec()).await;
    assert_quota_429(&r, "alice's slot is still held by the abandoned wasm");

    let deadline = Instant::now() + Duration::from_secs(10);
    let r = loop {
        let r = send(&st, "POST", "/act/pi:dc", Some("alice"), None, b"sleep:10".to_vec()).await;
        if r.status == StatusCode::OK || Instant::now() > deadline {
            break r;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    };
    assert_eq!((r.status, r.body.as_str()), (StatusCode::OK, "slept:10"), "freed once the wasm ended: {}", r.body);
}

async fn send_idem(st: &Arc<AppState>, uri: &str, who: &str, key: &str, body: &str) -> Resp {
    let req = Request::builder()
        .method("POST")
        .uri(uri)
        .header("idempotency-key", key)
        .header(header::AUTHORIZATION, format!("Bearer {}", mint(who)))
        .body(Body::from(body.to_string()))
        .unwrap();
    let resp = crate::build_router(st.clone(), Vec::new()).oneshot(req).await.unwrap();
    let (status, headers) = (resp.status(), resp.headers().clone());
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    Resp { status, headers, body: String::from_utf8_lossy(&bytes).to_string() }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn idempotent_path_refuses_at_the_cap_releases_the_claim_and_replays_a_done_key() {
    let clock = need!(CLOCK);
    let st = with_caps(true, Some(1), Some(1));
    deploy_ok(&st, Some("alice"), "verb=pi:idem&kind=action&exec=public", &clock).await;

    // A completed key, run while below the cap.
    let done = send_idem(&st, "/act/pi:idem", "alice", "k-done", "sleep:10").await;
    assert_eq!((done.status, done.body.as_str()), (StatusCode::OK, "slept:10"), "{}", done.body);

    let held = st.principal_inflight.try_acquire(&st, &principal("alice"), "pi:idem").expect("slot").expect("capped");
    let refused = send_idem(&st, "/act/pi:idem", "alice", "k-new", "sleep:10").await;
    assert_quota_429(&refused, "a keyed POST at the cap");
    assert!(refused.body.contains("\"restact_verb\":\":idem\""), "the 429 names the verb: {}", refused.body);
    // A stored result is replayed even at the cap: replay runs no guest code.
    let replay = send_idem(&st, "/act/pi:idem", "alice", "k-done", "sleep:10").await;
    assert_eq!(
        (replay.status, replay.body.as_str()),
        (StatusCode::OK, "slept:10"),
        "replay at the cap: {}",
        replay.body
    );
    drop(held);

    // The refused key's claim was released: the same key now runs (a leaked claim would be 409).
    let again = send_idem(&st, "/act/pi:idem", "alice", "k-new", "sleep:10").await;
    assert_eq!(
        (again.status, again.body.as_str()),
        (StatusCode::OK, "slept:10"),
        "same key after release: {}",
        again.body
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn validation_writes_at_the_cap_are_429_not_503() {
    let clock = need!(CLOCK);
    let st = with_caps(true, Some(1), Some(1));
    deploy_ok(&st, Some("alice"), "verb=pi:val&kind=action&exec=public", &clock).await;
    let held = st.principal_inflight.try_acquire(&st, &principal("alice"), "pi:val").expect("slot").expect("capped");

    let code = send(&st, "PUT", "/act/pi:val/code", Some("alice"), Some("application/wasm"), clock.clone()).await;
    assert_quota_429(&code, "PUT :verb/code at the cap");
    let rb = send(&st, "POST", "/act/pi:val/rollback", Some("alice"), None, Vec::new()).await;
    assert_quota_429(&rb, "POST :verb/rollback at the cap");
    drop(held);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn data_plane_delete_at_the_cap_is_429() {
    let st = with_caps(true, Some(1), Some(1));
    let put = send(&st, "PUT", "/act/pi/del", Some("alice"), Some("application/json"), br#"{"a":1}"#.to_vec()).await;
    assert!(put.status.is_success(), "seed write: {} {}", put.status, put.body);
    let held = st.principal_inflight.try_acquire(&st, &principal("alice"), "pi/del").expect("slot").expect("capped");
    let del = send(&st, "DELETE", "/act/pi/del", Some("alice"), None, Vec::new()).await;
    assert_quota_429(&del, "a data-plane DELETE at the cap");
    drop(held);
    let del = send(&st, "DELETE", "/act/pi/del", Some("alice"), None, Vec::new()).await;
    assert!(del.status.is_success(), "released: {} {}", del.status, del.body);
}

/// Embedder routes run guest code through `RouteExecutor`, so its methods take the same permit and
/// per-principal slot as a built-in request, billed to the requester (ADR-0144 D1, D6).
mod route_executor_invoke {
    use super::*;
    use crate::wasm_exec::VerbKind;

    fn exec(st: &Arc<AppState>, requester: Principal) -> crate::RouteExecutor {
        crate::RouteExecutor::new(st, requester)
    }

    /// A call from `requester`, running as `runs_as`, on the quick word-count function.
    fn count(st: &Arc<AppState>, requester: Principal, runs_as: &str) -> Result<Vec<u8>, crate::InvocationError> {
        exec(st, requester).invoke("wcsdk:count", Some(VerbKind::Function), &principal(runs_as), b"alpha beta".to_vec())
    }

    fn sleeper(
        st: &Arc<AppState>,
        requester: Principal,
        runs_as: &str,
    ) -> tokio::task::JoinHandle<Result<Vec<u8>, crate::InvocationError>> {
        let (st, runs_as) = (st.clone(), runs_as.to_string());
        tokio::task::spawn_blocking(move || {
            exec(&st, requester).invoke(
                "pi:sleep",
                Some(VerbKind::Action),
                &principal(&runs_as),
                format!("sleep:{HOLD_MS}").into_bytes(),
            )
        })
    }

    fn code(r: Result<Vec<u8>, crate::InvocationError>, what: &str) -> String {
        match r {
            Err(e) => e.code,
            Ok(_) => panic!("{what}: expected a refusal"),
        }
    }

    async fn blocking<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> T {
        tokio::task::spawn_blocking(f).await.unwrap()
    }

    fn with_global(st: Arc<AppState>, n: usize) -> Arc<AppState> {
        let mut st = Arc::try_unwrap(st).unwrap_or_else(|_| panic!("shared"));
        st.wasm_limiter = Arc::new(tokio::sync::Semaphore::new(n));
        Arc::new(st)
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn the_permit_and_slot_are_held_while_the_verb_runs() {
        let clock = need!(CLOCK);
        let st = with_global(with_caps(true, Some(1), Some(1)), 4);
        deploy_ok(&st, Some("alice"), "verb=pi:sleep&kind=action&exec=public", &clock).await;

        let h = sleeper(&st, principal("alice"), "alice");
        tokio::time::sleep(SETTLE).await;
        assert_eq!(st.wasm_limiter.available_permits(), 3, "the embedder call holds a global permit");
        assert_eq!(st.principal_inflight.live_keys(), 1, "the embedder call holds a slot");
        let builtin = send(&st, "POST", "/act/pi:sleep", Some("alice"), None, b"sleep:10".to_vec()).await;
        assert_quota_429(&builtin, "a built-in call by the same principal while the embedder call runs");

        assert!(h.await.unwrap().is_ok());
        assert_eq!(st.wasm_limiter.available_permits(), 4, "the permit is released");
        assert_eq!(st.principal_inflight.live_keys(), 0, "the slot is released");
        let after = send(&st, "POST", "/act/pi:sleep", Some("alice"), None, b"sleep:10".to_vec()).await;
        assert_eq!(after.status, StatusCode::OK, "{}", after.body);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_requester_at_its_cap_is_refused_quota_at_once_and_others_are_not() {
        let wc = need!(WC);
        let st = with_caps(true, Some(1), Some(1));
        deploy_ok(&st, Some("alice"), "verb=wcsdk:count&kind=function&exec=public", &wc).await;
        let held = st.principal_inflight.try_acquire(&st, &principal("alice"), "x").expect("slot").expect("capped");
        let t = Instant::now();
        let s = st.clone();
        let r = blocking(move || count(&s, principal("alice"), "alice")).await;
        assert_eq!(code(r, "alice at her cap"), "quota");
        assert!(t.elapsed() < Duration::from_secs(1), "refused without queueing: {:?}", t.elapsed());
        let s = st.clone();
        assert!(blocking(move || count(&s, principal("bob"), "bob")).await.is_ok(), "another requester is unaffected");
        drop(held);
        let s = st.clone();
        assert!(blocking(move || count(&s, principal("alice"), "alice")).await.is_ok());
        assert_eq!(st.principal_inflight.live_keys(), 0);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_saturated_host_is_unavailable_and_the_slot_is_given_back() {
        let wc = need!(WC);
        let st = with_global(with_caps(true, Some(1), Some(1)), 1);
        deploy_ok(&st, Some("alice"), "verb=wcsdk:count&kind=function&exec=public", &wc).await;
        let held = st.wasm_limiter.clone().try_acquire_owned().expect("the one permit");
        let s = st.clone();
        let r = blocking(move || {
            exec(&s, principal("alice")).invoke(
                "wcsdk:count",
                Some(VerbKind::Function),
                &principal("alice"),
                b"a".to_vec(),
            )
        })
        .await;
        match r {
            Err(e) => assert_eq!(
                (e.code.as_str(), e.message.as_str()),
                ("unavailable", crate::http_util::WASM_SATURATED_DETAIL)
            ),
            Ok(_) => panic!("expected a refusal"),
        }
        assert_eq!(st.principal_inflight.live_keys(), 0, "the slot is released on the global refusal");
        drop(held);
        let s = st.clone();
        assert!(blocking(move || count(&s, principal("alice"), "alice")).await.is_ok(), "released");
        assert_eq!(st.wasm_limiter.available_permits(), 1);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_call_waits_for_a_permit_freed_within_the_bound() {
        let wc = need!(WC);
        let st = with_global(with_caps(true, Some(1), Some(1)), 1);
        deploy_ok(&st, Some("alice"), "verb=wcsdk:count&kind=function&exec=public", &wc).await;
        let held = st.wasm_limiter.clone().try_acquire_owned().expect("the one permit");
        let s = st.clone();
        let t = Instant::now();
        let h = tokio::task::spawn_blocking(move || count(&s, principal("alice"), "alice"));
        tokio::time::sleep(Duration::from_millis(300)).await;
        drop(held);
        let r = h.await.unwrap();
        let took = t.elapsed();
        assert!(r.is_ok(), "{r:?}");
        assert!(took >= Duration::from_millis(300) && took < Duration::from_secs(4), "waited for the permit: {took:?}");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn the_slot_is_billed_to_the_requester_not_the_identity_it_runs_as() {
        let clock = need!(CLOCK);
        let st = with_caps(true, Some(1), Some(1));
        deploy_ok(&st, Some("alice"), "verb=pi:sleep&kind=action&exec=public", &clock).await;

        // An anonymous request whose route runs the verb as alice parks in the anonymous bucket.
        let h = sleeper(&st, Principal::anonymous(), "alice");
        tokio::time::sleep(SETTLE).await;
        let s = st.clone();
        let again = blocking(move || {
            exec(&s, Principal::anonymous()).invoke(
                "pi:sleep",
                Some(VerbKind::Action),
                &principal("alice"),
                b"sleep:10".to_vec(),
            )
        })
        .await;
        assert_eq!(code(again, "a second anonymous request"), "quota");
        let alice = send(&st, "POST", "/act/pi:sleep", Some("alice"), None, b"sleep:10".to_vec()).await;
        assert_eq!(
            (alice.status, alice.body.as_str()),
            (StatusCode::OK, "slept:10"),
            "alice's own slots are untouched: {}",
            alice.body
        );
        assert!(h.await.unwrap().is_ok());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn object_writes_take_the_same_bounds() {
        let st = with_global(with_caps(true, Some(1), Some(1)), 1);
        let attrs = || std::collections::BTreeMap::from([("n".to_string(), serde_json::json!("v"))]);
        let held = st.principal_inflight.try_acquire(&st, &principal("alice"), "x").expect("slot").expect("capped");
        let s = st.clone();
        let r = blocking(move || exec(&s, principal("alice")).object_put("pi/w", &principal("alice"), attrs())).await;
        assert_eq!(r.unwrap_err().code, "quota", "object_put at the slot cap");
        let s = st.clone();
        let r = blocking(move || {
            exec(&s, principal("alice")).object_put_blob("pi/b", &principal("alice"), "text/plain", b"x".to_vec())
        })
        .await;
        assert_eq!(r.unwrap_err().code, "quota", "object_put_blob at the slot cap");
        drop(held);

        let permit = st.wasm_limiter.clone().try_acquire_owned().expect("the one permit");
        let s = st.clone();
        let r = blocking(move || exec(&s, principal("alice")).object_put("pi/w", &principal("alice"), attrs())).await;
        assert_eq!(r.unwrap_err().code, "unavailable", "object_put on a saturated host");
        assert_eq!(st.principal_inflight.live_keys(), 0);
        drop(permit);

        let s = st.clone();
        let r = blocking(move || exec(&s, principal("alice")).object_put("pi/w", &principal("alice"), attrs())).await;
        assert!(r.is_ok(), "{r:?}");
        assert_eq!(st.wasm_limiter.available_permits(), 1);
        assert_eq!(st.principal_inflight.live_keys(), 0);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_registered_route_is_bounded_through_the_router() {
        let wc = need!(WC);
        let st = with_caps(true, Some(1), Some(1));
        deploy_ok(&st, Some("alice"), "verb=wcsdk:count&kind=function&exec=public", &wc).await;
        let handler: crate::RouteHandler = Arc::new(|rc: crate::RouteContext| {
            let who = rc.principal.clone();
            match rc.exec.invoke("wcsdk:count", Some(VerbKind::Function), &who, b"a b".to_vec()) {
                Ok(_) => Ok(crate::RouteResponse::json(b"{}".to_vec())),
                Err(e) if e.code == "quota" => Err(crate::RouteError::new(429, e.message)),
                Err(e) => Err(crate::RouteError::new(500, e.message)),
            }
        });
        let mut hb = crate::HostBuilder::new().register_route("POST", "/pi-route", handler);
        let app = crate::build_router_with(st.clone(), hb.take_routes());
        let call = |app: axum::Router| async move {
            let req = Request::builder()
                .method("POST")
                .uri("/pi-route")
                .header(header::AUTHORIZATION, format!("Bearer {}", mint("alice")))
                .body(Body::empty())
                .unwrap();
            app.oneshot(req).await.unwrap().status()
        };
        assert_eq!(call(app.clone()).await, StatusCode::OK, "control");
        let held = st.principal_inflight.try_acquire(&st, &principal("alice"), "x").expect("slot").expect("capped");
        assert_eq!(call(app.clone()).await, StatusCode::TOO_MANY_REQUESTS, "the route at alice's cap");
        drop(held);
        assert_eq!(call(app).await, StatusCode::OK, "released");
    }
}
