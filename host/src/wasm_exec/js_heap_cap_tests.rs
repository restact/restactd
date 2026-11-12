//! The JS runner's per-call heap cap (ADR-0171): bit 0x80 of the frame's mode byte says a little-endian
//! u32 heap cap in bytes follows it. The cap only lowers the runner's built-in 24 MiB heap, and
//! restactd itself never sends one, so these cells build the flagged frame with a test-only encoder and
//! drive the built `js_runner.wasm` directly. Needs a runner built from this source
//! (`scripts/build-js-runner.sh`); `RESTACT_REQUIRE_JS=1` makes a missing one fail.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use super::*;
use crate::store::MemStore;

const MIB: usize = 1024 * 1024;
/// The smallest cap the runner accepts: the measured minimum heap that runs a trivial script with every
/// binding installed, rounded up to a whole MiB (`MIN_SCRIPT_HEAP_BYTES` in the runner).
const FLOOR: u32 = 1024 * 1024;
const FLAG: u8 = 0x80;

const TRIVIAL: &str = "function invoke(i) { return i; }";

/// A script that retains `mib` MiB of distinct one-MiB strings and answers how many it kept.
fn retains(mib: usize) -> String {
    format!("function invoke(i){{ var keep = []; for (var k = 0; k < {mib}; k++) keep.push('x'.repeat(1048576) + k); return String(keep.length); }}")
}

/// The flagged frame: `RA`, `mode | 0x80`, the cap, then the script length, script and input.
fn capped_frame(mode: u8, cap: u32, script: &str, input: &[u8]) -> Vec<u8> {
    let mut f = vec![0x52, 0x41, mode | FLAG];
    f.extend_from_slice(&cap.to_le_bytes());
    f.extend_from_slice(&(script.len() as u32).to_le_bytes());
    f.extend_from_slice(script.as_bytes());
    f.extend_from_slice(input);
    f
}

fn uncapped_frame(mode: u8, script: &str) -> Vec<u8> {
    frame::frame(mode, script.as_bytes(), b"")
}

type Outcome = std::result::Result<Vec<u8>, InvokeError>;

/// Run each payload in turn on the one pre-instantiated runner. None when the runner is not built.
fn run_frames(payloads: Vec<Vec<u8>>) -> Option<Vec<Outcome>> {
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
    let fuel = 100_000_000_000;
    let deadline = (30_000 / ctx.tick_ms).max(1);
    let mut out = Vec::new();
    for payload in payloads {
        let mut state = super::store_read_fault_tests::frame(&exec, "alice");
        state.wasi = clocks::verb_wasi_ctx(&crate::wasi_limits::WasiLimits::default());
        state.pool = Arc::new(AtomicU64::new(fuel));
        let (r, store) = instantiate_and_call(&ctx.engine, &pre, state, deadline, ctx.tick_ms, fuel, payload);
        let left = store.get_fuel().unwrap_or(0);
        assert!(left > fuel / 2, "the script must cost a small part of the fuel, so only the runner can trip: {left} left");
        out.push(r);
    }
    Some(out)
}

fn guest_code(r: &Outcome) -> (String, String) {
    match r {
        Err(InvokeError::Guest { code, message }) => (code.clone(), message.clone()),
        other => panic!("expected a guest error, got {other:?}"),
    }
}

/// Heap exhaustion answers what it answers with no cap: the engine's `script-error`, out of memory.
fn assert_memory_limit(r: &Outcome, what: &str) {
    let (code, message) = guest_code(r);
    assert_eq!(code, "script-error", "{what}: {message}");
    assert!(message.contains("out of memory"), "{what}: not an out-of-memory error: {message}");
}

fn assert_frame_error(r: &Outcome, what: &str) {
    let (code, message) = guest_code(r);
    assert_eq!(code, "internal", "{what}: a malformed frame is a host fault, not memory-limit: {message}");
}

/// A call that retains about 8 MiB succeeds with no cap and fails out of memory under a 4 MiB cap,
/// on the same runner.
#[test]
fn a_cap_below_what_the_script_retains_is_memory_limit() {
    let script = retains(8);
    let Some(r) = run_frames(vec![
        uncapped_frame(frame::FRAME_RUN, &script),
        capped_frame(frame::FRAME_RUN, (4 * MIB) as u32, &script, b""),
    ]) else {
        return;
    };
    assert_eq!(r[0].as_ref().expect("control: 8 MiB fits the built-in heap"), b"8");
    assert_memory_limit(&r[1], "a 4 MiB cap over an 8 MiB script");
}

/// A cap above the built-in heap is not an error and does not raise it: 30 MiB still fails.
#[test]
fn a_cap_above_the_built_in_heap_does_not_raise_it() {
    let script = retains(30);
    let Some(r) = run_frames(vec![
        capped_frame(frame::FRAME_RUN, (64 * MIB) as u32, &script, b""),
        capped_frame(frame::FRAME_RUN, (64 * MIB) as u32, &retains(8), b""),
    ]) else {
        return;
    };
    assert_memory_limit(&r[0], "a 64 MiB cap leaves the 24 MiB heap");
    assert_eq!(r[1].as_ref().expect("a cap above 24 MiB is accepted, not refused"), b"8");
}

