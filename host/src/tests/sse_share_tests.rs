//! One account's and the anonymous callers' shares of the node's open event streams (ADR-0144).
//!
//! The limits are configured on the state, not through the environment. The share sits above the `Executor` seam, so
//! the process-isolation backend is covered by the black-box section of `scripts/quota-test.sh`.

use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::http::{header, HeaderMap, Request, StatusCode};
use axum::response::Response;
use tower::ServiceExt;

use crate::app_state::AppState;
use crate::principal_inflight::PrincipalInflight;
use crate::response_budget::ResponseBudget;
use crate::tests::read_limiter_tests::built;

const SECRET: &[u8] = b"read-limiter-secret";
const OBJECT: &str = "/act/doc";
const HOST: &str = "/act/@host/probe";
const SUBTREE: &str = "/act/doc?scope=subtree";
const ACCOUNT_FULL: &str = "this account has too many event streams open on this node; close one and retry";
const ANONYMOUS_FULL: &str = "too many event streams from unauthenticated callers are open on this node; retry later";

fn mint(sub: &str) -> String {
    crate::auth::mint_hs256(&serde_json::json!({"sub": sub, "exp": 9_999_999_999u64}), SECRET)
}

/// A state with room for `node` streams and the given shares. `authed`: HS256 configured.
fn state(authed: bool, node: usize, account: Option<u32>, anonymous: Option<u32>) -> Arc<AppState> {
    let (st, _store) = built(authed, 64, None, Duration::from_secs(5));
    let mut st = Arc::try_unwrap(st).unwrap_or_else(|_| panic!("state already shared"));
    st.sse_limiter = Arc::new(tokio::sync::Semaphore::new(node));
    st.sse_shares = Arc::new(PrincipalInflight::new(account, anonymous));
    st.response_budget = Some(Arc::new(ResponseBudget::new(16 * 1024 * 1024)));
    Arc::new(st)
}

async fn ask(st: &Arc<AppState>, method: &str, uri: &str, who: Option<&str>, last_id: Option<u64>) -> Response {
    let mut b = Request::builder()
        .method(method)
        .uri(uri)
        .header(header::HOST, "localhost")
        .header(header::ACCEPT, "text/event-stream");
    if let Some(w) = who {
        b = b.header(header::AUTHORIZATION, format!("Bearer {}", mint(w)));
    }
    if let Some(id) = last_id {
        b = b.header("last-event-id", id.to_string());
    }
    crate::build_router(st.clone(), Vec::new()).oneshot(b.body(Body::empty()).unwrap()).await.unwrap()
}

/// An open stream; dropping it is the client going away.
async fn open(st: &Arc<AppState>, uri: &str, who: Option<&str>) -> Response {
    let r = ask(st, "GET", uri, who, None).await;
    assert_eq!(r.status(), StatusCode::OK, "{uri} as {who:?} must open");
    r
}

struct Refusal {
    status: StatusCode,
    headers: HeaderMap,
    body: serde_json::Value,
}

async fn refused(st: &Arc<AppState>, uri: &str, who: Option<&str>) -> Refusal {
    let r = ask(st, "GET", uri, who, None).await;
    assert_ne!(r.status(), StatusCode::OK, "{uri} as {who:?} must be refused");
    let (status, headers) = (r.status(), r.headers().clone());
    let bytes = axum::body::to_bytes(r.into_body(), usize::MAX).await.unwrap();
    Refusal { status, headers, body: serde_json::from_slice(&bytes).unwrap_or_default() }
}

fn assert_refusal(r: &Refusal, status: StatusCode, code: &str, detail: &str, what: &str) {
    assert_eq!(r.status, status, "{what}: {}", r.body);
    assert_eq!(r.body["restact_code"], code, "{what}: {}", r.body);
    assert_eq!(r.body["detail"], detail, "{what}: {}", r.body);
    assert_eq!(r.headers.get(header::RETRY_AFTER).map(|v| v.as_bytes()), Some(&b"1"[..]), "{what}: Retry-After");
}

/// The node's free places and the number of callers holding a share place.
fn held(st: &Arc<AppState>) -> (usize, usize) {
    (st.sse_limiter.available_permits(), st.sse_shares.live_keys())
}

async fn an_account_at_its_share_is_refused_on_every_kind_of_topic_while_another_subscribes() {
    let st = state(true, 16, Some(3), Some(1));
    // One stream of each kind: all three count against the same share.
    let mut streams = Vec::new();
    for uri in [OBJECT, HOST, SUBTREE] {
        streams.push(open(&st, uri, Some("alice")).await);
    }
    for uri in [OBJECT, HOST, SUBTREE] {
        let r = refused(&st, uri, Some("alice")).await;
        assert_refusal(&r, StatusCode::TOO_MANY_REQUESTS, "quota", ACCOUNT_FULL, uri);
        drop(open(&st, uri, Some("bob")).await);
    }
    assert_eq!(held(&st), (13, 1), "a refused subscribe holds no node place, and bob's are free again");
    streams.pop();
    streams.push(open(&st, OBJECT, Some("alice")).await);
    drop(streams);
    assert_eq!(held(&st), (16, 0), "every place is free once the streams are gone");
}

