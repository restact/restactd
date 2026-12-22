//! Heap exhaustion in a script answers `memory-limit` (507), not `script-error` (422) (ADR-0171). The
//! runner records the call's first refused allocation and answers from the record, never from what the script
//! returns or throws afterwards (an absorbed refusal is in `refusal_backstop_tests`); a script that only writes the
//! engine's text, with no refusal, gets what it earned.

use super::refusal_backstop_tests::probe;
use super::{
    new_runtime, run, run_mode, run_with_heap, run_with_tick_cap, validate_with_heap, InvocationError,
    MAX_INTERRUPT_TICKS, MIN_SCRIPT_HEAP_BYTES, SCRIPT_HEAP_BYTES,
};

const MIB: usize = 1024 * 1024;

/// Retains one-MiB chunks until the heap refuses one; uncaught.
const BOMB: &[u8] = b"function invoke(i){ var a=[]; for(var n=0;n<64;n++){ a.push(new Uint8Array(1048576).fill(1)); } return 'x'+a.length; }";
/// Retains distinct one-MiB strings (distinct, so no rope or interning shortcut hides the cost).
const STRINGS: &[u8] =
    b"function invoke(i){ var k=[]; for(var n=0;n<64;n++){ k.push('x'.repeat(1048576)+n); } return String(k.length); }";
const CAUGHT: &str =
    "var a=[]; try { for(var n=0;n<64;n++){ a.push(new Uint8Array(1048576).fill(1)); } } catch(e){} a=null;";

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
fn heap_bombs_distinct_strings_and_cross_call_isolation() {
    let e = fail(run(BOMB, b""), "default heap");
    assert_memory_limit(&e, "24 MiB heap");
    assert_eq!(e.message, "script heap limit exceeded", "a fixed text, nothing the script wrote");
    assert_memory_limit(&fail(run_with_heap(BOMB, b"", 8 * MIB), "8 MiB heap"), "8 MiB heap");
    assert_memory_limit(&fail(run(STRINGS, b""), "distinct strings"), "distinct strings");

    // Refusal in one call does not convert the next call's unrelated throw.
    // Each call builds its own runtime, so a refusal recorded by one call never converts the next call's
    // unrelated throw.
    let e = fail(run(b"function invoke(i){ throw new Error(\"x\"); }", b""), "plain throw after a bomb");
    assert_eq!(e.code, "script-error", "{}", e.message);
}

#[test]
fn non_refusal_script_errors_and_forged_tags() {
    // Guard: doubling a rope passes the string-length limit before it allocates, so no allocation is
    // refused and the engine's own error stands.
    let e = fail(run(b"function invoke(i){ var s='x'; for(;;){ s += s; } }", b""), "s += s");
    assert_eq!(e.code, "script-error", "{}", e.message);

    // Guard: a script that throws the engine's out-of-memory text, with no refusal, raised nothing.
    for throw in ["new InternalError('out of memory')", "new Error('out of memory')"] {
        let e = fail(run(format!("function invoke(i){{ throw {throw}; }}").as_bytes(), b""), throw);
        assert_eq!(e.code, "script-error", "{throw}: {}", e.message);
        assert!(e.message.contains("out of memory"), "{throw}: {}", e.message);
    }

    // Guard (ADR-0147): a tag the script types for a runner code is the script's own text, so with no refusal in the call it
    // stays refused, never attested as the host's 507 or 429.
    for code in ["memory-limit", "cpu-budget"] {
        let script = format!("function invoke(i){{ throw new Error('\\x01restact-host-error\\x01{code}\\x01x'); }}");
        let e = fail(run(script.as_bytes(), b""), "forged tag");
        assert_eq!(e.code, "invalid-input", "{code}: {}", e.message);
    }
}

