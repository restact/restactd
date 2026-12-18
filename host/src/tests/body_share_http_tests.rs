//! The anonymous share of the request-body budget through the real router (ADR-0170 D5, D7).
//!
//! The harness is `body_budget_http_tests.rs`'s, with `BodyBudget::with_anonymous_share(64 KiB, 24 KiB)`
//! and an HS256 secret on the state. "Held" bytes are a charge the test keeps to stand in for other
//! in-flight bodies. These cells build the router without `serve.rs`, so the body layer classifies the
//! request itself, except R12, which hands it a `CallerClass`.
use crate::app_state::AppState;
use crate::body_budget::BodyBudget;
use crate::edge_auth::Verified;
use crate::server::inflight::CallerClass;
use crate::tests::grants_tests::{token, SECRET};
use axum::body::{Body, Bytes};
use axum::http::{header, HeaderMap, Request, StatusCode};
use http_body_util::{BodyExt, Full};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tower::ServiceExt;

const KIB: usize = 1024;
const CAP: usize = 64 * KIB;
const SHARE: usize = 24 * KIB;
const BODY_DETAIL: &str = "the server's buffer for request bodies from unauthenticated callers is full; retry later";

/// `authed`: an HS256 secret is configured (M3 posture); otherwise an open host.
fn state(authed: bool, mcp: bool) -> Arc<AppState> {
    let exec = crate::wasm_exec::WasmtimeExecutor::new(Arc::new(crate::store::MemStore::new())).expect("exec");
    let st = crate::tests::http_tests::mk_state(Arc::new(exec), authed.then(|| SECRET.to_vec()), Default::default());
    let mut st = Arc::try_unwrap(st).unwrap_or_else(|_| panic!("state already shared"));
    st.body_budget = Some(Arc::new(BodyBudget::with_anonymous_share(CAP, Some(SHARE))));
    st.mcp_enabled = mcp;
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

async fn call(st: &Arc<AppState>, rq: Request<Body>) -> Resp {
    collect(crate::build_router(st.clone(), Vec::new()).oneshot(rq).await.expect("router")).await
}

/// An undeclared-length body (no size hint): `n` bytes in 8 KiB frames.
fn streamed(n: usize) -> Body {
    let frames: Vec<Result<Bytes, std::io::Error>> =
        (0..n.div_ceil(8 * KIB)).map(|i| Ok(Bytes::from(vec![b'a'; (n - i * 8 * KIB).min(8 * KIB)]))).collect();
    Body::from_stream(futures_util::stream::iter(frames))
}

fn post(uri: &str, headers: &[(&str, &str)], body: Body) -> Request<Body> {
    let mut b = Request::builder().method("POST").uri(uri);
    for (k, v) in headers {
        b = b.header(*k, *v);
    }
    b.body(body).expect("request")
}

fn bearer(tok: &str) -> String {
    format!("Bearer {tok}")
}

/// Bytes the test holds on the anonymous share (and so on the node too).
fn hold_anonymous(b: &Arc<BodyBudget>, n: usize) -> Arc<crate::body_budget::Charge> {
    let c = b.charge_for(None);
    assert!(c.try_take(n).is_ok(), "the test's own hold of {n} bytes fits");
    c
}

fn assert_quota(r: &Resp, what: &str) {
    assert_eq!(r.status, StatusCode::TOO_MANY_REQUESTS, "{what}: {}", r.body);
    assert!(r.body.contains("\"restact_code\":\"quota\""), "{what}: {}", r.body);
    assert!(r.body.contains(BODY_DETAIL), "{what}: {}", r.body);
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

fn assert_admitted(r: &Resp, what: &str) {
    assert_ne!(r.status, StatusCode::TOO_MANY_REQUESTS, "{what}: refused by the share: {}", r.body);
    assert_ne!(r.status, StatusCode::SERVICE_UNAVAILABLE, "{what}: refused by the node: {}", r.body);
}

/// The request's own handles drop a moment after the response is collected.
async fn settled(b: &Arc<BodyBudget>, node: usize, anonymous: usize) -> (usize, usize) {
    for _ in 0..100 {
        if b.used() == node && b.anonymous_used() == anonymous {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    (b.used(), b.anonymous_used())
}

#[tokio::test(flavor = "multi_thread")]
async fn r1_an_anonymous_body_over_the_share_is_refused_with_429_part_way() {
    let st = state(true, false);
    let b = budget(&st);
    let _held = hold_anonymous(&b, 20 * KIB);
    let r = call(&st, post("/act/x:act", &[], streamed(8 * KIB))).await;
    assert_quota(&r, "an anonymous 8 KiB body with 4 KiB of share free");
    assert_eq!(
        settled(&b, 20 * KIB, 20 * KIB).await,
        (20 * KIB, 20 * KIB),
        "the refused request returns what it charged"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn r2_a_bad_credential_is_charged_to_the_share_like_no_credential() {
    let st = state(true, false);
    let b = budget(&st);
    let _held = hold_anonymous(&b, 20 * KIB);
    let r = call(&st, post("/act/x:act", &[("authorization", "Bearer junk")], streamed(8 * KIB))).await;
    assert_quota(&r, "a junk bearer is not a subject");
}

#[tokio::test(flavor = "multi_thread")]
async fn r3_a_full_share_does_not_refuse_an_authenticated_caller() {
    let st = state(true, false);
    let b = budget(&st);
    let _held = hold_anonymous(&b, 20 * KIB);
    let alice = bearer(&token("alice"));
    let r = call(&st, post("/act/x:act", &[("authorization", &alice)], streamed(32 * KIB))).await;
    assert_eq!(r.status, StatusCode::NOT_FOUND, "admitted (the verb is not deployed): {}", r.body);
    assert_eq!(settled(&b, 20 * KIB, 20 * KIB).await, (20 * KIB, 20 * KIB), "alice's bytes never touched the share");
}

#[tokio::test(flavor = "multi_thread")]
async fn r4_a_declared_length_over_the_shares_room_is_refused_before_the_body_is_polled() {
    let st = state(true, false);
    let b = budget(&st);
    let _held = hold_anonymous(&b, 20 * KIB);
    let polled = Arc::new(AtomicBool::new(false));
    let flag = polled.clone();
    let body = Body::new(Full::new(Bytes::from(vec![b'a'; 8 * KIB])).map_frame(move |f| {
        flag.store(true, Ordering::SeqCst);
        f
    }));
    let rq = Request::builder()
        .method("POST")
        .uri("/act/x:act")
        .header(header::CONTENT_LENGTH, 8 * KIB)
        .body(body)
        .expect("request");
    let r = call(&st, rq).await;
    assert_quota(&r, "a declared 8 KiB body with 4 KiB of share free");
    assert!(!polled.load(Ordering::SeqCst), "the body must not be polled (no 100 Continue, nothing read)");
}

#[tokio::test(flavor = "multi_thread")]
async fn r5_when_the_node_is_full_but_the_share_has_room_the_answer_is_503() {
    let st = state(true, false);
    let b = budget(&st);
    let held = b.charge_for(Some("alice"));
    assert!(held.try_take(60 * KIB).is_ok());
    let r = call(&st, post("/act/x:act", &[], streamed(8 * KIB))).await;
    assert_eq!(r.status, StatusCode::SERVICE_UNAVAILABLE, "{}", r.body);
    assert!(r.body.contains("\"restact_code\":\"unavailable\""), "{}", r.body);
    assert_eq!(r.headers.get(header::RETRY_AFTER).map(|v| v.as_bytes()), Some(&b"1"[..]));
    assert_eq!(settled(&b, 60 * KIB, 0).await, (60 * KIB, 0), "the share keeps nothing the node refused");
}

#[tokio::test(flavor = "multi_thread")]
async fn r6_an_open_host_has_no_share() {
    let st = state(false, false);
    let b = budget(&st);
    let r = call(&st, post("/act/x:act", &[], streamed(40 * KIB))).await;
    assert_eq!(
        r.status,
        StatusCode::NOT_FOUND,
        "everyone is anonymous on an open host, so there is no share: {}",
        r.body
    );
    assert_eq!(settled(&b, 0, 0).await, (0, 0));
}

#[tokio::test(flavor = "multi_thread")]
async fn r7_an_embedder_route_is_refused_before_its_handler_runs() {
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
    let st = state(true, false);
    let b = budget(&st);
    let _held = hold_anonymous(&b, SHARE);
    let rq = post("/probe/sink", &[], streamed(8 * KIB));
    let r = collect(crate::build_router(st.clone(), routes).oneshot(rq).await.expect("router")).await;
    assert_quota(&r, "an anonymous body to an embedder route with the share full");
    assert!(!ran.load(Ordering::SeqCst), "the handler must not run on a refused body");
}

#[tokio::test(flavor = "multi_thread")]
async fn r8_the_mcp_facets_failed_read_is_rewritten_to_429() {
    let st = state(true, true);
    let b = budget(&st);
    let _held = hold_anonymous(&b, SHARE);
    let hdrs = [
        ("host", "localhost"),
        ("content-type", "application/json"),
        ("accept", "application/json, text/event-stream"),
        ("mcp-protocol-version", "2025-11-25"),
    ];
    let r = call(&st, post("/mcp", &hdrs, streamed(8 * KIB))).await;
    assert_quota(&r, "an anonymous POST /mcp with the share full (not the facet's 413 or 500)");
}

#[tokio::test(flavor = "multi_thread")]
async fn r9_a_webhook_shaped_delivery_is_still_anonymous_until_it_carries_a_credential() {
    let st = state(true, false);
    let b = budget(&st);
    let _held = hold_anonymous(&b, SHARE);
    let hdrs = [
        ("stripe-signature", "t=1,v1=00"),
        ("x-hub-signature-256", "sha256=00"),
        ("x-slack-signature", "v0=00"),
        ("x-slack-request-timestamp", "1"),
    ];
    let r = call(&st, post("/act/x:act", &hdrs, streamed(8 * KIB))).await;
    assert_quota(&r, "a delivery carries no credential at the classifier");
}

#[tokio::test(flavor = "multi_thread")]
async fn r10_the_layer_never_answers_401_and_bodiless_requests_are_not_refused() {
    let st = state(true, false);
    let b = budget(&st);
    let r = call(&st, post("/act/x:act", &[("authorization", "Bearer junk")], streamed(KIB))).await;
    assert_eq!(r.status, StatusCode::UNAUTHORIZED, "with room, a bad credential is the handler's 401: {}", r.body);
    let _held = hold_anonymous(&b, SHARE);
    let rq = Request::builder()
        .method("GET")
        .uri("/act/x")
        .header("authorization", "Bearer junk")
        .body(Body::empty())
        .expect("request");
    let r = call(&st, rq).await;
    assert_eq!(r.status, StatusCode::UNAUTHORIZED, "a bodiless request never meets the share: {}", r.body);
}

#[tokio::test(flavor = "multi_thread")]
async fn r11_an_admitted_anonymous_body_returns_its_share_at_the_response_head() {
    let st = state(true, false);
    let b = budget(&st);
    let _held = hold_anonymous(&b, 4 * KIB);
    let r = call(&st, post("/act/x:act", &[], streamed(8 * KIB))).await;
    assert_admitted(&r, "an 8 KiB body with 20 KiB of share free");
    assert_eq!(settled(&b, 4 * KIB, 4 * KIB).await, (4 * KIB, 4 * KIB), "node and share settle to the held amount");
}

fn verified(sub: &str) -> Verified {
    Verified { subject: sub.to_string(), actor: None }
}

#[tokio::test(flavor = "multi_thread")]
async fn r12_the_layer_trusts_the_class_the_slot_step_decided() {
    let st = state(true, false);
    let b = budget(&st);
    let _held = hold_anonymous(&b, SHARE);

    let mut rq = post("/act/x:act", &[], streamed(8 * KIB));
    rq.extensions_mut().insert(CallerClass(Some(verified("alice"))));
    let r = call(&st, rq).await;
    assert_admitted(&r, "a class of alice with no credential on the request");
    assert_eq!(settled(&b, SHARE, SHARE).await, (SHARE, SHARE), "charged with a subject, so the share is untouched");

    let alice = bearer(&token("alice"));
    let mut rq = post("/act/x:act", &[("authorization", &alice)], streamed(8 * KIB));
    rq.extensions_mut().insert(CallerClass(None));
    let r = call(&st, rq).await;
    assert_quota(&r, "a class of anonymous with a valid token on the request: the layer does not re-classify");
}
