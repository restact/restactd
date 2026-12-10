//! A heap refusal ends the call as `memory-limit` (ADR-0179): the engine stops at the next poll, on return from the native
//! call and at entry to any handler, a finally entered on a normal completion included. When an opcode itself ignores a
//! refused allocation (`js_function_set_properties`, `js_closure`, `js_op_define_class`, `build_for_in_iterator`,
//! `js_dynamic_import`, `reset_weak_ref`), the straight-line bytecode up to the next of those points can still run, but it
//! can make no call, run no loop and enter no handler, and the answer is 507. Every site inside a native call ends at the
//! native's return (ADR-0179 D9).
//! Each cell has a control with the refusal swapped for a no-op.

use super::stack_interrupt_tests::{all_answer, answer, no_core_record, swallowing_paths};
use super::{new_runtime, EngineGuard, MAX_INTERRUPT_TICKS, STACK_LIMIT_DETAIL};
use rquickjs::{CatchResultExt, Context, Function, Value};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

pub(crate) const MIB: usize = 1024 * 1024;
/// A heap that a 64 MiB request exceeds.
pub(crate) const HEAP: usize = 4 * MIB;
/// Tick cap that a spinning script trips within a moment.
pub(crate) const TICKS: u32 = 3;
/// One request no heap under 64 MiB can serve.
pub(crate) const REFUSE: &str = "new ArrayBuffer(64 * 1048576);";
/// The runner's fixed answer to a heap refusal.
pub(crate) const HEAP_ANSWER: &str = "error:memory-limit:script heap limit exceeded";
/// A child that has not answered by now never polled the interrupt handler.
const HANG_AFTER: Duration = Duration::from_secs(20);

