//! A guest stack overflow ends the invocation as `memory-limit` and no script can catch it: a guest that
//! survived with a nearly full stack could make a deep native call that runs off the shadow stack, which
//! brings back an engine-dependent trap. The detail is a fixed runner string, never guest text.

use super::{
    host_error_from, install_globals, new_runtime, run, InvocationError, MAX_INTERRUPT_TICKS, SCRIPT_HEAP_BYTES,
};
use rquickjs::{CatchResultExt, Context, Function, Value};

fn fail(r: Result<Vec<u8>, InvocationError>, what: &str) -> InvocationError {
    match r {
        Ok(out) => panic!("{what}: expected an error, got {:?}", String::from_utf8_lossy(&out)),
        Err(e) => e,
    }
}

fn assert_memory_limit(script: &str, what: &str) -> InvocationError {
    let e = fail(run(script.as_bytes(), b""), what);
    assert_eq!(e.code, "memory-limit", "{what}: {}", e.message);
    e
}

const PLAIN: &str = "function invoke(i){ function r(n){ return r(n+1) + 1; } return r(0); }";
const CAUGHT: &str = "function invoke(i){ function r(n){ return r(n+1) + 1; } try { return r(0); } catch (e) { return 'caught'; } }";
const FINALLY: &str = "function invoke(i){ function r(n){ return r(n+1) + 1; } try { return r(0); } catch (e) { return 'caught'; } finally { globalThis.fin = 1; } }";
const RETHROW: &str = "function invoke(i){ function r(n){ return r(n+1) + 1; } try { return r(0); } catch (e) { throw 'something else'; } }";
const THEN_DEEP: &str = "function invoke(i){ function r(n){ return r(n+1) + 1; } try { r(0) } catch (e) {} \
    var a = []; for (var k = 0; k < 3000; k++) a = [a]; return JSON.stringify(a); }";

#[test]
fn unbounded_recursion_is_memory_limit() {
    assert_memory_limit(PLAIN, "plain recursion");
}

#[test]
fn a_try_catch_around_the_recursion_catches_nothing() {
    assert_memory_limit(CAUGHT, "try/catch");
}

#[test]
fn a_finally_and_a_rethrowing_catch_do_not_change_the_outcome() {
    assert_memory_limit(FINALLY, "try/catch/finally");
    assert_memory_limit(RETHROW, "catch that throws a string");
}

/// The deep native call after a caught overflow is never reached, so nothing depends on what an engine
/// does with a call that starts on a full stack.
#[test]
fn a_caught_overflow_followed_by_a_deep_stringify_is_memory_limit() {
    assert_memory_limit(THEN_DEEP, "caught overflow, then JSON.stringify");
}

#[test]
fn recursion_through_a_native_builtin_is_memory_limit() {
    assert_memory_limit(
        "function invoke(i){ var o = { get x(){ return this.x; } }; return o.x; }",
        "getter recursion",
    );
    assert_memory_limit(
        "function invoke(i){ function r(){ return [1].map(r); } return r(); }",
        "Array.prototype.map recursion",
    );
    assert_memory_limit(
        "function invoke(i){ function r(){ return [1].map(r); } try { return r(); } catch (e) { return 'caught'; } }",
        "caught Array.prototype.map recursion",
    );
    assert_memory_limit(
        "function invoke(i){ return JSON.stringify(JSON.parse('['.repeat(100000))); }",
        "deep JSON.parse",
    );
    assert_memory_limit(
        "function invoke(i){ try { JSON.parse('['.repeat(100000)); } catch (e) { return 'caught'; } }",
        "caught deep JSON.parse",
    );
}

