//! The clock-import trap contract: the JS runner reads the monotonic clock only in its interrupt handler, so a
//! host with no fuel ends a script by trapping there, and that trap ends the instance wherever the handler runs:
//! inside script callbacks a builtin makes, inside `Error.prepareStackTrace` and `Error.stackTraceLimit` hooks, after a
//! swallowed tick-cap trip, past a swallowed stack overflow and after the heap cap refuses. A script has no way to
//! catch it, run on after it, or call back into the instance. Each cell also runs without the trap, so a script
//! that never reaches its hook cannot pass vacuously. Skipped when the runner is not built; a panic under
//! `RESTACT_REQUIRE_JS=1`.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod js_runner_support;
use js_runner_support::{run, shared, Opts, Outcome, Run};

/// A loop that costs a few reads of the clock.
const SPIN: &str = "for (var k = 0; k < 2000000; k++) {}";

/// Reads after the marker at which the instance is ended.
const TRAP_AT: u64 = 2;

fn script(body: &str) -> String {
    body.replace("SPIN", SPIN)
}

const FUEL: u64 = 4_000_000_000;

/// The cell: the marker fired, the clock trap ended the instance, nothing after it ran, and the instance is dead.
/// `never` are the log messages that only a script that survived the trap prints.
fn trapped(name: &str, src: &str, opts: Opts, never: &[&str]) {
    let Some(sh) = shared() else { return };
    let r = run(sh, &script(src), &Opts { trap_after_marker: Some(TRAP_AT), fuel: opts.fuel.max(FUEL), ..opts });
    assert!(r.marker.is_some(), "{name}: the hot marker never fired, so the trap point was not reached ({:?})", r.outcome);
    assert_eq!(r.outcome, Outcome::ClockTrap, "{name}: the clock trap must end the call ({} reads after the marker)", r.reads_after_marker());
    assert!(r.reads_after_marker() as u64 >= TRAP_AT, "{name}: ended before the trap point");
    for m in never {
        assert!(!r.logged(m), "{name}: script ran on after the trap: {m:?} was logged (logs: {:?})", r.logs.iter().map(|l| &l.0).collect::<Vec<_>>());
    }
    assert!(r.reentry_refused, "{name}: the instance accepted a second call after the trap");
}

fn control(src: &str, opts: Opts) -> Option<Run> {
    let sh = shared()?;
    Some(run(sh, &script(src), &opts))
}

fn ran_to_completion(name: &str, src: &str, expect: &[&str]) {
    let Some(r) = control(src, Opts { fuel: FUEL, ..Opts::default() }) else { return };
    assert!(r.marker.is_some(), "{name} (control): the hot marker never fired ({:?})", r.outcome);
    assert!(matches!(r.outcome, Outcome::Returned(_)), "{name} (control): expected the script to finish without a trap, got {:?}", r.outcome);
    for m in expect {
        assert!(r.logged(m), "{name} (control): {m:?} never logged, so the cell does not exercise what it claims");
    }
}

macro_rules! callback_cells {
    ($($name:ident => $setup:expr, $call:expr;)*) => {$(
        #[test]
        fn $name() {
            // The callback is the marker site and then spins; the script around it tries to catch, finish and log.
            let src = format!(
                "{setup} function invoke(i){{ try {{ {call}; log('survived'); }} catch (e) {{ log('caught'); }} finally {{ log('finally'); }} log('after'); return 'done'; }}",
                setup = $setup, call = $call
            );
            ran_to_completion(stringify!($name), &src, &["after"]);
            trapped(stringify!($name), &src, Opts::default(), &["survived", "caught", "finally", "after"]);
        }
    )*};
}

const HOOK: &str = "function hook(){ log('hot'); SPIN; log('hook-end'); return 1; }";

