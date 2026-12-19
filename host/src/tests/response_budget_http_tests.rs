//! The per-node response budget through the real router.
//!
//! The budget is configured on the state (the `with_caps` pattern of `principal_inflight_http_tests`),
//! not through the environment. "Held" bytes are a `Charge` the test keeps to stand in for other
//! responses a slow client has not read. The layer sits above the `Executor` seam, so the process
//! isolation backend is covered by `scripts/response-budget-test.sh`.
use crate::app_state::AppState;
use crate::body_budget::BodyBudget;
use crate::response_budget::{Charge, ResponseBudget};
use crate::store::Store;
use axum::body::{Body, Bytes};
use axum::http::{header, HeaderMap, Request, StatusCode};
use http_body_util::BodyExt;
use std::sync::Arc;
use std::time::Duration;
use tower::ServiceExt;

const KIB: usize = 1024;
const CAP: usize = 256 * KIB;

fn state_on(store: Arc<dyn Store>, cap: Option<usize>) -> Arc<AppState> {
    let exec = crate::wasm_exec::WasmtimeExecutor::new(store).expect("exec");
    exec.register_native_verb("rb/{id}:big", native_big_spec(), Arc::new(|_| Ok(vec![b'z'; 200 * KIB])));
    let st = crate::tests::http_tests::mk_state(Arc::new(exec), None, Default::default());
    let mut st = Arc::try_unwrap(st).unwrap_or_else(|_| panic!("state already shared"));
    st.response_budget = cap.map(|c| Arc::new(ResponseBudget::new(c)));
    st.body_budget = Some(Arc::new(BodyBudget::new(8 * 1024 * KIB)));
    Arc::new(st)
}

fn native_big_spec() -> crate::wasm_exec::NativeVerbSpec {
    let mut policy = crate::policy::Policy::default_for("anonymous");
    policy.write = vec![crate::policy::Subject::Public];
    crate::wasm_exec::NativeVerbSpec::new(crate::wasm_exec::VerbKind::Action, policy)
}

fn state(cap: Option<usize>) -> Arc<AppState> {
    state_on(Arc::new(crate::store::MemStore::new()), cap)
}

fn budget(st: &Arc<AppState>) -> Arc<ResponseBudget> {
    st.response_budget.clone().expect("a budget is configured")
}

fn fill(b: &Arc<ResponseBudget>) -> Charge {
    b.try_charge(b.cap_bytes()).expect("the budget starts empty")
}

struct Resp {
    status: StatusCode,
    headers: HeaderMap,
    body: Bytes,
}

impl Resp {
    fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }
}

async fn collect(resp: axum::response::Response) -> Resp {
    let (status, headers) = (resp.status(), resp.headers().clone());
    let body = axum::body::to_bytes(resp.into_body(), usize::MAX).await.expect("response body");
    Resp { status, headers, body }
}

async fn call(st: &Arc<AppState>, req: Request<Body>) -> axum::response::Response {
    crate::build_router(st.clone(), Vec::new()).oneshot(req).await.expect("router")
}

fn req(method: &str, uri: &str, ct: Option<&str>, body: Vec<u8>) -> Request<Body> {
    let mut b = Request::builder().method(method).uri(uri);
    if let Some(ct) = ct {
        b = b.header(header::CONTENT_TYPE, ct);
    }
    b.body(Body::from(body)).expect("request")
}

fn get(uri: &str) -> Request<Body> {
    req("GET", uri, None, Vec::new())
}

