//! A heap refusal ends the call as `memory-limit` whatever the script does next, and no script runs after it, on the
//! real runner under wasmtime (ADR-0179; the native twin is `refusal_backstop_tests` in the runner crate, which also proves the
//! stop at the return of a native that dropped the refusal). The engine's out-of-memory error is uncatchable and no production
//! builtin or engine helper drops it, so the refusal ends the call where it is raised. The probe is an ambient identity read
//! (`caller.scopes()`, "after" in the harness's log) that no runner check gates: a script that ran on would make it. Each cell has
//! a control that swaps the refusal for a no-op, so a script that never reaches its probe cannot pass vacuously. Skipped when the
//! runner is not built; a panic under `RESTACT_REQUIRE_JS=1`.
use crate::js_runner_support;
use js_runner_support::{run, shared, Opts, Outcome};

/// One request the script heap can never serve.
const REFUSE: &str = "new ArrayBuffer(1073741824);";

/// The probe a script that ran on would make.
const PROBE: &str = "caller.scopes();";

fn returned(o: &Outcome) -> &str {
    match o {
        Outcome::Returned(s) => s,
        other => panic!("the call must return its error, got {other:?}"),
    }
}

fn is_memory_limit(o: &Outcome) -> bool {
    matches!(o, Outcome::Returned(s) if s.contains("memory-limit") && s.contains("script heap limit exceeded"))
}

/// A callee that fails inside the async generator's result-resolution path: the error is the callee's, raised where a builtin
/// that calls back into script catches an ordinary error and goes on. An ordinary error and a primitive are taken as a rejection
/// and the script runs on; every uncatchable error ends the call, so no engine helper in the shipped runner lets a script run
/// on after one.
const CALLEE_IN_RESOLUTION: &str = "function callee(f) { Object.defineProperty(Object.prototype, 'then', { get() { f(); }, configurable: true }); (async function* () {})().next(); delete Object.prototype.then; }";

/// Guard: ordinary errors stay catchable through that path (the script runs on, so the cells below reach it), and each kind of
/// uncatchable error ends the call with its own code and no script after it. A later engine change that drops one again goes red
/// here.
fn no_engine_helper_lets_the_script_run_on_after_an_uncatchable_error() {
    let Some(sh) = shared() else { return };
    for (what, body) in [("an ordinary error", "throw new Error('x');"), ("a primitive", "throw 1;")] {
        let src = format!(
            "{CALLEE_IN_RESOLUTION} function invoke(i){{ callee(function(){{ {body} }}); {PROBE} return 'survived'; }}"
        );
        let r = run(sh, &src, &Opts::default());
        assert!(r.logged("after"), "the path did not let the script run on after {what} ({:?}), so the cells below would pass for the wrong reason", r.outcome);
    }
    for (what, body, code, ticks) in [
        ("an InternalError the script built", "throw new InternalError('x');", "script-error", None),
        ("a heap refusal", REFUSE, "memory-limit", None),
        ("a stack overflow", "(function f() { return 1 + f(); })();", "memory-limit", None),
        ("the tick cap's trip", "for (;;) {}", "cpu-budget", Some(3)),
    ] {
        let src = format!(
            "{CALLEE_IN_RESOLUTION} function invoke(i){{ callee(function(){{ {body} }}); {PROBE} return 'survived'; }}"
        );
        let r = run(sh, &src, &Opts { ticks, ..Opts::default() });
        assert!(!r.logged("after"), "the script ran on after {what} ({:?})", r.outcome);
        assert!(returned(&r.outcome).contains(code), "want {code} for {what}, got {:?}", r.outcome);
    }
}

/// A refusal inside a callee of the resolution path ends memory-limit and the statements after it never run.
fn a_refusal_in_the_resolution_path_ends_memory_limit_and_the_script_stops() {
    let Some(sh) = shared() else { return };
    let src = |refuse: &str| {
        format!("{CALLEE_IN_RESOLUTION} function invoke(i){{ log('start'); callee(function(){{ {refuse} }}); {PROBE} return 'survived'; }}")
    };
    let c = run(sh, &src("0;"), &Opts::default());
    assert!(
        c.logged("after") && returned(&c.outcome).contains("Ok"),
        "control: the script must run to its return ({:?})",
        c.outcome
    );
    let r = run(sh, &src(REFUSE), &Opts::default());
    assert!(r.logged("start"), "the script never started ({:?})", r.outcome);
    assert!(is_memory_limit(&r.outcome), "want the memory limit, got {:?}", r.outcome);
    assert!(!r.logged("after"), "the script ran on after the refusal");
}

/// (name, body). Each body makes the engine call back into script after the first callback refused, and the second
/// callback makes the probe.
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
        ("a refusal in the resolution path, then a call", "callee(function () { refuse(); }); bump();"),
    ]
}

fn engine_driven(body: &str, refusing: bool) -> String {
    let r = if refusing { REFUSE } else { "0;" };
    format!("{CALLEE_IN_RESOLUTION} function refuse() {{ {r} }} function bump() {{ {PROBE} }} function invoke(i) {{ log('start'); {body} return 'survived'; }}")
}

fn no_script_runs_after_a_refusal_in_an_engine_loop() {
    let Some(sh) = shared() else { return };
    let bad: Vec<String> = engine_driven_cells()
        .into_iter()
        .filter_map(|(name, body)| {
            let r = run(sh, &engine_driven(body, true), &Opts::default());
            (!r.logged("start") || r.logged("after") || !is_memory_limit(&r.outcome))
                .then(|| format!("  {name}: {:?}, probe made: {}", r.outcome, r.logged("after")))
        })
        .collect();
    assert!(bad.is_empty(), "want the memory limit with no callback after the refusal:\n{}", bad.join("\n"));
}

