//! A keyed action's Idempotency-Key claim must outlive the verb, not the request future: a
//! client that times out or disconnects and retries must not start a second execution while the
//! first still runs (single-flight is what the header exists for).
//!
//! The verb is `examples/clock-probe-sdk` in `sleep:<ms>` mode: it parks inside the blocking
//! task for a known wall time, so "the request future is gone but the verb is still running" is
//! a fixed window rather than a race. Dropping the future is `tokio::time::timeout` around the
//! router call.
use crate::app_state::AppState;
use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tower::ServiceExt;

const SECRET: &[u8] = b"idem-claim-secret";
const CLOCK: &str = "examples/clock-probe-sdk/target/wasm32-wasip2/release/clock_probe_sdk.wasm";
/// How long the first run keeps executing after its request future is dropped.
const RUN_MS: u64 = 2_000;
/// How long the first request is allowed to live before it is dropped.
const DROP_AFTER: Duration = Duration::from_millis(400);

fn clock() -> Option<Vec<u8>> {
    let p = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("..").join(CLOCK);
    match std::fs::read(p) {
        Ok(v) => Some(v),
        Err(_) if std::env::var("RESTACT_REQUIRE_SDK").as_deref() == Ok("1") => {
            panic!("RESTACT_REQUIRE_SDK=1 but {CLOCK} is not built")
        }
        Err(_) => {
            crate::require_artifact::missing(crate::require_artifact::Artifact::Demo, CLOCK);
            None
        }
    }
}

fn mint(sub: &str) -> String {
    crate::auth::mint_hs256(&serde_json::json!({"sub": sub, "exp": 9_999_999_999u64}), SECRET)
}

fn state() -> Arc<AppState> {
    let exec = crate::wasm_exec::WasmtimeExecutor::new(Arc::new(crate::store::MemStore::new())).expect("exec");
    crate::http_tests::mk_state(Arc::new(exec), Some(SECRET.to_vec()), Default::default())
}

fn call(st: &Arc<AppState>, method: &str, uri: &str, key: Option<&str>, ct: Option<&str>, body: &str) -> impl std::future::Future<Output = (StatusCode, String)> {
    let mut b = Request::builder()
        .method(method)
        .uri(uri)
        .header(header::AUTHORIZATION, format!("Bearer {}", mint("alice")));
    if let Some(k) = key {
        b = b.header("idempotency-key", k);
    }
    if let Some(ct) = ct {
        b = b.header(header::CONTENT_TYPE, ct);
    }
    let req = b.body(Body::from(body.to_string())).unwrap();
    let router = crate::build_router(st.clone(), Vec::new());
    async move {
        let resp = router.oneshot(req).await.unwrap();
        let status = resp.status();
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.unwrap();
        (status, String::from_utf8_lossy(&bytes).to_string())
    }
}

async fn deploy(st: &Arc<AppState>, verb: &str, extra: &str, wasm: &[u8]) {
    let uri = format!("/v1/modules?verb={verb}&kind=action&exec=public{extra}");
    let mut b = Request::builder()
        .method("POST")
        .uri(uri)
        .header(header::AUTHORIZATION, format!("Bearer {}", mint("alice")))
        .header(header::CONTENT_TYPE, "application/wasm");
    b = b.header(header::CONTENT_LENGTH, wasm.len());
    let resp = crate::build_router(st.clone(), Vec::new()).oneshot(b.body(Body::from(wasm.to_vec())).unwrap()).await.unwrap();
    let s = resp.status();
    let body = axum::body::to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    assert_eq!(s, StatusCode::CREATED, "deploy {verb}: {}", String::from_utf8_lossy(&body));
}