/// Child half of `probe`: runs the script on a runtime from `new_runtime` and keeps it alive afterwards, so the global
/// `trace` can be read from Rust (a property read runs no script). Prints the heap record, the trip flag and the trace.
#[test]
#[ignore]
fn rb_child() {
    let Ok(script) = std::env::var("RB_SCRIPT") else { return };
    no_core_record();
    let heap: usize = std::env::var("RB_HEAP").ok().and_then(|h| h.parse().ok()).unwrap_or(HEAP);
    let ticks: u32 = std::env::var("RB_TICKS").ok().and_then(|t| t.parse().ok()).unwrap_or(MAX_INTERRUPT_TICKS);
    let input = std::env::var("RB_INPUT").ok().and_then(|p| std::fs::read(p).ok()).map(|b| String::from_utf8_lossy(&b).into_owned()).unwrap_or_default();
    let Ok((rt, tripped, refused)) = new_runtime(ticks, heap) else { return };
    let ctx = Context::full(&rt).unwrap();
    let _engine = EngineGuard::new(&ctx);
    ctx.with(|c| {
        let _ = super::install_test_absorber(&c);
        let _ = c.eval::<(), _>(script).catch(&c);
        if let Ok(f) = c.globals().get::<_, Function>("invoke") {
            let _ = f.call::<_, Value>((input,)).catch(&c);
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
/// the runner's own drain would stop before a job after a stop, this one does not): `refused=<bool> tripped=<bool> trace=<the script's global trace>`, or `hung` /
/// `exit:<n>` when the child never answered.
pub(crate) fn probe(script: &str, heap: usize, ticks: Option<u32>, drain: bool, gc: bool) -> String {
    probe_with_input(script, b"", heap, ticks, drain, gc)
}

/// `probe` with the request input handed to `invoke` (through a file removed afterwards).
pub(crate) fn probe_with_input(script: &str, input: &[u8], heap: usize, ticks: Option<u32>, drain: bool, gc: bool) -> String {
    static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let path = std::env::temp_dir().join(format!("rb-input-{}-{}", std::process::id(), NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)));
    std::fs::write(&path, input).unwrap();
    let a = probe_at(script, &path, heap, ticks, drain, gc);
    let _ = std::fs::remove_file(&path);
    a
}

fn probe_at(script: &str, input: &std::path::Path, heap: usize, ticks: Option<u32>, drain: bool, gc: bool) -> String {
    let mut cmd = Command::new("sh");
    cmd.args(["-c", "ulimit -c 0; exec \"$0\" --exact refusal_backstop_tests::rb_child --ignored --nocapture"])
        .arg(std::env::current_exe().unwrap())
        .env("RB_SCRIPT", script)
        .env("RB_HEAP", heap.to_string())
        .env("RB_INPUT", input)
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

/// The refusal as one statement, absorbed by the test absorber (a native call that drops what its callee threw and returns
/// normally, which no engine builtin does for an uncatchable error), so the script is resumed by the engine until the stop at
/// the native return.
const ABSORB: &str = "__absorb(function () { new ArrayBuffer(64 * 1048576); });";

/// Every swallowing path with a refusal as its body, raised in the callee or absorbed inside it: the builtin returns normally
/// (or hands the error on), the script would return a value, and the call is still the memory limit.
#[test]
fn a_refusal_a_builtin_absorbs_still_ends_memory_limit() {
    for (what, body) in [("raised", REFUSE), ("absorbed in the callee", ABSORB)] {
        let cells: Vec<(&str, String)> = swallowing_paths()
            .into_iter()
            .map(|(n, s)| (n, format!("function invoke(i) {{ {} return 'escaped'; }}", s.replace("{B}", body))))
            .collect();
        all_answer(&cells, HEAP, None, &|a| a == HEAP_ANSWER, &format!("{HEAP_ANSWER} ({what})"));
    }
}

/// The same paths with the refusal absorbed inside the callee: the builtin returns normally, and the engine stops the script on
/// return from the builtin's native call, so a store of the script's own right after it never runs. The answer alone cannot
/// show that (the allocator's record names the memory limit whatever the script did next), so the cell reads the trace.
#[test]
fn nothing_runs_after_a_builtin_whose_callee_absorbed_a_refusal() {
    let bad: Vec<String> = swallowing_paths()
        .into_iter()
        .filter_map(|(name, s)| {
            let script = format!("var trace = ''; function invoke(i) {{ {} trace += 'E'; return 'escaped'; }}", s.replace("{B}", ABSORB));
            let a = probe(&script, HEAP, None, false, false);
            (a != "refused=true tripped=false trace=").then(|| format!("  {name}: {a}"))
        })
        .collect();
    assert!(bad.is_empty(), "want refused=true tripped=false trace= (the script never ran on):\n{}", bad.join("\n"));
}

/// Control: with the refusal replaced by a no-op each path reaches the store after it.
#[test]
fn the_same_paths_without_a_refusal_reach_the_store_after_the_builtin() {
    let bad: Vec<String> = swallowing_paths()
        .into_iter()
        .filter_map(|(name, s)| {
            let script = format!("var trace = ''; function invoke(i) {{ {} trace += 'E'; return 'escaped'; }}", s.replace("{B}", "__absorb(function () {});"));
            let a = probe(&script, HEAP, None, false, false);
            (a != "refused=false tripped=false trace=E").then(|| format!("  {name}: {a}"))
        })
        .collect();
    assert!(bad.is_empty(), "want refused=false tripped=false trace=E:\n{}", bad.join("\n"));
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

const PRE: &str = "var trace = ''; function bump() { trace += 'x'; } function refuse() { __absorb(function () { {R} }); }";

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

/// A script stopped by a refusal is not a runaway loop: it ends as the memory limit, never as a tripped tick cap and
/// never through the instance backstop. The stop on return from the absorber's native call comes before the loop's first pass.
#[test]
fn a_script_stopped_by_a_refusal_never_trips_the_cpu_budget() {
    let script = format!("function invoke(i) {{ {ABSORB} while (true) {{}} }}");
    assert_eq!(answer(&script, HEAP, Some(TICKS)), HEAP_ANSWER);
    let looping = format!("var trace = ''; function invoke(i) {{ {ABSORB} for (;;) {{ trace += 'x'; }} }}");
    let got = probe(&looping, HEAP, Some(TICKS), false, false);
    assert_eq!(got, "refused=true tripped=false trace=", "the script ran on after the refusal");
}

/// A trip the script survives: the test absorber drops the error of its callee, so a trip raised in it is swallowed and the
/// script runs on. No shipped helper does this.
pub(crate) fn trip() -> &'static str {
    "__absorb(function () { for (;;) {} });"
}

const OVERFLOW: &str = "__absorb(function () { (function f() { return 1 + f(); })(); });";

/// The stop check every host import runs (`stopped_now`) must see a trip the script survived: a trip is the one stop the engine
/// does not remember itself, so only the handler's flag tells the imports. `__stopped()` is that check as a value.
#[test]
fn the_imports_stop_check_sees_a_swallowed_trip() {
    let script = format!("var trace = ''; function invoke(i) {{ trace += __stopped() ? 'S' : 'L'; {} trace += __stopped() ? 'S' : 'L'; return 'escaped'; }}", trip());
    assert_eq!(probe(&script, HEAP, Some(TICKS), false, false), "refused=false tripped=true trace=LS");
}

/// The first stop wins: a trip, then a stack overflow the test absorber swallows, ends cpu-budget. A refusal
/// cannot follow an overflow (every call after one polls and is stopped), so the order of those two is the next cells'.
#[test]
fn a_trip_then_an_overflow_ends_cpu_budget() {
    let script = format!("function invoke(i) {{ {} {OVERFLOW} return 'escaped'; }}", trip());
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

/// An overflow the script swallowed, then a request that would be refused: the script is stopped at that call, so the
/// refusal never happens and the answer is the overflow's.
#[test]
fn an_overflow_stops_the_script_before_a_later_refusal_and_keeps_its_text() {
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

/// A refusal absorbed by a native call that runs no script afterwards, then straight-line code: no call, jump or charged
/// builtin separates the two, so only a stop on return from the native call that met it keeps the store from running. Each
/// shape is (name, body with `{R}` for the absorbed refusal, the trace a run without a refusal leaves).
fn strong_cells() -> Vec<(&'static str, &'static str, &'static str)> {
    vec![
        ("an absorbed refusal, then a store", "{R} trace += 'S';", "S"),
        ("the same, then two stores and an expression", "{R} trace += 'S'; var q = 1 + 2; trace += 'T';", "ST"),
        ("a prepareStackTrace hook that absorbs a refusal, then a store", "Error.prepareStackTrace = function () { {R} }; new Error('x'); trace += 'S';", "S"),
        (
            "an iterator close that absorbs a refusal under a throw, then the catch clause",
            "try { for (var x of { [Symbol.iterator]() { return { next() { return { done: false }; }, return() { {R} } }; } }) { throw 1; } } catch (e) { trace += 'C'; }",
            "C",
        ),
        ("a disposal that absorbs a refusal under a throw, then the catch clause", "try { using x = { [Symbol.dispose]() { {R} } }; throw 1; } catch (e) { trace += 'C'; }", "C"),
        ("an absorbed refusal, a throw, then the finally clause", "try { {R} throw 1; } finally { trace += 'F'; }", "F"),
        ("an absorbed refusal, a throw, then the catch clause", "try { {R} throw 1; } catch (e) { trace += 'C'; }", "C"),
    ]
}

fn strong_script(body: &str, refusing: bool) -> String {
    format!("var trace = ''; function invoke(i) {{ {} return 'escaped'; }}", body.replace("{R}", if refusing { ABSORB } else { "0;" }))
}

/// Once a refusal is recorded the script stops on return from the native call that met it and at entry to any catch or
/// finally handler: no store of the script's own runs. A stop at the next poll alone leaves each of these stores in place.
#[test]
fn no_straight_line_code_runs_after_an_absorbed_refusal() {
    let bad: Vec<String> = strong_cells()
        .into_iter()
        .filter_map(|(name, body, _)| {
            let a = probe(&strong_script(body, true), HEAP, None, false, false);
            (a != "refused=true tripped=false trace=").then(|| format!("  {name}: {a}"))
        })
        .collect();
    assert!(bad.is_empty(), "want refused=true tripped=false trace= (nothing ran on):\n{}", bad.join("\n"));
}

/// Control: with no refusal each shape leaves its trace, so every cell above reaches its store.
#[test]
fn the_same_straight_line_code_without_a_refusal_runs() {
    let bad: Vec<String> = strong_cells()
        .into_iter()
        .filter_map(|(name, body, want)| {
            let a = probe(&strong_script(body, false), HEAP, None, false, false);
            (a != format!("refused=false tripped=false trace={want}")).then(|| format!("  {name}: {a}"))
        })
        .collect();
    assert!(bad.is_empty(), "the store was never reached, so the cell above proves nothing:\n{}", bad.join("\n"));
}

/// A refusal absorbed by a native constructor (`new` on a native function, a path of its own from the call of a native function)
/// stops the script on its return too, so the store right after it never runs.
const ABSORB_CTOR: &str = "new __AbsorbCtor(function () { new ArrayBuffer(64 * 1048576); });";

#[test]
fn no_straight_line_code_runs_after_a_native_constructor_absorbed_a_refusal() {
    let script = |absorb: &str| format!("var trace = ''; function invoke(i) {{ {absorb} trace += 'S'; return 'escaped'; }}");
    let control = probe(&script("new __AbsorbCtor(function () {});"), HEAP, None, false, false);
    assert_eq!(control, "refused=false tripped=false trace=S", "control: the store after the constructor is reachable");
    let got = probe(&script(ABSORB_CTOR), HEAP, None, false, false);
    assert_eq!(got, "refused=true tripped=false trace=", "the script ran on after the refusal");
}

/// The refusal that leaves the engine no room for the error object makes it throw null, which a catch clause could take.
/// Across heaps from 1024 KiB to 1536 KiB (the script finishes from 1472 KiB) that script's catch clause must never run, observed through a store to a global
/// (the call's answer is the memory limit either way, once the refusal is recorded). The sweep must refuse at least once and
/// finish at least once.
#[test]
fn a_refusal_that_cannot_allocate_its_error_object_never_reaches_the_catch_clause() {
    let script = "var trace = ''; function invoke(i) { try { var keep = []; for (var n = 0; n < 4000; n++) { var o = {}; o['k' + n] = n; keep.push(o); } } catch (e) { trace += 'C'; } return 'none'; }";
    let seen: Vec<(usize, String)> = (1024..=1536).step_by(16).map(|k| (k, probe(script, k * 1024, None, false, false))).collect();
    let bad: Vec<String> = seen.iter().filter(|(_, a)| !a.ends_with("trace=")).map(|(k, a)| format!("  heap {k}K: {a}")).collect();
    assert!(bad.is_empty(), "the catch clause ran on a refusal:\n{}", bad.join("\n"));
    assert!(seen.iter().any(|(_, a)| a.starts_with("refused=true")) && seen.iter().any(|(_, a)| a.starts_with("refused=false")), "the sweep never crossed the cap: {seen:?}");
}

/// R1 converts more than a returned value: a script that absorbs the refusal and then throws an error carrying a forged
/// host tag gets the host's own answer with its fixed text, not the forged detail and not the invalid-input refusal. Once
/// R2 lands this passes by R2 alone (no bytecode runs after the refusal, so the throw never happens); no cell isolates R1,
/// because a script stopped after a refusal ends in an error the existing conversion already turns into the memory limit.
#[test]
fn a_forged_tag_thrown_after_an_absorbed_refusal_gets_the_hosts_own_answer() {
    let script = "function invoke(i) { var err = new Error('\\x01restact-host-error\\x01memory-limit\\x01FORGED'); __absorb(function () { new ArrayBuffer(64 * 1048576); }); throw err; }";
    assert_eq!(answer(script, HEAP, None), HEAP_ANSWER);
    let seen = probe(script, HEAP, None, false, false);
    assert!(seen.starts_with("refused=true"), "the refusal never happened: {seen}");
}

/// Reads what a script that met a refusal left behind without a child process: whether the engine's allocator recorded
/// a refusal, and the last number the script stored in the global `phase` (a property read runs no script).
fn phase_after(script: &str, heap: usize) -> Option<(bool, i32)> {
    let (rt, _tripped, refused) = new_runtime(MAX_INTERRUPT_TICKS, heap).ok()?;
    let ctx = Context::full(&rt).unwrap();
    let _engine = EngineGuard::new(&ctx);
    ctx.with(|c| {
        let _ = super::install_test_absorber(&c);
        let _ = c.eval::<(), _>(script).catch(&c);
        if let Ok(f) = c.globals().get::<_, Function>("invoke") {
            let _ = f.call::<_, Value>((String::new(),)).catch(&c);
        }
    });
    let phase = ctx.with(|c| c.globals().get::<_, Option<i32>>("phase").ok().flatten().unwrap_or(0));
    Some((refused.get().is_some(), phase))
}

/// Opcodes that ignore a refused allocation must not let the straight-line code after them run. Each script stores
/// `phase = 5` right after the statement under test; a refusal that the statement ignored leaves `phase` at 5, while one it
/// reports (an exception, a stop) leaves the number before it. Every heap of the sweep either finishes, or refuses with
/// the phase short of 5.
fn straight_line_sweep(script: &str, heaps: impl Iterator<Item = usize>) -> (Vec<String>, usize) {
    let (mut bad, mut refusing) = (Vec::new(), 0);
    for heap in heaps {
        if let Some((refused, phase)) = phase_after(script, heap) {
            refusing += usize::from(refused);
            if refused && phase == 5 {
                bad.push(format!("  heap {}K: a refusal, then phase {phase}", heap / 1024));
            }
        }
    }
    (bad, refusing)
}

/// A new atom grows the atom hash table first; a refused growth that is ignored lets the property store after the
/// refusal complete and the statements after it run.
#[test]
fn a_refused_atom_hash_growth_runs_no_straight_line_code() {
    let script = "var phase = 0, keep = []; function invoke(i) { for (var n = 0; n < 60000; n++) { phase = 1; var o = {}; phase = 2; keep[n] = o; phase = 3; var key = 'k' + n; phase = 4; o[key] = n; phase = 5; } return 'none'; }";
    let (bad, refusing) = straight_line_sweep(script, (1280..=1500).step_by(2).map(|k| k * 1024));
    assert!(refusing > 20, "the sweep barely refused ({refusing})");
    assert!(bad.is_empty(), "{} caps ran on after a refused atom table growth:\n{}", bad.len(), bad[..bad.len().min(12)].join("\n"));
}

/// A refusal, then a walk that calls thousands of disposers and swallows the stop each one meets (`OP_using_dispose` and
/// `DisposableStack.dispose` keep going past an error). The engine itself stops every call after a refusal, so the walk is
/// finite and the answer is the memory limit; the instance backstop is for a script that overflows or trips and must not
/// count these calls.
const NOOP_DISPOSERS: usize = 6000;

fn disposer_walk_scripts(refusing: bool) -> Vec<(&'static str, String)> {
    let r = if refusing { REFUSE } else { "0;" };
    let stack = format!(
        "function invoke(i) {{ var s = new DisposableStack(); for (var k = 0; k < {NOOP_DISPOSERS}; k++) s.defer(function () {{}}); s.defer(function () {{ {r} }}); s.dispose(); return 'escaped'; }}"
    );
    // One shared disposable keeps the script under the 128 KiB a single environment string may hold.
    let mut using = String::from("function invoke(i) { var o = { [Symbol.dispose]() {} }; {");
    for k in 0..NOOP_DISPOSERS - 1000 {
        using.push_str(&format!(" using u{k}=o;"));
    }
    using.push_str(&format!(" using last = {{ [Symbol.dispose]() {{ {r} }} }}; }} return 'escaped'; }}"));
    vec![("DisposableStack with thousands of defers", stack), ("thousands of using declarations in one block", using)]
}

#[test]
fn a_refusal_then_thousands_of_swallowed_disposers_ends_memory_limit_not_the_backstop() {
    let cells = disposer_walk_scripts(true);
    all_answer(&cells, HEAP, None, &|a| a == HEAP_ANSWER, HEAP_ANSWER);
}

/// Control for the cell above: without the refusal both walks finish and return their value.
#[test]
fn the_same_disposer_walks_without_a_refusal_return_their_value() {
    for (name, script) in disposer_walk_scripts(false) {
        assert_eq!(answer(&script, HEAP, None), "ok:escaped", "{name}");
    }
}

/// `OP_gosub` enters a finally clause on a normal completion, with no exception to skip it. A refusal that `js_closure`
/// ignores (the function's length or prototype define) must still keep the finally body from running: the store in it
/// is the probe.
#[test]
fn a_finally_after_an_ignored_refusal_in_a_closure_does_not_run() {
    let script = "var phase = 0, keep = []; function invoke(i) { for (var n = 0; n < 200000; n++) { phase = 1; try { phase = 2; var f = function () {}; keep[n] = f; phase = 3; } finally { phase = 5; } } return 'none'; }";
    let (bad, refusing) = straight_line_sweep(script, (1024..=3072).step_by(4).map(|k| k * 1024));
    assert!(refusing > 100, "the sweep barely refused ({refusing})");
    assert!(bad.is_empty(), "{} caps ran a finally after a refusal:\n{}", bad.len(), bad[..bad.len().min(12)].join("\n"));
}

/// `a.length = 0` on an array with sparse elements deletes them one by one, and an ignored refused compaction lets the script run on.
#[test]
fn a_refused_shape_compaction_in_an_array_truncation_runs_no_straight_line_code() {
    let script = "var phase = 0, keep = []; function invoke(i) { for (var n = 0; n < 100000; n++) { phase = 0; var a = []; for (var k = 0; k < 40; k++) a[k * 1000003] = k; keep[n] = a; phase = 1; a.length = 0; phase = 5; } return 'none'; }";
    let (bad, refusing) = straight_line_sweep(script, (1024..=1536).step_by(2).map(|k| k * 1024));
    assert!(refusing > 100, "the sweep barely refused ({refusing})");
    assert!(bad.is_empty(), "{} caps ran on after a refused compaction:\n{}", bad.len(), bad[..bad.len().min(12)].join("\n"));
}

/// Guard for the absorber the cells above stand on: with nothing refused or tripped it drops what its callee threw and the
/// script runs on, so a cell that ends early never ends because the absorber itself stopped the script.
#[test]
fn the_test_absorber_resumes_the_script_after_a_harmless_body() {
    let cells = [
        ("a body that returns", "__absorb(function () {}); trace += 'A';", "A"),
        ("a body that throws an ordinary error", "__absorb(function () { throw new Error('x'); }); trace += 'A';", "A"),
        ("a body that throws a primitive", "__absorb(function () { throw 1; }); trace += 'A';", "A"),
        ("a body that throws an InternalError the script built", "__absorb(function () { throw new InternalError('x'); }); trace += 'A';", "A"),
        ("a constructor body that throws an ordinary error", "new __AbsorbCtor(function () { throw new Error('x'); }); trace += 'A';", "A"),
        ("a constructor body that throws a primitive", "new __AbsorbCtor(function () { throw 1; }); trace += 'A';", "A"),
        ("a body that overflows nothing and is absorbed twice", "__absorb(function () { __absorb(function () { throw 1; }); trace += 'B'; }); trace += 'A';", "BA"),
    ];
    let bad: Vec<String> = cells
        .iter()
        .filter_map(|(name, body, want)| {
            let a = probe(&format!("var trace = ''; function invoke(i) {{ {body} return 'r'; }}"), HEAP, None, false, false);
            (a != format!("refused=false tripped=false trace={want}")).then(|| format!("  {name}: {a}"))
        })
        .collect();
    assert!(bad.is_empty(), "the absorber stopped the script or kept the error:\n{}", bad.join("\n"));
}