/// Control for the cell above: with no refusal each body makes its callback, so the probe is reachable.
fn the_same_callbacks_without_a_refusal_do_make_the_probe() {
    let Some(sh) = shared() else { return };
    let bad: Vec<String> = engine_driven_cells()
        .into_iter()
        .filter_map(|(name, body)| {
            let r = run(sh, &engine_driven(body, false), &Opts::default());
            (!r.logged("after") || !returned(&r.outcome).contains("Ok")).then(|| format!("  {name}: {:?}", r.outcome))
        })
        .collect();
    assert!(bad.is_empty(), "the callback never ran, so the cell above proves nothing:\n{}", bad.join("\n"));
}

/// A script stopped by a refusal is not a runaway loop: it ends as the memory limit at once and with no trip of the tick cap,
/// where a loop that kept running would burn the whole fuel budget.
fn a_loop_after_a_refusal_is_never_reached() {
    let Some(sh) = shared() else { return };
    let src = format!("function invoke(i){{ log('start'); {REFUSE} {PROBE} for (;;) {{}} }}");
    let r = run(sh, &src, &Opts::default());
    assert!(r.logged("start"), "the script never started ({:?})", r.outcome);
    assert!(is_memory_limit(&r.outcome), "want the memory limit, got {:?}", r.outcome);
    assert!(!r.logged("after"));
    assert!(r.fuel_used < 500_000_000, "the refusal took {} fuel to end the call", r.fuel_used);
}

/// A trip ends the call as cpu-budget where it is raised: a refusal the script would ask for after it is never asked for.
fn a_refusal_requested_after_a_trip_is_never_made() {
    let Some(sh) = shared() else { return };
    let src = format!("{CALLEE_IN_RESOLUTION} function invoke(i){{ callee(function(){{ for (;;) {{}} }}); {PROBE} {REFUSE} return 'survived'; }}");
    let r = run(sh, &src, &Opts { ticks: Some(3), ..Opts::default() });
    assert!(
        matches!(&r.outcome, Outcome::Returned(s) if s.contains("cpu-budget")),
        "want cpu-budget, got {:?}",
        r.outcome
    );
    assert!(!r.logged("after"), "the script ran on after the trip");
}

/// An overflow ends the call with the overflow's own memory-limit text: the refusal the script would ask for after it is never asked for.
fn a_refusal_requested_after_an_overflow_is_never_made() {
    let Some(sh) = shared() else { return };
    let src = format!("{CALLEE_IN_RESOLUTION} function invoke(i){{ callee(function(){{ (function f() {{ return 1 + f(); }})(); }}); {PROBE} {REFUSE} return 'survived'; }}");
    let r = run(sh, &src, &Opts::default());
    assert!(
        matches!(&r.outcome, Outcome::Returned(s) if s.contains("memory-limit") && s.contains("script stack limit exceeded")),
        "got {:?}",
        r.outcome
    );
    assert!(!r.logged("after"), "the script ran on after the overflow");
}

/// A refusal in the last disposer to run, after thousands of disposers that did nothing: the walk is finite and the answer is the
/// memory limit, not the instance backstop (a wasm trap).
fn thousands_of_disposers_before_a_refusal_end_memory_limit_not_the_backstop() {
    let Some(sh) = shared() else { return };
    let stack = |r: &str| {
        format!("function invoke(i){{ var s = new DisposableStack(); for (var k = 0; k < 6000; k++) s.defer(function () {{}}); s.defer(function () {{ {r} }}); s.dispose(); return 'escaped'; }}")
    };
    let using = |r: &str| {
        let mut s = "function invoke(i){ var o = { [Symbol.dispose]() {} }; {".to_string();
        for k in 0..5000 {
            s.push_str(&format!(" using u{k}=o;"));
        }
        s.push_str(&format!(" using last = {{ [Symbol.dispose]() {{ {r} }} }}; }} return 'escaped'; }}"));
        s
    };
    for (name, src) in [("DisposableStack", stack as fn(&str) -> String), ("using", using as fn(&str) -> String)] {
        let opts = Opts { fuel: 40_000_000_000, ..Opts::default() };
        let c = run(sh, &src("0;"), &opts);
        assert!(
            returned(&c.outcome).contains("U8(101), U8(115), U8(99)") && !is_memory_limit(&c.outcome),
            "{name} control: the walk must finish ({:?})",
            c.outcome
        );
        let r = run(sh, &src(REFUSE), &opts);
        assert!(is_memory_limit(&r.outcome), "{name}: want the memory limit, got {:?}", r.outcome);
    }
}

#[test]
fn js_runner_refusal_backstop_batch_01() {
    batch!(
        no_engine_helper_lets_the_script_run_on_after_an_uncatchable_error,
        a_refusal_in_the_resolution_path_ends_memory_limit_and_the_script_stops,
        no_script_runs_after_a_refusal_in_an_engine_loop,
        the_same_callbacks_without_a_refusal_do_make_the_probe,
        a_loop_after_a_refusal_is_never_reached,
        a_refusal_requested_after_a_trip_is_never_made,
    );
}

#[test]
fn js_runner_refusal_backstop_batch_02() {
    batch!(
        a_refusal_requested_after_an_overflow_is_never_made,
        thousands_of_disposers_before_a_refusal_end_memory_limit_not_the_backstop,
    );
}
