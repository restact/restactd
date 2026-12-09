//! A heap refusal ends the call as `memory-limit` whatever the script does next, and no script runs after it, on the
//! real runner under wasmtime (ADR-0179; the native twin is `refusal_backstop_tests` in the runner crate). The engine's
//! out-of-memory error is uncatchable, and the builtins that catch an exception pass it on, but a helper that discards the
//! result of a call (the async generator's resolve helper) can still absorb it, so the runner answers from its own record of
//! the refusal and stops the script at its next poll. A `log` call after the refusal is the probe: it must never be made (a
//! call, so it sees a stop at the next poll only; the native cells' stores see the stronger stop). Each cell has a control
//! that swaps the refusal for a no-op, so a script that never reaches its probe cannot pass vacuously. Skipped when the
//! runner is not built; a panic under `RESTACT_REQUIRE_JS=1`.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod js_runner_support;
use js_runner_support::{run, shared, Opts, Outcome};

/// A call that drops the error of its callee and returns normally, which no builtin does for an uncatchable error: the async
/// generator's resolve helper discards the result of resolving with a value whose `then` getter threw, so the callee runs as
/// that getter. (The native cells use the test-only `__absorb`; the shipped runner has none.)
const ABSORB_DEF: &str = "function absorb(f) { Object.defineProperty(Object.prototype, 'then', { get() { f(); }, configurable: true }); (async function* () {})().next(); delete Object.prototype.then; }";

/// One request the script heap can never serve.
const REFUSE: &str = "new ArrayBuffer(1073741824);";

fn returned(o: &Outcome) -> &str {
    match o {
        Outcome::Returned(s) => s,
        other => panic!("the call must return its error, got {other:?}"),
    }
}

fn is_memory_limit(o: &Outcome) -> bool {
    matches!(o, Outcome::Returned(s) if s.contains("memory-limit") && s.contains("script heap limit exceeded"))
}

/// Guard for the absorber: it drops the error of its callee and the script runs on, whatever the callee threw. A later engine change
/// that makes the helper pass an uncatchable error on would end every cell below early, so each would pass for the wrong reason;
/// this one goes red then instead.
#[test]
fn the_absorber_lets_the_script_run_on_after_each_kind_of_error() {
    let Some(sh) = shared() else { return };
    for (what, body) in [
        ("an ordinary error", "throw new Error('x');"),
        ("a primitive", "throw 1;"),
        ("an InternalError the script built", "throw new InternalError('x');"),
    ] {
        let src = format!("{ABSORB_DEF} function invoke(i){{ absorb(function(){{ {body} }}); log('after-absorb'); return 'survived'; }}");
        let r = run(sh, &src, &Opts::default());
        assert!(r.logged("after-absorb"), "the absorber did not let the script run on after {what} ({:?})", r.outcome);
    }
}

/// A script that absorbs the refusal in a helper that discards its callee's error and returns a value of its own still ends `memory-limit`, and
/// the statements after the refusal never run.
#[test]
fn a_refusal_absorbed_by_a_helper_ends_memory_limit_and_the_script_stops() {
    let Some(sh) = shared() else { return };
    let src = |refuse: &str| format!("{ABSORB_DEF} function invoke(i){{ log('start'); absorb(function(){{ {refuse} }}); log('after-refusal'); return 'survived'; }}");
    let c = run(sh, &src("0;"), &Opts::default());
    assert!(c.logged("after-refusal") && returned(&c.outcome).contains("Ok"), "control: the script must run to its return ({:?})", c.outcome);
    let r = run(sh, &src(REFUSE), &Opts::default());
    assert!(r.logged("start"), "the script never started ({:?})", r.outcome);
    assert!(is_memory_limit(&r.outcome), "want the memory limit, got {:?}", r.outcome);
    assert!(!r.logged("after-refusal"), "the script ran on after the refusal");
}

/// (name, body). Each body makes the engine call back into script after another callback absorbed a refusal, and the
/// second callback logs.
fn engine_driven_cells() -> Vec<(&'static str, &'static str)> {
    vec![
        ("a call after the refusal", "refuse(); bump();"),
        ("a thenable's then getter", "refuse(); Promise.resolve({ get then() { bump(); } });"),
        ("using disposal runs the next disposer", "{ using a = { [Symbol.dispose]() { bump(); } }; using b = { [Symbol.dispose]() { refuse(); } }; }"),
        ("DisposableStack runs the next disposer", "var s = new DisposableStack(); s.defer(function () { bump(); }); s.defer(function () { refuse(); }); s.dispose();"),
        ("a getter the engine reads next", "JSON.stringify({ get a() { refuse(); return 1; }, get b() { bump(); return 2; } });"),
        ("the next element of an array callback", "[1, 2].forEach(function (x) { if (x === 1) refuse(); else bump(); });"),
        ("a prepareStackTrace hook after the refusal", "Error.prepareStackTrace = function () { bump(); return ''; }; refuse(); new Error('x').stack;"),
        ("a prepareStackTrace hook that refuses, then reads on", "Error.prepareStackTrace = function () { refuse(); bump(); return ''; }; new Error('x').stack;"),
    ]
}

fn engine_driven(body: &str, refusing: bool) -> String {
    let r = if refusing { REFUSE } else { "0;" };
    format!("{ABSORB_DEF} function refuse() {{ absorb(function () {{ {r} }}); }} function bump() {{ log('after-refusal'); }} function invoke(i) {{ log('start'); {body} return 'survived'; }}")
}

