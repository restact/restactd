//! A guest stack overflow ends the invocation as `memory-limit` and no script can catch it: a guest that
//! survived with a nearly full stack could make a deep native call that runs off the shadow stack, which
//! brings back an engine-dependent trap. The detail is a fixed runner string, never guest text.

use super::{
    heap_refused, host_error_from, install_globals, new_runtime, run, run_mode, run_with_heap, run_with_tick_cap,
    stack_overflowed, validate, EngineGuard, InvocationError, MAX_INTERRUPT_TICKS, SCRIPT_HEAP_BYTES,
    STACK_LIMIT_DETAIL,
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
const CAUGHT: &str =
    "function invoke(i){ function r(n){ return r(n+1) + 1; } try { return r(0); } catch (e) { return 'caught'; } }";
const FINALLY: &str = "function invoke(i){ function r(n){ return r(n+1) + 1; } try { return r(0); } catch (e) { return 'caught'; } finally { globalThis.fin = 1; } }";
const RETHROW: &str = "function invoke(i){ function r(n){ return r(n+1) + 1; } try { return r(0); } catch (e) { throw 'something else'; } }";
const THEN_DEEP: &str = "function invoke(i){ function r(n){ return r(n+1) + 1; } try { r(0) } catch (e) {} \
    var a = []; for (var k = 0; k < 3000; k++) a = [a]; return JSON.stringify(a); }";

#[test]
fn direct_caught_builtin_overflows_fixed_detail_and_controls() {
    let cases = [
        ("plain recursion", PLAIN),
        ("try/catch", CAUGHT),
        ("try/catch/finally", FINALLY),
        ("catch that throws a string", RETHROW),
        // The deep native call after a caught overflow is never reached, so nothing depends on what an engine
        // does with a call that starts on a full stack.
        ("caught overflow, then JSON.stringify", THEN_DEEP),
        ("getter recursion", "function invoke(i){ var o = { get x(){ return this.x; } }; return o.x; }"),
        ("Array.prototype.map recursion", "function invoke(i){ function r(){ return [1].map(r); } return r(); }"),
        ("caught Array.prototype.map recursion", "function invoke(i){ function r(){ return [1].map(r); } try { return r(); } catch (e) { return 'caught'; } }"),
        ("deep JSON.parse", "function invoke(i){ return JSON.stringify(JSON.parse('['.repeat(100000))); }"),
        ("caught deep JSON.parse", "function invoke(i){ try { JSON.parse('['.repeat(100000)); } catch (e) { return 'caught'; } }"),
    ];
    for (label, script) in cases {
        assert_memory_limit(script, label);
    }

    // Detail is a fixed runner string carrying no guest or engine text.
    // The detail names no guest function and is the same string whatever the script called its functions.
    let a = assert_memory_limit(
        "function invoke(i){ function SECRET_NAME_ALPHA(n){ return SECRET_NAME_ALPHA(n+1) + 1; } return SECRET_NAME_ALPHA(0); }",
        "named alpha",
    );
    let b = assert_memory_limit(
        "function invoke(i){ function other_beta(n){ return other_beta(n+1) + 1; } return other_beta(0); }",
        "named beta",
    );
    assert!(!a.message.is_empty());
    assert_eq!(a.message, b.message);
    for guest_text in ["SECRET_NAME_ALPHA", "other_beta", "RangeError", "Maximum call stack"] {
        assert!(
            !a.message.contains(guest_text) && !b.message.contains(guest_text),
            "guest or engine text in {:?}",
            a.message
        );
    }

    // Controls: ordinary recursion depth 100 succeeds; guest-thrown RangeError stays ordinary.
    // Controls: ordinary depth is unaffected, and a guest cannot forge the outcome by throwing the engine's words.
    let out =
        run(b"function invoke(i){ function r(n){ return n == 0 ? 0 : 1 + r(n-1); } return String(r(100)); }", b"")
            .expect("depth 100 is fine");
    assert_eq!(out, b"100");
    let out = run(
        b"function invoke(i){ try { throw new RangeError('Maximum call stack size exceeded'); } catch (e) { return 'caught ' + e.message; } }",
        b"",
    )
    .expect("a thrown RangeError is catchable");
    assert_eq!(out, b"caught Maximum call stack size exceeded");
    let e = fail(
        run(b"function invoke(i){ throw new RangeError('Maximum call stack size exceeded'); }", b""),
        "uncaught forged error",
    );
    assert_eq!(e.code, "script-error", "{}", e.message);
}

mod unwind {
    use super::*;

    const PREPARE: &str =
        "Error.prepareStackTrace = function(){ globalThis.cb = (globalThis.cb | 0) + 1; return ''; };";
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
    const CAUGHT: &str =
        "function invoke(i){ function r(n){ return r(n+1) + 1; } try { return r(0); } catch (e) { return 'caught'; } }";

    #[test]
    fn stack_trace_hooks_never_run_for_the_overflow() {
        for (label, script) in [
            ("prepareStackTrace bare", format!("{PREPARE} {BARE}")),
            ("prepareStackTrace caught", format!("{PREPARE} {CAUGHT}")),
            ("stackTraceLimit bare", format!("{LIMIT} {BARE}")),
            ("stackTraceLimit caught", format!("{LIMIT} {CAUGHT}")),
        ] {
            assert_eq!(callbacks_in(&script), 0, "{label}");
        }
    }
}

/// A native call that absorbs an overflow (the test absorber, standing for any builtin that catches an exception) must not let
/// the call return normally: the engine remembers the overflow for the runtime's life, and the call ends `memory-limit`.
/// The Promise constructor, a thenable lookup and `Promise.try` pass the overflow on, and their cells are kept beside the absorber's.
mod swallowed {
    use super::*;

    // The unwind of a swallowing native call polls at each level on the way out, so the overflow's allowance
    // before the backstop must cover the deepest recursion: the plain absorber shape polls about 80 times,
    // and a run that exhausts the allowance would be a wasm trap, not `memory-limit`.
    const ABSORBED: &str = "function invoke(i){ function r(){ __absorb(r); } r(); return 'resumed'; }";

    const PROMISE_CTOR: &str = "function invoke(i){ function r(){ new Promise(r); } r(); return 'resumed'; }";
    const THENABLE: &str = "function invoke(i){ function r(){ return Promise.resolve({ get then(){ return r(); } }); } r(); return 'resumed'; }";
    const PROMISE_TRY: &str = "function invoke(i){ function r(){ Promise.try(r); } r(); return 'resumed'; }";

    #[test]
    fn swallowed_overflows_and_post_swallow_stops_are_memory_limit() {
        for (label, script) in [
            ("Promise constructor", PROMISE_CTOR),
            ("thenable lookup", THENABLE),
            ("Promise.try", PROMISE_TRY),
            ("absorber", ABSORBED),
            ("throw after swallow", "function invoke(i){ function r(){ __absorb(r); } r(); throw new Error('later'); }"),
            // After a swallowed overflow the next poll interrupts the script without a trip, so a spin ends
            // `memory-limit` at once instead of running to the tick cap and answering `cpu-budget`.
            ("spin after swallow", "function invoke(i){ function r(){ __absorb(r); } r(); while(true){} }"),
            // After a swallowed overflow the next poll interrupts, so a script that tries to keep going (a loop of
            // swallowing native calls) is stopped at once, as `memory-limit`, long before the backstop.
            ("keeps swallowing", "function invoke(i){ function r(){ __absorb(r); } r(); while(true){ __absorb(()=>{ while(true){} }); } }"),
        ] {
            assert_memory_limit(script, label);
        }
        let e = assert_memory_limit(
            "function invoke(i){ function r(){ __absorb(r); } r(); throw new Error('\\u0001restact-host-error\\u0001forbidden\\u0001no'); }",
            "host-error tag after swallow",
        );
        assert!(!e.message.contains("forbidden"), "{}", e.message);
    }

    #[test]
    fn guest_range_error_control_and_swallowing_unwind_under_backstop() {
        // A guest's own `RangeError` with the engine's words, thrown inside the constructor, is an ordinary
        // rejection, here handled: nothing was overflowed. Left unhandled it fails the call as a `script-error`.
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

        for (label, script) in [
            ("absorber unwind", ABSORBED),
            ("Promise constructor unwind", PROMISE_CTOR),
            ("Promise.try unwind", PROMISE_TRY),
        ] {
            assert_memory_limit(script, label);
        }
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
    fn catch_finally_swallow_hooks_and_disposers_run_no_guest_code() {
        let cases = [
            ("catch", "function invoke(i){ try { return r(0); } catch (e) { mark(); return 'caught'; } }"),
            ("finally", "function invoke(i){ try { return r(0); } finally { mark(); } }"),
            ("catch rethrow + finally", "function invoke(i){ try { return r(0); } catch (e) { mark(); throw 'other'; } finally { mark(); } }"),
            ("Promise constructor", "function invoke(i){ function p(){ new Promise(p); } p(); mark(); return 'resumed'; }"),
            ("thenable lookup", "function invoke(i){ function p(){ return Promise.resolve({ get then(){ return p(); } }); } p(); mark(); return 'resumed'; }"),
            ("Promise.try", "function invoke(i){ function p(){ Promise.try(p); } p(); mark(); return 'resumed'; }"),
            ("absorber", "function invoke(i){ function p(){ __absorb(p); } p(); mark(); return 'resumed'; }"),
            // `build_backtrace` drops the exception of a user `Error.prepareStackTrace` that overflows and restores the
            // error it was building a trace for.
            ("prepareStackTrace restore", "function invoke(i){ Error.prepareStackTrace = function(){ return r(0); }; try { null.x; } catch (e) { mark(); return 'resumed'; } }"),
            // `JS_IteratorClose` puts the pending error back when `return()` (or a `return` getter) throws.
            ("iterator return() method", "function invoke(i){ var it = { [Symbol.iterator](){ return { next(){ return { value: 1, done: false }; }, return(){ return r(0); } }; } }; try { for (var x of it) throw 'boom'; } catch (e) { mark(); return 'resumed'; } }"),
            ("iterator return getter", "function invoke(i){ var it = { [Symbol.iterator](){ return { next(){ return { value: 1, done: false }; }, get return(){ return r(0); } }; } }; try { for (var x of it) throw 'boom'; } catch (e) { mark(); return 'resumed'; } }"),
            // A disposer that overflows while an error is pending becomes the `.error` of a `SuppressedError`.
            ("using disposer", "function invoke(i){ try { using x = { [Symbol.dispose](){ return r(0); } }; throw 'boom'; } catch (e) { mark(); return 'resumed'; } }"),
            ("DisposableStack", "function invoke(i){ try { const s = new DisposableStack(); s.defer(()=>{ r(0); }); s.defer(()=>{ throw 'boom'; }); s.dispose(); } catch (e) { mark(); return 'resumed'; } }"),
            // The runner's own bridge must not turn the pending overflow into a fresh, catchable error: `llm.complete`
            // reads the request's fields before any grant check.
            ("llm.complete connector getter", "function invoke(i){ try { llm.complete({ get connector(){ return r(0); } }); } catch (e) { mark(); return 'resumed'; } }"),
            ("llm.complete messages getter", "function invoke(i){ try { llm.complete({ connector: 'c', get messages(){ return r(0); } }); } catch (e) { mark(); return 'resumed'; } }"),
            ("llm.complete message role getter", "function invoke(i){ try { llm.complete({ connector: 'c', messages: [{ get role(){ return r(0); } }] }); } catch (e) { mark(); return 'resumed'; } }"),
        ];
        for (label, body) in cases {
            assert_stopped(body, label);
        }

        // Tiny tick cap stays memory-limit, not cpu-budget.
        // A swallow on a host with a tiny tick cap still answers `memory-limit`: the handler stops the script before
        // it counts a tick, so the overflow never turns into a trip.
        assert_stopped_with(
            "function invoke(i){ function p(){ __absorb(p); } p(); while(true){ mark(); } }",
            1,
            SCRIPT_HEAP_BYTES,
            "swallow under one-tick cap",
        );

        // Full heap from absorbed refusals stops before recursion starts.
        // The script fills the heap by absorbing refusals before it recurses. The first refusal is the first stop, so the call
        // ends with the heap's text and the recursion never starts (ADR-0179): the overflow's error is never needed, and no
        // catch clause runs.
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
    /// limit with a fixed text, whichever stop came first, and no catch clause runs. The caps that hit both stops span about
    /// 3 KiB and move with the globals the runner installs, so the sweep steps by less than that.
    #[test]
    fn an_overflow_with_the_heap_nearly_full_runs_no_catch() {
        let _probe = crate::EngineProbe::enter();
        let body = "function invoke(i){ function f(n){ var s = 'x'.repeat(8192); return f(n + 1) + s.length; } \
                    try { return f(0); } catch (e) { mark(); return 'resumed'; } }";
        let script = format!("{PRE}{body}");
        let mut details = std::collections::BTreeSet::new();
        let mut both = Vec::new();
        for kib in (1024..=3072).step_by(2) {
            let heap = kib * 1024;
            let e =
                fail(run_with_limits(script.as_bytes(), MAX_INTERRUPT_TICKS, heap), "frames that each hold an array");
            assert_eq!(e.code, "memory-limit", "heap {kib}K: {}", e.message);
            let (marked, overflowed, refused) = flags_after(&script, MAX_INTERRUPT_TICKS, heap);
            assert!(!marked, "heap {kib}K: the guest ran after the stop");
            if overflowed && refused {
                both.push(kib);
            }
            details.insert(e.message);
        }
        assert!(!both.is_empty(), "no cap of the sweep refused the overflow's own error object");
        let want: std::collections::BTreeSet<String> =
            [STACK_LIMIT_DETAIL, "script heap limit exceeded"].map(String::from).into();
        assert_eq!(details, want, "the sweep did not cross from one stop to the other");
    }

    #[test]
    fn overflow_in_runner_conversions_controls_and_deep_parser_nesting() {
        // The answer rests on one check after the closure, so every path the runner takes after the script returned
        // (the return's own conversion, the `handle` members, the lookup of the entry point) answers the same.
        let to_json = format!("{PRE}function invoke(i){{ return {{ toJSON(){{ return r(0); }} }}; }}");
        let deep =
            format!("{PRE}function invoke(i){{ var a = []; for (var k = 0; k < 100000; k++) a = [a]; return a; }}");
        let invoke_getter = format!("{PRE}Object.defineProperty(globalThis, 'invoke', {{ get(){{ return r(0); }} }});");
        let top_level = format!("{PRE}r(0);");
        for (what, script) in
            [("toJSON", to_json), ("deep return", deep), ("invoke getter", invoke_getter), ("top level", top_level)]
        {
            let e = fail(run(script.as_bytes(), b""), what);
            assert_eq!((e.code.as_str(), e.message.as_str()), ("memory-limit", STACK_LIMIT_DETAIL), "{what}");
        }
        let handle_member = format!("{PRE}function handle(i){{ return {{ get status(){{ return r(0); }} }}; }}");
        let handle_getter = format!("{PRE}Object.defineProperty(globalThis, 'handle', {{ get(){{ return r(0); }} }});");
        let header_getter =
            format!("{PRE}function handle(i){{ return {{ headers: {{ get 'x-a'(){{ return r(0); }} }} }}; }}");
        for (what, script) in [
            ("handle member getter", handle_member),
            ("handle global getter", handle_getter),
            ("handle header getter", header_getter),
        ] {
            let e = fail(run_mode(script.as_bytes(), b"", MAX_INTERRUPT_TICKS, SCRIPT_HEAP_BYTES, true), what);
            assert_eq!((e.code.as_str(), e.message.as_str()), ("memory-limit", STACK_LIMIT_DETAIL), "{what}");
        }

        // Controls: normal run and plain cpu-budget trip unaffected.
        // Controls: the post-closure check does not touch a call that never overflowed, and a plain trip is still `cpu-budget`.
        assert_eq!(run_with_heap(b"function invoke(i){ return 'fine'; }", b"", SCRIPT_HEAP_BYTES).unwrap(), b"fine");
        let e = fail(run_with_tick_cap(b"function invoke(i){ while(true){} }", b"", 1), "spin");
        assert_eq!(e.code, "cpu-budget");

        // A source that overflows the parser at deploy answers what a run of it would, not a `syntax-error`.
        let parens = format!("function invoke(i){{ return {}1{}; }}", "(".repeat(100_000), ")".repeat(100_000));
        let blocks = format!("function invoke(i){{ {}{} return 1; }}", "{".repeat(5000), "}".repeat(5000));
        for (what, src) in [("closed parens", parens), ("nested blocks", blocks), ("unclosed [", "[".repeat(5000))] {
            let e = fail(validate(src.as_bytes()), what);
            assert_eq!((e.code.as_str(), e.message.as_str()), ("memory-limit", STACK_LIMIT_DETAIL), "{what}");
        }

        // Controls: the engine's overflow flag decides, not the message words, so an ordinary syntax error and
        // the regexp compiler's own depth refusal stay `syntax-error` with engine text.
        let plain = "function invoke(i){\n  var = ;\n}".to_string();
        let worded = "import 'Maximum call stack size exceeded';".to_string();
        let regex = format!("function invoke(i){{ return /{}a{}/.test('a'); }}", "(?:".repeat(5000), ")".repeat(5000));
        for (what, src, text) in [
            ("plain syntax error", plain, "at verb:2:7"),
            ("an error that quotes the engine's words", worded, "Maximum call stack size exceeded"),
            ("deeply nested regexp", regex, "stack overflow"),
        ] {
            let e = fail(validate(src.as_bytes()), what);
            assert_eq!(e.code, "syntax-error", "{what}: {}", e.message);
            assert!(e.message.contains(text), "{what}: {}", e.message);
        }
    }
}

/// A getter of `maxBytes` stops a call as a getter anywhere else does, and the host is not reached (ADR-0240).
mod options_getters {
    use super::*;
    use crate::host_double::{arm, take_calls};

    const CALLS: [&str; 3] = [
        "obj.getManyAt('p', ['a'], { get maxBytes() { return GET; } })",
        "obj.query({ get maxBytes() { return GET; } })",
        "obj.querySelect({ properties: [], get maxBytes() { return GET; } })",
    ];

    #[test]
    fn a_recursing_max_bytes_getter_is_memory_limit_and_reaches_no_import() {
        let _host = arm();
        for call in CALLS {
            let call = call.replace("GET", "r(0)");
            let script = format!(
                "function r(n){{ return r(n+1) + 1; }} function invoke(i){{ try {{ {call}; return 'no-error'; }} catch (e) {{ return 'caught'; }} }}"
            );
            let e = fail(run(script.as_bytes(), b""), &call);
            assert_eq!((e.code.as_str(), e.message.as_str()), ("memory-limit", STACK_LIMIT_DETAIL), "{call}");
            assert_eq!(take_calls(), Vec::<String>::new(), "{call}");
        }
    }

    #[test]
    fn a_throwing_max_bytes_getter_is_the_scripts_own_error_and_reaches_no_import() {
        let _host = arm();
        for call in CALLS {
            let call = call.replace("GET", "boom()");
            let script = format!(
                "function boom(){{ throw new Error('mine'); }} function invoke(i){{ try {{ {call}; return 'no-error'; }} catch (e) {{ return e.message; }} }}"
            );
            let out = run(script.as_bytes(), b"").unwrap_or_else(|e| panic!("{call}: {e:?}"));
            assert_eq!(String::from_utf8(out).unwrap(), "mine", "{call}");
            assert_eq!(take_calls(), Vec::<String>::new(), "{call}");
        }
    }

    /// A stop that the getter absorbed ends the call before the import.
    #[test]
    fn a_stop_absorbed_by_a_max_bytes_getter_reaches_no_import() {
        let _host = arm();
        for call in CALLS {
            let call = call.replace("GET", "(__absorb(function () { while (true) {} }), 4)");
            let script = format!("function invoke(){{ {call}; return 'ok'; }}");
            let e = fail(run_with_tick_cap(script.as_bytes(), b"", 20), &call);
            assert_eq!(e.code, "cpu-budget", "{call}");
            assert_eq!(take_calls(), Vec::<String>::new(), "{call}");
        }
    }
}
