//! A heap refusal ends the call as `memory-limit` whatever the script does next, and no script runs after it
//! (ADR-0179, ADR-0171). The engine's out-of-memory error is uncatchable, but some builtins absorb it (a Promise
//! executor, a thenable lookup, a disposal, a hook), so the runner answers from its own record of the refusal and
//! stops the script at the next poll instead of trusting the error. Each cell that checks "nothing ran" also runs a
//! control with the refusal swapped for a no-op, so a script that never reaches its probe cannot pass vacuously.

use super::stack_interrupt_tests::{all_answer, answer, swallowing_paths};
use super::{new_runtime, EngineGuard, MAX_INTERRUPT_TICKS, STACK_LIMIT_DETAIL};
use rquickjs::{CatchResultExt, Context, Function, Value};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

pub(crate) const MIB: usize = 1024 * 1024;
/// A heap that one 64 MiB request always passes.
pub(crate) const HEAP: usize = 4 * MIB;
/// Tick cap that a spinning script trips within a moment.
pub(crate) const TICKS: u32 = 3;
/// One request no heap under 64 MiB can serve.
pub(crate) const REFUSE: &str = "new ArrayBuffer(64 * 1048576);";
/// The runner's fixed answer to a heap refusal.
pub(crate) const HEAP_ANSWER: &str = "error:memory-limit:script heap limit exceeded";
/// A child that has not answered by now never polled the interrupt handler.
const HANG_AFTER: Duration = Duration::from_secs(20);

/// Child half of `probe`: runs the script the way `run_mode` does, but keeps the runtime alive afterwards so the
/// script's own record can be read from Rust (a plain property read runs no script). Prints the heap record, the trip
/// flag and the global `trace` string.
#[test]
#[ignore]
fn rb_child() {
    let Ok(script) = std::env::var("RB_SCRIPT") else { return };
    let heap: usize = std::env::var("RB_HEAP").ok().and_then(|h| h.parse().ok()).unwrap_or(HEAP);
    let ticks: u32 = std::env::var("RB_TICKS").ok().and_then(|t| t.parse().ok()).unwrap_or(MAX_INTERRUPT_TICKS);
    let Ok((rt, tripped, refused)) = new_runtime(ticks, heap) else { return };
    let ctx = Context::full(&rt).unwrap();
    let _engine = EngineGuard::new(&ctx);
    ctx.with(|c| {
        let _ = c.eval::<(), _>(script).catch(&c);
        if let Ok(f) = c.globals().get::<_, Function>("invoke") {
            let _ = f.call::<_, Value>(()).catch(&c);
        }
    });
    if std::env::var("RB_GC").is_ok() {
        rt.run_gc();
    }
    if std::env::var("RB_DRAIN").is_ok() {
        ctx.with(|c| {
            let _ = c.drain_jobs();
        });
    }
    let trace = ctx.with(|c| c.globals().get::<_, Value>("trace").ok().and_then(|v| v.as_string().and_then(|s| s.to_string().ok())).unwrap_or_default());
    let trace: String = trace.chars().take(40).collect();
    println!("RB_RESULT=refused={} tripped={} trace={trace}", refused.get().is_some(), tripped.get());
}