/// A JSON object whose one string member makes the whole body `n` bytes.
fn json_of(n: usize) -> Vec<u8> {
    let mut v = br#"{"a":""#.to_vec();
    v.extend(std::iter::repeat_n(b'x', n.saturating_sub(8)));
    v.extend_from_slice(br#""}"#);
    v
}

async fn put_ok(st: &Arc<AppState>, uri: &str, ct: &str, body: Vec<u8>) {
    let r = collect(call(st, req("PUT", uri, Some(ct), body)).await).await;
    assert!(r.status.is_success(), "seed {uri}: {} {}", r.status, r.text());
}

fn assert_unavailable(r: &Resp, what: &str) {
    assert_eq!(r.status, StatusCode::SERVICE_UNAVAILABLE, "{what}: {}", r.text());
    assert!(r.text().contains("\"restact_code\":\"unavailable\""), "{what}: {}", r.text());
    assert_eq!(
        r.headers
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .map(|s| s.starts_with("application/problem+json")),
        Some(true),
        "{what}: content type"
    );
    assert_eq!(r.headers.get(header::RETRY_AFTER).map(|v| v.as_bytes()), Some(&b"1"[..]), "{what}: Retry-After");
}

/// The response's own handles drop a moment after the body is collected.
async fn settled(b: &Arc<ResponseBudget>, want: usize) -> usize {
    for _ in 0..100 {
        if b.used_bytes() == want {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    b.used_bytes()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_large_object_get_at_a_full_budget_is_503_and_takes_nothing() {
    let st = state(Some(CAP));
    put_ok(&st, "/act/rb-obj", "application/json", json_of(200 * KIB)).await;
    let b = budget(&st);
    let _held = fill(&b);
    let r = collect(call(&st, get("/act/rb-obj")).await).await;
    assert_unavailable(&r, "a 200 KiB object with the budget full");
    assert_eq!(b.used_bytes(), CAP, "the refused response took nothing");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_response_with_room_is_charged_until_its_body_is_read_and_dropped() {
    let st = state(Some(CAP));
    put_ok(&st, "/act/rb-blob", "application/octet-stream", vec![b'b'; 200 * KIB]).await;
    let b = budget(&st);
    let resp = call(&st, get("/act/rb-blob")).await;
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(
        resp.headers().get(header::CONTENT_LENGTH).map(|v| v.as_bytes()),
        Some(&b"204800"[..]),
        "the exact length survives the wrapper"
    );
    assert!(b.used_bytes() >= 200 * KIB, "charged while the body is unpolled (used {})", b.used_bytes());
    let r = collect(resp).await;
    assert_eq!(r.body.len(), 200 * KIB);
    drop(r);
    assert_eq!(settled(&b, 0).await, 0, "the charge is returned once the bytes are dropped");
}

#[tokio::test(flavor = "multi_thread")]
async fn small_responses_and_problems_flow_at_a_full_budget() {
    let st = state(Some(CAP));
    put_ok(&st, "/act/rb-small", "application/json", json_of(KIB)).await;
    let b = budget(&st);
    let _held = fill(&b);
    let small = collect(call(&st, get("/act/rb-small")).await).await;
    assert_eq!(small.status, StatusCode::OK, "a 1 KiB object is exempt: {}", small.text());
    let health = collect(call(&st, get("/healthz")).await).await;
    assert_eq!(health.status, StatusCode::OK, "/healthz is exempt");
    let absent = collect(call(&st, get("/act/rb-absent")).await).await;
    assert_eq!(
        absent.status,
        StatusCode::NOT_FOUND,
        "an absent object is a small problem, not a 503: {}",
        absent.text()
    );
    assert_eq!(b.used_bytes(), CAP, "none of them was charged");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_head_is_never_charged() {
    let st = state(Some(CAP));
    put_ok(&st, "/act/rb-blob", "application/octet-stream", vec![b'b'; 200 * KIB]).await;
    let b = budget(&st);
    let _held = fill(&b);
    let r = collect(call(&st, req("HEAD", "/act/rb-blob", None, Vec::new())).await).await;
    assert_eq!(r.status, StatusCode::OK, "a HEAD at a full budget is served");
    assert_eq!(r.headers.get(header::CONTENT_LENGTH).map(|v| v.as_bytes()), Some(&b"204800"[..]));
    assert_eq!(b.used_bytes(), CAP, "nothing was charged");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_not_modified_is_never_charged() {
    let st = state(Some(CAP));
    put_ok(&st, "/act/rb-blob", "application/octet-stream", vec![b'b'; 200 * KIB]).await;
    let b = budget(&st);
    let first = call(&st, get("/act/rb-blob")).await;
    let etag = first.headers().get(header::ETAG).expect("a blob GET carries an ETag").clone();
    drop(collect(first).await);
    assert_eq!(settled(&b, 0).await, 0);
    let _held = fill(&b);
    let rq = Request::builder()
        .method("GET")
        .uri("/act/rb-blob")
        .header(header::IF_NONE_MATCH, etag)
        .body(Body::empty())
        .expect("request");
    let r = collect(call(&st, rq).await).await;
    assert_eq!(r.status, StatusCode::NOT_MODIFIED);
    assert_eq!(b.used_bytes(), CAP, "nothing was charged");
}

/// A POST of 1 KiB to an action that answers 200 KiB, held at a full budget.
async fn held_post(st: &Arc<AppState>) -> tokio::task::JoinHandle<Resp> {
    let (st2, rq) = (st.clone(), req("POST", "/act/rb/1:big", Some("text/plain"), vec![b'q'; KIB]));
    tokio::spawn(async move { collect(call(&st2, rq).await).await })
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_unsafe_request_whose_response_does_not_fit_waits_for_room() {
    let st = state(Some(CAP));
    let b = budget(&st);
    let ok = collect(call(&st, req("POST", "/act/rb/1:big", Some("text/plain"), vec![b'q'; KIB])).await).await;
    assert_eq!(ok.status, StatusCode::OK, "the action answers 200 KiB with room: {}", ok.text().len());
    assert_eq!(ok.body.len(), 200 * KIB);
    drop(ok);
    assert_eq!(settled(&b, 0).await, 0);

    let held = fill(&b);
    let mut post = held_post(&st).await;
    let early = tokio::time::timeout(Duration::from_millis(300), &mut post).await;
    assert!(early.is_err(), "a POST must wait, not be answered or refused, while the budget is full");
    drop(held);
    let r = tokio::time::timeout(Duration::from_secs(5), post)
        .await
        .expect("it completes once there is room")
        .expect("join");
    assert_eq!(r.status, StatusCode::OK, "{}", r.text().len());
    assert_eq!(r.body.len(), 200 * KIB, "the full body");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_waiting_response_holds_no_request_body_charge() {
    let st = state(Some(CAP));
    let b = budget(&st);
    let held = fill(&b);
    let post = held_post(&st).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(!post.is_finished(), "the POST is waiting (the intercept fired)");
    let body_budget = st.body_budget.clone().expect("request budget");
    assert_eq!(body_budget.used(), 0, "the request body's charge is returned before the response waits");
    drop(held);
    let _ = tokio::time::timeout(Duration::from_secs(5), post).await.expect("completes").expect("join");
}

fn sse_req(after: u64) -> Request<Body> {
    Request::builder()
        .method("GET")
        .uri("/act/rb-sse")
        .header(header::ACCEPT, "text/event-stream")
        .header("last-event-id", after.to_string())
        .body(Body::empty())
        .expect("request")
}

fn event_data(kib: usize) -> String {
    format!("{{\"d\":\"{}\"}}", "e".repeat(kib * KIB - 8))
}

async fn next_frame(body: &mut Body) -> String {
    let f = tokio::time::timeout(Duration::from_secs(5), body.frame())
        .await
        .expect("a frame within 5 s")
        .expect("a frame")
        .expect("ok");
    String::from_utf8_lossy(f.into_data().expect("data frame").as_ref()).into_owned()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_sse_replay_is_charged_at_subscribe_and_returned_as_frames_are_formatted() {
    let st = state(Some(CAP));
    put_ok(&st, "/act/rb-sse", "application/json", br#"{"k":"v"}"#.to_vec()).await;
    let b = budget(&st);
    let mut first_seq = 0;
    for i in 0..4 {
        let ev = st.event_bus.publish("rb-sse", "say", &event_data(50));
        if i == 0 {
            first_seq = ev.seq;
        }
    }
    let after = first_seq - 1;

    let permits = st.sse_limiter.available_permits();
    let held = fill(&b);
    let refused = collect(call(&st, sse_req(after)).await).await;
    assert_unavailable(&refused, "a replay of 204 KiB with the budget full");
    assert_eq!(st.sse_limiter.available_permits(), permits, "the refused subscribe holds no stream slot");
    drop(held);
    assert_eq!(b.used_bytes(), 0);

    let resp = call(&st, sse_req(after)).await;
    assert_eq!(resp.status(), StatusCode::OK, "with room the subscribe is served");
    let at_start = b.used_bytes();
    assert!(at_start >= 204 * KIB, "the replay is charged at subscribe (used {at_start})");
    let mut body = resp.into_body();
    let mut seen = 0;
    let mut first_read = None;
    while seen < 4 {
        let frame = next_frame(&mut body).await;
        seen += frame.matches("event: say").count();
        first_read.get_or_insert_with(|| b.used_bytes());
    }
    assert!(first_read.expect("a frame was read") < at_start, "the charge falls as frames are formatted");
    assert_eq!(settled(&b, 0).await, 0, "a fully read replay holds nothing");

    st.event_bus.publish("rb-sse", "say", &event_data(50));
    let live = next_frame(&mut body).await;
    assert!(live.contains("event: say"), "a live event arrives: {live:?}");
    assert_eq!(settled(&b, 0).await, 0, "live frames are not charged");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_sse_replay_larger_than_the_budget_runs_alone_in_an_empty_budget_and_is_refused_in_a_used_one() {
    let st = state(Some(CAP));
    put_ok(&st, "/act/rb-sse", "application/json", br#"{"k":"v"}"#.to_vec()).await;
    let b = budget(&st);
    let mut first_seq = 0;
    for i in 0..6 {
        let ev = st.event_bus.publish("rb-sse", "say", &event_data(60));
        if i == 0 {
            first_seq = ev.seq;
        }
    }
    let after = first_seq - 1;

    let some = b.try_charge(KIB).expect("one KiB in use");
    let refused = collect(call(&st, sse_req(after)).await).await;
    assert_unavailable(&refused, "a 360 KiB replay against a 256 KiB budget that is not empty");
    drop(some);

    let resp = call(&st, sse_req(after)).await;
    assert_eq!(resp.status(), StatusCode::OK, "a replay larger than the budget runs alone in an empty one");
    let mut body = resp.into_body();
    let mut seen = next_frame(&mut body).await.matches("event: say").count();
    assert_eq!(b.used_bytes(), CAP, "an oversize replay holds the whole budget while what is left exceeds it");
    seen += next_frame(&mut body).await.matches("event: say").count();
    assert_eq!(b.used_bytes(), 244 * KIB, "the shares match the four 61 KiB events still unformatted");
    while seen < 6 {
        seen += next_frame(&mut body).await.matches("event: say").count();
    }
    assert_eq!(settled(&b, 0).await, 0, "the whole replay returned its charge");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_head_event_stream_request_is_never_charged_or_refused() {
    let st = state(Some(CAP));
    put_ok(&st, "/act/rb-sse", "application/json", br#"{"k":"v"}"#.to_vec()).await;
    let b = budget(&st);
    let first = st.event_bus.publish("rb-sse", "say", &event_data(50));
    let held = fill(&b);
    let mut req = sse_req(first.seq - 1);
    *req.method_mut() = axum::http::Method::HEAD;
    let r = call(&st, req).await;
    assert_eq!(r.status(), StatusCode::OK, "a HEAD takes no replay charge and is served");
    drop(r);
    assert_eq!(b.used_bytes(), CAP, "only the test's own fill is held");
    drop(held);
}

#[tokio::test(flavor = "multi_thread")]
async fn without_a_budget_nothing_is_refused() {
    let st = state(None);
    put_ok(&st, "/act/rb-obj", "application/json", json_of(200 * KIB)).await;
    let r = collect(call(&st, get("/act/rb-obj")).await).await;
    assert_eq!(r.status, StatusCode::OK, "no budget, no refusal");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_large_blob_on_the_fs_store_is_charged_like_any_other() {
    let dir = tempfile::tempdir().expect("tempdir");
    let store: Arc<dyn Store> =
        Arc::new(crate::store::FsStore::open_with_object_cap(dir.path(), None).expect("open FsStore"));
    let st = state_on(store, Some(CAP));
    let payload: Vec<u8> = (0..200 * KIB).map(|i| (i % 251) as u8).collect();
    put_ok(&st, "/act/rb-blob", "application/octet-stream", payload.clone()).await;
    let b = budget(&st);
    let held = fill(&b);
    let r = collect(call(&st, get("/act/rb-blob")).await).await;
    assert_unavailable(&r, "a 200 KiB blob on Fs with the budget full");
    drop(held);
    let r = collect(call(&st, get("/act/rb-blob")).await).await;
    assert_eq!(r.status, StatusCode::OK);
    assert_eq!(r.body.as_ref(), payload.as_slice(), "the exact bytes");
}

#[cfg(feature = "postgres")]
#[tokio::test(flavor = "multi_thread")]
async fn pg_a_large_blob_is_charged_like_any_other() {
    let Some(url) = std::env::var("RESTACT_DATABASE_URL").ok().filter(|s| !s.is_empty()) else {
        assert!(
            std::env::var("RESTACT_TEST_REQUIRE_PG").is_err(),
            "RESTACT_TEST_REQUIRE_PG is set but RESTACT_DATABASE_URL is not"
        );
        eprintln!("SKIP postgres leg of response_budget_http_tests: RESTACT_DATABASE_URL unset");
        return;
    };
    let backend = crate::pg::test_support::backend(&url).expect("connect the PostgreSQL test backend");
    let store: Arc<dyn Store> = Arc::new(crate::pg::PgStore::from_backend_with_object_cap(backend, None));
    let st = state_on(store, Some(CAP));
    let payload: Vec<u8> = (0..200 * KIB).map(|i| (i % 251) as u8).collect();
    put_ok(&st, "/act/rb-blob-pg", "application/octet-stream", payload.clone()).await;
    let b = budget(&st);
    let held = fill(&b);
    let r = collect(call(&st, get("/act/rb-blob-pg")).await).await;
    assert_unavailable(&r, "a 200 KiB blob on PostgreSQL with the budget full");
    drop(held);
    let r = collect(call(&st, get("/act/rb-blob-pg")).await).await;
    assert_eq!(r.status, StatusCode::OK);
    assert_eq!(r.body.as_ref(), payload.as_slice(), "the exact bytes");
}

#[cfg(debug_assertions)]
#[tokio::test(flavor = "multi_thread")]
#[should_panic(expected = "classified for the response budget")]
async fn an_unclassified_streamed_body_trips_the_layers_debug_assertion() {
    let st = state(Some(CAP));
    let app = axum::Router::new()
        .route(
            "/s",
            axum::routing::get(|| async {
                let frames: Vec<Result<Bytes, std::io::Error>> = vec![Ok(Bytes::from(vec![0u8; 8 * KIB]))];
                Body::from_stream(futures_util::stream::iter(frames))
            }),
        )
        .layer(axum::middleware::from_fn_with_state(st.clone(), crate::response_budget::layer));
    let _ = app.oneshot(get("/s")).await;
}
