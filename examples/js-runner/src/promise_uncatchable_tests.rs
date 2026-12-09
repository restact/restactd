//! Every path where a QuickJS builtin turns a pending error into a promise rejection, a `SuppressedError` or a
//! `false` result, or that keeps the original error (quickjs-ng#1776, #1777, #1778 and #1871). The vendored engine leaves an uncatchable error pending
//! only on some of them; on the rest the script resumes after the interrupt trips. The tick cap's handler stays
//! tripped and stops the instance `BACKSTOP_CALLS` handler calls later, and `run_mode` reports `cpu-budget` for any
//! tripped call, so a script never ends its call any other way, however often it swallows the trip. The runner never
//! drains the job queue, so no rejection handler ever sees the error. Each cell runs in a child process: the
//! backstop ends the process.

use super::{run_with_tick_cap, BACKSTOP_EXIT};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

const CAP: u32 = 20;
/// A child still running by now has escaped both the tick cap and the backstop.
const HANG_AFTER: Duration = Duration::from_secs(30);
const SPIN: &str = "while (true) {}";

/// Child half: runs `PU_SCRIPT` under the small tick cap and prints the answer on a marked line.
#[test]
#[ignore]
fn pu_child() {
    let Ok(script) = std::env::var("PU_SCRIPT") else { return };
    let out = match run_with_tick_cap(script.as_bytes(), b"", CAP) {
        Ok(b) => format!("ok:{}", String::from_utf8_lossy(&b)),
        Err(e) => format!("error:{}", e.code),
    };
    println!("PU_RESULT={out}");
}

/// `ok:<text>`, `error:<code>`, `exit:<code>` for an exit with no answer (the backstop), `crash:<status>` or `hung`.
fn answer(script: &str) -> String {
    let mut child = Command::new("sh")
        .args(["-c", "ulimit -c 0; exec \"$0\" --exact promise_uncatchable_tests::pu_child --ignored --nocapture"])
        .arg(std::env::current_exe().unwrap())
        .env("PU_SCRIPT", script)
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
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
    match text.lines().find_map(|l| l.strip_prefix("PU_RESULT=")) {
        Some(a) => a.to_string(),
        None => match status.code() {
            Some(c) => format!("exit:{c}"),
            None => format!("crash:{status:?}"),
        },
    }
}

/// The statement that reaches each path, with `{B}` where the body that throws goes. The comment names the C site.
fn paths() -> Vec<(&'static str, &'static str)> {
    vec![
        // js_promise_constructor: the executor's error rejects the promise.
        ("Promise constructor executor", "new Promise(function () { {B} });"),
        // js_promise_try
        ("Promise.try", "Promise.try(function () { {B} });"),
        // js_promise_resolve_function_call: the then getter of a resolution value.
        ("resolve() of a thenable, then getter", "new Promise(function (r) { r({ get then() { {B} } }); });"),
        ("Promise.resolve of a thenable, then getter", "Promise.resolve({ get then() { {B} } });"),
        ("Promise.withResolvers resolve, then getter", "Promise.withResolvers().resolve({ get then() { {B} } });"),
        ("async return of a thenable, then getter", "(async function () { return { get then() { {B} } }; })();"),
        ("await of a thenable, then getter", "(async function () { await { get then() { {B} } }; })();"),
        // js_promise_all and js_promise_race: iterator setup, and C.resolve of each element.
        ("Promise.all iterator", "Promise.all({ [Symbol.iterator]() { {B} } });"),
        ("Promise.allSettled iterator", "Promise.allSettled({ [Symbol.iterator]() { {B} } });"),
        ("Promise.any iterator", "Promise.any({ [Symbol.iterator]() { {B} } });"),
        ("Promise.race iterator", "Promise.race({ [Symbol.iterator]() { {B} } });"),
        ("Promise.all iterator next", "Promise.all({ [Symbol.iterator]() { return { next() { {B} } }; } });"),
        ("Promise.all element then getter", "Promise.all([{ get then() { {B} } }]);"),
        ("Promise.allSettled element then getter", "Promise.allSettled([{ get then() { {B} } }]);"),
        ("Promise.any element then getter", "Promise.any([{ get then() { {B} } }]);"),
        ("Promise.race element then getter", "Promise.race([{ get then() { {B} } }]);"),
        ("Promise.all resolve getter", "var C = function (ex) { return new Promise(ex); }; Object.defineProperty(C, 'resolve', { get() { {B} } }); Promise.all.call(C, [1]);"),
        // js_async_generator_resume_next (#1777)
        ("async generator body", "(async function* () { {B} })().next();"),
        // js_async_from_sync_iterator_next
        ("for await over a sync iterator", "(async function () { for await (var x of { [Symbol.iterator]() { return { next() { {B} } }; } }) {} })();"),
        ("for await over a sync value thenable", "(async function () { for await (var x of [{ get then() { {B} } }]) {} })();"),
        // Array.fromAsync
        ("Array.fromAsync", "Array.fromAsync({ [Symbol.iterator]() { {B} } });"),
        // using / DisposableStack / AsyncDisposableStack: SuppressedError or rejection.
        ("using disposal", "try { using x = { [Symbol.dispose]() { {B} } }; throw 1; } catch (e) {}"),
        ("DisposableStack.dispose", "try { var s = new DisposableStack(); s.defer(function () { {B} }); s.defer(function () { throw 1; }); s.dispose(); } catch (e) {}"),
        ("AsyncDisposableStack.disposeAsync", "var s = new AsyncDisposableStack(); s.defer(function () { {B} }); s.disposeAsync();"),
        ("await using disposal", "(async function () { await using x = { [Symbol.asyncDispose]() { {B} } }; })();"),
        // import(): the specifier conversion and module evaluation (#1778).
        ("import() specifier", "import({ toString() { {B} } });"),
        // JS_IteratorClose on a throw completion drops the error of return() (#1871, third commit).
        ("for-of close on throw, return()", "try { for (var x of { [Symbol.iterator]() { return { next() { return { done: false }; }, return() { {B} } }; } }) { throw 1; } } catch (e) {}"),
        ("Array.from close on throw, return()", "try { Array.from({ [Symbol.iterator]() { return { next() { return { done: false }; }, return() { {B} } }; } }, function () { throw 1; }); } catch (e) {}"),
        ("destructuring close on throw, return()", "try { var [a = (function () { throw 1; })()] = { [Symbol.iterator]() { return { next() { return { done: false }; }, return() { {B} } }; } }; } catch (e) {}"),
        // build_backtrace: the error of Error.prepareStackTrace is dropped and the original error kept.
        ("Error.prepareStackTrace", "Error.prepareStackTrace = function () { {B} }; new Error('x');"),
        // js_typed_array_define_own_property (#1871, third commit): the conversion error becomes false.
        ("Reflect.defineProperty on a typed array", "Reflect.defineProperty(new Uint8Array(1), 0, { value: { valueOf() { {B} } } });"),
    ]
}