/// What the script left behind after the call (and, with `drain`, after the job queue ran, an embedder's way;
/// the runner never drains it): `refused=<bool> tripped=<bool> trace=<the script's global trace>`, or `hung` /
/// `exit:<n>` when the child never answered.
pub(crate) fn probe(script: &str, heap: usize, ticks: Option<u32>, drain: bool, gc: bool) -> String {
    let mut cmd = Command::new("sh");
    cmd.args(["-c", "ulimit -c 0; exec \"$0\" --exact refusal_backstop_tests::rb_child --ignored --nocapture"])
        .arg(std::env::current_exe().unwrap())
        .env("RB_SCRIPT", script)
        .env("RB_HEAP", heap.to_string())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    if let Some(t) = ticks {
        cmd.env("RB_TICKS", t.to_string());
    }
    if drain {
        cmd.env("RB_DRAIN", "1");
    }
    if gc {
        cmd.env("RB_GC", "1");
    }
    let mut child = cmd.spawn().unwrap();
    let start = Instant::now();
    let status = loop {
        if let Some(s) = child.try_wait().unwrap() {
            break s;
        }
        if start.elapsed() > HANG_AFTER {
            let _ = child.kill();
            let _ = child.wait();
            return "hung".to_string();
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    let mut text = String::new();
    std::io::Read::read_to_string(child.stdout.as_mut().unwrap(), &mut text).unwrap();
    match text.lines().find_map(|l| l.strip_prefix("RB_RESULT=")) {
        Some(a) => a.to_string(),
        None => format!("exit:{status:?}"),
    }
}

/// The refusal as one statement, absorbed by a Promise executor (upstream's constructor turns the executor's exception
/// into a rejection and lets the script run on).
const ABSORB: &str = "new Promise(function () { new ArrayBuffer(64 * 1048576); });";

/// Every swallowing path with a refusal as its body: the builtin takes the error, the script returns a value, and the
/// call is still the memory limit.
#[test]
fn a_refusal_a_builtin_absorbs_still_ends_memory_limit() {
    let cells: Vec<(&str, String)> = swallowing_paths()
        .into_iter()
        .map(|(n, s)| (n, format!("function invoke(i) {{ {} return 'escaped'; }}", s.replace("{B}", REFUSE))))
        .collect();
    all_answer(&cells, HEAP, None, &|a| a == HEAP_ANSWER, HEAP_ANSWER);
}

/// The refusal is the engine's own, so the script cannot choose its text: a script that absorbs it and then returns or
/// throws words of its own, or a value shaped like the host's tag, still gets the fixed answer.
#[test]
fn an_absorbed_refusal_hides_what_the_script_returns_or_throws_next() {
    let tag = "\\x01restact-host-error\\x01";
    let cells = [
        ("returns text", format!("function invoke(i) {{ {ABSORB} return 'all fine'; }}")),
        ("throws an error", format!("function invoke(i) {{ {ABSORB} throw new Error('gave up'); }}")),
        ("returns a tag-shaped string", format!("function invoke(i) {{ {ABSORB} return '{tag}memory-limit{tag}x'; }}")),
        ("returns nothing", format!("function invoke(i) {{ {ABSORB} }}")),
    ];
    all_answer(&cells, HEAP, None, &|a| a == HEAP_ANSWER, HEAP_ANSWER);
}

/// Control for the cells above: the same shape without a refusal returns its value, so each reaches its return.
#[test]
fn the_same_script_without_a_refusal_returns_its_value() {
    let script = "function invoke(i) { new Promise(function () { new ArrayBuffer(1024); }); return 'all fine'; }";
    assert_eq!(answer(script, HEAP, None), "ok:all fine");
}

const PRE: &str = "var trace = ''; function bump() { trace += 'x'; } function refuse() { new Promise(function () { {R} }); }";

/// (name, body of `invoke`, drain the job queue and run the collector afterwards). Each body bumps `trace` in a callback the
/// engine makes after another callback absorbed a refusal, with no statement of the script's own between the two, so
/// only the runner stopping the script keeps `trace` empty.
fn after_refusal_cells() -> Vec<(&'static str, &'static str, bool)> {
    vec![
        ("a call after the refusal", "refuse(); bump();", false),
        ("a thenable's then getter", "refuse(); Promise.resolve({ get then() { bump(); } });", false),
        (
            "using disposal runs the next disposer",
            "{ using a = { [Symbol.dispose]() { bump(); } }; using b = { [Symbol.dispose]() { refuse(); } }; }",
            false,
        ),
        ("DisposableStack runs the next disposer", "var s = new DisposableStack(); s.defer(function () { bump(); }); s.defer(function () { refuse(); }); s.dispose();", false),
        ("a getter the engine reads next", "JSON.stringify({ get a() { refuse(); return 1; }, get b() { bump(); return 2; } });", false),
        ("the next element of an array callback", "[1, 2].forEach(function (x) { if (x === 1) refuse(); else bump(); });", false),
        ("the next toString of a join", "[{ toString() { refuse(); return 'a'; } }, { toString() { bump(); return 'b'; } }].join();", false),
        ("a prepareStackTrace hook after the refusal", "Error.prepareStackTrace = function () { bump(); return ''; }; refuse(); new Error('x').stack;", false),
        ("a prepareStackTrace hook that refuses, then reads on", "Error.prepareStackTrace = function () { refuse(); bump(); return ''; }; new Error('x').stack;", false),
        ("the next job in the queue", "Promise.resolve().then(function () { refuse(); }); Promise.resolve().then(function () { bump(); });", true),
        ("a thenable job, then the next job", "Promise.resolve({ then() { refuse(); } }); Promise.resolve().then(function () { bump(); });", true),
        (
            "await using disposal in a job",
            "(async function () { await using a = { [Symbol.asyncDispose]() { bump(); } }; await using b = { [Symbol.asyncDispose]() { refuse(); } }; })();",
            true,
        ),
        (
            "a finalizer that refuses, then reads on",
            "var r = new FinalizationRegistry(function () { refuse(); bump(); }); (function () { r.register({}, 1); })();",
            true,
        ),
    ]
}

fn after_refusal_script(body: &str, refusing: bool) -> String {
    let pre = PRE.replace("{R}", if refusing { REFUSE } else { "0;" });
    format!("{pre} function invoke(i) {{ {body} return 'escaped'; }}")
}

/// No script runs after a refusal beyond the native step it happened in: the callbacks the engine makes next are
/// stopped at their first poll, so none bumps the trace.
#[test]
fn no_script_runs_after_a_refusal_an_engine_loop_absorbed() {
    let bad: Vec<String> = after_refusal_cells()
        .into_iter()
        .filter_map(|(name, body, drain)| {
            let a = probe(&after_refusal_script(body, true), HEAP, None, drain, drain);
            (a != "refused=true tripped=false trace=").then(|| format!("  {name}: {a}"))
        })
        .collect();
    assert!(bad.is_empty(), "want refused=true tripped=false trace= (the script never ran on):\n{}", bad.join("\n"));
}

/// Control for the cell above: with no refusal each body does bump the trace once, so every cell reaches its callback,
/// and the refusal in the cell above is what keeps it empty.
#[test]
fn the_same_callbacks_without_a_refusal_do_bump_the_trace() {
    let bad: Vec<String> = after_refusal_cells()
        .into_iter()
        .filter_map(|(name, body, drain)| {
            let a = probe(&after_refusal_script(body, false), HEAP, None, drain, drain);
            (a != "refused=false tripped=false trace=x").then(|| format!("  {name}: {a}"))
        })
        .collect();
    assert!(bad.is_empty(), "want refused=false tripped=false trace=x (the callback ran once):\n{}", bad.join("\n"));
}

/// A script stopped by a refusal is not a runaway loop: it ends as the memory limit at its first poll, never as a
/// tripped tick cap and never through the instance backstop. Under a tiny tick cap a loop that kept running would trip it.
#[test]
fn a_script_stopped_by_a_refusal_never_trips_the_cpu_budget() {
    let script = format!("function invoke(i) {{ {ABSORB} while (true) {{}} }}");
    assert_eq!(answer(&script, HEAP, Some(TICKS)), HEAP_ANSWER);
    let looping = format!("var trace = ''; function invoke(i) {{ {ABSORB} for (;;) {{ trace += 'x'; }} }}");
    let got = probe(&looping, HEAP, Some(TICKS), false, false);
    assert_eq!(got, "refused=true tripped=false trace=x", "the loop may run its first pass, no more");
}

fn trip() -> &'static str {
    "new Promise(function () { for (;;) {} });"
}

const OVERFLOW: &str = "new Promise(function () { (function f() { return 1 + f(); })(); });";

/// The first stop wins and an earlier cpu-budget is not masked by a later one: a trip, then a stack overflow, then a refusal in
/// one call, each swallowed by a Promise executor, ends cpu-budget.
#[test]
fn a_trip_then_an_overflow_then_a_refusal_ends_cpu_budget() {
    let script = format!("function invoke(i) {{ {} {OVERFLOW} {ABSORB} return 'escaped'; }}", trip());
    let got = answer(&script, HEAP, Some(TICKS));
    assert!(got.starts_with("error:cpu-budget:"), "want cpu-budget, got {got}");
}

/// A refusal after a swallowed trip does not rename it: the trip is the first stop. The probe shows the refusal did
/// happen after the trip, so the answer is not vacuous.
#[test]
fn a_refusal_after_a_swallowed_trip_stays_cpu_budget() {
    let script = format!("var trace = ''; function invoke(i) {{ {} {REFUSE} return 'escaped'; }}", trip());
    let seen = probe(&script, HEAP, Some(TICKS), false, false);
    assert_eq!(seen, "refused=true tripped=true trace=", "the refusal must come after the trip");
    let got = answer(&script, HEAP, Some(TICKS));
    assert!(got.starts_with("error:cpu-budget:"), "want cpu-budget, got {got}");
}

/// An overflow the script swallowed, then a refusal: one stop, the overflow's text (the script is stopped at its next call, so
/// the refusal never happens, and one that did would not rename the overflow).
#[test]
fn an_overflow_then_a_refusal_ends_with_the_overflows_text() {
    let script = format!("function invoke(i) {{ {OVERFLOW} {REFUSE} return 'escaped'; }}");
    assert_eq!(answer(&script, HEAP, None), format!("error:memory-limit:{STACK_LIMIT_DETAIL}"));
}

/// A refusal, then a script that would overflow the stack: the refusal stopped the script first, so it ends with the heap's
/// text and the recursion never starts.
#[test]
fn a_refusal_then_an_overflow_ends_with_the_refusals_text() {
    let script = format!("function invoke(i) {{ {ABSORB} (function f() {{ return 1 + f(); }})(); return 'escaped'; }}");
    assert_eq!(answer(&script, HEAP, None), HEAP_ANSWER);
}
