//! restact#976: a verb must not park inside a WASI host call past its wall limit.
//!
//! Fuel and epoch interruption only apply while guest code runs, so a verb that calls
//! `std::thread::sleep(Duration::MAX)` (`monotonic-clock.subscribe-duration` + a blocking
//! `poll`) used to hold its invocation thread, and its `RESTACT_MAX_WASM_INFLIGHT` permit,
//! forever. The probe is `examples/clock-probe-sdk` with its `sleep:` / `poll:` input modes.
//!
//! Every cell runs on a helper thread with its own runtime and waits on a bounded channel, so
//! a regression FAILS the cell (and leaks a parked thread, harmless at process exit) instead
//! of hanging the suite.
use crate::auth::Principal;
use crate::wasm_exec::InvokeError;
use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tower::ServiceExt;

const SDK_CLOCK: &str = "examples/clock-probe-sdk/target/wasm32-wasip2/release/clock_probe_sdk.wasm";
/// The verb's wall limit in these cells.
const WALL_MS: u64 = 300;
/// What "ends within the wall limit" means here: the limit plus a generous margin.
const MARGIN: Duration = Duration::from_secs(5);
/// How long a cell waits for its helper thread before declaring the invocation hung.
const HANG_GUARD: Duration = Duration::from_secs(20);

fn probe_wasm() -> Option<Vec<u8>> {
    let p = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("..").join(SDK_CLOCK);
    match std::fs::read(p) {
        Ok(v) => Some(v),
        Err(_) if std::env::var("RESTACT_REQUIRE_SDK").as_deref() == Ok("1") => panic!(
            "RESTACT_REQUIRE_SDK=1 but clock_probe_sdk.wasm is not built (cd examples/clock-probe-sdk && cargo build --release --target wasm32-wasip2)"
        ),
        Err(_) => {
            crate::require_artifact::missing(crate::require_artifact::Artifact::Demo, "clock_probe_sdk.wasm");
            None
        }
    }
}

/// Run `f` on a helper thread with a runtime; fail (not hang) if it does not finish.
fn bounded<T: Send + 'static>(
    what: &str,
    f: impl FnOnce(&tokio::runtime::Runtime) -> T + Send + 'static,
) -> T {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().unwrap();
        let out = f(&rt);
        let _ = tx.send(out);
        // Never wait on a parked blocking task.
        rt.shutdown_background();
    });
    rx.recv_timeout(HANG_GUARD)
        .unwrap_or_else(|_| panic!("{what}: still blocked after {HANG_GUARD:?} (the WASI host call is not bounded by the wall limit)"))
}

async fn send(st: &Arc<crate::app_state::AppState>, req: Request<Body>) -> (StatusCode, String) {
    let resp = crate::build_router(st.clone(), Vec::new()).oneshot(req).await.unwrap();
    let s = resp.status();
    let b = axum::body::to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    (s, String::from_utf8_lossy(&b).to_string())
}

async fn deploy(st: &Arc<crate::app_state::AppState>, wasm: &[u8], wall_ms: u64) {
    let req = Request::builder()
        .method("POST")
        .uri(format!("/v1/modules?verb=sl:probe&kind=action&wall_ms={wall_ms}"))
        .header(header::CONTENT_TYPE, "application/wasm")
        .body(Body::from(wasm.to_vec()))
        .unwrap();
    let (s, b) = send(st, req).await;
    assert_eq!(s, StatusCode::CREATED, "deploy failed: {b}");
}

async fn call(st: &Arc<crate::app_state::AppState>, input: &str) -> (StatusCode, String) {
    let req = Request::builder().method("POST").uri("/v1/sl:probe").body(Body::from(input.to_string())).unwrap();
    send(st, req).await
}

fn state_with_permits(n: usize) -> Arc<crate::app_state::AppState> {
    let st = crate::http_tests::fresh_state();
    let mut st = Arc::try_unwrap(st).unwrap_or_else(|_| panic!("state already shared"));
    st.wasm_limiter = Arc::new(tokio::sync::Semaphore::new(n));
    st.wasm_permits = n;
    Arc::new(st)
}

