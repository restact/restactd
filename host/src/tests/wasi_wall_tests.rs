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
const WALL_MS: u64 = 1_500;
/// What "ends within the wall limit" means here: the limit plus a generous margin.
pub(crate) const MARGIN: Duration = Duration::from_secs(5);
/// How long a cell waits for its helper thread before declaring the invocation hung.
const HANG_GUARD: Duration = Duration::from_secs(20);
/// How long a [`setup`] phase may take. Setup compiles runners and components, which a loaded machine with a cold
/// compile cache can stretch well past [`HANG_GUARD`]; no call under test runs in it.
const SETUP_GUARD: Duration = Duration::from_secs(300);

fn probe_wasm() -> Option<Vec<u8>> {
    let p = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("..").join(SDK_CLOCK);
    match std::fs::read(p) {
        Ok(v) => Some(v),
        Err(_) if std::env::var("RESTACT_REQUIRE_SDK").as_deref() == Ok("1") => panic!(
            "RESTACT_REQUIRE_SDK=1 but clock_probe_sdk.wasm is not built (cd examples/clock-probe-sdk && cargo build --release --target wasm32-wasip2)"
        ),
        Err(_) => {
            crate::tests::require_artifact::missing(crate::tests::require_artifact::Artifact::Demo, "clock_probe_sdk.wasm");
            None
        }
    }
}

/// Where a [`bounded`] helper thread is: in a [`setup`] phase or not, and since when.
#[derive(Clone, Copy)]
struct Phase {
    setup: bool,
    since: Instant,
}

thread_local! {
    static PHASE: std::cell::RefCell<Option<Arc<std::sync::Mutex<Phase>>>> = const { std::cell::RefCell::new(None) };
}

fn set_phase(setup: bool) {
    PHASE.with(|p| {
        if let Some(p) = p.borrow().as_ref() {
            *p.lock().unwrap() = Phase { setup, since: Instant::now() };
        }
    });
}

/// Run `f`, the part of a [`bounded`] cell that builds what the call under test needs, under [`SETUP_GUARD`]
/// instead of [`HANG_GUARD`]; the hang clock restarts when it returns. On any other thread it just runs `f`.
pub(crate) fn setup<R>(f: impl FnOnce() -> R) -> R {
    struct Ends;
    impl Drop for Ends {
        fn drop(&mut self) {
            set_phase(false);
        }
    }
    set_phase(true);
    let _ends = Ends;
    f()
}

/// Run `f` on a helper thread with a runtime; fail (not hang) if it does not finish. Everything outside a
/// [`setup`] phase must finish within [`HANG_GUARD`] of the phase's end (or of the start, with none).
pub(crate) fn bounded<T: Send + 'static>(
    what: &str,
    f: impl FnOnce(&tokio::runtime::Runtime) -> T + Send + 'static,
) -> T {
    bounded_by(what, HANG_GUARD, SETUP_GUARD, f)
}

/// [`bounded`] with the two guards named.
fn bounded_by<T: Send + 'static>(
    what: &str,
    hang_guard: Duration,
    setup_guard: Duration,
    f: impl FnOnce(&tokio::runtime::Runtime) -> T + Send + 'static,
) -> T {
    let phase = Arc::new(std::sync::Mutex::new(Phase { setup: false, since: Instant::now() }));
    let (tx, rx) = std::sync::mpsc::channel();
    let p = phase.clone();
    std::thread::spawn(move || {
        PHASE.with(|cell| *cell.borrow_mut() = Some(p));
        let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().unwrap();
        let out = f(&rt);
        let _ = tx.send(out);
        // Never wait on a parked blocking task.
        rt.shutdown_background();
    });
    loop {
        match rx.recv_timeout(Duration::from_millis(100)) {
            Ok(out) => return out,
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => panic!("{what}: the helper thread panicked"),
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                let Phase { setup: in_setup, since } = *phase.lock().unwrap();
                if in_setup {
                    assert!(since.elapsed() < setup_guard, "{what}: setup did not finish within {setup_guard:?}");
                } else {
                    assert!(
                        since.elapsed() < hang_guard,
                        "{what}: still blocked after {hang_guard:?} (the WASI host call is not bounded by the wall limit)"
                    );
                }
            }
        }
    }
}

/// A setup phase longer than the hang guard passes, and the hang clock restarts when it ends.
#[test]
fn bounded_setup_does_not_spend_the_hang_guard() {
    let hang = Duration::from_secs(1);
    let out = bounded_by("slow setup", hang, Duration::from_secs(30), move |_rt| {
        setup(|| std::thread::sleep(hang * 3));
        std::thread::sleep(Duration::from_millis(100));
        "done"
    });
    assert_eq!(out, "done");
}

