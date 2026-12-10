//! Heap exhaustion in a script answers `memory-limit` (507), not `script-error` (422) (ADR-0171). The
//! runner records the call's first refused allocation and answers from the record, never from what the script
//! returns or throws afterwards (an absorbed refusal is in `refusal_backstop_tests`); a script that only writes the
//! engine's text, with no refusal, gets what it earned.

use super::refusal_backstop_tests::probe;
use super::{
    new_runtime, run, run_mode, run_with_heap, run_with_tick_cap, validate_with_heap, InvocationError, MAX_INTERRUPT_TICKS,
    MIN_SCRIPT_HEAP_BYTES, SCRIPT_HEAP_BYTES,
};

const MIB: usize = 1024 * 1024;

/// Retains one-MiB chunks until the heap refuses one; uncaught.
const BOMB: &[u8] = b"function invoke(i){ var a=[]; for(var n=0;n<64;n++){ a.push(new Uint8Array(1048576).fill(1)); } return 'x'+a.length; }";
/// Retains distinct one-MiB strings (distinct, so no rope or interning shortcut hides the cost).
const STRINGS: &[u8] = b"function invoke(i){ var k=[]; for(var n=0;n<64;n++){ k.push('x'.repeat(1048576)+n); } return String(k.length); }";
const CAUGHT: &str = "var a=[]; try { for(var n=0;n<64;n++){ a.push(new Uint8Array(1048576).fill(1)); } } catch(e){} a=null;";

fn fail(r: Result<Vec<u8>, InvocationError>, what: &str) -> InvocationError {
    match r {
        Ok(out) => panic!("{what}: expected an error, got {:?}", String::from_utf8_lossy(&out)),
        Err(e) => e,
    }
}

fn assert_memory_limit(e: &InvocationError, what: &str) {
    assert_eq!(e.code, "memory-limit", "{what}: {}", e.message);
}

#[test]
fn an_uncaught_heap_bomb_is_memory_limit_at_the_default_and_a_given_heap() {
    let e = fail(run(BOMB, b""), "default heap");
    assert_memory_limit(&e, "24 MiB heap");
    assert_eq!(e.message, "script heap limit exceeded", "a fixed text, nothing the script wrote");
    let e = fail(run_with_heap(BOMB, b"", 8 * MIB), "8 MiB heap");
    assert_memory_limit(&e, "8 MiB heap");
}

#[test]
fn distinct_strings_that_exhaust_the_heap_are_memory_limit() {
    assert_memory_limit(&fail(run(STRINGS, b""), "distinct strings"), "distinct strings");
}

/// Each call builds its own runtime, so a refusal recorded by one call never converts the next call's
/// unrelated throw.
#[test]
fn a_refusal_in_one_call_does_not_convert_the_next_calls_error() {
    assert_memory_limit(&fail(run(BOMB, b""), "bomb"), "bomb");
    let e = fail(run(b"function invoke(i){ throw new Error(\"x\"); }", b""), "plain throw after a bomb");
    assert_eq!(e.code, "script-error", "{}", e.message);
}

/// Guard: doubling a rope passes the string-length limit before it allocates, so no allocation is
/// refused and the engine's own error stands.
#[test]
fn doubling_a_string_past_its_length_limit_stays_script_error() {
    let e = fail(run(b"function invoke(i){ var s='x'; for(;;){ s += s; } }", b""), "s += s");
    assert_eq!(e.code, "script-error", "{}", e.message);
}

/// Guard: a script that throws the engine's out-of-memory text, with no refusal, raised nothing.
#[test]
fn a_thrown_out_of_memory_text_stays_script_error() {
    for throw in ["new InternalError('out of memory')", "new Error('out of memory')"] {
        let e = fail(run(format!("function invoke(i){{ throw {throw}; }}").as_bytes(), b""), throw);
        assert_eq!(e.code, "script-error", "{throw}: {}", e.message);
        assert!(e.message.contains("out of memory"), "{throw}: {}", e.message);
    }
}

/// The engine's out-of-memory error is uncatchable, so a catch around the bomb never runs and the script cannot recover
/// by returning a value afterwards.
#[test]
fn a_caught_heap_bomb_that_would_recover_ends_memory_limit() {
    let script = format!("function invoke(i){{ {CAUGHT} return 'recovered'; }}");
    let e = fail(run(script.as_bytes(), b""), "caught bomb then return");
    assert_memory_limit(&e, "caught bomb then return");
    assert_eq!(e.message, "script heap limit exceeded", "a fixed text, nothing the script wrote");
    // The catch clause's own store, read back: the answer above is the memory limit whether or not it ran.
    let traced = format!("var trace = ''; function invoke(i){{ {} return 'recovered'; }}", CAUGHT.replace("catch(e){}", "catch(e){ trace += 'C'; }"));
    assert_eq!(probe(&traced, SCRIPT_HEAP_BYTES, None, false, false), "refused=true tripped=false trace=", "the catch clause ran on a refusal");
}