#[test]
fn no_script_runs_after_a_refusal_an_engine_loop_absorbed() {
    let Some(sh) = shared() else { return };
    let bad: Vec<String> = engine_driven_cells()
        .into_iter()
        .filter_map(|(name, body)| {
            let r = run(sh, &engine_driven(body, true), &Opts::default());
            (!r.logged("start") || r.logged("after-refusal") || !is_memory_limit(&r.outcome)).then(|| format!("  {name}: {:?}, after-refusal logged: {}", r.outcome, r.logged("after-refusal")))
        })
        .collect();
    assert!(bad.is_empty(), "want the memory limit with no callback after the refusal:\n{}", bad.join("\n"));
}

/// Control for the cell above: with no refusal each body makes its callback, so the probe is reachable.
#[test]
fn the_same_callbacks_without_a_refusal_do_log() {
    let Some(sh) = shared() else { return };
    let bad: Vec<String> = engine_driven_cells()
        .into_iter()
        .filter_map(|(name, body)| {
            let r = run(sh, &engine_driven(body, false), &Opts::default());
            (!r.logged("after-refusal") || !returned(&r.outcome).contains("Ok")).then(|| format!("  {name}: {:?}", r.outcome))
        })
        .collect();
    assert!(bad.is_empty(), "the callback never ran, so the cell above proves nothing:\n{}", bad.join("\n"));
}

/// A script stopped by a refusal is not a runaway loop: the next poll ends it as the memory limit, at once and with no
/// trip of the tick cap, where a loop that kept running would burn the whole fuel budget.
#[test]
fn a_loop_after_a_refusal_is_stopped_at_once() {
    let Some(sh) = shared() else { return };
    let src = format!("{ABSORB_DEF} function invoke(i){{ log('start'); absorb(function(){{ {REFUSE} }}); log('after-refusal'); for (;;) {{}} }}");
    let r = run(sh, &src, &Opts::default());
    assert!(r.logged("start"), "the script never started ({:?})", r.outcome);
    assert!(is_memory_limit(&r.outcome), "want the memory limit, got {:?}", r.outcome);
    assert!(!r.logged("after-refusal"));
    assert!(r.fuel_used < 500_000_000, "the refusal took {} fuel to end the call", r.fuel_used);
}

/// The first stop wins: a trip swallowed by that helper, then a refusal, ends `cpu-budget`. The wasm harness cannot
/// show the refusal happened (nothing after it runs); the native twin's probe does.
#[test]
fn a_refusal_after_a_swallowed_trip_stays_cpu_budget() {
    let Some(sh) = shared() else { return };
    let src = format!("{ABSORB_DEF} function invoke(i){{ absorb(function(){{ for (;;) {{}} }}); {REFUSE} return 'survived'; }}");
    let r = run(sh, &src, &Opts { ticks: Some(3), ..Opts::default() });
    assert!(matches!(&r.outcome, Outcome::Returned(s) if s.contains("cpu-budget")), "want cpu-budget, got {:?}", r.outcome);
}

/// An overflow swallowed by that helper, then a refusal: the overflow's own memory-limit text stands.
#[test]
fn a_refusal_after_a_swallowed_overflow_keeps_the_overflows_text() {
    let Some(sh) = shared() else { return };
    let src = format!("{ABSORB_DEF} function invoke(i){{ absorb(function(){{ (function f() {{ return 1 + f(); }})(); }}); {REFUSE} return 'survived'; }}");
    let r = run(sh, &src, &Opts::default());
    assert!(matches!(&r.outcome, Outcome::Returned(s) if s.contains("memory-limit") && s.contains("script stack limit exceeded")), "got {:?}", r.outcome);
}

/// A refusal, then thousands of disposers that each swallow the stop: the engine ends every call after the refusal
/// itself, so the walk is finite and the answer is the memory limit, not the instance backstop (a wasm trap).
#[test]
fn thousands_of_swallowed_disposers_after_a_refusal_end_memory_limit_not_the_backstop() {
    let Some(sh) = shared() else { return };
    let stack = |r: &str| {
        format!("{ABSORB_DEF} function invoke(i){{ var s = new DisposableStack(); for (var k = 0; k < 6000; k++) s.defer(function () {{}}); s.defer(function () {{ absorb(function () {{ {r} }}); }}); s.dispose(); return 'escaped'; }}")
    };
    let using = |r: &str| {
        let mut s = format!("{ABSORB_DEF} function invoke(i){{ var o = {{ [Symbol.dispose]() {{}} }}; {{");
        for k in 0..5000 {
            s.push_str(&format!(" using u{k}=o;"));
        }
        s.push_str(&format!(" using last = {{ [Symbol.dispose]() {{ absorb(function () {{ {r} }}); }} }}; }} return 'escaped'; }}"));
        s
    };
    for (name, src) in [("DisposableStack", stack as fn(&str) -> String), ("using", using as fn(&str) -> String)] {
        let opts = Opts { fuel: 40_000_000_000, ..Opts::default() };
        let c = run(sh, &src("0;"), &opts);
        assert!(returned(&c.outcome).contains("U8(101), U8(115), U8(99)") && !is_memory_limit(&c.outcome), "{name} control: the walk must finish ({:?})", c.outcome);
        let r = run(sh, &src(REFUSE), &opts);
        assert!(is_memory_limit(&r.outcome), "{name}: want the memory limit, got {:?}", r.outcome);
    }
}