fn invoke(st: &Arc<crate::app_state::AppState>, input: &str) -> (Result<Vec<u8>, InvokeError>, Duration) {
    let t = Instant::now();
    let r = st.exec.invoke("sl:probe", None, &Principal::anonymous(), input.as_bytes().to_vec());
    (r, t.elapsed())
}

fn assert_ends_at_wall(input: &'static str) {
    let Some(wasm) = probe_wasm() else { return };
    let (r, took) = bounded(input, move |rt| {
        let st = crate::http_tests::fresh_state();
        rt.block_on(deploy(&st, &wasm, WALL_MS));
        invoke(&st, input)
    });
    assert!(matches!(r, Err(InvokeError::Timeout)), "{input}: want Err(Timeout), got {r:?}");
    assert!(took < MARGIN, "{input}: ended after {took:?}, wall limit is {WALL_MS} ms");
}

#[test]
fn wasi_sleep_forever_ends_at_the_wall_limit() {
    assert_ends_at_wall("sleep:max");
}

#[test]
fn wasi_never_ready_pollable_ends_at_the_wall_limit() {
    assert_ends_at_wall("poll:never");
}

#[test]
fn wasi_long_but_finite_sleep_ends_at_the_wall_limit() {
    // 10 minutes: not an overflow into Deadline::Never, just a sleep far past the wall limit.
    assert_ends_at_wall("sleep:600000");
}

#[test]
fn invocation_after_a_blocked_one_still_runs() {
    let Some(wasm) = probe_wasm() else { return };
    let (first, second) = bounded("follow-up invocation", move |rt| {
        let st = crate::http_tests::fresh_state();
        rt.block_on(deploy(&st, &wasm, WALL_MS));
        let first = invoke(&st, "sleep:max").0;
        (first, invoke(&st, "sleep:10").0)
    });
    assert!(matches!(first, Err(InvokeError::Timeout)), "blocked call: got {first:?}");
    assert_eq!(second.expect("follow-up"), b"slept:10");
}

#[test]
fn http_blocked_call_answers_408_and_releases_its_inflight_permit() {
    let Some(wasm) = probe_wasm() else { return };
    // One permit: if the blocked call keeps it, the follow-up queues forever.
    let (first, second, took) = bounded("http blocked call + follow-up", move |rt| {
        let st = state_with_permits(1);
        rt.block_on(async {
            deploy(&st, &wasm, WALL_MS).await;
            let t = Instant::now();
            let first = tokio::time::timeout(MARGIN, call(&st, "sleep:max")).await;
            let took = t.elapsed();
            let second = tokio::time::timeout(MARGIN, call(&st, "sleep:10")).await;
            (first, second, took)
        })
    });
    let (s, body) = first.unwrap_or_else(|_| panic!("blocked call never answered within {MARGIN:?}"));
    assert_eq!(s, StatusCode::REQUEST_TIMEOUT, "{body}");
    assert!(took < MARGIN, "answered after {took:?}");
    let (s, body) = second.unwrap_or_else(|_| panic!("follow-up never ran: the blocked call kept the only inflight permit"));
    assert_eq!((s, body.as_str()), (StatusCode::OK, "slept:10"));
}

#[test]
fn a_legitimate_short_sleep_is_not_clamped() {
    let Some(wasm) = probe_wasm() else { return };
    let (r, took) = bounded("short sleep", move |rt| {
        let st = crate::http_tests::fresh_state();
        rt.block_on(deploy(&st, &wasm, 2_000));
        invoke(&st, "sleep:50")
    });
    assert_eq!(r.expect("a 50 ms sleep under a 2 s wall limit succeeds"), b"slept:50");
    assert!(took >= Duration::from_millis(50), "the sleep did not actually sleep: {took:?}");
}
