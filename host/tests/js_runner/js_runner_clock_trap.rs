//! The clock-import trap contract: the JS runner reads the monotonic clock in every interrupt-handler call, so a
//! host with no fuel ends a script by trapping there, and that trap ends the instance wherever the handler runs:
//! inside script callbacks a builtin makes, inside `Error.prepareStackTrace` and `Error.stackTraceLimit` hooks, at the tripping poll of the
//! tick cap, past a stack overflow and after a heap refusal. A script has no way to catch it, run on after it, or call back into
//! the instance. Each cell also runs without the trap, so a script
//! that never reaches its hook cannot pass vacuously. Skipped when the runner is not built; a panic under
//! `RESTACT_REQUIRE_JS=1`.
use crate::js_runner_support;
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
    assert!(
        r.marker.is_some(),
        "{name}: the hot marker never fired, so the trap point was not reached ({:?})",
        r.outcome
    );
    assert_eq!(
        r.outcome,
        Outcome::ClockTrap,
        "{name}: the clock trap must end the call ({} reads after the marker)",
        r.reads_after_marker()
    );
    assert!(r.reads_after_marker() as u64 >= TRAP_AT, "{name}: ended before the trap point");
    for m in never {
        assert!(
            !r.logged(m),
            "{name}: script ran on after the trap: {m:?} was logged (logs: {:?})",
            r.logs.iter().map(|l| &l.0).collect::<Vec<_>>()
        );
    }
    assert!(r.reentry_trapped, "{name}: the instance accepted a second call after the trap");
}

fn control(src: &str, opts: Opts) -> Option<Run> {
    let sh = shared()?;
    Some(run(sh, &script(src), &opts))
}

fn ran_to_completion(name: &str, src: &str, expect: &[&str]) {
    let Some(r) = control(src, Opts { fuel: FUEL, ..Opts::default() }) else { return };
    assert!(r.marker.is_some(), "{name} (control): the hot marker never fired ({:?})", r.outcome);
    assert!(
        matches!(r.outcome, Outcome::Returned(_)),
        "{name} (control): expected the script to finish without a trap, got {:?}",
        r.outcome
    );
    for m in expect {
        assert!(r.logged(m), "{name} (control): {m:?} never logged, so the cell does not exercise what it claims");
    }
}

