//! A script frame's own error returned past the wall is a `timeout`; a limit its runner mints stays
//! that limit (ADR-0052). One in-process frame is driven directly: the epoch would trap a deployed
//! script at its wall before it could throw, so the wall here is one second and the epoch ten or more.
//!
//! Needs the built runner (`scripts/build-js-runner.sh`); `RESTACT_REQUIRE_JS=1` makes a missing one fail.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use super::*;
use crate::http_verb::frame::{FrameRules, HttpFrame};
use crate::http_verb::frame_tests::entry;
use crate::http_verb::response::RedirectGrant;
use crate::store::MemStore;
use crate::tests::require_artifact::{missing, Artifact};

const RUNNER_REL: &str = "../examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm";

const WALL_TICKS: u64 = 1_000;
/// For the in-time case, so a loaded machine cannot make it late.
const ROOMY_WALL_TICKS: u64 = 60_000;
/// Spins past the one-second wall by the clock the script reads.
const PASS_WALL: &str = "var t = Date.now(); while (Date.now() - t < 1500) {}";
const REFUSE: &str = "try { response.setStatus(401); } catch (e) {}";
const HEAP: &str = "var a = []; for (;;) { a.push(new Array(100000).fill(1)); }";

/// One HTTP script frame as a deployed one is run, its refusal and outcome handling included.
fn run(body: &str) -> Option<std::result::Result<Vec<u8>, InvokeError>> {
    run_within(WALL_TICKS, body)
}

fn run_within(wall_ticks: u64, body: &str) -> Option<std::result::Result<Vec<u8>, InvokeError>> {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(RUNNER_REL);
    let Ok(runner) = std::fs::read(path) else {
        missing(Artifact::Js, "js-runner.wasm");
        return None;
    };
    let (_store, exec) = super::store_read_fault_tests::setup_on(Arc::new(MemStore::new()));
    let sha = exec.register_script_runtime("text/javascript", &runner).expect("register the runner");
    let ctx = exec.ctx();
    let pre = ctx.pre_for_sha(&sha).expect("pre-instantiate the runner");
    assert!(ctx.tick_ms >= 10, "the epoch deadline must lie well past the wall");
    let mut state = super::store_read_fault_tests::frame(&exec, "alice");
    state.script_heap = Some(frame::SCRIPT_HEAP_BYTES);
    state.http = Some(HttpFrame::root(&entry("POST")).with_rules(Some(FrameRules {
        kind: VerbKind::Action,
        verb_name: Some("run".to_string()),
        grant: RedirectGrant::None,
        listed_origins: Vec::new(),
        declared_types: Vec::new(),
        request_headers: Vec::new(),
        request_query: Vec::new(),
    })));
    let fuel = 1_000_000_000_000;
    state.pool = Arc::new(AtomicU64::new(fuel));
    let script = format!("function handle(i){{ {body} }}");
    let payload = frame::frame(frame::FRAME_HTTP, script.as_bytes(), b"");
    // A wall tick of 1 ms under the engine's own epoch ticks.
    let (r, _store, _) = instantiate_and_call(&ctx.engine, &pre, state, wall_ticks, 1, fuel, payload);
    Some(frame_outcome(r, &mut Default::default(), Some(crate::failure::Language::JavaScript)))
}

fn status_and_code(r: std::result::Result<Vec<u8>, InvokeError>) -> (u16, String) {
    match r {
        Ok(_) => (200, String::new()),
        Err(e) => {
            let (status, code, _) = crate::http_util::invoke_error_parts(e);
            (status.as_u16(), code)
        }
    }
}

fn is(got: (u16, String), status: u16, code: &str, what: &str) {
    assert_eq!((got.0, got.1.as_str()), (status, code), "{what}");
}

#[test]
fn an_in_time_script_error_keeps_its_code() {
    let Some(r) = run_within(ROOMY_WALL_TICKS, "throw new Error('boom');") else { return };
    is(status_and_code(r), 422, "script-error", "a throw inside the wall");
}

/// Control: the spin does carry the script past its wall with the epoch still ahead.
#[test]
fn a_late_script_success_is_a_timeout() {
    let Some(r) = run(&format!("{PASS_WALL} return {{ body: 'ok' }};")) else { return };
    is(status_and_code(r), 504, "timeout", "a success past the wall");
}

/// The timeout is the host's own, so it holds nothing of what the script said (no `restact_failure`).
#[test]
fn a_late_script_error_is_a_timeout() {
    let Some(r) = run(&format!("{PASS_WALL} throw new Error('boom');")) else { return };
    assert!(matches!(r, Err(InvokeError::Timeout)), "got {r:?}");
}

#[test]
fn a_late_script_error_after_a_refused_setter_is_a_timeout() {
    let Some(r) = run(&format!("{REFUSE} {PASS_WALL} throw new Error('boom');")) else { return };
    assert!(matches!(r, Err(InvokeError::Timeout)), "got {r:?}");
}

#[test]
fn a_late_runner_memory_limit_keeps_its_code() {
    let Some(r) = run(&format!("{PASS_WALL} {HEAP}")) else { return };
    is(status_and_code(r), 507, "memory-limit", "a limit the runner mints past the wall");
}

/// Once a call was refused for the wall, a limit the runner mints afterwards does not stand. `obj.delete` is a
/// refusal the script can catch, and the logged line shows it did and ran on to the heap limit.
#[test]
fn a_late_runner_memory_limit_after_a_refused_call_is_a_timeout() {
    use tracing_subscriber::layer::SubscriberExt as _;
    let layer = crate::telemetry::test_capture::CaptureLayer::new();
    let body =
        format!("{PASS_WALL} try {{ obj.delete(); }} catch (e) {{ log('delete answered ' + e.message); }} {HEAP}");
    let r = tracing::subscriber::with_default(tracing_subscriber::registry().with(layer.clone()), || run(&body));
    let Some(r) = r else { return };
    let logged: Vec<_> = layer
        .events()
        .into_iter()
        .filter(|e| e.target == crate::telemetry::facade::TARGET_GUEST)
        .filter_map(|e| e.fields.get("message").cloned())
        .collect();
    assert!(
        logged.iter().any(|m| m.contains("limit passed before this call started")),
        "no wall refusal caught: {r:?} {logged:?}"
    );
    assert!(matches!(r, Err(InvokeError::Timeout)), "got {r:?}");
}
