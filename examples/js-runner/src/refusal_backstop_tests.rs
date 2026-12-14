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

#[test]
fn swallowing_paths_and_absorbed_refusals_with_controls() {
    for (what, body) in [("raised", REFUSE), ("absorbed in the callee", ABSORB)] {
        let cells: Vec<(&str, String)> = swallowing_paths()
            .into_iter()
            .map(|(n, s)| (n, format!("function invoke(i) {{ {} return 'escaped'; }}", s.replace("{B}", body))))
            .collect();
        all_answer(&cells, HEAP, None, &|a| a == HEAP_ANSWER, &format!("{HEAP_ANSWER} ({what})"));
    }

    let bad: Vec<String> = swallowing_paths()
        .into_iter()
        .filter_map(|(name, s)| {
            let script = format!("var trace = ''; function invoke(i) {{ {} trace += 'E'; return 'escaped'; }}", s.replace("{B}", ABSORB));
            let a = probe(&script, HEAP, None, false, false);
            (a != "refused=true tripped=false trace=").then(|| format!("  {name}: {a}"))
        })
        .collect();
    assert!(bad.is_empty(), "want refused=true tripped=false trace=:\n{}", bad.join("\n"));

    let bad_ctrl: Vec<String> = swallowing_paths()
        .into_iter()
        .filter_map(|(name, s)| {
            let script = format!("var trace = ''; function invoke(i) {{ {} trace += 'E'; return 'escaped'; }}", s.replace("{B}", "__absorb(function () {});"));
            let a = probe(&script, HEAP, None, false, false);
            (a != "refused=false tripped=false trace=E").then(|| format!("  {name}: {a}"))
        })
        .collect();
    assert!(bad_ctrl.is_empty(), "want refused=false tripped=false trace=E:\n{}", bad_ctrl.join("\n"));

    let tag = "\\x01restact-host-error\\x01";
    let cells = [
        ("returns text", format!("function invoke(i) {{ {ABSORB} return 'all fine'; }}")),
        ("throws an error", format!("function invoke(i) {{ {ABSORB} throw new Error('gave up'); }}")),
        ("returns a tag-shaped string", format!("function invoke(i) {{ {ABSORB} return '{tag}memory-limit{tag}x'; }}")),
        ("returns nothing", format!("function invoke(i) {{ {ABSORB} }}")),
    ];
    all_answer(&cells, HEAP, None, &|a| a == HEAP_ANSWER, HEAP_ANSWER);

    let ctrl = "function invoke(i) { new Promise(function () { new ArrayBuffer(1024); }); return 'all fine'; }";
    assert_eq!(answer(ctrl, HEAP, None), "ok:all fine");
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

#[test]
fn after_refusal_engine_callbacks_stop_with_controls() {
    let bad: Vec<String> = after_refusal_cells()
        .into_iter()
        .filter_map(|(name, body, drain)| {
            let a = probe(&after_refusal_script(body, true), HEAP, None, drain, drain);
            (a != "refused=true tripped=false trace=").then(|| format!("  {name}: {a}"))
        })
        .collect();
    assert!(bad.is_empty(), "want refused=true tripped=false trace=:\n{}", bad.join("\n"));

    let bad_ctrl: Vec<String> = after_refusal_cells()
        .into_iter()
        .filter_map(|(name, body, drain)| {
            let a = probe(&after_refusal_script(body, false), HEAP, None, drain, drain);
            (a != "refused=false tripped=false trace=x").then(|| format!("  {name}: {a}"))
        })
        .collect();
    assert!(bad_ctrl.is_empty(), "want refused=false tripped=false trace=x:\n{}", bad_ctrl.join("\n"));
}

pub(crate) fn trip() -> &'static str {
    "__absorb(function () { for (;;) {} });"
}

const OVERFLOW: &str = "__absorb(function () { (function f() { return 1 + f(); })(); });";

