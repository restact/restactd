//! /mcp: an estimate of the request is charged to the same per-request body charge as its bytes, and held to the budget
//! and to the share. The harness is body_share_http_tests.rs's: a 64 KiB budget with a 24 KiB share, an HS256 secret on the state, and the real router.
//!
//! The request is charged twice the estimate less the bytes already charged. A charge that could never fit, even with
//! nothing else in flight, is `413` (a retry cannot help); one that fits only when other requests finish is `429` for the
//! share and `503` for the node, both with `Retry-After: 1`.

use crate::app_state::AppState;
use crate::body_budget::BodyBudget;
use crate::tests::grants_tests::{token, SECRET};
use axum::body::Body;
use axum::http::{header, HeaderMap, Request, StatusCode};
use std::sync::Arc;
use std::time::Duration;
use tower::ServiceExt;

const KIB: usize = 1024;
const CAP: usize = 64 * KIB;
const SHARE: usize = 24 * KIB;

fn state_with(budget: Option<Arc<BodyBudget>>) -> Arc<AppState> {
    let exec = crate::wasm_exec::WasmtimeExecutor::new(Arc::new(crate::store::MemStore::new())).expect("exec");
    let st = crate::tests::http_tests::mk_state(Arc::new(exec), Some(SECRET.to_vec()), Default::default());
    let mut st = Arc::try_unwrap(st).unwrap_or_else(|_| panic!("state already shared"));
    st.body_budget = budget;
    st.mcp_enabled = true;
    Arc::new(st)
}

fn state() -> Arc<AppState> {
    state_with(Some(Arc::new(BodyBudget::with_anonymous_share(CAP, Some(SHARE)))))
}

fn budget(st: &Arc<AppState>) -> Arc<BodyBudget> {
    st.body_budget.clone().expect("a budget is configured")
}

struct Resp {
    status: StatusCode,
    headers: HeaderMap,
    body: String,
}

async fn post_mcp(st: &Arc<AppState>, bearer: Option<&str>, body: String) -> Resp {
    let mut b = Request::builder()
        .method("POST")
        .uri("/mcp")
        .header(header::HOST, "localhost")
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::ACCEPT, "application/json, text/event-stream");
    if let Some(t) = bearer {
        b = b.header(header::AUTHORIZATION, format!("Bearer {t}"));
    }
    let resp = crate::build_router(st.clone(), Vec::new())
        .oneshot(b.body(Body::from(body)).expect("request"))
        .await
        .expect("router");
    let (status, headers) = (resp.status(), resp.headers().clone());
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.expect("body");
    Resp { status, headers, body: String::from_utf8_lossy(&bytes).to_string() }
}

