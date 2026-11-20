//! The per-tenant cap on standing registrations answers 429 with the registered `quota` code and
//! no `Retry-After`: the cap does not clear with time, only when the tenant deletes one, so a
//! retry hint would mislead a client into polling.
//!
//! Targets are native verbs (no JS runner); the cells run over a memory and a filesystem store.

use std::sync::Arc;

use axum::body::Body;
use axum::http::{header, Method, Request, StatusCode};
use serde_json::{json, Value};
use tower::ServiceExt;

use crate::app_state::AppState;
use crate::policy::{Policy, Subject};
use crate::registrations::RegState;
use crate::store::{FsStore, MemStore, Store};
use crate::wasm_exec::{NativeVerbSpec, VerbKind, WasmtimeExecutor};

fn state(store: Arc<dyn Store>) -> Arc<AppState> {
    let exec = Arc::new(WasmtimeExecutor::new(Arc::new(MemStore::new())).expect("executor"));
    exec.register_native_verb(
        "capq/t:act",
        NativeVerbSpec::new(
            VerbKind::Action,
            Policy {
                owner: "capq".to_string(),
                read: vec![Subject::Public],
                execute: vec![Subject::Public],
                write: vec![Subject::Owner],
            },
        ),
        Arc::new(|_ctx| Ok(Vec::new())),
    );
    let st = crate::tests::http_tests::mk_state(exec, None, Default::default());
    // One schedule and one subscription allowed, no subscription min gap.
    let regs = Arc::new(RegState::new(store, true, 1, 1, 1, 0));
    crate::tests::http_tests::with_regs(st, regs)
}

async fn post(st: &Arc<AppState>, noun: &str, body: &Value) -> (StatusCode, axum::http::HeaderMap, Value) {
    let req = Request::builder()
        .method(Method::POST)
        .uri(format!("/v1/{noun}"))
        .header("host", "localhost")
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
        .unwrap();
    let resp = crate::build_router(st.clone(), Vec::new()).oneshot(req).await.unwrap();
    let (parts, body) = resp.into_parts();
    let bytes = axum::body::to_bytes(body, usize::MAX).await.unwrap();
    (parts.status, parts.headers, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
}

async fn assert_cap(st: Arc<AppState>, noun: &str, body: Value) {
    let (s, _, v) = post(&st, noun, &body).await;
    assert_eq!(s, StatusCode::CREATED, "setup: the first {noun} fits under the cap: {v}");
    let (s, h, v) = post(&st, noun, &body).await;
    assert_eq!(s, StatusCode::TOO_MANY_REQUESTS, "{noun}: {v}");
    assert_eq!(v["restact_code"], "quota", "{noun}: {v}");
    assert!(
        h.get(header::RETRY_AFTER).is_none(),
        "{noun}: a per-tenant cap carries no Retry-After, got {:?}",
        h.get(header::RETRY_AFTER)
    );
}

fn schedule_body() -> Value {
    json!({ "target": "capq/t:act", "intervalSeconds": 60 })
}

fn subscription_body() -> Value {
    json!({ "target": "capq/t:act", "topic": "@host/capq" })
}

fn fs_store() -> (Arc<dyn Store>, tempfile::TempDir) {
    let dir = tempfile::tempdir().expect("tempdir");
    (Arc::new(FsStore::open(dir.path()).expect("open FsStore")), dir)
}

#[tokio::test]
async fn schedule_cap_is_quota_without_retry_after_mem() {
    assert_cap(state(Arc::new(MemStore::new())), "schedules", schedule_body()).await;
}

#[tokio::test]
async fn schedule_cap_is_quota_without_retry_after_fs() {
    let (store, _dir) = fs_store();
    assert_cap(state(store), "schedules", schedule_body()).await;
}

#[tokio::test]
async fn subscription_cap_is_quota_without_retry_after_mem() {
    assert_cap(state(Arc::new(MemStore::new())), "subscriptions", subscription_body()).await;
}

#[tokio::test]
async fn subscription_cap_is_quota_without_retry_after_fs() {
    let (store, _dir) = fs_store();
    assert_cap(state(store), "subscriptions", subscription_body()).await;
}
