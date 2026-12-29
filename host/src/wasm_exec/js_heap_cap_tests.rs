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

/// Run each payload in turn, each on a fresh instance of the one pre-instantiated runner. None when the runner is not built.
fn run_frames(payloads: Vec<Vec<u8>>) -> Option<Vec<Outcome>> {
    run_frames_in(64 * MIB, payloads)
}

/// `run_frames` under a store memory limit of `max_memory` bytes.
fn run_frames_in(max_memory: usize, payloads: Vec<Vec<u8>>) -> Option<Vec<Outcome>> {
    run_frames_flagged(max_memory, payloads).map(|v| v.into_iter().map(|(r, _)| r).collect())
}

/// `run_frames_in`, with each frame's store `oom` flag: set when the store limit refused a grow.
fn run_frames_flagged(max_memory: usize, payloads: Vec<Vec<u8>>) -> Option<Vec<(Outcome, bool)>> {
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
        state.max_memory = max_memory;
        let (r, store, _) = instantiate_and_call(&ctx.engine, &pre, state, deadline, ctx.tick_ms, fuel, payload);
        let left = store.get_fuel().unwrap_or(0);
        assert!(
            left > fuel / 2,
            "the script must cost a small part of the fuel, so only the runner can trip: {left} left"
        );
        out.push((r, store.data().oom));
    }
    Some(out)
}

fn guest_code(r: &Outcome) -> (String, String) {
    match r {
        Err(InvokeError::Guest { code, message }) => (code.clone(), message.clone()),
        other => panic!("expected a guest error, got {other:?}"),
    }
}

/// Heap exhaustion is the verb's memory limit: the runner's `memory-limit` with its fixed text, never the
/// engine's `script-error` and never a message the script could have written.
fn assert_out_of_memory(r: &Outcome, what: &str) {
    let (code, message) = guest_code(r);
    assert_eq!(code, "memory-limit", "{what}: {message}");
    assert!(message.contains("heap limit exceeded"), "{what}: not the runner's heap-limit text: {message}");
}

fn assert_frame_error(r: &Outcome, what: &str) {
    let (code, message) = guest_code(r);
    assert_eq!(code, "internal", "{what}: a malformed frame is a host fault, not a heap error: {message}");
}

/// A call that retains about 8 MiB succeeds with no cap and fails out of memory under a 4 MiB cap,
/// with a fresh instance per call.
#[test]
fn a_cap_below_what_the_script_retains_is_out_of_memory() {
    let script = retains(8);
    let Some(r) = run_frames(vec![
        uncapped_frame(frame::FRAME_RUN, &script),
        capped_frame(frame::FRAME_RUN, (4 * MIB) as u32, &script, b""),
    ]) else {
        return;
    };
    assert_eq!(r[0].as_ref().expect("control: 8 MiB fits the built-in heap"), b"8");
    assert_out_of_memory(&r[1], "a 4 MiB cap over an 8 MiB script");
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
    assert_out_of_memory(&r[0], "a 64 MiB cap leaves the 24 MiB heap");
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
    assert_out_of_memory(&r[1], "a 4 MiB cap in mode 0x03");
}

/// A capped call leaves nothing behind: the next uncapped call has the full heap (the same-instance case is the runner's own unit test).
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
    assert_out_of_memory(&r[0], "the capped call");
    assert_eq!(r[1].as_ref().expect("the next uncapped call gets the full 24 MiB again"), b"20");
    assert_out_of_memory(&r[2], "a capped call after an uncapped one is capped again");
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

/// A compile that needs more than a low cap fails under it: a ~2 MiB string literal does not fit a
/// 1 MiB heap, so a validate frame that dropped the cap would pass it. The same source unflagged
/// compiles under the built-in heap.
#[test]
fn validate_mode_applies_the_cap_to_its_compile() {
    let big = format!("var s = '{}'; function invoke(i) {{ return i; }}", "x".repeat(2 * MIB));
    let Some(r) = run_frames(vec![
        capped_frame(frame::FRAME_VALIDATE, FLOOR, &big, b""),
        uncapped_frame(frame::FRAME_VALIDATE, &big),
    ]) else {
        return;
    };
    let (code, message) = guest_code(&r[0]);
    assert_eq!(code, "syntax-error", "{message}");
    assert!(message.contains("out of memory"), "not an out-of-memory failure: {message}");
    assert_eq!(r[1].as_ref().expect("uncapped, the same source compiles"), b"");
}

/// The runner holds a call's payload once, not twice, so restactd's default 32 MiB store limit still
/// takes a large input. Sized by measurement: with one copy of the payload, inputs up to 10 MiB run
/// and 11 MiB do not; with a second copy of the payload, 7 MiB runs and 8 MiB does not. 9 MiB sits
/// in the band that tells the two apart.
#[test]
fn a_large_input_fits_the_default_store_limit() {
    let script = "function invoke(i) { return String(i.length); }";
    let input = vec![b'a'; 9 * MIB];
    let Some(r) = run_frames_in(32 * MIB, vec![frame::frame(frame::FRAME_RUN, script.as_bytes(), &input)]) else {
        return;
    };
    assert_eq!(r[0].as_ref().expect("a 9 MiB input runs under the default limit"), (9 * MIB).to_string().as_bytes());
}

