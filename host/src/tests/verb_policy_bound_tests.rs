//! The merged verb policy is bounded by the per-action caps alone (restactd#2162): each stored action
//! passed the same check when written, so a partial update can never produce an over-cap policy and
//! the whole-policy `413` row does not apply. The caps themselves are shape limits, a `400`
//! `invalid-input`, and a refused write stores nothing.

use std::sync::Arc;

use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use serde_json::{json, Value};
use tower::ServiceExt;

use crate::app_state::AppState;
use crate::store::{FsStore, MemStore, Store};
use crate::tests::grants_tests::{token, SECRET};
use crate::tests::http_tests::mk_state;
use crate::tests::link_at_deploy_tests::verb_component;
use crate::wasm_exec::WasmtimeExecutor;

const MAX_MATCHERS: usize = 64;
const MAX_MATCHER_BYTES: usize = 512;
const ROUTE: &str = "pb/2162:v";

fn stores() -> Vec<(&'static str, Arc<dyn Store>, Option<tempfile::TempDir>)> {
    let dir = tempfile::tempdir().expect("tempdir");
    let fs = FsStore::open(dir.path()).expect("open FsStore");
    vec![("mem", Arc::new(MemStore::new()), None), ("fs", Arc::new(fs), Some(dir))]
}

fn state(store: Arc<dyn Store>) -> Arc<AppState> {
    let exec = WasmtimeExecutor::new(store.clone()).expect("executor");
    let st = mk_state(Arc::new(exec), Some(SECRET.to_vec()), Default::default());
    let mut st = Arc::try_unwrap(st).unwrap_or_else(|_| panic!("state already shared"));
    st.store = store;
    Arc::new(st)
}

async fn call(st: &Arc<AppState>, method: &str, uri: &str, ctype: Option<&str>, body: Vec<u8>) -> (StatusCode, String) {
    let mut b =
        Request::builder().method(method).uri(uri).header(header::AUTHORIZATION, format!("Bearer {}", token("alice")));
    if let Some(c) = ctype {
        b = b.header(header::CONTENT_TYPE, c);
    }
    let resp =
        crate::grants::test_router(st).oneshot(b.body(Body::from(body)).expect("request")).await.expect("response");
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.expect("body");
    (status, String::from_utf8_lossy(&bytes).to_string())
}

async fn put_policy(st: &Arc<AppState>, body: &Value) -> (StatusCode, String) {
    call(st, "PUT", &format!("/act/{ROUTE}/policy"), Some("application/json"), body.to_string().into_bytes()).await
}

async fn stored_policy(st: &Arc<AppState>) -> Value {
    let (s, t) = call(st, "GET", &format!("/act/{ROUTE}/policy"), None, Vec::new()).await;
    assert_eq!(s, StatusCode::OK, "{t}");
    serde_json::from_str(&t).expect("policy JSON")
}

/// `n` distinct valid matchers, the first `owner` (so the writer keeps read access to GET the policy back), the
/// rest exactly `len` bytes (`sub:` + index + padding).
fn matchers(tag: &str, n: usize, len: usize) -> Vec<String> {
    (0..n)
        .map(|i| {
            if i == 0 {
                return "owner".to_string();
            }
            let head = format!("sub:{tag}{i}-");
            format!("{head}{}", "p".repeat(len - head.len()))
        })
        .collect()
}

async fn deployed(store: Arc<dyn Store>) -> Arc<AppState> {
    let st = state(store);
    let (s, t) = call(
        &st,
        "POST",
        &format!("/act/modules?verb={ROUTE}&kind=action&exec=public"),
        Some("application/wasm"),
        verb_component(""),
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "setup deploy: {t}");
    st
}

fn assert_invalid_input(r: &(StatusCode, String), what: &str) {
    assert_eq!(r.0, StatusCode::BAD_REQUEST, "{what}: {}", r.1);
    let j: Value = serde_json::from_str(&r.1).unwrap_or(Value::Null);
    assert_eq!(j["restact_code"], "invalid-input", "{what}: {}", r.1);
}

/// A partial update that leaves all three actions at the cap is accepted and keeps every stored matcher.
#[tokio::test(flavor = "multi_thread")]
async fn a_partial_merge_that_leaves_all_three_actions_at_the_cap_is_accepted() {
    for (n, store, _d) in stores() {
        let st = deployed(store).await;
        let read = matchers("r", MAX_MATCHERS, MAX_MATCHER_BYTES);
        let exec = matchers("x", MAX_MATCHERS, MAX_MATCHER_BYTES);
        let write = matchers("w", MAX_MATCHERS, MAX_MATCHER_BYTES);
        let r = put_policy(&st, &json!({"read": read})).await;
        assert_eq!(r.0, StatusCode::NO_CONTENT, "[{n}] read at the cap: {}", r.1);
        let r = put_policy(&st, &json!({"execute": exec})).await;
        assert_eq!(r.0, StatusCode::NO_CONTENT, "[{n}] execute at the cap: {}", r.1);
        // Names only write: read and execute are kept from the store, so the merged policy is the maximum.
        let r = put_policy(&st, &json!({"write": write})).await;
        assert_eq!(r.0, StatusCode::NO_CONTENT, "[{n}] write at the cap, merging into two full actions: {}", r.1);
        assert_ne!(r.0, StatusCode::PAYLOAD_TOO_LARGE);
        let p = stored_policy(&st).await;
        for (k, want) in [("read", &read), ("execute", &exec), ("write", &write)] {
            let got: Vec<&str> = p[k]
                .as_array()
                .unwrap_or_else(|| panic!("{k} is an array: {p}"))
                .iter()
                .filter_map(Value::as_str)
                .collect();
            assert_eq!(got.len(), MAX_MATCHERS, "[{n}] {k} keeps all {MAX_MATCHERS} matchers");
            assert!(got.iter().skip(1).all(|m| m.len() == MAX_MATCHER_BYTES), "[{n}] {k} matchers keep their length");
            assert_eq!(got, want.iter().map(String::as_str).collect::<Vec<_>>(), "[{n}] {k}");
        }
    }
}

/// One matcher over the count, and one byte over the length, are `400 invalid-input` (never `413`), and the
/// stored policy is unchanged.
#[tokio::test(flavor = "multi_thread")]
async fn a_policy_over_the_per_action_caps_is_a_400_and_stores_nothing() {
    for (n, store, _d) in stores() {
        let st = deployed(store).await;
        let ok = put_policy(&st, &json!({"read": matchers("r", MAX_MATCHERS, MAX_MATCHER_BYTES)})).await;
        assert_eq!(ok.0, StatusCode::NO_CONTENT, "[{n}] setup: {}", ok.1);
        let before = stored_policy(&st).await;
        let cases = [
            ("a count one over the cap", json!({"write": matchers("w", MAX_MATCHERS + 1, 16)})),
            (
                "a matcher one byte over the cap",
                json!({"write": ["owner", format!("sub:w1-{}", "p".repeat(MAX_MATCHER_BYTES + 1 - "sub:w1-".len()))]}),
            ),
            ("the stored action over the cap", json!({"read": matchers("r", MAX_MATCHERS + 1, 16)})),
        ];
        for (what, body) in cases {
            let r = put_policy(&st, &body).await;
            assert_invalid_input(&r, &format!("[{n}] {what}"));
            assert_eq!(stored_policy(&st).await, before, "[{n}] {what}: the stored policy is unchanged");
        }
    }
}