macro_rules! callback_cells {
    ($($name:ident => $setup:expr, $call:expr;)*) => {$(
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
    trap_in_a_json_reviver => HOOK, "JSON.parse('[1]', function(k, v){ hook(); return v; })";
    trap_in_a_replace_function => HOOK, "'abc'.replace(/b/, function(){ hook(); return 'x'; })";
    trap_in_an_array_from_map_function => HOOK, "Array.from([1, 2], function(x){ hook(); return x; })";
    trap_in_an_iterator_next => format!("{HOOK} var it = {{ [Symbol.iterator](){{ return {{ next(){{ hook(); return {{ done: true }}; }} }}; }} }};"), "Array.from(it)";
    trap_in_a_promise_executor => HOOK, "new Promise(function(){ hook(); })";
    trap_in_a_class_static_block => HOOK, "(class { static { hook(); } })";
}

const PREPARE: &str = "Error.prepareStackTrace = function(){ log('hot'); SPIN; log('hook-end'); return ''; };";
const LIMIT: &str = "Error.stackTraceLimit = { valueOf(){ log('hot'); SPIN; log('hook-end'); return 5; } };";

/// A trap inside the script's `Error.prepareStackTrace`, whether the script reads the stack in a try, a catch or a finally.
fn trap_in_prepare_stack_trace_is_not_catchable() {
    let src = format!("{PREPARE} function invoke(i){{ try {{ try {{ new Error('x').stack; log('survived'); }} catch (e) {{ log('caught'); }} finally {{ log('finally'); }} }} catch (e) {{ log('outer'); }} log('after'); return 'done'; }}");
    ran_to_completion("prepareStackTrace in try", &src, &["hook-end", "after"]);
    trapped(
        "prepareStackTrace in try",
        &src,
        Opts::default(),
        &["hook-end", "survived", "caught", "finally", "outer", "after"],
    );
}

fn trap_in_prepare_stack_trace_from_a_catch_block() {
    let src = format!("{PREPARE} function invoke(i){{ try {{ throw new Error('x'); }} catch (e) {{ try {{ e.stack; }} catch (e2) {{ log('caught'); }} finally {{ log('finally'); }} }} log('after'); return 'done'; }}");
    ran_to_completion("prepareStackTrace in catch", &src, &["hook-end", "after"]);
    trapped("prepareStackTrace in catch", &src, Opts::default(), &["hook-end", "caught", "finally", "after"]);
}

/// The error escapes `invoke`, so the runner itself turns it into the verb's error and may read its stack.
fn trap_in_prepare_stack_trace_when_the_error_leaves_invoke() {
    let src = format!("{PREPARE} function invoke(i){{ throw new Error('x'); }}");
    ran_to_completion("prepareStackTrace on escape", &src, &["hook-end"]);
    trapped("prepareStackTrace on escape", &src, Opts::default(), &["hook-end"]);
}

fn trap_in_prepare_stack_trace_from_a_rejected_promise() {
    let src = format!("{PREPARE} function invoke(i){{ Promise.reject(new Error('x')).catch(function(e){{ e.stack; log('caught'); }}); log('after'); return 'done'; }}");
    ran_to_completion("prepareStackTrace in a job", &src, &["hook-end"]);
    trapped("prepareStackTrace in a job", &src, Opts::default(), &["hook-end", "caught"]);
}

fn trap_in_a_stack_trace_limit_valueof() {
    let src = format!("{LIMIT} function invoke(i){{ try {{ new Error('x'); log('survived'); }} catch (e) {{ log('caught'); }} finally {{ log('finally'); }} log('after'); return 'done'; }}");
    ran_to_completion("stackTraceLimit", &src, &["hook-end", "after"]);
    trapped("stackTraceLimit", &src, Opts::default(), &["hook-end", "survived", "caught", "finally", "after"]);
}

/// A hook that traps while the script is already unwinding an error.
fn trap_in_prepare_stack_trace_during_a_finally() {
    let src = format!("{PREPARE} function invoke(i){{ try {{ throw new Error('a'); }} finally {{ try {{ new Error('b').stack; }} catch (e) {{ log('caught'); }} log('finally-end'); }} }}");
    ran_to_completion("prepareStackTrace in finally", &src, &["hook-end"]);
    trapped("prepareStackTrace in finally", &src, Opts::default(), &["hook-end", "caught", "finally-end"]);
}

/// Top-level code runs before `invoke` exists; a trap there ends the instance as well.
fn trap_in_top_level_code() {
    let src = "log('hot'); SPIN; log('top-end'); function invoke(i){ log('after'); return 'done'; }";
    ran_to_completion("top level", src, &["top-end", "after"]);
    trapped("top level", src, Opts::default(), &["top-end", "after"]);
}

/// The tripping poll reads the clock like every other, so a deadline-enforcing embedder's clock ends the instance there. The
/// number of reads after the marker is found by moving the trap one read later until the call stops being trapped: the trap
/// at the last read ends the instance, and a trap one read later never fires because the trip ends the call at that poll. The
/// probes are ambient identity reads, which no runner check gates.
fn a_clock_trap_at_the_tripping_poll_ends_the_instance() {
    let src = "function invoke(i){ caller.isAnonymous(); for (;;) {} }";
    let sh = shared().unwrap();
    let go = |k: Option<u64>| run(sh, src, &Opts { ticks: Some(3), trap_after_marker: k, ..Opts::default() });
    let c = go(None);
    assert!(c.marker.is_some(), "control: the marker never fired ({:?})", c.outcome);
    assert!(
        matches!(&c.outcome, Outcome::Returned(s) if s.contains("cpu-budget")),
        "control: a tripped call returns its cpu-budget error, got {:?}",
        c.outcome
    );
    let last = (1..=64u64)
        .take_while(|k| go(Some(*k)).outcome == Outcome::ClockTrap)
        .last()
        .expect("the first read after the marker did not trap");
    let r = go(Some(last));
    assert_eq!(
        r.outcome,
        Outcome::ClockTrap,
        "a call of the handler at the trip reads the clock ({} reads after the marker)",
        r.reads_after_marker()
    );
    assert!(r.reentry_trapped);
    let past = go(Some(last + 1));
    assert!(
        matches!(&past.outcome, Outcome::Returned(s) if s.contains("cpu-budget")),
        "the call ended cpu-budget at the trip, with no read after it: {:?}",
        past.outcome
    );
}

/// A trip ends the call where it is raised: neither a finally block nor the statements after the loop run, so no handler call and
/// no host import follows it, and the runner's instance backstop is never reached.
fn a_tripped_call_runs_no_script_after_the_trip() {
    let src = "function invoke(i){ caller.isAnonymous(); try { for (;;) {} } finally { caller.roles(); for (;;) {} } caller.scopes(); }";
    let Some(c) = control(src, Opts { ticks: Some(3), ..Opts::default() }) else { return };
    assert!(c.logged("hot"), "control: the marker never fired ({:?})", c.outcome);
    assert!(
        matches!(&c.outcome, Outcome::Returned(s) if s.contains("cpu-budget")),
        "want cpu-budget, got {:?}",
        c.outcome
    );
    assert!(
        !c.logged("end") && !c.logged("after"),
        "script ran after the trip (logs: {:?})",
        c.logs.iter().map(|l| &l.0).collect::<Vec<_>>()
    );
    assert!(c.fuel_used < 500_000_000, "the trip took {} fuel to end the call", c.fuel_used);
}

/// Stack overflow is uncatchable and the handler stops the script at every poll from then on, a finally block's loop
/// included. With no clock trap set the call still ends, quickly, with `memory-limit`.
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

/// The heap cap refuses an allocation inside a Promise executor and the call ends there: a later statement never runs. The poll
/// the engine makes to end the call reads the clock like every other, so a clock trap there ends the instance. The control without a
/// refusal gives the number of reads before the script's own next statement; the first read past them is the stop poll.
fn a_clock_trap_after_a_heap_refusal_ends_the_instance_at_once() {
    let Some(sh) = shared() else { return };
    let src = |refuse: &str| {
        format!("function invoke(i){{ caller.isAnonymous(); new Promise(function(){{ {refuse} }}); caller.roles(); caller.scopes(); SPIN; return 'done'; }}")
    };
    let c = control(&src("0;"), Opts { fuel: FUEL, ..Opts::default() }).unwrap();
    assert!(
        c.logged("after") && matches!(c.outcome, Outcome::Returned(_)),
        "control: the script must run on without a refusal ({:?})",
        c.outcome
    );
    let (m, end) = (
        c.marker.expect("control: the hot marker never fired"),
        c.logs.iter().find(|l| l.0 == "end").expect("control: no end log").2,
    );
    let pre = end - m;
    let r = control(&src("new ArrayBuffer(1073741824);"), Opts { fuel: FUEL, ..Opts::default() }).unwrap();
    assert!(
        r.marker.is_some() && !r.logged("end") && !r.logged("after"),
        "the script ran on after the refusal (logs {:?})",
        r.logs.iter().map(|l| &l.0).collect::<Vec<_>>()
    );
    assert!(
        matches!(&r.outcome, Outcome::Returned(s) if s.contains("memory-limit")),
        "an untrapped refusal ends memory-limit, got {:?}",
        r.outcome
    );
    assert!(
        r.reads_after_marker() > pre,
        "the stop poll after the refusal reads the clock: {} reads after the marker, want at least {}",
        r.reads_after_marker(),
        pre + 1
    );
    let t = run(
        sh,
        &script(&src("new ArrayBuffer(1073741824);")),
        &Opts { trap_after_marker: Some(pre as u64 + 1), fuel: FUEL, ..Opts::default() },
    );
    assert_eq!(
        t.outcome,
        Outcome::ClockTrap,
        "the first clock read after the refusal ({} after the marker) must end the instance; the call ended {:?}",
        pre + 1,
        t.outcome
    );
    assert!(!t.logged("end") && !t.logged("after"), "the script ran on after the refusal");
    assert!(t.reentry_trapped, "the instance accepted a second call after the trap");
}

/// Fuel allowed between two clock reads (the bound `js_runner_clock_poll.rs` uses).
const MAX_GAP_FUEL: u64 = 10_000_000;
const RECURSE: &str = "function f(n){ return n === 0 ? 0 : 1 + f(n - 1); }";

/// Reads between the marker and the end of a recursion to depth `n` that returns, or None when it overflows the
/// stack. The harness's own re-entry call after the run reads the clock too, so the count stops at an `end` log.
fn reads_to_depth(n: u64) -> Option<usize> {
    let sh = shared()?;
    let r = run(
        sh,
        &format!("{RECURSE} function invoke(i){{ log('hot'); f({n}); log('end'); return 'ok'; }}"),
        &Opts::default(),
    );
    match &r.outcome {
        Outcome::Returned(s) if s.starts_with("Result(Ok") => Some(r.logs.iter().find(|l| l.0 == "end")?.2 - r.marker?),
        _ => None,
    }
}

/// Every handler call reads the clock, the ones after a stack overflow included. The marker cannot be logged after the
/// overflow (the handler stops every call), so the trap is set at the first read past the ones the deepest recursion
/// that still returns makes, which is the first read the overflowing run makes after it overflowed.
fn a_clock_trap_after_a_stack_overflow_ends_the_instance_at_once() {
    let Some(sh) = shared() else { return };
    let (mut lo, mut hi) = (1u64, 1_000_000u64);
    assert!(reads_to_depth(lo).is_some(), "a shallow recursion must return");
    assert!(reads_to_depth(hi).is_none(), "a recursion to depth {hi} must overflow the stack");
    while hi - lo > 1 {
        let mid = lo + (hi - lo) / 2;
        if reads_to_depth(mid).is_some() {
            lo = mid;
        } else {
            hi = mid;
        }
    }
    let pre = reads_to_depth(lo).unwrap();
    let src = "function f(n){ return n === 0 ? 0 : 1 + f(n - 1); } function invoke(i){ log('hot'); try { f(1000000000); } catch (e) { caller.roles(); } finally { for (;;) {} } }";
    let r = run(sh, src, &Opts { trap_after_marker: Some(pre as u64 + 1), ..Opts::default() });
    let m = r.marker.expect("the hot marker never fired");
    assert_eq!(
        r.outcome,
        Outcome::ClockTrap,
        "the first clock read after the overflow (read {} after the marker) must end the instance; the call ended {:?} with {} reads after the marker",
        pre + 1,
        r.outcome,
        r.reads_after_marker()
    );
    assert!(!r.logged("end"), "the script caught the overflow");
    assert!(r.reentry_trapped, "the instance accepted a second call after the trap");
    let from = if pre > 0 { r.reads[m + pre - 1] } else { r.logs.iter().find(|l| l.0 == "hot").unwrap().1 };
    let to = *r.reads.last().unwrap();
    assert!(from - to <= MAX_GAP_FUEL, "{} fuel between the last read before the overflow and the trap", from - to);
}

#[test]
fn js_runner_clock_trap_batch_01() {
    batch!(
        trap_in_a_sort_comparator,
        trap_in_a_getter,
        trap_in_a_valueof,
        trap_in_a_tostring_conversion,
        trap_in_a_proxy_trap,
        trap_in_to_json,
        trap_in_a_json_reviver,
        trap_in_a_replace_function,
    );
}

#[test]
fn js_runner_clock_trap_batch_02() {
    batch!(
        trap_in_an_array_from_map_function,
        trap_in_an_iterator_next,
        trap_in_a_promise_executor,
        trap_in_a_class_static_block,
        trap_in_prepare_stack_trace_is_not_catchable,
        trap_in_prepare_stack_trace_from_a_catch_block,
        trap_in_prepare_stack_trace_when_the_error_leaves_invoke,
        trap_in_prepare_stack_trace_from_a_rejected_promise,
    );
}

#[test]
fn js_runner_clock_trap_batch_03() {
    batch!(
        trap_in_a_stack_trace_limit_valueof,
        trap_in_prepare_stack_trace_during_a_finally,
        trap_in_top_level_code,
        a_clock_trap_at_the_tripping_poll_ends_the_instance,
        a_tripped_call_runs_no_script_after_the_trip,
        a_stack_overflow_in_a_finally_still_ends_the_call,
        a_clock_trap_after_a_heap_refusal_ends_the_instance_at_once,
        a_clock_trap_after_a_stack_overflow_ends_the_instance_at_once,
    );
}