callback_cells! {
    trap_in_a_sort_comparator => format!("{HOOK} var cmp = function(a, b){{ hook(); return a - b; }};"), "[2, 1].sort(cmp)";
    trap_in_a_getter => format!("{HOOK} var o = {{ get p(){{ hook(); return 1; }} }};"), "o.p";
    trap_in_a_valueof => format!("{HOOK} var o = {{ valueOf(){{ hook(); return 1; }} }};"), "o + 1";
    trap_in_a_tostring_conversion => format!("{HOOK} var o = {{ toString(){{ hook(); return 'x'; }} }};"), "String(o)";
    trap_in_a_proxy_trap => format!("{HOOK} var p = new Proxy({{}}, {{ get(){{ hook(); return 1; }} }});"), "p.x";
    trap_in_to_json => format!("{HOOK} var o = {{ toJSON(){{ hook(); return 1; }} }};"), "JSON.stringify(o)";
    trap_in_a_json_reviver => format!("{HOOK}"), "JSON.parse('[1]', function(k, v){ hook(); return v; })";
    trap_in_a_replace_function => format!("{HOOK}"), "'abc'.replace(/b/, function(){ hook(); return 'x'; })";
    trap_in_an_array_from_map_function => format!("{HOOK}"), "Array.from([1, 2], function(x){ hook(); return x; })";
    trap_in_an_iterator_next => format!("{HOOK} var it = {{ [Symbol.iterator](){{ return {{ next(){{ hook(); return {{ done: true }}; }} }}; }} }};"), "Array.from(it)";
    trap_in_a_promise_executor => format!("{HOOK}"), "new Promise(function(){ hook(); })";
    trap_in_a_class_static_block => format!("{HOOK}"), "(class { static { hook(); } })";
}

const PREPARE: &str = "Error.prepareStackTrace = function(){ log('hot'); SPIN; log('hook-end'); return ''; };";
const LIMIT: &str = "Error.stackTraceLimit = { valueOf(){ log('hot'); SPIN; log('hook-end'); return 5; } };";

/// A trap inside the script's `Error.prepareStackTrace`, whether the script reads the stack in a try, a catch or a finally.
#[test]
fn trap_in_prepare_stack_trace_is_not_catchable() {
    let src = format!("{PREPARE} function invoke(i){{ try {{ try {{ new Error('x').stack; log('survived'); }} catch (e) {{ log('caught'); }} finally {{ log('finally'); }} }} catch (e) {{ log('outer'); }} log('after'); return 'done'; }}");
    ran_to_completion("prepareStackTrace in try", &src, &["hook-end", "after"]);
    trapped("prepareStackTrace in try", &src, Opts::default(), &["hook-end", "survived", "caught", "finally", "outer", "after"]);
}

#[test]
fn trap_in_prepare_stack_trace_from_a_catch_block() {
    let src = format!("{PREPARE} function invoke(i){{ try {{ throw new Error('x'); }} catch (e) {{ try {{ e.stack; }} catch (e2) {{ log('caught'); }} finally {{ log('finally'); }} }} log('after'); return 'done'; }}");
    ran_to_completion("prepareStackTrace in catch", &src, &["hook-end", "after"]);
    trapped("prepareStackTrace in catch", &src, Opts::default(), &["hook-end", "caught", "finally", "after"]);
}

/// The error escapes `invoke`, so the runner itself turns it into the verb's error and may read its stack.
#[test]
fn trap_in_prepare_stack_trace_when_the_error_leaves_invoke() {
    let src = format!("{PREPARE} function invoke(i){{ throw new Error('x'); }}");
    ran_to_completion("prepareStackTrace on escape", &src, &["hook-end"]);
    trapped("prepareStackTrace on escape", &src, Opts::default(), &["hook-end"]);
}

#[test]
fn trap_in_prepare_stack_trace_from_a_rejected_promise() {
    let src = format!("{PREPARE} function invoke(i){{ Promise.reject(new Error('x')).catch(function(e){{ e.stack; log('caught'); }}); log('after'); return 'done'; }}");
    ran_to_completion("prepareStackTrace in a job", &src, &["hook-end"]);
    trapped("prepareStackTrace in a job", &src, Opts::default(), &["hook-end", "caught"]);
}

#[test]
fn trap_in_a_stack_trace_limit_valueof() {
    let src = format!("{LIMIT} function invoke(i){{ try {{ new Error('x'); log('survived'); }} catch (e) {{ log('caught'); }} finally {{ log('finally'); }} log('after'); return 'done'; }}");
    ran_to_completion("stackTraceLimit", &src, &["hook-end", "after"]);
    trapped("stackTraceLimit", &src, Opts::default(), &["hook-end", "survived", "caught", "finally", "after"]);
}

/// A hook that traps while the script is already unwinding an error.
#[test]
fn trap_in_prepare_stack_trace_during_a_finally() {
    let src = format!("{PREPARE} function invoke(i){{ try {{ throw new Error('a'); }} finally {{ try {{ new Error('b').stack; }} catch (e) {{ log('caught'); }} log('finally-end'); }} }}");
    ran_to_completion("prepareStackTrace in finally", &src, &["hook-end"]);
    trapped("prepareStackTrace in finally", &src, Opts::default(), &["hook-end", "caught", "finally-end"]);
}