/// The runner's declared linear-memory maximum, in pages. Declared by `examples/js-runner/build.rs`
/// (ADR-0171 D9): the one memory bound an embedder with no outside limiter gets.
const RUNNER_MAX_PAGES: u64 = 2560;

/// Read from the built artifact, since the flag is applied at link time and no source states it.
#[test]
fn the_runner_declares_a_linear_memory_maximum_of_2560_pages() {
    use wasmparser::{Parser, Payload};
    let js = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm");
    let Ok(bytes) = std::fs::read(js) else {
        crate::tests::require_artifact::missing(crate::tests::require_artifact::Artifact::Js, "js-runner.wasm");
        return;
    };
    let mut maxima = Vec::new();
    for payload in Parser::new(0).parse_all(&bytes) {
        if let Payload::MemorySection(reader) = payload.expect("parse js_runner.wasm") {
            for m in reader {
                maxima.push(m.expect("memory entry").maximum);
            }
        }
    }
    assert_eq!(maxima, vec![Some(RUNNER_MAX_PAGES)], "the runner's defined memories and their maxima, in pages");
}

fn repeat_char(c: char, n: usize) -> Vec<u8> {
    std::iter::repeat_n(c, n).collect::<String>().into_bytes()
}

/// Guard: the worst inputs measured to succeed fit under a store limit 25% below the declared maximum
/// (128 MiB = 2560 pages / 1.25), so the maximum leaves the headroom it was sized for.
#[test]
fn the_worst_measured_input_fits_a_quarter_under_the_maximum() {
    let len = "function invoke(i){ return String(i.length); }";
    let echo = "function invoke(i){ return i; }";
    // Fills the heap to within a few arrays of its cap with 64 KiB typed arrays (running out is uncatchable), frees two,
    // then echoes CJK input: the worst valid-UTF-8 HTTP case.
    let cjk_fill = "function invoke(i){ var k = []; try { for (var n = 0; n < 248; n++) k.push(new Uint8Array(65536)); } catch (e) {} k.pop(); k.pop(); return i; }";
    // 46 MiB of UTF-8 (two bytes a character) and 12 MiB of UTF-8 (three bytes a character).
    let latin = repeat_char('\u{e9}', 23 * MIB);
    let bad_utf8 = vec![0xFFu8; 12032 * 1024];
    let ascii = vec![b'a'; 23 * MIB];
    let cjk = repeat_char('\u{4e00}', 4 * MIB);
    let Some(r) = run_frames_flagged(
        128 * MIB,
        vec![
            frame::frame(frame::FRAME_RUN, len.as_bytes(), &latin),
            frame::frame(frame::FRAME_RUN, len.as_bytes(), &bad_utf8),
            frame::frame(frame::FRAME_RUN, echo.as_bytes(), &ascii),
            frame::frame(frame::FRAME_RUN, cjk_fill.as_bytes(), &cjk),
        ],
    ) else {
        return;
    };
    // A refused grow at the store limit can surface as QuickJS's own out-of-memory `script-error`, so the
    // store's flag, not the outcome, says which bound was hit.
    let check = |what: &str, (r, oom): &(Outcome, bool), want: &[u8]| {
        match r {
        Ok(v) => assert_eq!(v, want, "{what}"),
        Err(e) if *oom => panic!("{what}: the store limit refused a grow, so the linear peak passed 128 MiB; re-measure the declared maximum ({e:?})"),
        Err(e) => panic!("{what}: failed with no grow refused, so the heap baseline moved; lower the input ({e:?})"),
    }
    };
    check("latin-1 46 MiB", &r[0], b"24117248");
    check("invalid utf-8", &r[1], b"12320768");
    check("ascii 23 MiB", &r[2], &ascii);
    check("cjk 12 MiB", &r[3], &cjk);
}

/// The fill above sits near the cap: 8 more arrays of the same size end the call in memory-limit, so a heap that gets
/// cheaper per array, or a cap that moves, shows here rather than leaving the guard passing with room to spare.
#[test]
fn the_fill_the_guard_uses_is_near_the_heap_cap() {
    let fill =
        "function invoke(i){ var k = []; for (var n = 0; n < 256; n++) k.push(new Uint8Array(65536)); return i; }";
    let cjk = repeat_char('\u{4e00}', 4 * MIB);
    let Some(r) = run_frames_in(128 * MIB, vec![frame::frame(frame::FRAME_RUN, fill.as_bytes(), &cjk)]) else {
        return;
    };
    assert_out_of_memory(&r[0], "256 arrays of 64 KiB");
}