#[test]
fn a_caught_heap_bomb_followed_by_an_unrelated_throw_is_memory_limit() {
    let script = format!("function invoke(i){{ {CAUGHT} throw new Error('gave up'); }}");
    let e = fail(run(script.as_bytes(), b""), "caught bomb then throw");
    assert_memory_limit(&e, "caught bomb then throw");
    assert!(!e.message.contains("gave up"), "the script's text does not ride on the attested code: {}", e.message);
}

/// Guard (ADR-0147): a tag the script types for a runner code is the script's own text, so with no refusal in the call it
/// stays refused, never attested as the host's 507 or 429.
#[test]
fn a_forged_memory_limit_tag_stays_invalid_input() {
    for code in ["memory-limit", "cpu-budget"] {
        let script = format!("function invoke(i){{ throw new Error('\\x01restact-host-error\\x01{code}\\x01x'); }}");
        let e = fail(run(script.as_bytes(), b""), "forged tag");
        assert_eq!(e.code, "invalid-input", "{code}: {}", e.message);
    }
}

/// Guard: after a refusal the script is stopped before it can throw a forged tag, so the call ends with the host's own
/// 507 and its fixed text. The forged detail, and a forged tag naming another code, never reach the answer. The first
/// prelude cannot be caught at all, the second is absorbed by the test absorber (the engine stops the script on its return).
#[test]
fn a_forged_tag_after_a_refusal_never_reaches_the_answer() {
    const ABSORBED: &str = "__absorb(function(){ new ArrayBuffer(64 * 1048576); });";
    for prelude in [CAUGHT, ABSORBED] {
        for code in ["memory-limit", "cpu-budget", "unauthorized"] {
            let script = format!("function invoke(i){{ {prelude} throw new Error('\\x01restact-host-error\\x01{code}\\x01forged-detail'); }}");
            let e = fail(run(script.as_bytes(), b""), "forged tag after a refusal");
            assert_memory_limit(&e, &format!("prelude {prelude:?}, tag {code}"));
            assert_eq!(e.message, "script heap limit exceeded", "prelude {prelude:?}, tag {code}: nothing the script wrote rides on the answer");
        }
    }
}

/// Guard: a tripped interrupt bound wins over a recorded refusal. The refusal comes after the trip here: the runner ends a
/// script at a refusal, so a loop after one is stopped, not tripped (`a_script_stopped_by_a_refusal_never_trips_the_cpu_budget`).
#[test]
fn a_tripped_cpu_budget_wins_over_a_recorded_refusal() {
    let script = format!("function invoke(i){{ {} new ArrayBuffer(64 * 1048576); return 'escaped'; }}", super::refusal_backstop_tests::trip());
    let (tx, rx) = std::sync::mpsc::channel();
    let spawned = script.clone();
    std::thread::spawn(move || {
        let _ = tx.send(run_with_tick_cap(spawned.as_bytes(), b"", 20));
    });
    assert_eq!(probe(&script, SCRIPT_HEAP_BYTES, Some(20), false, false), "refused=true tripped=true trace=", "the refusal must come after the trip");
    let r = rx.recv_timeout(std::time::Duration::from_secs(30)).expect("the loop must be cut off");
    let e = fail(r, "trip, then a refusal");
    assert_eq!(e.code, "cpu-budget", "{}", e.message);
}

/// A result string the heap cannot hold is the memory limit, not the converter's "unknown error".
#[test]
fn a_result_too_large_for_the_heap_is_memory_limit() {
    let e = fail(run(b"function invoke(i){ return '\\u0100'.repeat(12 * 1024 * 1024); }", b""), "12M U+0100 result");
    assert_memory_limit(&e, "12M U+0100 result");
}

#[test]
fn an_http_mode_heap_bomb_is_memory_limit() {
    let script = b"function handle(i){ var a=[]; for(var n=0;n<64;n++){ a.push(new Uint8Array(1048576).fill(1)); } return { body: 'x' }; }";
    let e = fail(run_mode(script, b"", MAX_INTERRUPT_TICKS, SCRIPT_HEAP_BYTES, true), "http bomb");
    assert_memory_limit(&e, "http bomb");
}

/// Guard: an upload too big to compile at the floor stays a syntax error (ADR-0171 D5).
#[test]
fn a_compile_that_does_not_fit_the_floor_stays_syntax_error() {
    let big = format!("var s = '{}'; function invoke(i) {{ return i; }}", "x".repeat(2 * MIB));
    let e = fail(validate_with_heap(big.as_bytes(), MIN_SCRIPT_HEAP_BYTES), "2 MiB literal at the floor");
    assert_eq!(e.code, "syntax-error", "{}", e.message);
}

/// The allocator owns the cap, so QuickJS's own limit stays at its unset value.
#[test]
fn quickjs_own_memory_limit_is_unset() {
    let rt = new_runtime(MAX_INTERRUPT_TICKS, SCRIPT_HEAP_BYTES).map(|t| t.0).expect("a runtime");
    assert_eq!(rt.memory_usage().malloc_limit, 0, "set_memory_limit refuses first and records nothing");
}