/// The detail names no guest function and is the same string whatever the script called its functions.
#[test]
fn the_detail_is_a_fixed_runner_string() {
    let a = assert_memory_limit(
        "function invoke(i){ function SECRET_NAME_ALPHA(n){ return SECRET_NAME_ALPHA(n+1) + 1; } return SECRET_NAME_ALPHA(0); }",
        "named alpha",
    );
    let b = assert_memory_limit(
        "function invoke(i){ function other_beta(n){ return other_beta(n+1) + 1; } return other_beta(0); }",
        "named beta",
    );
    assert!(!a.message.is_empty(), "the refusal says what happened");
    assert_eq!(a.message, b.message, "the text is the runner's, not the script's");
    for guest_text in ["SECRET_NAME_ALPHA", "other_beta", "RangeError", "Maximum call stack"] {
        assert!(!a.message.contains(guest_text) && !b.message.contains(guest_text), "guest or engine text in {:?}", a.message);
    }
}

/// Controls: ordinary depth is unaffected, and a guest cannot forge the outcome by throwing the engine's words.
#[test]
fn recursion_of_depth_100_succeeds() {
    let out = run(b"function invoke(i){ function r(n){ return n == 0 ? 0 : 1 + r(n-1); } return String(r(100)); }", b"").expect("depth 100 is fine");
    assert_eq!(out, b"100");
}

#[test]
fn a_guest_thrown_range_error_stays_an_ordinary_catchable_error() {
    let out = run(
        b"function invoke(i){ try { throw new RangeError('Maximum call stack size exceeded'); } catch (e) { return 'caught ' + e.message; } }",
        b"",
    )
    .expect("a thrown RangeError is catchable");
    assert_eq!(out, b"caught Maximum call stack size exceeded");
    let e = fail(run(b"function invoke(i){ throw new RangeError('Maximum call stack size exceeded'); }", b""), "uncaught forged error");
    assert_eq!(e.code, "script-error", "a guest must not forge memory-limit: {}", e.message);
}

mod unwind {
    use super::*;

    const PREPARE: &str = "Error.prepareStackTrace = function(){ globalThis.cb = (globalThis.cb | 0) + 1; return ''; };";
    const LIMIT: &str = "Error.stackTraceLimit = { valueOf(){ globalThis.cb = (globalThis.cb | 0) + 1; return 5; } };";

    /// Run `invoke`, which must not return (the overflow is uncatchable), and count the hook calls it
    /// provoked in the context that outlives the aborted call.
    fn callbacks_in(script: &str) -> i32 {
        let (rt, _tripped, _) = new_runtime(MAX_INTERRUPT_TICKS, SCRIPT_HEAP_BYTES).unwrap();
        let ctx = Context::full(&rt).unwrap();
        ctx.with(|ctx| {
            install_globals(&ctx).unwrap();
            ctx.eval::<(), _>(script).catch(&ctx).unwrap();
            let f: Function = ctx.globals().get("invoke").unwrap();
            let r = f.call::<_, Value>((String::new(),)).catch(&ctx);
            let caught = match r {
                Ok(v) => panic!("the overflow was caught by the script and the call returned {v:?}"),
                Err(c) => c,
            };
            assert!(host_error_from(&caught).is_none(), "an overflow is not a host-capability error");
            ctx.eval::<i32, _>("globalThis.cb | 0").catch(&ctx).unwrap()
        })
    }

    const BARE: &str = "function invoke(i){ function r(n){ return r(n+1) + 1; } return r(0); }";
    const CAUGHT: &str = "function invoke(i){ function r(n){ return r(n+1) + 1; } try { return r(0); } catch (e) { return 'caught'; } }";

    #[test]
    fn prepare_stack_trace_never_runs_for_the_overflow() {
        assert_eq!(callbacks_in(&format!("{PREPARE} {BARE}")), 0);
        assert_eq!(callbacks_in(&format!("{PREPARE} {CAUGHT}")), 0);
    }

    #[test]
    fn a_stack_trace_limit_with_side_effects_never_runs_for_the_overflow() {
        assert_eq!(callbacks_in(&format!("{LIMIT} {BARE}")), 0);
        assert_eq!(callbacks_in(&format!("{LIMIT} {CAUGHT}")), 0);
    }
}
