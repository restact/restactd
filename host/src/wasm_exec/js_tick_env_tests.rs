//! The JS runner's interrupt cap is lowered by the embedder through the WASI environment, and
//! restactd never presents a guest any environment, so the variable cannot apply here.
//!
//! * One test pins that every guest context restactd builds has an empty environment and no arguments
//!   (both executor backends build theirs through `verb_wasi_ctx`).
//! * Another runs the built runner with `RESTACT_JS_MAX_TICKS` in the guest's WASI context and checks
//!   the runner honours it, with host fuel far above the script's cost so only the runner can trip.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use super::*;
use crate::store::MemStore;
use wasmtime_wasi::cli::WasiCliCtxView;
use wasmtime_wasi::p2::bindings::cli::environment::Host as _;

/// A script that costs the runner about 200 interrupt ticks, nowhere near the host's fuel.
const BUSY: &str = "function invoke(i){ var s = 0; for (var k = 0; k < 1000000; k++) s += k; return s; }";
const BUSY_OUT: &[u8] = b"499999500000";

/// The context `verb_wasi_ctx` builds carries no environment and no arguments, so nothing in
/// restactd's own environment (or a verb's request) can reach a guest's `RESTACT_JS_MAX_TICKS`.
#[test]
fn verb_wasi_ctx_presents_an_empty_environment_and_no_arguments() {
    let mut wasi = clocks::verb_wasi_ctx(&crate::wasi_limits::WasiLimits::default());
    let mut table = ResourceTable::new();
    let mut view = WasiCliCtxView { ctx: wasi.cli(), table: &mut table };
    assert!(view.get_environment().unwrap().is_empty(), "a guest must see no environment");
    assert!(view.get_arguments().unwrap().is_empty(), "a guest must see no arguments");
}

/// Run the built JS runner with `wasi` as its guest context and return the invocation result.
/// None when the runner is not built (the caller skips through `require_artifact`).
fn run_runner(wasi: WasiCtx, script: &str) -> Option<std::result::Result<Vec<u8>, InvokeError>> {
    run_runner_in_mode(wasi, script, frame::FRAME_RUN)
}

/// [`run_runner`] with the frame's mode byte chosen, so an HTTP verb's frame (mode 0x03) can be driven.
fn run_runner_in_mode(wasi: WasiCtx, script: &str, mode: u8) -> Option<std::result::Result<Vec<u8>, InvokeError>> {
    let js = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm");
    let Ok(runner) = std::fs::read(js) else {
        crate::tests::require_artifact::missing(crate::tests::require_artifact::Artifact::Js, "js-runner.wasm");
        return None;
    };
    let (_store, exec) = super::store_read_fault_tests::setup_on(Arc::new(MemStore::new()));
    let sha = exec.register_script_runtime("text/javascript", &runner).expect("register js runner");
    let ctx = exec.ctx();
    let pre = ctx.pre_for_sha(&sha).expect("pre-instantiate the runner");
    let mut state = super::store_read_fault_tests::frame(&exec, "alice");
    state.wasi = wasi;
    let fuel = 100_000_000_000;
    state.pool = Arc::new(AtomicU64::new(fuel));
    let payload = frame::frame(mode, script.as_bytes(), b"");
    let deadline = (30_000 / ctx.tick_ms).max(1);
    let (r, store, _) = instantiate_and_call(&ctx.engine, &pre, state, deadline, ctx.tick_ms, fuel, payload);
    let left = store.get_fuel().unwrap_or(0);
    assert!(left > fuel / 2, "the script must cost a small part of the fuel, so only the runner can trip: {left} left");
    Some(r)
}

fn limits() -> crate::wasi_limits::WasiLimits {
    crate::wasi_limits::WasiLimits::default()
}

/// A guest context that carries `RESTACT_JS_MAX_TICKS=20` makes the shipped runner cut a
/// script of about 200 ticks with its own `cpu-budget`; the same script under restactd's
/// empty environment finishes. Needs a runner built from this source (`scripts/build-js-runner.sh`).
#[test]
fn the_built_runner_honours_the_wasi_environment_cap() {
    let Some(control) = run_runner(clocks::verb_wasi_ctx(&limits()), BUSY) else { return };
    assert_eq!(control.expect("control: an empty environment leaves the built-in cap"), BUSY_OUT);

    let capped = WasiCtxBuilder::new().env("RESTACT_JS_MAX_TICKS", "20").max_random_size(limits().random_bytes).build();
    let Some(r) = run_runner(capped, BUSY) else { return };
    match r {
        Err(InvokeError::Guest { code, message }) => {
            assert_eq!(code, "cpu-budget", "{message}");
            assert_eq!(message, "script CPU budget exhausted");
        }
        other => panic!("RESTACT_JS_MAX_TICKS=20 must trip the runner's own cpu-budget, got {other:?}"),
    }
}

