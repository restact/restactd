//! The per-node request-body budget through the real router.
//!
//! The budget is configured on the state (the `with_caps` pattern of `principal_inflight_http_tests`),
//! not through the environment. "Held" bytes are a `Charge` the test keeps to stand in for other
//! in-flight bodies. The gate sits above the `Executor` seam, so the process-isolation backend is
//! covered by `scripts/body-budget-test.sh`.
use crate::app_state::AppState;
use crate::body_budget::BodyBudget;
use axum::body::{Body, Bytes};
use axum::http::{header, HeaderMap, Request, StatusCode};
use http_body_util::{BodyExt, Full};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tower::ServiceExt;

const KIB: usize = 1024;
const CAP: usize = 64 * KIB;
const DEMO: &str = "examples/demo/target/wasm32-wasip1/release/demo.wasm";

fn state(cap: Option<usize>) -> Arc<AppState> {
    let exec = crate::wasm_exec::WasmtimeExecutor::new(Arc::new(crate::store::MemStore::new())).expect("exec");
    let st = crate::tests::http_tests::mk_state(Arc::new(exec), None, Default::default());
    let mut st = Arc::try_unwrap(st).unwrap_or_else(|_| panic!("state already shared"));
    st.body_budget = cap.map(|c| Arc::new(BodyBudget::new(c)));
    Arc::new(st)
}

fn budget(st: &Arc<AppState>) -> Arc<BodyBudget> {
    st.body_budget.clone().expect("a budget is configured")
}

struct Resp {
    status: StatusCode,
    headers: HeaderMap,
    body: String,
}

async fn collect(resp: axum::response::Response) -> Resp {
    let (status, headers) = (resp.status(), resp.headers().clone());
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.expect("response body");
    Resp { status, headers, body: String::from_utf8_lossy(&bytes).to_string() }
}

async fn call(st: &Arc<AppState>, req: Request<Body>) -> axum::response::Response {
    crate::build_router(st.clone(), Vec::new()).oneshot(req).await.expect("router")
}

fn req(method: &str, uri: &str, ct: Option<&str>, body: Body) -> Request<Body> {
    let mut b = Request::builder().method(method).uri(uri);
    if let Some(ct) = ct {
        b = b.header(header::CONTENT_TYPE, ct);
    }
    b.body(body).expect("request")
}

/// An undeclared-length body (no size hint): `n` bytes in 8 KiB frames.
fn streamed(n: usize, fill: u8) -> Body {
    let frames: Vec<Result<Bytes, std::io::Error>> =
        (0..n.div_ceil(8 * KIB)).map(|i| Ok(Bytes::from(vec![fill; (n - i * 8 * KIB).min(8 * KIB)]))).collect();
    Body::from_stream(futures_util::stream::iter(frames))
}