/// A tools/call whose arguments hold `v` (the tool does not exist: the call never gets that far).
fn tool_call(v: &str) -> String {
    format!(r#"{{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{{"name":"nope","arguments":{{"v":{v}}}}}}}"#)
}

/// A tools/call whose arguments hold `n` small objects.
fn objects_body(n: usize) -> String {
    tool_call(&format!("[{}]", vec![r#"{"a":0}"#; n].join(",")))
}

/// Charged more than the whole budget however idle the node is.
fn never_fits() -> String {
    objects_body(600)
}

/// A tools/call whose arguments are a flat array of `n` numbers.
fn numbers_body(n: usize) -> String {
    tool_call(&format!("[{}]", vec!["0"; n].join(",")))
}

/// Charged less than the share on an idle node, more than what is left of it beside a holder of 10 KiB.
fn fits_alone() -> String {
    objects_body(8)
}

/// A tools/call with one long string value.
fn long_string() -> String {
    tool_call(&format!("\"{}\"", "a".repeat(5 * KIB)))
}

async fn settled(b: &Arc<BodyBudget>) -> (usize, usize) {
    for _ in 0..100 {
        if b.used() == 0 && b.anonymous_used() == 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    (b.used(), b.anonymous_used())
}

fn assert_refused(r: &Resp, status: StatusCode, code: &str, what: &str) {
    assert_eq!(r.status, status, "{what}: {}", r.body);
    assert!(r.body.contains(&format!("\"restact_code\":\"{code}\"")), "{what}: {}", r.body);
    assert_eq!(r.headers.get(header::RETRY_AFTER).map(|v| v.as_bytes()), Some(&b"1"[..]), "{what}: Retry-After");
}

/// A charge that never fits says so: no Retry-After.
fn assert_too_large(r: &Resp, what: &str) {
    assert_eq!(r.status, StatusCode::PAYLOAD_TOO_LARGE, "{what}: {}", r.body);
    assert!(r.body.contains("\"restact_code\":\"payload-too-large\""), "{what}: {}", r.body);
    assert!(r.headers.get(header::RETRY_AFTER).is_none(), "{what}: a retry cannot help, so no Retry-After");
}

fn assert_admitted(r: &Resp, what: &str) {
    for refused in [StatusCode::TOO_MANY_REQUESTS, StatusCode::SERVICE_UNAVAILABLE, StatusCode::PAYLOAD_TOO_LARGE] {
        assert_ne!(r.status, refused, "{what}: refused by the budget: {}", r.body);
    }
    // The intercept: the request reached the facet (a mis-built request would be a 400 or 404 from an outer layer).
    assert!(
        r.status != StatusCode::NOT_FOUND && r.status != StatusCode::BAD_REQUEST,
        "{what}: /mcp did not take the request: {} {}",
        r.status,
        r.body
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn json_parse_charge_a_charge_that_never_fits_is_413_for_every_caller() {
    let st = state();
    let b = budget(&st);
    let body = never_fits();
    assert!(body.len() < SHARE / 2, "the body alone fits the share: {} bytes", body.len());
    assert_too_large(&post_mcp(&st, None, body.clone()).await, "a caller held to the share");
    assert_eq!(settled(&b).await, (0, 0), "the refused request returns what it charged");
    assert_too_large(&post_mcp(&st, Some(&token("alice")), body).await, "a verified caller");
    assert_eq!(settled(&b).await, (0, 0), "the refused request returns what it charged");
}

#[tokio::test(flavor = "multi_thread")]
async fn json_parse_charge_a_charge_that_fits_later_is_refused_by_the_share_with_429() {
    let st = state();
    let b = budget(&st);
    let body = fits_alone();
    assert_admitted(&post_mcp(&st, None, body.clone()).await, "alone on an idle node");
    assert_eq!(settled(&b).await, (0, 0));
    let holder = b.charge_for(None);
    holder.try_take(10 * KIB).expect("the holder fits");
    assert_refused(
        &post_mcp(&st, None, body.clone()).await,
        StatusCode::TOO_MANY_REQUESTS,
        "quota",
        "beside a holder of the share",
    );
    drop(holder);
    assert_eq!(settled(&b).await, (0, 0), "the refused request returns what it charged");
    assert_admitted(&post_mcp(&st, None, body).await, "once the holder is gone");
}

#[tokio::test(flavor = "multi_thread")]
async fn json_parse_charge_a_charge_that_fits_later_is_refused_by_the_node_with_503() {
    let st = state();
    let b = budget(&st);
    let alice = token("alice");
    let body = fits_alone();
    assert_admitted(&post_mcp(&st, Some(&alice), body.clone()).await, "alone on an idle node");
    let holder = b.charge();
    holder.try_take(50 * KIB).expect("the holder fits");
    assert_refused(
        &post_mcp(&st, Some(&alice), body.clone()).await,
        StatusCode::SERVICE_UNAVAILABLE,
        "unavailable",
        "beside a holder of the node",
    );
    drop(holder);
    assert_eq!(settled(&b).await, (0, 0), "the refused request returns what it charged");
    assert_admitted(&post_mcp(&st, Some(&alice), body).await, "once the holder is gone");
}

#[tokio::test(flavor = "multi_thread")]
async fn json_parse_charge_a_tools_call_with_one_long_string_is_served() {
    let st = state();
    let b = budget(&st);
    let body = long_string();
    assert_admitted(&post_mcp(&st, None, body.clone()).await, "a tools/call with one long string");
    assert_eq!(settled(&b).await, (0, 0), "an admitted request returns what it charged");
    assert_admitted(&post_mcp(&st, Some(&token("alice")), body).await, "the same call, verified");
}

/// A charge above the share and under the node cap can never be taken by a caller held to the share, so it is
/// `413` for that caller and served to a verified one.
#[tokio::test(flavor = "multi_thread")]
async fn json_parse_charge_a_charge_over_the_share_and_under_the_node_cap_is_413_only_for_the_share() {
    let st = state();
    let b = budget(&st);
    // 12 objects: a charge of about 25 KiB, over the 24 KiB share and under the 64 KiB cap.
    let body = objects_body(12);
    assert_too_large(&post_mcp(&st, None, body.clone()).await, "a caller held to the share");
    assert_eq!(settled(&b).await, (0, 0), "the refused request returns what it charged");
    assert_admitted(&post_mcp(&st, Some(&token("alice")), body).await, "a verified caller, same body");
    assert_eq!(settled(&b).await, (0, 0));
}

/// 96 bytes per value. For a verified caller on the 64 KiB budget a flat array of numbers is admitted up to about 300 values
/// at 96 per value (900 at 32, 240 at 120), so these two sizes pin the figure from both sides.
#[tokio::test(flavor = "multi_thread")]
async fn json_parse_charge_counts_96_bytes_per_value() {
    let st = state();
    let alice = token("alice");
    assert_admitted(&post_mcp(&st, Some(&alice), numbers_body(250)).await, "250 numbers");
    assert_too_large(&post_mcp(&st, Some(&alice), numbers_body(600)).await, "600 numbers");
}