async fn a_head_and_a_failed_replay_give_the_place_back() {
    let st = state(true, 4, Some(1), Some(1));
    for _ in 0..3 {
        let r = ask(&st, "HEAD", OBJECT, Some("alice"), None).await;
        assert_eq!(r.status(), StatusCode::OK, "a HEAD of the stream");
        drop(r);
        assert_eq!(held(&st), (4, 0), "after a HEAD");
    }

    let first = st.event_bus.publish("doc", "say", "{}").seq;
    let budget = st.response_budget.clone().expect("a budget");
    let full = budget.try_charge(budget.cap_bytes()).expect("the budget starts empty");
    let r = ask(&st, "GET", OBJECT, Some("alice"), Some(first - 1)).await;
    assert_eq!(r.status(), StatusCode::SERVICE_UNAVAILABLE, "a replay that does not fit");
    drop(r);
    assert_eq!(held(&st), (4, 0), "after a refused replay");
    drop(full);
    // Control: a stream that opens does hold the places.
    let stream = open(&st, OBJECT, Some("alice")).await;
    assert_eq!(held(&st), (3, 1), "an open stream");
    drop(stream);
}

async fn anonymous_callers_share_their_own_places_and_an_open_host_has_no_share() {
    let st = state(true, 16, Some(1), Some(2));
    let streams = [open(&st, OBJECT, None).await, open(&st, SUBTREE, None).await];
    let r = refused(&st, OBJECT, None).await;
    assert_refusal(&r, StatusCode::TOO_MANY_REQUESTS, "quota", ANONYMOUS_FULL, "a third anonymous stream");
    drop(open(&st, OBJECT, Some("alice")).await);
    drop(streams);

    let st = state(false, 16, Some(1), Some(1));
    let streams = [open(&st, OBJECT, None).await, open(&st, HOST, None).await, open(&st, OBJECT, None).await];
    assert_eq!(held(&st), (13, 0), "an open host counts only the node's places");
    drop(streams);
}

async fn an_unreadable_topic_stays_404_at_a_full_share() {
    let st = state(true, 16, Some(1), Some(1));
    let put = Request::builder()
        .method("PUT")
        .uri("/act/hidden")
        .header(header::HOST, "localhost")
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::AUTHORIZATION, format!("Bearer {}", mint("alice")))
        .body(Body::from(r#"{"k":1,"$policy":{"read":["owner"]}}"#))
        .unwrap();
    let r = crate::build_router(st.clone(), Vec::new()).oneshot(put).await.unwrap();
    assert!(r.status().is_success(), "seed: {}", r.status());

    let streams = [open(&st, OBJECT, Some("bob")).await, open(&st, OBJECT, None).await];
    for who in [Some("bob"), None] {
        for uri in ["/act/hidden", "/act/hidden?scope=subtree"] {
            let r = refused(&st, uri, who).await;
            assert_eq!(r.status, StatusCode::NOT_FOUND, "{uri} as {who:?}: {}", r.body);
        }
        assert_eq!(refused(&st, OBJECT, who).await.status, StatusCode::TOO_MANY_REQUESTS, "control: {who:?} is full");
    }
    drop(streams);
}

async fn a_full_node_answers_503_with_retry_after_and_keeps_no_share_place() {
    let st = state(true, 1, Some(4), Some(2));
    let stream = open(&st, OBJECT, Some("alice")).await;
    let r = refused(&st, OBJECT, Some("bob")).await;
    assert_refusal(
        &r,
        StatusCode::SERVICE_UNAVAILABLE,
        "unavailable",
        "too many concurrent event subscriptions",
        "the node's one place is taken",
    );
    assert_eq!(held(&st), (0, 1), "bob holds no share place");
    drop(stream);
    drop(open(&st, OBJECT, Some("bob")).await);
}

#[test]
fn sse_share_cases() {
    crate::tests::test_support::run_isolated_async_cases!(
        unpaused;
        an_account_at_its_share_is_refused_on_every_kind_of_topic_while_another_subscribes,
        a_head_and_a_failed_replay_give_the_place_back,
        anonymous_callers_share_their_own_places_and_an_open_host_has_no_share,
        an_unreadable_topic_stays_404_at_a_full_share,
        a_full_node_answers_503_with_retry_after_and_keeps_no_share_place,
    );
}