/// A JSON object whose one string member makes the whole body `n` bytes.
fn json_of(n: usize) -> Vec<u8> {
    let pad = n.saturating_sub(8);
    let mut v = br#"{"a":""#.to_vec();
    v.extend(std::iter::repeat_n(b'x', pad));
    v.extend_from_slice(br#""}"#);
    v
}

async fn put_ok(st: &Arc<AppState>, uri: &str, ct: &str, body: Vec<u8>) {
    let r = collect(call(st, req("PUT", uri, Some(ct), Body::from(body))).await).await;
    assert!(r.status.is_success(), "seed {uri}: {} {}", r.status, r.body);
}

fn assert_unavailable(r: &Resp, what: &str) {
    assert_eq!(r.status, StatusCode::SERVICE_UNAVAILABLE, "{what}: {}", r.body);
    assert!(r.body.contains("\"restact_code\":\"unavailable\""), "{what}: {}", r.body);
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

/// The request's own handles drop a moment after the response is collected.
async fn settled_used(b: &Arc<BodyBudget>, want: usize) -> usize {
    for _ in 0..100 {
        if b.used() == want {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    b.used()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_body_that_outgrows_the_budget_part_way_is_refused_with_503() {
    let st = state(Some(CAP));
    let b = budget(&st);
    let held = b.charge();
    assert!(held.try_add(60 * KIB));
    let r = collect(call(&st, req("POST", "/act/x:act", None, streamed(32 * KIB, b'a'))).await).await;
    assert_unavailable(&r, "a 32 KiB undeclared body with 4 KiB free");
    assert_eq!(settled_used(&b, 60 * KIB).await, 60 * KIB, "the refused request returns what it charged");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_refused_write_changes_nothing() {
    let st = state(Some(CAP));
    let b = budget(&st);
    let held = b.charge();
    assert!(held.try_add(60 * KIB));
    let r =
        collect(call(&st, req("PUT", "/act/bb-obj", Some("application/json"), streamed(32 * KIB, b'a'))).await).await;
    assert_unavailable(&r, "a PUT refused part-way");
    let g = collect(call(&st, req("GET", "/act/bb-obj", None, Body::empty())).await).await;
    assert_eq!(g.status, StatusCode::NOT_FOUND, "the refused PUT must not have created the object: {}", g.body);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_declared_length_that_cannot_fit_is_refused_before_the_body_is_read() {
    let st = state(Some(CAP));
    let b = budget(&st);
    let held = b.charge();
    assert!(held.try_add(60 * KIB));
    let polled = Arc::new(AtomicBool::new(false));
    let flag = polled.clone();
    let body = Body::new(Full::new(Bytes::from(vec![b'a'; 16 * KIB])).map_frame(move |f| {
        flag.store(true, Ordering::SeqCst);
        f
    }));
    let rq = Request::builder()
        .method("POST")
        .uri("/act/x:act")
        .header(header::CONTENT_LENGTH, 16 * KIB)
        .body(body)
        .expect("request");
    let r = collect(call(&st, rq).await).await;
    assert_unavailable(&r, "a 16 KiB declared body with 4 KiB free");
    assert!(!polled.load(Ordering::SeqCst), "the body must not be polled (no 100 Continue, nothing read)");
}

#[tokio::test(flavor = "multi_thread")]
async fn bodiless_requests_are_served_at_a_full_budget() {
    let st = state(Some(CAP));
    let b = budget(&st);
    put_ok(&st, "/act/bb-obj", "application/json", br#"{"a":"1"}"#.to_vec()).await;
    put_ok(&st, "/act/bb-blob", "application/octet-stream", b"blob-bytes".to_vec()).await;
    let held = b.charge();
    assert!(held.try_add(CAP));
    let get = |uri: &'static str, accept: Option<&'static str>| {
        let st = st.clone();
        async move {
            let mut rq = Request::builder().method("GET").uri(uri);
            if let Some(a) = accept {
                rq = rq.header(header::ACCEPT, a);
            }
            call(&st, rq.body(Body::empty()).unwrap()).await
        }
    };
    assert_eq!(collect(get("/healthz", None).await).await.status, StatusCode::OK, "/healthz");
    assert_eq!(collect(get("/readyz", None).await).await.status, StatusCode::OK, "/readyz");
    let o = collect(get("/act/bb-obj", None).await).await;
    assert_eq!(o.status, StatusCode::OK, "data-plane GET: {}", o.body);
    let blob = collect(get("/act/bb-blob", None).await).await;
    assert_eq!((blob.status, blob.body.as_str()), (StatusCode::OK, "blob-bytes"), "blob GET");
    let sse = get("/act/bb-obj", Some("text/event-stream")).await;
    assert_eq!(sse.status(), StatusCode::OK, "bodiless SSE subscribe");
    assert!(
        sse.headers()
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|c| c.contains("text/event-stream")),
        "the subscribe is a stream"
    );
    assert_eq!(b.used(), CAP, "bodiless requests charge nothing and release nothing");
}

#[tokio::test(flavor = "multi_thread")]
async fn the_charge_is_returned_when_the_response_head_is_ready() {
    let st = state(Some(CAP));
    let b = budget(&st);
    put_ok(&st, "/act/bb-obj", "application/json", br#"{"a":"1"}"#.to_vec()).await;
    let rq = Request::builder()
        .method("GET")
        .uri("/act/bb-obj")
        .header(header::ACCEPT, "text/event-stream")
        .body(Body::from(vec![b'z'; KIB]))
        .expect("request");
    let sse = call(&st, rq).await;
    assert_eq!(sse.status(), StatusCode::OK, "an SSE-shaped GET carrying a body still subscribes");
    assert_eq!(settled_used(&b, 0).await, 0, "a stream that is still open holds no budget");
    drop(sse);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_async_operations_input_stays_charged_until_the_operation_ends() {
    let Some(wasm) =
        std::fs::read(std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("..").join(DEMO)).ok().or_else(|| {
            crate::tests::require_artifact::missing(crate::tests::require_artifact::Artifact::Demo, DEMO);
            None
        })
    else {
        return;
    };
    // Large enough to deploy the demo module, small enough that two 5 MiB inputs cannot coexist.
    let cap = 8 * 1024 * KIB;
    let input = 5 * 1024 * KIB;
    let st = state(Some(cap));
    let b = budget(&st);
    let dep = collect(
        call(
            &st,
            req(
                "POST",
                "/act/modules?verb=bb:spin&kind=action&fuel=100000000000000&wall_ms=1500",
                Some("application/wasm"),
                Body::from(wasm),
            ),
        )
        .await,
    )
    .await;
    assert_eq!(dep.status, StatusCode::CREATED, "deploy: {}", dep.body);
    assert_eq!(settled_used(&b, 0).await, 0, "the deploy returned its charge");

    let mut body = b"loop ".to_vec();
    body.extend(std::iter::repeat_n(b'x', input - 5));
    let rq = Request::builder()
        .method("POST")
        .uri("/act/bb:spin")
        .header("prefer", "respond-async")
        .body(Body::from(body.clone()))
        .expect("request");
    let started = collect(call(&st, rq).await).await;
    assert_eq!(started.status, StatusCode::ACCEPTED, "respond-async start: {}", started.body);
    let v: serde_json::Value = serde_json::from_str(&started.body).expect("202 body");
    let id = v["name"].as_str().expect("name").strip_prefix("operations/").expect("operations/ prefix").to_string();
    assert!(b.used() >= input, "the input is charged while the operation runs (used {})", b.used());

    let refused = collect(call(&st, req("POST", "/act/bb-none:act", None, Body::from(body.clone()))).await).await;
    assert_unavailable(&refused, "a second 5 MiB body while the async input is held");

    let mut done = false;
    for _ in 0..200 {
        let r = collect(call(&st, req("GET", &format!("/operations/{id}"), None, Body::empty())).await).await;
        if serde_json::from_str::<serde_json::Value>(&r.body).is_ok_and(|j| j["done"] == true) {
            done = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(done, "operation {id} never finished");
    assert_eq!(settled_used(&b, 0).await, 0, "the charge is returned when the operation ends");
    let again = collect(call(&st, req("POST", "/act/bb-none:act", None, Body::from(body))).await).await;
    assert_eq!(again.status, StatusCode::NOT_FOUND, "admitted again (the route is not deployed): {}", again.body);
}

#[tokio::test(flavor = "multi_thread")]
async fn with_no_budget_a_large_body_is_handled_normally() {
    let st = state(None);
    assert!(st.body_budget.is_none());
    let r = collect(call(&st, req("POST", "/act/bb-none:act", None, Body::from(vec![b'a'; 1024 * KIB]))).await).await;
    assert_eq!(r.status, StatusCode::NOT_FOUND, "{}", r.body);
    assert!(!r.body.contains("unavailable"), "{}", r.body);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_body_read_error_that_is_not_the_budgets_keeps_its_4xx() {
    let st = state(Some(CAP));
    let b = budget(&st);
    let frames: Vec<Result<Bytes, std::io::Error>> =
        vec![Ok(Bytes::from_static(b"{\"a\":")), Err(std::io::Error::other("client went away"))];
    let r = collect(
        call(
            &st,
            req("PUT", "/act/bb-err", Some("application/json"), Body::from_stream(futures_util::stream::iter(frames))),
        )
        .await,
    )
    .await;
    assert!(r.status.is_client_error(), "{} {}", r.status, r.body);
    assert_ne!(r.status, StatusCode::SERVICE_UNAVAILABLE, "an error the budget did not raise is not rewritten");
    assert!(!r.body.contains("unavailable"), "{}", r.body);
    assert_eq!(settled_used(&b, 0).await, 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_body_within_the_free_room_is_admitted_and_returns_its_charge() {
    let st = state(Some(CAP));
    let b = budget(&st);
    let held = b.charge();
    assert!(held.try_add(30 * KIB));
    put_ok(&st, "/act/bb-obj", "application/json", json_of(20 * KIB)).await;
    assert_eq!(settled_used(&b, 30 * KIB).await, 30 * KIB);
}

#[tokio::test(flavor = "multi_thread")]
async fn an_embedder_route_body_refused_part_way_is_503_and_the_handler_does_not_run() {
    let ran = Arc::new(AtomicBool::new(false));
    let flag = ran.clone();
    let mut builder = crate::HostBuilder::new().register_route(
        "POST",
        "/probe/sink",
        Arc::new(move |_rc: crate::RouteContext| {
            flag.store(true, Ordering::SeqCst);
            Ok(crate::RouteResponse::status(200, "ran"))
        }),
    );
    let routes = builder.take_routes();
    let st = state(Some(CAP));
    let b = budget(&st);
    let held = b.charge();
    assert!(held.try_add(60 * KIB));
    let rq = req("POST", "/probe/sink", None, streamed(32 * KIB, b'a'));
    let r = collect(crate::build_router(st.clone(), routes).oneshot(rq).await.expect("router")).await;
    assert_unavailable(&r, "an embedder route body refused part-way (its own read answers 400)");
    assert!(!ran.load(Ordering::SeqCst), "the handler must not run on a refused body");
    assert_eq!(settled_used(&b, 60 * KIB).await, 60 * KIB);
}