/// Outside setup, work past the hang guard still fails the cell, including after a setup phase.
#[test]
fn bounded_work_after_setup_past_the_hang_guard_fails() {
    let hang = Duration::from_millis(300);
    let r = std::panic::catch_unwind(|| {
        bounded_by("hung call", hang, Duration::from_secs(30), move |_rt| {
            setup(|| ());
            std::thread::sleep(hang * 10);
        })
    });
    let msg = r.expect_err("a call past the hang guard must fail the cell");
    let msg = msg.downcast_ref::<String>().cloned().unwrap_or_default();
    assert!(msg.contains("hung call: still blocked after"), "{msg}");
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
        .uri(format!("/act/modules?verb=sl:probe&kind=action&wall_ms={wall_ms}"))
        .header(header::CONTENT_TYPE, "application/wasm")
        .body(Body::from(wasm.to_vec()))
        .unwrap();
    let (s, b) = send(st, req).await;
    assert_eq!(s, StatusCode::CREATED, "deploy failed: {b}");
}

async fn call(st: &Arc<crate::app_state::AppState>, input: &str) -> (StatusCode, String) {
    let req = Request::builder().method("POST").uri("/act/sl:probe").body(Body::from(input.to_string())).unwrap();
    send(st, req).await
}

fn state_with_permits(n: usize) -> Arc<crate::app_state::AppState> {
    let st = crate::tests::http_tests::fresh_state();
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
        let st = setup(|| {
            let st = crate::tests::http_tests::fresh_state();
            rt.block_on(deploy(&st, &wasm, WALL_MS));
            st
        });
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
fn wasi_probe_poll_mode_ends_at_the_wall_limit() {
    // The probe's `poll:never` makes the same host calls as `sleep:max` (a `subscribe-duration` and a
    // `block`); `subscribe-instant` and `poll` themselves are covered by the wat cells below.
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
        let st = setup(|| {
            let st = crate::tests::http_tests::fresh_state();
            rt.block_on(deploy(&st, &wasm, WALL_MS));
            st
        });
        let first = invoke(&st, "sleep:max").0;
        (first, invoke(&st, "sleep:10").0)
    });
    assert!(matches!(first, Err(InvokeError::Timeout)), "blocked call: got {first:?}");
    assert_eq!(second.expect("follow-up"), b"slept:10");
}

#[test]
fn http_blocked_call_answers_504_and_releases_its_inflight_permit() {
    let Some(wasm) = probe_wasm() else { return };
    // One permit: if the blocked call keeps it, the follow-up queues forever.
    let (first, second, took) = bounded("http blocked call + follow-up", move |rt| {
        let st = state_with_permits(1);
        setup(|| rt.block_on(deploy(&st, &wasm, WALL_MS)));
        rt.block_on(async {
            let t = Instant::now();
            let first = tokio::time::timeout(MARGIN, call(&st, "sleep:max")).await;
            let took = t.elapsed();
            let second = tokio::time::timeout(MARGIN, call(&st, "sleep:10")).await;
            (first, second, took)
        })
    });
    let (s, body) = first.unwrap_or_else(|_| panic!("blocked call never answered within {MARGIN:?}"));
    assert_eq!(s, StatusCode::GATEWAY_TIMEOUT, "{body}");
    assert!(took < MARGIN, "answered after {took:?}");
    let (s, body) =
        second.unwrap_or_else(|_| panic!("follow-up never ran: the blocked call kept the only inflight permit"));
    assert_eq!((s, body.as_str()), (StatusCode::OK, "slept:10"));
}

#[test]
fn a_legitimate_short_sleep_is_not_clamped() {
    let Some(wasm) = probe_wasm() else { return };
    let (r, took) = bounded("short sleep", move |rt| {
        let st = setup(|| {
            let st = crate::tests::http_tests::fresh_state();
            rt.block_on(deploy(&st, &wasm, 4_000));
            st
        });
        invoke(&st, "sleep:50")
    });
    assert_eq!(r.expect("a 50 ms sleep under a 4 s wall limit succeeds"), b"slept:50");
    assert!(took >= Duration::from_millis(50), "the sleep did not actually sleep: {took:?}");
}

// ---- wat component: subscribe-instant and poll, with no guest work after the wait -----------------
//
// The Rust probe's allocator reaches an epoch check right after a sleep, so it never shows that a
// guest returning Ok straight after a cut wait is answered Timeout. It also cannot call
// `subscribe-instant` or `poll` directly. These components import `@0.2.0` of both interfaces
// (resolved by semver to the host's shadow) and return at once after the wait.

use crate::executors::Executor;
use crate::policy::Policy;
use crate::process_exec::ProcessExecutor;
use crate::store::{FsStore, MemStore, Store as _};
use crate::wasm_exec::{DeployOptions, Limits, VerbKind, WasmtimeExecutor};

