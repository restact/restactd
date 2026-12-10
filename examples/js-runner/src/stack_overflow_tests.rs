//! A guest stack overflow ends the invocation as `memory-limit` and no script can catch it: a guest that
//! survived with a nearly full stack could make a deep native call that runs off the shadow stack, which
//! brings back an engine-dependent trap. The detail is a fixed runner string, never guest text.

use super::{
    heap_refused, host_error_from, install_globals, new_runtime, run, run_mode, run_with_heap, run_with_tick_cap, validate,
    EngineGuard, InvocationError, MAX_INTERRUPT_TICKS, SCRIPT_HEAP_BYTES, STACK_LIMIT_DETAIL,
    stack_overflowed,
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
            // A property read, not a script: the engine interrupts every script poll after an overflow.
            ctx.globals().get::<_, Option<i32>>("cb").unwrap().unwrap_or(0)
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

/// A native call that absorbs an overflow (the test absorber, standing for any builtin that catches an exception) must not let
/// the call return normally: the engine remembers the overflow for the runtime's life, and the call ends `memory-limit`.
/// The Promise constructor, a thenable lookup and `Promise.try` pass the overflow on, and their cells are kept beside the absorber's.
mod swallowed {
    use super::*;

    const ABSORBED: &str = "function invoke(i){ function r(){ __absorb(r); } r(); return 'resumed'; }";

    const PROMISE_CTOR: &str = "function invoke(i){ function r(){ new Promise(r); } r(); return 'resumed'; }";
    const THENABLE: &str = "function invoke(i){ function r(){ return Promise.resolve({ get then(){ return r(); } }); } r(); return 'resumed'; }";
    const PROMISE_TRY: &str = "function invoke(i){ function r(){ Promise.try(r); } r(); return 'resumed'; }";

    #[test]
    fn an_overflow_swallowed_by_the_promise_constructor_is_memory_limit() {
        assert_memory_limit(PROMISE_CTOR, "Promise constructor");
    }

    #[test]
    fn an_overflow_swallowed_by_a_thenable_lookup_is_memory_limit() {
        assert_memory_limit(THENABLE, "thenable lookup");
    }

    #[test]
    fn an_overflow_swallowed_by_promise_try_is_memory_limit() {
        assert_memory_limit(PROMISE_TRY, "Promise.try");
    }

    #[test]
    fn an_overflow_absorbed_by_a_native_call_is_memory_limit() {
        assert_memory_limit(ABSORBED, "absorber");
    }

    #[test]
    fn a_swallowed_overflow_beats_what_the_resumed_script_throws_or_returns() {
        assert_memory_limit(
            "function invoke(i){ function r(){ __absorb(r); } r(); throw new Error('later'); }",
            "throw after the swallow",
        );
        let e = assert_memory_limit(
            "function invoke(i){ function r(){ __absorb(r); } r(); throw new Error('\\u0001restact-host-error\\u0001forbidden\\u0001no'); }",
            "host-error tag after the swallow",
        );
        assert!(!e.message.contains("forbidden"), "{}", e.message);
    }

    /// After a swallowed overflow the next poll interrupts the script without a trip, so a spin ends
    /// `memory-limit` at once instead of running to the tick cap and answering `cpu-budget`.
    #[test]
    fn a_spin_after_a_swallowed_overflow_is_cut_off_as_memory_limit() {
        assert_memory_limit(
            "function invoke(i){ function r(){ __absorb(r); } r(); while(true){} }",
            "spin after the swallow",
        );
    }

    /// A guest's own `RangeError` with the engine's words, thrown inside the constructor, is an ordinary
    /// rejection, here handled: nothing was overflowed. Left unhandled it fails the call as a `script-error`.
    #[test]
    fn a_guest_range_error_inside_a_promise_constructor_is_ordinary() {
        let out = run(
            b"function invoke(i){ var p = new Promise(function(){ throw new RangeError('Maximum call stack size exceeded'); }); \
              p.catch(function(){}); return 'fine'; }",
            b"",
        )
        .expect("a rejected promise is the script's own business");
        assert_eq!(out, b"fine");
        let e = run(
            b"function invoke(i){ new Promise(function(){ throw new RangeError('Maximum call stack size exceeded'); }); return 'fine'; }",
            b"",
        )
        .unwrap_err();
        assert_eq!(e.code, "script-error", "{}", e.message);
    }

    /// After a swallowed overflow the next poll interrupts, so a script that tries to keep going (a loop of
    /// swallowing native calls) is stopped at once, as `memory-limit`, long before the backstop.
    #[test]
    fn a_script_that_keeps_swallowing_after_an_overflow_is_stopped_at_the_next_poll() {
        assert_memory_limit(
            "function invoke(i){ function r(){ __absorb(r); } r(); \
             while(true){ __absorb(()=>{ while(true){} }); } }",
            "keeps swallowing",
        );
    }

    /// The unwind of a swallowing native call polls at each level on the way out, so the overflow's allowance
    /// before the backstop must cover the deepest recursion: the plain absorber shape polls about 80 times,
    /// and a run that exhausts the allowance would be a wasm trap, not `memory-limit`.
    #[test]
    fn the_unwind_of_a_swallowing_native_call_stays_under_the_backstop() {
        assert_memory_limit("function invoke(i){ function r(){ __absorb(r); } r(); return 'resumed'; }", "absorber unwind");
        assert_memory_limit("function invoke(i){ function r(){ new Promise(r); } r(); return 'resumed'; }", "Promise constructor unwind");
        assert_memory_limit("function invoke(i){ function r(){ Promise.try(r); } r(); return 'resumed'; }", "Promise.try unwind");
    }
}

/// No guest code runs after an overflow: a guest function a `catch`, `finally` or swallowing builtin would
/// call (`mark()`) is never entered, whichever way the engine handed control back to the script, and the call
/// ends `memory-limit` with the fixed detail. The engine zeroes its poll counter at the overflow, so the next
/// call or backward branch reaches the handler, which stops the script.
mod no_guest_code {
    use super::*;

    const PRE: &str = "function mark(){ globalThis.marked = 1; } function r(n){ return r(n+1) + 1; } ";

    /// Run `invoke` in a kept context, registered with the handler as `run_mode` registers it, and say whether
    /// the guest's `mark()` ran. The call's own outcome is not looked at: `assert_stopped` checks that through `run`.
    fn marked_after(script: &str, ticks: u32, heap: usize) -> bool {
        flags_after(script, ticks, heap).0
    }

    /// `marked_after`, plus whether the engine raised its stack overflow and whether it met a refused allocation.
    fn flags_after(script: &str, ticks: u32, heap: usize) -> (bool, bool, bool) {
        let (rt, _tripped, _) = new_runtime(ticks, heap).unwrap();
        let ctx = Context::full(&rt).unwrap();
        let _engine = EngineGuard::new(&ctx);
        ctx.with(|ctx| {
            install_globals(&ctx).unwrap();
            ctx.eval::<(), _>(script).catch(&ctx).unwrap();
            let f: Function = ctx.globals().get("invoke").unwrap();
            let _ = f.call::<_, Value>((String::new(),)).catch(&ctx);
            // A property read, not a script: after an overflow every script poll is interrupted.
            let marked = ctx.globals().get::<_, Option<i32>>("marked").unwrap().is_some();
            (marked, stack_overflowed(&ctx), heap_refused(&ctx))
        })
    }

    fn assert_stopped_with(body: &str, ticks: u32, heap: usize, what: &str) {
        assert_stopped_as(body, ticks, heap, STACK_LIMIT_DETAIL, what);
    }

    /// `assert_stopped_with` for a call whose first stop is another one, whose fixed detail is `detail`.
    fn assert_stopped_as(body: &str, ticks: u32, heap: usize, detail: &str, what: &str) {
        let script = format!("{PRE}{body}");
        let e = fail(run_with_limits(script.as_bytes(), ticks, heap), what);
        assert_eq!(e.code, "memory-limit", "{what}: {}", e.message);
        assert_eq!(e.message, detail, "{what}");
        assert!(!marked_after(&script, ticks, heap), "{what}: the guest ran after the stop");
    }

    fn run_with_limits(script: &[u8], ticks: u32, heap: usize) -> Result<Vec<u8>, InvocationError> {
        run_mode(script, b"", ticks, heap, false)
    }

    fn assert_stopped(body: &str, what: &str) {
        assert_stopped_with(body, MAX_INTERRUPT_TICKS, SCRIPT_HEAP_BYTES, what);
    }

    #[test]
    fn a_catch_and_a_finally_run_nothing() {
        assert_stopped("function invoke(i){ try { return r(0); } catch (e) { mark(); return 'caught'; } }", "catch");
        assert_stopped("function invoke(i){ try { return r(0); } finally { mark(); } }", "finally");
        assert_stopped(
            "function invoke(i){ try { return r(0); } catch (e) { mark(); throw 'other'; } finally { mark(); } }",
            "catch that rethrows, and finally",
        );
    }

    #[test]
    fn the_promise_constructor_a_thenable_and_promise_try_run_nothing_after_swallowing() {
        assert_stopped("function invoke(i){ function p(){ new Promise(p); } p(); mark(); return 'resumed'; }", "Promise constructor");
        assert_stopped(
            "function invoke(i){ function p(){ return Promise.resolve({ get then(){ return p(); } }); } p(); mark(); return 'resumed'; }",
            "thenable lookup",
        );
        assert_stopped("function invoke(i){ function p(){ Promise.try(p); } p(); mark(); return 'resumed'; }", "Promise.try");
    }

    #[test]
    fn a_native_call_that_absorbs_an_overflow_runs_nothing_after_it() {
        assert_stopped("function invoke(i){ function p(){ __absorb(p); } p(); mark(); return 'resumed'; }", "absorber");
    }

    /// A swallow on a host with a tiny tick cap still answers `memory-limit`: the handler stops the script before
    /// it counts a tick, so the overflow never turns into a trip.
    #[test]
    fn a_swallow_under_a_tiny_tick_cap_is_memory_limit_not_cpu_budget() {
        assert_stopped_with(
            "function invoke(i){ function p(){ __absorb(p); } p(); while(true){ mark(); } }",
            1,
            SCRIPT_HEAP_BYTES,
            "swallow, then a loop that calls mark(), under a one-tick cap",
        );
    }

    /// `build_backtrace` drops the exception of a user `Error.prepareStackTrace` that overflows and restores the
    /// error it was building a trace for.
    #[test]
    fn a_prepare_stack_trace_that_overflows_runs_no_catch() {
        assert_stopped(
            "function invoke(i){ Error.prepareStackTrace = function(){ return r(0); }; \
             try { null.x; } catch (e) { mark(); return 'resumed'; } }",
            "prepareStackTrace restore",
        );
    }

    /// `JS_IteratorClose` puts the pending error back when `return()` (or a `return` getter) throws.
    #[test]
    fn an_iterator_close_that_overflows_runs_no_catch() {
        assert_stopped(
            "function invoke(i){ var it = { [Symbol.iterator](){ return { next(){ return { value: 1, done: false }; }, return(){ return r(0); } }; } }; \
             try { for (var x of it) throw 'boom'; } catch (e) { mark(); return 'resumed'; } }",
            "return() method",
        );
        assert_stopped(
            "function invoke(i){ var it = { [Symbol.iterator](){ return { next(){ return { value: 1, done: false }; }, get return(){ return r(0); } }; } }; \
             try { for (var x of it) throw 'boom'; } catch (e) { mark(); return 'resumed'; } }",
            "return getter",
        );
    }

    /// A disposer that overflows while an error is pending becomes the `.error` of a `SuppressedError`.
    #[test]
    fn a_disposer_that_overflows_runs_no_catch() {
        assert_stopped(
            "function invoke(i){ try { using x = { [Symbol.dispose](){ return r(0); } }; throw 'boom'; } catch (e) { mark(); return 'resumed'; } }",
            "using",
        );
        assert_stopped(
            "function invoke(i){ try { const s = new DisposableStack(); s.defer(()=>{ r(0); }); s.defer(()=>{ throw 'boom'; }); s.dispose(); } \
             catch (e) { mark(); return 'resumed'; } }",
            "DisposableStack",
        );
    }

    /// The script fills the heap by absorbing refusals before it recurses. The first refusal is the first stop, so the call
    /// ends with the heap's text and the recursion never starts (ADR-0179): the overflow's error is never needed, and no
    /// catch clause runs.
    #[test]
    fn a_heap_filled_by_absorbed_refusals_stops_before_the_recursion_starts() {
        assert_stopped_as(
            "function invoke(i){ var a = []; try { for (;;) a.push(new Array(64)); } catch (e) {} \
             try { for (;;) a.push({}); } catch (e) {} \
             try { return r(0); } catch (e) { mark(); return 'resumed'; } }",
            MAX_INTERRUPT_TICKS,
            2 * 1024 * 1024,
            "script heap limit exceeded",
            "recursion on a full heap",
        );
    }

    /// With the heap nearly full when the stack runs out, the engine may have no room for the overflow's error, and then
    /// throws its preallocated uncatchable error, not a `null` a catch clause would take. Each frame holds an array, so the
    /// cap is reached at some depth: swept over caps either side of the one the overflow needs, every call ends as the memory
    /// limit with a fixed text, whichever stop came first, and no catch clause runs.
    #[test]
    fn an_overflow_with_the_heap_nearly_full_runs_no_catch() {
        let _probe = crate::EngineProbe::enter();
        let body = "function invoke(i){ function f(n){ var s = 'x'.repeat(8192); return f(n + 1) + s.length; } \
                    try { return f(0); } catch (e) { mark(); return 'resumed'; } }";
        let script = format!("{PRE}{body}");
        let mut details = std::collections::BTreeSet::new();
        let mut both = Vec::new();
        for kib in (1024..=3072).step_by(8) {
            let heap = kib * 1024;
            let e = fail(run_with_limits(script.as_bytes(), MAX_INTERRUPT_TICKS, heap), "frames that each hold an array");
            assert_eq!(e.code, "memory-limit", "heap {kib}K: {}", e.message);
            let (marked, overflowed, refused) = flags_after(&script, MAX_INTERRUPT_TICKS, heap);
            assert!(!marked, "heap {kib}K: the guest ran after the stop");
            if overflowed && refused {
                both.push(kib);
            }
            details.insert(e.message);
        }
        assert!(!both.is_empty(), "no cap of the sweep refused the overflow's own error object");
        let want: std::collections::BTreeSet<String> = [STACK_LIMIT_DETAIL, "script heap limit exceeded"].map(String::from).into();
        assert_eq!(details, want, "the sweep did not cross from one stop to the other");
    }

    /// The runner's own bridge must not turn the pending overflow into a fresh, catchable error: `llm.complete`
    /// reads the request's fields before any grant check.
    #[test]
    fn a_request_getter_that_overflows_runs_no_catch() {
        assert_stopped(
            "function invoke(i){ try { llm.complete({ get connector(){ return r(0); } }); } catch (e) { mark(); return 'resumed'; } }",
            "llm.complete connector getter",
        );
        assert_stopped(
            "function invoke(i){ try { llm.complete({ connector: 'c', get messages(){ return r(0); } }); } catch (e) { mark(); return 'resumed'; } }",
            "llm.complete messages getter",
        );
        assert_stopped(
            "function invoke(i){ try { llm.complete({ connector: 'c', messages: [{ get role(){ return r(0); } }] }); } catch (e) { mark(); return 'resumed'; } }",
            "llm.complete message role getter",
        );
    }

    /// The answer rests on one check after the closure, so every path the runner takes after the script returned
    /// (the return's own conversion, the `handle` members, the lookup of the entry point) answers the same.
    #[test]
    fn an_overflow_in_the_runners_own_conversion_is_memory_limit() {
        let to_json = format!("{PRE}function invoke(i){{ return {{ toJSON(){{ return r(0); }} }}; }}");
        let deep = format!("{PRE}function invoke(i){{ var a = []; for (var k = 0; k < 100000; k++) a = [a]; return a; }}");
        let invoke_getter = format!("{PRE}Object.defineProperty(globalThis, 'invoke', {{ get(){{ return r(0); }} }});");
        let top_level = format!("{PRE}r(0);");
        for (what, script) in [("toJSON", to_json), ("deep return", deep), ("invoke getter", invoke_getter), ("top level", top_level)] {
            let e = fail(run(script.as_bytes(), b""), what);
            assert_eq!((e.code.as_str(), e.message.as_str()), ("memory-limit", STACK_LIMIT_DETAIL), "{what}");
        }
        let handle_member = format!("{PRE}function handle(i){{ return {{ get status(){{ return r(0); }} }}; }}");
        let handle_getter = format!("{PRE}Object.defineProperty(globalThis, 'handle', {{ get(){{ return r(0); }} }});");
        let header_getter = format!("{PRE}function handle(i){{ return {{ headers: {{ get 'x-a'(){{ return r(0); }} }} }}; }}");
        for (what, script) in [("handle member getter", handle_member), ("handle global getter", handle_getter), ("handle header getter", header_getter)] {
            let e = fail(run_mode(script.as_bytes(), b"", MAX_INTERRUPT_TICKS, SCRIPT_HEAP_BYTES, true), what);
            assert_eq!((e.code.as_str(), e.message.as_str()), ("memory-limit", STACK_LIMIT_DETAIL), "{what}");
        }
    }

    /// Controls: the post-closure check does not touch a call that never overflowed, and a plain trip is still `cpu-budget`.
    #[test]
    fn a_run_that_never_overflowed_is_unaffected() {
        assert_eq!(run_with_heap(b"function invoke(i){ return 'fine'; }", b"", SCRIPT_HEAP_BYTES).unwrap(), b"fine");
        let e = fail(run_with_tick_cap(b"function invoke(i){ while(true){} }", b"", 1), "spin");
        assert_eq!(e.code, "cpu-budget");
    }

    /// A deploy-time compile of a source nested deep enough to overflow the parser answers a `syntax-error`
    /// carrying the engine's text ("Error: Maximum call stack size exceeded"), not a trap.
    #[test]
    fn a_source_nested_deeper_than_the_parser_can_follow_is_a_syntax_error() {
        let src = format!("function invoke(i){{ return {}1{}; }}", "(".repeat(100_000), ")".repeat(100_000));
        let e = fail(validate(src.as_bytes()), "deeply nested source");
        assert_eq!(e.code, "syntax-error", "{}", e.message);
        assert!(e.message.contains("Maximum call stack size exceeded"), "the engine's own text: {}", e.message);
    }
}