/// An input whose copies outgrow the runner's declared maximum is the verb's memory limit (507), not a
/// heap `script-error` and not a trap. The store limit is raised so only the runner's maximum can bind.
/// Peaks near 300 MiB resident (input, frame, runner growth).
#[test]
fn growth_past_the_runner_maximum_is_a_memory_limit() {
    let input = vec![b'a'; 80 * MIB];
    let Some(r) = run_frames_in(
        512 * MIB,
        vec![frame::frame(frame::FRAME_RUN, b"function invoke(i){ return String(i.length); }", &input)],
    ) else {
        return;
    };
    assert!(matches!(r[0], Err(InvokeError::OutOfMemory)), "an 80 MiB input must end in memory-limit, got {:?}", r[0]);
}

/// A store limit that binds before the runner's own 24 MiB cap refuses the linear-memory grow: the call
/// is still the memory limit, and the store's `oom` flag says the limiter refused it.
#[test]
fn a_store_limit_under_the_heap_cap_is_a_memory_limit_with_oom_set() {
    let Some(r) = run_frames_flagged(16 * MIB, vec![uncapped_frame(frame::FRAME_RUN, &retains(30))]) else {
        return;
    };
    let (outcome, oom) = &r[0];
    let (code, message) = guest_code(outcome);
    assert_eq!(code, "memory-limit", "{message}");
    assert!(message.contains("memory limit exceeded"), "the store limit answers the host's text: {message}");
    assert!(*oom, "the store limit refused the grow, so `oom` is set");
}

/// Guard: a script that only writes the engine's out-of-memory text raised nothing, so it stays its own
/// `script-error`, at the default store limit and under a cap.
#[test]
fn a_forged_out_of_memory_text_stays_a_script_error() {
    let script = "function invoke(i) { throw new Error('out of memory'); }";
    let Some(r) =
        run_frames(vec![uncapped_frame(frame::FRAME_RUN, script), capped_frame(frame::FRAME_RUN, FLOOR, script, b"")])
    else {
        return;
    };
    for out in &r {
        let (code, message) = guest_code(out);
        assert_eq!(code, "script-error", "{message}");
    }
}

/// Call `payloads` in order on ONE instance of the pre-instantiated runner, so they share its linear
/// memory. None when the runner is not built.
fn run_frames_on_one_instance(payloads: Vec<Vec<u8>>) -> Option<Vec<Outcome>> {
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
    let mut state = super::store_read_fault_tests::frame(&exec, "alice");
    state.wasi = clocks::verb_wasi_ctx(&crate::wasi_limits::WasiLimits::default());
    state.pool = Arc::new(AtomicU64::new(fuel));
    state.max_memory = 64 * MIB;
    state.wall.arm(deadline, ctx.tick_ms);
    let mut store = Store::new(&ctx.engine, state);
    store.limiter(|s| s);
    store.set_epoch_deadline(deadline);
    store.set_fuel(fuel).expect("fuel");
    let plugin = pre.instantiate(&mut store).expect("instantiate the runner once");
    let mut out = Vec::new();
    for payload in payloads {
        out.push(match plugin.call_invoke(&mut store, &payload).expect("the call does not trap") {
            Ok(bytes) => Ok(bytes),
            Err(g) => Err(guest_error(g.code, g.message)),
        });
    }
    Some(out)
}

/// A runner instance serves one call: the second `invoke` on it is refused `internal` (RUN, then
/// VALIDATE), and a fresh instance afterwards serves its first call, so no embedder can run a second
/// call over memory a refused allocation may have corrupted.
#[test]
fn a_second_call_on_one_runner_instance_is_refused_and_a_fresh_instance_serves() {
    let Some(same) = run_frames_on_one_instance(vec![
        uncapped_frame(frame::FRAME_RUN, TRIVIAL),
        uncapped_frame(frame::FRAME_RUN, TRIVIAL),
        uncapped_frame(frame::FRAME_VALIDATE, TRIVIAL),
    ]) else {
        return;
    };
    assert!(same[0].is_ok(), "control: the first call on the instance runs: {:?}", same[0]);
    let (code, message) = guest_code(&same[1]);
    assert_eq!(code, "internal", "the second RUN on one instance: {message}");
    assert_eq!(message, "a runner instance serves one call");
    let (code, message) = guest_code(&same[2]);
    assert_eq!(code, "internal", "a VALIDATE after a call on one instance: {message}");
    assert_eq!(message, "a runner instance serves one call");

    let Some(fresh) =
        run_frames(vec![uncapped_frame(frame::FRAME_RUN, TRIVIAL), uncapped_frame(frame::FRAME_RUN, TRIVIAL)])
    else {
        return;
    };
    assert!(fresh.iter().all(Result::is_ok), "a fresh instance serves its call again: {fresh:?}");
}