/// A JS verb runs under the smallest random cap boot accepts (256 bytes, getentropy's chunk): the runner's
/// per-runtime and per-context draws must fit it on both backends, which build their context here.
#[test]
fn a_js_verb_runs_at_the_smallest_accepted_random_cap() {
    let at_floor = crate::wasi_limits::WasiLimits { random_bytes: 256, ..limits() };
    let Some(r) =
        run_runner(clocks::verb_wasi_ctx(&at_floor), "function invoke(i){ return String(Math.random() < 1); }")
    else {
        return;
    };
    assert_eq!(r.expect("a JS call must run at a random cap of 256"), b"true");
}

/// `crypto.getRandomValues` fills 64 KiB and `crypto.randomUUID` answers under the smallest random cap boot accepts: the
/// host grants at most 256 bytes a call, so the runner must draw in chunks of that size (restactd#2198).
#[test]
fn a_js_verb_draws_64_kib_and_a_uuid_at_the_smallest_accepted_random_cap() {
    let at_floor = crate::wasi_limits::WasiLimits { random_bytes: 256, ..limits() };
    let src = r#"function invoke(i) {
        var a = new Uint8Array(65536);
        if (crypto.getRandomValues(a) !== a) return 'not the same object';
        var empty = 0;
        for (var c = 0; c < 256; c++) { var any = false; for (var k = 0; k < 256; k++) { if (a[c * 256 + k] !== 0) { any = true; break; } } if (!any) empty++; }
        var u = crypto.randomUUID();
        var shaped = /^[0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$/.test(u);
        return 'empty-chunks=' + empty + ' uuid=' + shaped;
    }"#;
    let Some(r) = run_runner(clocks::verb_wasi_ctx(&at_floor), src) else { return };
    assert_eq!(
        r.expect("crypto must run at a random cap of 256"),
        b"empty-chunks=0 uuid=true",
        "every 256-byte chunk of the 64 KiB view must hold random bytes"
    );
}

/// Two instances under the production context draw different first Math.random values: the seed is fresh per call.
#[test]
fn production_instances_draw_different_math_random_values() {
    let src = "function invoke(i){ return String(Math.random()); }";
    let Some(a) = run_runner(clocks::verb_wasi_ctx(&limits()), src) else { return };
    let b = run_runner(clocks::verb_wasi_ctx(&limits()), src).expect("second run");
    assert_ne!(
        a.expect("first call"),
        b.expect("second call"),
        "two production instances must not share a Math.random seed"
    );
}

/// A malformed value fails the frame closed under the real wasm runner, never falling back.
#[test]
fn the_built_runner_fails_closed_on_a_malformed_environment_cap() {
    let bad = WasiCtxBuilder::new().env("RESTACT_JS_MAX_TICKS", "abc").max_random_size(limits().random_bytes).build();
    let Some(r) = run_runner(bad, "function invoke(i){ return 1; }") else { return };
    match r {
        Err(InvokeError::Guest { code, message }) => {
            assert_eq!(code, "internal", "{message}");
            assert!(message.contains("RESTACT_JS_MAX_TICKS"), "{message}");
        }
        other => panic!("a malformed cap must fail the frame with internal, got {other:?}"),
    }
}

/// An HTTP verb's frame (mode 0x03) runs under the embedder's cap too: the same script that finishes
/// under the built-in cap is cut with `cpu-budget` at `RESTACT_JS_MAX_TICKS=20`.
#[test]
fn the_built_runner_honours_the_environment_cap_in_http_mode() {
    let Some(control) = run_runner_in_mode(clocks::verb_wasi_ctx(&limits()), BUSY, frame::FRAME_HTTP) else { return };
    assert_eq!(control.expect("control: an HTTP frame under the built-in cap runs"), BUSY_OUT);

    let capped = WasiCtxBuilder::new().env("RESTACT_JS_MAX_TICKS", "20").max_random_size(limits().random_bytes).build();
    let Some(r) = run_runner_in_mode(capped, BUSY, frame::FRAME_HTTP) else { return };
    match r {
        Err(InvokeError::Guest { code, message }) => assert_eq!(code, "cpu-budget", "{message}"),
        other => panic!("an HTTP frame must honour RESTACT_JS_MAX_TICKS=20, got {other:?}"),
    }
}