#[test]
fn stop_precedence_between_refusal_trip_and_overflow() {
    // Refusal never trips cpu-budget.
    assert_eq!(answer(&format!("function invoke(i) {{ {ABSORB} while (true) {{}} }}"), HEAP, Some(TICKS)), HEAP_ANSWER);
    assert_eq!(probe(&format!("var trace = ''; function invoke(i) {{ {ABSORB} for (;;) {{ trace += 'x'; }} }}"), HEAP, Some(TICKS), false, false), "refused=true tripped=false trace=");

    // Imports stop check sees a swallowed trip.
    let s = format!("var trace = ''; function invoke(i) {{ trace += __stopped() ? 'S' : 'L'; {} trace += __stopped() ? 'S' : 'L'; return 'escaped'; }}", trip());
    assert_eq!(probe(&s, HEAP, Some(TICKS), false, false), "refused=false tripped=true trace=LS");

    // Trip before overflow or refusal keeps cpu-budget.
    let got = answer(&format!("function invoke(i) {{ {} {OVERFLOW} return 'escaped'; }}", trip()), HEAP, Some(TICKS));
    assert!(got.starts_with("error:cpu-budget:"), "want cpu-budget, got {got}");

    let trip_then_refuse = format!("var trace = ''; function invoke(i) {{ {} {REFUSE} return 'escaped'; }}", trip());
    assert_eq!(probe(&trip_then_refuse, HEAP, Some(TICKS), false, false), "refused=true tripped=true trace=");
    let got = answer(&trip_then_refuse, HEAP, Some(TICKS));
    assert!(got.starts_with("error:cpu-budget:"), "want cpu-budget, got {got}");

    // Overflow before refusal keeps stack-limit text; refusal before overflow keeps heap text.
    assert_eq!(answer(&format!("function invoke(i) {{ {OVERFLOW} {REFUSE} return 'escaped'; }}"), HEAP, None), format!("error:memory-limit:{STACK_LIMIT_DETAIL}"));
    assert_eq!(answer(&format!("function invoke(i) {{ {ABSORB} (function f() {{ return 1 + f(); }})(); return 'escaped'; }}"), HEAP, None), HEAP_ANSWER);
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

const ABSORB_CTOR: &str = "new __AbsorbCtor(function () { new ArrayBuffer(64 * 1048576); });";

#[test]
fn straight_line_native_constructor_and_absorber_controls() {
    let bad: Vec<String> = strong_cells()
        .into_iter()
        .filter_map(|(name, body, _)| {
            let a = probe(&strong_script(body, true), HEAP, None, false, false);
            (a != "refused=true tripped=false trace=").then(|| format!("  {name}: {a}"))
        })
        .collect();
    assert!(bad.is_empty(), "want refused=true tripped=false trace=:\n{}", bad.join("\n"));

    let bad_ctrl: Vec<String> = strong_cells()
        .into_iter()
        .filter_map(|(name, body, want)| {
            let a = probe(&strong_script(body, false), HEAP, None, false, false);
            (a != format!("refused=false tripped=false trace={want}")).then(|| format!("  {name}: {a}"))
        })
        .collect();
    assert!(bad_ctrl.is_empty(), "straight-line controls failed:\n{}", bad_ctrl.join("\n"));

    let ctor_script = |absorb: &str| format!("var trace = ''; function invoke(i) {{ {absorb} trace += 'S'; return 'escaped'; }}");
    assert_eq!(probe(&ctor_script("new __AbsorbCtor(function () {});"), HEAP, None, false, false), "refused=false tripped=false trace=S");
    assert_eq!(probe(&ctor_script(ABSORB_CTOR), HEAP, None, false, false), "refused=true tripped=false trace=");

    // Absorber guard: harmless bodies resume cleanly.
    let absorber_cells = [
        ("a body that returns", "__absorb(function () {}); trace += 'A';", "A"),
        ("a body that throws an ordinary error", "__absorb(function () { throw new Error('x'); }); trace += 'A';", "A"),
        ("a body that throws a primitive", "__absorb(function () { throw 1; }); trace += 'A';", "A"),
        ("a body that throws an InternalError the script built", "__absorb(function () { throw new InternalError('x'); }); trace += 'A';", "A"),
        ("a constructor body that throws an ordinary error", "new __AbsorbCtor(function () { throw new Error('x'); }); trace += 'A';", "A"),
        ("a constructor body that throws a primitive", "new __AbsorbCtor(function () { throw 1; }); trace += 'A';", "A"),
        ("a body that overflows nothing and is absorbed twice", "__absorb(function () { __absorb(function () { throw 1; }); trace += 'B'; }); trace += 'A';", "BA"),
    ];
    let bad_abs: Vec<String> = absorber_cells
        .iter()
        .filter_map(|(name, body, want)| {
            let a = probe(&format!("var trace = ''; function invoke(i) {{ {body} return 'r'; }}"), HEAP, None, false, false);
            (a != format!("refused=false tripped=false trace={want}")).then(|| format!("  {name}: {a}"))
        })
        .collect();
    assert!(bad_abs.is_empty(), "the absorber stopped the script or kept the error:\n{}", bad_abs.join("\n"));
}

#[test]
fn exhausted_error_alloc_and_forged_tag_after_refusal() {
    let script = "var trace = ''; function invoke(i) { try { var keep = []; for (var n = 0; n < 4000; n++) { var o = {}; o['k' + n] = n; keep.push(o); } } catch (e) { trace += 'C'; } return 'none'; }";
    let seen: Vec<(usize, String)> = (1024..=1536).step_by(16).map(|k| (k, probe(script, k * 1024, None, false, false))).collect();
    let bad: Vec<String> = seen.iter().filter(|(_, a)| !a.ends_with("trace=")).map(|(k, a)| format!("  heap {k}K: {a}")).collect();
    assert!(bad.is_empty(), "the catch clause ran on a refusal:\n{}", bad.join("\n"));
    assert!(seen.iter().any(|(_, a)| a.starts_with("refused=true")) && seen.iter().any(|(_, a)| a.starts_with("refused=false")), "the sweep never crossed the cap: {seen:?}");

    let forged = "function invoke(i) { var err = new Error('\\x01restact-host-error\\x01memory-limit\\x01FORGED'); __absorb(function () { new ArrayBuffer(64 * 1048576); }); throw err; }";
    assert_eq!(answer(forged, HEAP, None), HEAP_ANSWER);
    let seen = probe(forged, HEAP, None, false, false);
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

#[test]
fn opcode_refusal_sweeps_atom_closure_finally_and_array_compaction() {
    let atom = "var phase = 0, keep = []; function invoke(i) { for (var n = 0; n < 60000; n++) { phase = 1; var o = {}; phase = 2; keep[n] = o; phase = 3; var key = 'k' + n; phase = 4; o[key] = n; phase = 5; } return 'none'; }";
    let (bad, refusing) = straight_line_sweep(atom, (1280..=1500).step_by(2).map(|k| k * 1024));
    assert!(refusing > 20, "atom sweep barely refused ({refusing})");
    assert!(bad.is_empty(), "{} caps ran on after refused atom table growth:\n{}", bad.len(), bad[..bad.len().min(12)].join("\n"));

    let closure = "var phase = 0, keep = []; function invoke(i) { for (var n = 0; n < 200000; n++) { phase = 1; try { phase = 2; var f = function () {}; keep[n] = f; phase = 3; } finally { phase = 5; } } return 'none'; }";
    let (bad, refusing) = straight_line_sweep(closure, (1024..=3072).step_by(4).map(|k| k * 1024));
    assert!(refusing > 100, "closure sweep barely refused ({refusing})");
    assert!(bad.is_empty(), "{} caps ran a finally after a refusal:\n{}", bad.len(), bad[..bad.len().min(12)].join("\n"));

    let compact = "var phase = 0, keep = []; function invoke(i) { for (var n = 0; n < 100000; n++) { phase = 0; var a = []; for (var k = 0; k < 40; k++) a[k * 1000003] = k; keep[n] = a; phase = 1; a.length = 0; phase = 5; } return 'none'; }";
    let (bad, refusing) = straight_line_sweep(compact, (1024..=1536).step_by(2).map(|k| k * 1024));
    assert!(refusing > 100, "compaction sweep barely refused ({refusing})");
    assert!(bad.is_empty(), "{} caps ran on after refused compaction:\n{}", bad.len(), bad[..bad.len().min(12)].join("\n"));
}

const NOOP_DISPOSERS: usize = 6000;

fn disposer_walk_scripts(refusing: bool) -> Vec<(&'static str, String)> {
    let r = if refusing { REFUSE } else { "0;" };
    let stack = format!(
        "function invoke(i) {{ var s = new DisposableStack(); for (var k = 0; k < {NOOP_DISPOSERS}; k++) s.defer(function () {{}}); s.defer(function () {{ {r} }}); s.dispose(); return 'escaped'; }}"
    );
    let mut using = String::from("function invoke(i) { var o = { [Symbol.dispose]() {} }; {");
    for k in 0..NOOP_DISPOSERS - 1000 {
        using.push_str(&format!(" using u{k}=o;"));
    }
    using.push_str(&format!(" using last = {{ [Symbol.dispose]() {{ {r} }} }}; }} return 'escaped'; }}"));
    vec![("DisposableStack with thousands of defers", stack), ("thousands of using declarations in one block", using)]
}

#[test]
fn disposer_walks_with_and_without_refusal() {
    let cells = disposer_walk_scripts(true);
    all_answer(&cells, HEAP, None, &|a| a == HEAP_ANSWER, HEAP_ANSWER);
    for (name, script) in disposer_walk_scripts(false) {
        assert_eq!(answer(&script, HEAP, None), "ok:escaped", "{name}");
    }
}