/// Start a keyed run, drop its request future while the verb is still executing, and return once
/// the future is verifiably gone (the timeout fired) with the verb still running.
async fn start_and_drop(st: &Arc<AppState>, uri: &str, key: &str) -> Instant {
    let started = Instant::now();
    let r = tokio::time::timeout(DROP_AFTER, call(st, "POST", uri, Some(key), None, &format!("sleep:{RUN_MS}"))).await;
    assert!(r.is_err(), "the first request must still be running when it is dropped: {r:?}");
    started
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_dropped_keyed_request_keeps_its_claim_while_the_verb_still_runs() {
    let Some(wasm) = clock() else { return };
    let st = state();
    deploy(&st, "idem:drop", "&wall_ms=30000", &wasm).await;

    let started = start_and_drop(&st, "/v1/idem:drop", "k-drop").await;
    // The retry arrives while the first run has about RUN_MS - DROP_AFTER left. A second run
    // would sleep RUN_MS again and answer 200; a held claim refuses it at once.
    let (status, body) = call(&st, "POST", "/v1/idem:drop", Some("k-drop"), None, &format!("sleep:{RUN_MS}")).await;
    assert_eq!(
        status,
        StatusCode::CONFLICT,
        "a retry while the dropped request's verb still runs must be refused 409, not start a second execution: {body}"
    );
    assert!(body.contains("conflict"), "problem type conflict: {body}");
    assert!(started.elapsed() < Duration::from_millis(RUN_MS), "the refusal came after the first run ended, so it proves nothing: {:?}", started.elapsed());

    // Let the orphaned run finish so the blocking pool is idle when the test ends.
    tokio::time::sleep(Duration::from_millis(RUN_MS)).await;
}

/// Once the orphaned run has ended, the key is not wedged: a retry is either the first run's
/// result replayed or a fresh run, never a stuck 409.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_claim_of_a_dropped_request_is_settled_once_the_verb_has_ended() {
    let Some(wasm) = clock() else { return };
    let st = state();
    deploy(&st, "idem:settle", "&wall_ms=30000", &wasm).await;

    start_and_drop(&st, "/v1/idem:settle", "k-settle").await;
    tokio::time::sleep(Duration::from_millis(RUN_MS + 500)).await;
    let (status, body) = call(&st, "POST", "/v1/idem:settle", Some("k-settle"), None, "sleep:10").await;
    assert_eq!(status, StatusCode::OK, "after the first run ended the key must be usable: {body}");
    assert!(body.starts_with("slept:"), "{body}");
}

/// Pin: a verb that ends in error releases its claim, so a retry with the same key runs.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_errored_run_releases_its_claim_and_a_retry_runs() {
    let Some(wasm) = clock() else { return };
    let st = state();
    // A wall limit far below the sleep ends the run in an error.
    deploy(&st, "idem:err", "&wall_ms=300", &wasm).await;

    let (status, body) = call(&st, "POST", "/v1/idem:err", Some("k-err"), None, "sleep:3000").await;
    assert!(!status.is_success(), "the first run must end in error: {status} {body}");
    assert_ne!(status, StatusCode::CONFLICT, "{body}");
    let (status, body) = call(&st, "POST", "/v1/idem:err", Some("k-err"), None, "sleep:10").await;
    assert_eq!((status, body.as_str()), (StatusCode::OK, "slept:10"), "a released key runs again: {body}");
}

/// Pin: a successful run leaves its result behind and a retry replays it without running.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_successful_run_is_replayed_for_the_same_key_without_running() {
    let Some(wasm) = clock() else { return };
    let st = state();
    deploy(&st, "idem:ok", "&wall_ms=30000", &wasm).await;

    let (status, body) = call(&st, "POST", "/v1/idem:ok", Some("k-ok"), None, "sleep:10").await;
    assert_eq!((status, body.as_str()), (StatusCode::OK, "slept:10"), "{body}");
    // A different body under the same key replays the first result; a re-run would sleep 1500 ms
    // and answer slept:1500.
    let t = Instant::now();
    let (status, body) = call(&st, "POST", "/v1/idem:ok", Some("k-ok"), None, "sleep:1500").await;
    assert_eq!((status, body.as_str()), (StatusCode::OK, "slept:10"), "replay of the stored result: {body}");
    assert!(t.elapsed() < Duration::from_millis(1000), "a replay runs no guest code: {:?}", t.elapsed());
}