/// What a tripped call may end as: `cpu-budget` from `run_mode`, or the backstop's exit.
fn stopped(a: &str) -> bool {
    a == "error:cpu-budget" || a == format!("exit:{BACKSTOP_EXIT}")
}

fn run_all(make: &dyn Fn(&str) -> String, want: &dyn Fn(&str) -> bool, expected: &str) {
    let bad: Vec<String> = paths()
        .into_iter()
        .filter_map(|(name, stmt)| {
            let script = make(stmt);
            let a = answer(&script);
            (!want(&a)).then(|| format!("  {name}: {a}\n    {script}"))
        })
        .collect();
    assert!(bad.is_empty(), "expected {expected}:\n{}", bad.join("\n"));
}

/// A path entered again and again: each entry spins until the interrupt and, where the builtin swallows it, the loop
/// goes on. The call must end, and as `cpu-budget` or the backstop.
#[test]
fn a_loop_that_swallows_the_trip_is_stopped() {
    run_all(
        &|stmt| format!("function invoke(i) {{ for (;;) {{ {} }} }}", stmt.replace("{B}", SPIN)),
        &stopped,
        "cpu-budget or the backstop",
    );
}

/// One swallowed trip, then the script tries to answer: a tripped call is `cpu-budget`, whatever the script returns.
#[test]
fn an_answer_after_a_swallowed_trip_is_cpu_budget() {
    run_all(
        &|stmt| format!("function invoke(i) {{ {} return 'escaped'; }}", stmt.replace("{B}", SPIN)),
        &|a| a == "error:cpu-budget",
        "cpu-budget",
    );
}

/// The same answer read off the error the builtin left behind: a script that holds the interrupt error (a
/// `SuppressedError`'s `error`, a `false` from `Reflect.defineProperty`) still ends `cpu-budget`.
#[test]
fn a_caught_suppressed_interrupt_is_cpu_budget() {
    let script = format!(
        "function invoke(i) {{ try {{ using x = {{ [Symbol.dispose]() {{ {SPIN} }} }}; throw 1; }} catch (e) {{ return String(e.error); }} }}"
    );
    assert_eq!(answer(&script), "error:cpu-budget");
}

/// Control: the same paths with an ordinary error behave as JavaScript says, so the cells reach the builtin they name.
#[test]
fn an_ordinary_error_on_each_path_lets_the_call_answer() {
    run_all(
        &|stmt| format!("function invoke(i) {{ {} return 'answered'; }}", stmt.replace("{B}", "throw new Error('x');")),
        &|a| a == "ok:answered",
        "ok:answered",
    );
}