/// A verb that waits per `body` (core instructions over `$sub`, `$block`, `$poll`) and then returns ok.
fn wait_component(body: &str) -> Vec<u8> {
    let src = format!(
        r#"(component
  (import "wasi:io/poll@0.2.0" (instance $poll
    (export "pollable" (type $p (sub resource)))
    (export "[method]pollable.block" (func (param "self" (borrow $p))))
    (export "poll" (func (param "in" (list (borrow $p))) (result (list u32))))))
  (alias export $poll "pollable" (type $pollable))
  (import "wasi:clocks/monotonic-clock@0.2.0" (instance $clk
    (alias outer 1 $pollable (type $pp))
    (export "pollable" (type $pe (eq $pp)))
    (export "subscribe-instant" (func (param "when" u64) (result (own $pe))))))
  (core module $libc
    (memory (export "memory") 1)
    (func (export "realloc") (param i32 i32 i32 i32) (result i32) i32.const 512))
  (core instance $libc (instantiate $libc))
  (core func $sub (canon lower (func $clk "subscribe-instant")))
  (core func $block (canon lower (func $poll "[method]pollable.block")))
  (core func $pollf (canon lower (func $poll "poll") (memory (core memory $libc "memory")) (realloc (core func $libc "realloc"))))
  (core module $m
    (import "h" "sub" (func $sub (param i64) (result i32)))
    (import "h" "block" (func $block (param i32)))
    (import "h" "poll" (func $poll (param i32 i32 i32)))
    (import "libc" "memory" (memory 1))
    (func (export "invoke") (param i32 i32) (result i32) (local $h i32)
      {body}
      i32.const 0))
  (core instance $i (instantiate $m
    (with "h" (instance (export "sub" (func $sub)) (export "block" (func $block)) (export "poll" (func $pollf))))
    (with "libc" (instance $libc))))
  (type $err0 (record (field "code" string) (field "message" string)))
  (export $err "invocation-error" (type $err0))
  (type $f (func (param "input" (list u8)) (result (result (list u8) (error $err)))))
  (func (export "invoke") (type $f)
    (canon lift (core func $i "invoke") (memory (core memory $libc "memory")) (realloc (core func $libc "realloc")))))"#
    );
    wat::parse_str(&src).expect("fixture is valid WAT")
}

/// `subscribe-instant(u64::MAX)` then `pollable.block`.
fn instant_block() -> Vec<u8> {
    wait_component("i64.const -1 call $sub call $block")
}

/// `poll([subscribe-instant(u64::MAX)])`.
fn instant_poll() -> Vec<u8> {
    wait_component("i32.const 64 i64.const -1 call $sub i32.store i32.const 64 i32.const 1 i32.const 128 call $poll")
}

pub(crate) fn wait_opts() -> DeployOptions {
    DeployOptions {
        http: None,
        kind: VerbKind::Action,
        limits: Limits { wall_clock_ms: 300, ..Limits::default() },
        allowed_calls: Default::default(),
        source_media_type: "application/wasm".to_string(),
        policy: Policy::default_for("anonymous"),
        grant_compose: false,
        grant_data: false,
        grant_event: false,
        grant_llm: false,
        produces: None,
        description: None,
        requires: Vec::new(),
        schemas: Default::default(),
        runs_as_owner: false,
        invoker_grant: false,
        paused: false,
        deployed_by: None,
        stamp: Default::default(),
    }
}

/// Deploy `wasm` on both backends and assert each ends with Timeout within the margin.
fn assert_wat_ends_at_wall(what: &'static str, wasm: Vec<u8>) {
    let Some(bin) = crate::tests::delegation_stamp_tests::host_binary() else {
        crate::tests::require_artifact::missing(crate::tests::require_artifact::Artifact::Demo, "restactd binary");
        return;
    };
    let out = bounded(what, move |_rt| {
        let dir = tempfile::tempdir().unwrap();
        let inproc: Arc<dyn Executor> = Arc::new(WasmtimeExecutor::new(Arc::new(MemStore::new())).unwrap());
        let inner =
            WasmtimeExecutor::new(Arc::new(FsStore::open(crate::store::fs_store_root(dir.path())).unwrap())).unwrap();
        let mut pe = ProcessExecutor::new(inner, Some(dir.path().to_str().unwrap().to_string())).unwrap();
        pe.set_confinement(None);
        FsStore::open(crate::store::fs_store_root(dir.path())).unwrap().page_token_key(&[7u8; 32]).unwrap();
        pe.with_test_compile_child();
        pe.set_exe(bin);
        pe.set_worker_timeout_ms(10_000);
        let process: Arc<dyn Executor> = Arc::new(pe);
        let mut res = Vec::new();
        for (name, exec) in [("in-process", inproc), ("process-isolation", process)] {
            setup(|| exec.deploy("wl:wat", &wasm, wait_opts()).expect("deploy"));
            let t = Instant::now();
            let r = exec.invoke("wl:wat", Some(VerbKind::Action), &Principal::anonymous(), Vec::new());
            res.push((name, r, t.elapsed()));
        }
        res
    });
    for (name, r, took) in out {
        assert!(matches!(r, Err(InvokeError::Timeout)), "{what} / {name}: want Err(Timeout), got {r:?}");
        assert!(took < MARGIN, "{what} / {name}: ended after {took:?}, wall limit is 300 ms");
    }
}

#[test]
fn wat_subscribe_instant_block_ends_at_the_wall_limit() {
    assert_wat_ends_at_wall("subscribe-instant + block", instant_block());
}

#[test]
fn wat_poll_ends_at_the_wall_limit() {
    assert_wat_ends_at_wall("poll", instant_poll());
}