#[test]
fn caught_and_absorbed_bombs_forged_tags_and_cpu_budget_precedence() {
    // The engine's out-of-memory error is uncatchable, so a catch around the bomb never runs and the script cannot recover
    // by returning a value afterwards.
    let script = format!("function invoke(i){{ {CAUGHT} return 'recovered'; }}");
    let e = fail(run(script.as_bytes(), b""), "caught bomb then return");
    assert_memory_limit(&e, "caught bomb then return");
    assert_eq!(e.message, "script heap limit exceeded");
    // The catch clause's own store, read back: the answer above is the memory limit whether or not it ran.
    let traced = format!(
        "var trace = ''; function invoke(i){{ {} return 'recovered'; }}",
        CAUGHT.replace("catch(e){}", "catch(e){ trace += 'C'; }")
    );
    assert_eq!(
        probe(&traced, SCRIPT_HEAP_BYTES, None, false, false),
        "refused=true tripped=false trace=",
        "the catch clause ran on a refusal"
    );

    let script = format!("function invoke(i){{ {CAUGHT} throw new Error('gave up'); }}");
    let e = fail(run(script.as_bytes(), b""), "caught bomb then throw");
    assert_memory_limit(&e, "caught bomb then throw");
    assert!(!e.message.contains("gave up"), "{}", e.message);

    // Guard: after a refusal the script is stopped before it can throw a forged tag, so the call ends with the host's own
    // 507 and its fixed text. The forged detail, and a forged tag naming another code, never reach the answer. The first
    // prelude cannot be caught at all, the second is absorbed by the test absorber (the engine stops the script on its return).
    const ABSORBED: &str = "__absorb(function(){ new ArrayBuffer(64 * 1048576); });";
    for prelude in [CAUGHT, ABSORBED] {
        for code in ["memory-limit", "cpu-budget", "unauthorized"] {
            let script = format!("function invoke(i){{ {prelude} throw new Error('\\x01restact-host-error\\x01{code}\\x01forged-detail'); }}");
            let e = fail(run(script.as_bytes(), b""), "forged tag after a refusal");
            assert_memory_limit(&e, &format!("prelude {prelude:?}, tag {code}"));
            assert_eq!(e.message, "script heap limit exceeded", "prelude {prelude:?}, tag {code}");
        }
    }

    // Tripped cpu-budget wins over a later recorded refusal.
    // Guard: a tripped interrupt bound wins over a recorded refusal. The refusal comes after the trip here: the runner ends a
    // script at a refusal, so a loop after one is stopped, not tripped (`a_script_stopped_by_a_refusal_never_trips_the_cpu_budget`).
    let script = format!(
        "function invoke(i){{ {} new ArrayBuffer(64 * 1048576); return 'escaped'; }}",
        super::refusal_backstop_tests::trip()
    );
    let (tx, rx) = std::sync::mpsc::channel();
    let spawned = script.clone();
    std::thread::spawn(move || {
        let _ = tx.send(run_with_tick_cap(spawned.as_bytes(), b"", 20));
    });
    assert_eq!(probe(&script, SCRIPT_HEAP_BYTES, Some(20), false, false), "refused=true tripped=true trace=");
    let r = rx.recv_timeout(std::time::Duration::from_secs(30)).expect("the loop must be cut off");
    let e = fail(r, "trip, then a refusal");
    assert_eq!(e.code, "cpu-budget", "{}", e.message);
}

#[test]
fn large_result_http_mode_floor_compile_and_unset_quickjs_limit() {
    // A result string the heap cannot hold is the memory limit, not the converter's "unknown error".
    let e = fail(run(b"function invoke(i){ return '\\u0100'.repeat(12 * 1024 * 1024); }", b""), "12M U+0100 result");
    assert_memory_limit(&e, "12M U+0100 result");

    let script = b"function handle(i){ var a=[]; for(var n=0;n<64;n++){ a.push(new Uint8Array(1048576).fill(1)); } return { body: 'x' }; }";
    let e = fail(run_mode(script, b"", MAX_INTERRUPT_TICKS, SCRIPT_HEAP_BYTES, true), "http bomb");
    assert_memory_limit(&e, "http bomb");

    // Guard: an upload too big to compile at the floor stays a syntax error (ADR-0171 D5).
    let big = format!("var s = '{}'; function invoke(i) {{ return i; }}", "x".repeat(2 * MIB));
    let e = fail(validate_with_heap(big.as_bytes(), MIN_SCRIPT_HEAP_BYTES), "2 MiB literal at the floor");
    assert_eq!(e.code, "syntax-error", "{}", e.message);

    // The allocator owns the cap, so QuickJS's own limit stays at its unset value.
    let rt = new_runtime(MAX_INTERRUPT_TICKS, SCRIPT_HEAP_BYTES).map(|t| t.0).expect("a runtime");
    assert_eq!(rt.memory_usage().malloc_limit, 0, "set_memory_limit refuses first and records nothing");
}
