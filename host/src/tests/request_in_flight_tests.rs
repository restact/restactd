//! A repeat under the `Idempotency-Key` of a request that is still running is `409 request-in-flight` with
//! `Retry-After: 1`, a code only the server attests. A native verb held on a latch keeps the first one running.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use axum::body::Body;
use axum::http::{header, HeaderMap, Request, StatusCode};
use tower::ServiceExt;

use crate::app_state::AppState;
use crate::store::MemStore;
use crate::tests::grants_tests::{token, SECRET};
use crate::wasm_exec::{NativeHandler, NativeVerbSpec, VerbKind, WasmtimeExecutor};

const WAIT: Duration = Duration::from_secs(10);

#[derive(Default)]
struct Latch {
    open: Mutex<bool>,
    cv: Condvar,
    runs: AtomicUsize,
}

impl Latch {
    fn release(&self) {
        *self.open.lock().unwrap() = true;
        self.cv.notify_all();
    }
}

/// Opens the latch on drop, so a failing test leaves no thread parked.
struct ReleaseOnDrop(Arc<Latch>);
impl Drop for ReleaseOnDrop {
    fn drop(&mut self) {
        self.0.release();
    }
}

fn host() -> (Arc<AppState>, Arc<Latch>) {
    let exec = WasmtimeExecutor::new(Arc::new(MemStore::new())).expect("executor");
    let latch = Arc::new(Latch::default());
    let held = latch.clone();
    let handler: NativeHandler = Arc::new(move |_| {
        held.runs.fetch_add(1, Ordering::SeqCst);
        let open = held.open.lock().unwrap();
        let _unused = held.cv.wait_timeout_while(open, WAIT, |open| !*open).unwrap();
        Ok(b"done".to_vec())
    });
    let spec = NativeVerbSpec::new(VerbKind::Action, crate::policy::Policy::default_for("alice"));
    exec.register_native_verb("rif:hold", spec, handler);
    (crate::tests::http_tests::mk_state(Arc::new(exec), Some(SECRET.to_vec()), Default::default()), latch)
}

async fn post(st: Arc<AppState>, respond_async: bool) -> (StatusCode, HeaderMap, String) {
    let mut b = Request::builder()
        .method("POST")
        .uri("/act/rif:hold")
        .header(header::HOST, "localhost")
        .header(header::AUTHORIZATION, format!("Bearer {}", token("alice")))
        .header("idempotency-key", "k-1");
    if respond_async {
        b = b.header("prefer", "respond-async");
    }
    let resp = crate::build_router(st, Vec::new()).oneshot(b.body(Body::empty()).unwrap()).await.unwrap();
    let (status, headers) = (resp.status(), resp.headers().clone());
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    (status, headers, String::from_utf8_lossy(&bytes).into_owned())
}

async fn until_running(latch: &Latch) {
    let t = Instant::now();
    while latch.runs.load(Ordering::SeqCst) == 0 {
        assert!(t.elapsed() < WAIT, "the first request never reached the verb");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

fn assert_in_flight(r: &(StatusCode, HeaderMap, String), what: &str) {
    assert_eq!(r.0, StatusCode::CONFLICT, "{what}: {}", r.2);
    let body: serde_json::Value = serde_json::from_str(&r.2).expect("a problem body");
    assert_eq!(body["restact_code"], "request-in-flight", "{what}: {}", r.2);
    let retry: Vec<_> = r.1.get_all(header::RETRY_AFTER).iter().collect();
    assert_eq!(retry, ["1"], "{what}: Retry-After");
}

async fn repeat_of_a_running_request(respond_async: bool) {
    let (st, latch) = host();
    let _free = ReleaseOnDrop(latch.clone());
    let first = tokio::spawn(post(st.clone(), false));
    until_running(&latch).await;

    let repeat = post(st.clone(), respond_async).await;
    assert_in_flight(&repeat, "a repeat while the first runs");

    latch.release();
    let first = first.await.unwrap();
    assert_eq!(first.0, StatusCode::OK, "{}", first.2);
    let after = post(st.clone(), false).await;
    assert_eq!((after.0, after.2.as_str()), (StatusCode::OK, "done"), "the finished result replays");
    assert_eq!(after.1.get(header::RETRY_AFTER), None);
    assert_eq!(latch.runs.load(Ordering::SeqCst), 1, "the verb ran once");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_repeat_of_a_running_keyed_action_is_request_in_flight() {
    repeat_of_a_running_request(false).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_respond_async_repeat_of_a_running_keyed_action_is_request_in_flight() {
    repeat_of_a_running_request(true).await;
}

/// An accepted asynchronous start is a result already, so its repeat replays the `202` while the verb still runs.
#[tokio::test(flavor = "multi_thread")]
async fn a_repeat_of_an_accepted_async_start_replays_its_202() {
    let (st, latch) = host();
    let _free = ReleaseOnDrop(latch.clone());
    let first = post(st.clone(), true).await;
    assert_eq!(first.0, StatusCode::ACCEPTED, "{}", first.2);
    until_running(&latch).await;
    let repeat = post(st.clone(), true).await;
    assert_eq!(repeat.0, StatusCode::ACCEPTED, "{}", repeat.2);
    assert_eq!(repeat.1.get(header::LOCATION), first.1.get(header::LOCATION));
}