/// The floor: a trivial script runs at it and a frame one byte under it is a frame error.
#[test]
fn the_floor_runs_a_trivial_script_and_one_byte_under_is_a_frame_error() {
    let Some(r) = run_frames(vec![
        capped_frame(frame::FRAME_RUN, FLOOR, TRIVIAL, b"\"hi\""),
        capped_frame(frame::FRAME_RUN, FLOOR - 1, TRIVIAL, b"\"hi\""),
        capped_frame(frame::FRAME_HTTP, FLOOR, TRIVIAL, b"\"hi\""),
        capped_frame(frame::FRAME_HTTP, FLOOR - 1, TRIVIAL, b"\"hi\""),
        capped_frame(frame::FRAME_RUN, 0, TRIVIAL, b""),
    ]) else {
        return;
    };
    assert_eq!(r[0].as_ref().expect("a trivial script runs at the floor"), b"\"hi\"");
    assert_frame_error(&r[1], "one byte under the floor, mode 0x01");
    assert_eq!(r[2].as_ref().expect("a trivial script runs at the floor in mode 0x03"), b"\"hi\"");
    assert_frame_error(&r[3], "one byte under the floor, mode 0x03");
    assert_frame_error(&r[4], "a zero cap");
}

/// Mode 0x03 honours the cap like mode 0x01.
#[test]
fn http_mode_honours_the_cap() {
    let script = retains(8);
    let Some(r) = run_frames(vec![
        uncapped_frame(frame::FRAME_HTTP, &script),
        capped_frame(frame::FRAME_HTTP, (4 * MIB) as u32, &script, b""),
    ]) else {
        return;
    };
    assert_eq!(r[0].as_ref().expect("control: 8 MiB fits the built-in heap in mode 0x03"), b"8");
    assert_memory_limit(&r[1], "a 4 MiB cap in mode 0x03");
}

/// A capped call leaves nothing behind: the next uncapped call on the same runner has the full heap.
#[test]
fn a_capped_call_does_not_shrink_the_next_call() {
    let script = retains(20);
    let Some(r) = run_frames(vec![
        capped_frame(frame::FRAME_RUN, (4 * MIB) as u32, &script, b""),
        uncapped_frame(frame::FRAME_RUN, &script),
        capped_frame(frame::FRAME_RUN, (4 * MIB) as u32, &script, b""),
    ]) else {
        return;
    };
    assert_memory_limit(&r[0], "the capped call");
    assert_eq!(r[1].as_ref().expect("the next uncapped call gets the full 24 MiB again"), b"20");
    assert_memory_limit(&r[2], "a capped call after an uncapped one is capped again");
}

/// Validate mode accepts the flag and compiles under the cap.
#[test]
fn validate_mode_accepts_the_flag() {
    let Some(r) = run_frames(vec![
        capped_frame(frame::FRAME_VALIDATE, FLOOR, TRIVIAL, b""),
        capped_frame(frame::FRAME_VALIDATE, FLOOR - 1, TRIVIAL, b""),
        capped_frame(frame::FRAME_VALIDATE, FLOOR, "function invoke(", b""),
    ]) else {
        return;
    };
    assert_eq!(r[0].as_ref().expect("a flagged validate frame compiles"), b"");
    assert_frame_error(&r[1], "a validate cap under the floor");
    let (code, message) = guest_code(&r[2]);
    assert_eq!(code, "syntax-error", "a bad script is still a syntax error under the cap: {message}");
}

/// A frame that sets a bit other than 0x80, or names an unknown mode, or cuts off inside the cap
/// field, fails closed; an attacker-shaped options block never runs the script.
#[test]
fn malformed_flagged_frames_fail_closed() {
    let mut reserved = capped_frame(frame::FRAME_RUN, FLOOR, TRIVIAL, b"");
    reserved[2] |= 0x40;
    let unknown_mode = capped_frame(0x05, FLOOR, TRIVIAL, b"");
    // The flag set, then only two of the four cap bytes.
    let mut short = vec![0x52, 0x41, FLAG | frame::FRAME_RUN];
    short.extend_from_slice(&[0x00, 0x10]);
    // A script length that runs past the end, behind a valid cap.
    let mut oob = vec![0x52, 0x41, FLAG | frame::FRAME_RUN];
    oob.extend_from_slice(&FLOOR.to_le_bytes());
    oob.extend_from_slice(&100u32.to_le_bytes());
    oob.extend_from_slice(b"short");
    let Some(r) = run_frames(vec![reserved, unknown_mode, short, oob]) else { return };
    assert_frame_error(&r[0], "reserved bit 0x40");
    assert_frame_error(&r[1], "unknown mode under the flag");
    assert_frame_error(&r[2], "a frame too short for its cap field");
    assert_frame_error(&r[3], "a script length past the end after the cap");
}