/// Top-level code runs before `invoke` exists; a trap there ends the instance as well.
#[test]
fn trap_in_top_level_code() {
    let src = "log('hot'); SPIN; log('top-end'); function invoke(i){ log('after'); return 'done'; }";
    ran_to_completion("top level", src, &["top-end", "after"]);
    trapped("top level", src, Opts::default(), &["top-end", "after"]);
}

/// The tick cap tripped inside a swallowing builtin (a Promise executor): the script resumes with the handler still
/// tripped, and each handler call still reads the clock.
#[test]
fn trap_after_a_swallowed_tick_cap_trip() {
    let src = "new Promise(function(){ while (true) {} }); log('hot'); function invoke(i){ for (;;) {} }";
    let Some(c) = control(src, Opts { ticks: Some(3), ..Opts::default() }) else { return };
    assert!(c.marker.is_some(), "control: the swallowing Promise never let the script resume ({:?})", c.outcome);
    assert!(matches!(c.outcome, Outcome::Returned(_)), "control: a tripped call returns its cpu-budget error, got {:?}", c.outcome);
    let sh = shared().unwrap();
    let r = run(sh, src, &Opts { ticks: Some(3), trap_after_marker: Some(1), ..Opts::default() });
    assert_eq!(r.outcome, Outcome::ClockTrap, "a call of the handler after the trip reads the clock ({} reads after the marker)", r.reads_after_marker());
    assert!(r.reentry_refused);
}

/// The runner's own backstop ends a script that keeps swallowing the trip; a clock trap that comes before it wins.
#[test]
fn trap_before_the_backstop_of_a_script_that_keeps_swallowing_the_trip() {
    let src = "new Promise(function(){ while (true) {} }); log('hot'); function invoke(i){ for (;;) { new Promise(function(){ while (true) {} }); } }";
    let Some(c) = control(src, Opts { ticks: Some(3), ..Opts::default() }) else { return };
    assert!(c.marker.is_some(), "control: the first swallow never resumed ({:?})", c.outcome);
    assert_eq!(c.outcome, Outcome::Backstop, "control: without a clock trap the runner's backstop must end the instance");
    let sh = shared().unwrap();
    let r = run(sh, src, &Opts { ticks: Some(3), trap_after_marker: Some(3), ..Opts::default() });
    assert_eq!(r.outcome, Outcome::ClockTrap, "a clock trap inside the backstop's allowance ends the instance first ({} reads after the marker)", r.reads_after_marker());
    assert!(r.reentry_refused);
}

/// Stack overflow is uncatchable and the handler stops the script at every poll from then on, a finally block's loop
/// included. The clock is not read on that path, so this pins that the call still ends, quickly, with `memory-limit`.
#[test]
fn a_stack_overflow_in_a_finally_still_ends_the_call() {
    let src = "function f(){ return 1 + f(); } function invoke(i){ log('hot'); try { f(); } finally { for (;;) {} } }";
    let Some(c) = control(src, Opts::default()) else { return };
    assert!(c.marker.is_some(), "control: the hot marker never fired ({:?})", c.outcome);
    match &c.outcome {
        Outcome::Returned(s) => assert!(s.contains("memory-limit"), "expected memory-limit, got {s}"),
        o => panic!("an overflowed call must return its memory-limit error, got {o:?}"),
    }
    assert!(c.fuel_used < 500_000_000, "the overflow path took {} fuel to end", c.fuel_used);
}

/// The heap cap refuses an allocation and the script catches the out-of-memory exception and runs on: a clock trap
/// still ends it.
#[test]
fn trap_after_the_heap_cap_refused_an_allocation() {
    let src = "function invoke(i){ var a = []; try { for (;;) a.push(new Array(100000).fill(1)); } catch (e) { a = null; log('hot'); } SPIN; log('after-heap'); return 'done'; }";
    let Some(c) = control(src, Opts { fuel: 4_000_000_000, ..Opts::default() }) else { return };
    assert!(c.marker.is_some(), "control: the heap cap never refused ({:?}, logs {:?})", c.outcome, c.logs.iter().map(|l| &l.0).collect::<Vec<_>>());
    trapped("heap cap", src, Opts { fuel: 4_000_000_000, ..Opts::default() }, &["after-heap"]);
}
