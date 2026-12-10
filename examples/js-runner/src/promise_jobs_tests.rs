//! Queued promise work runs inside the call (ADR-0024). After `invoke` or `handle` returns normally the runner runs every queued job
//! under the same runtime, tick cap, heap cap and fuel: a `.then`, an `await` continuation, `queueMicrotask`, a FinalizationRegistry
//! cleanup. An async entry's settled value is the answer; a rejection maps like a throw; a promise rejected and still unhandled when the
//! queue empties fails the call; an entry promise still pending then fails it too. A throw from the entry runs no job. A stop (trip,
//! stack overflow, heap refusal) ends the queue: no job starts after it and the answer is the stop's own.
//! A native cell sees only the answer, so the cells that need "no script ran after the stop" are in `host/tests/js_runner_promise_jobs.rs`,
//! which records every host import. Each cell here runs in a child process: a stop that a job swallowed ends the child in the runner's
//! backstop (`exit:97`), a runaway as `hung`, and neither may take the harness with it.

use super::stack_interrupt_tests::no_core_record;
use super::{run_mode, KEY_COMPARISONS, MAX_INTERRUPT_TICKS, SCRIPT_HEAP_BYTES, STACK_LIMIT_DETAIL};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// Small enough that a spinning job trips fast, large enough for the one-line scripts here.
pub(crate) const SPIN_TICKS: u32 = 20;
pub(crate) const SPIN: &str = "function () { for (;;) {} }";
/// A child that has not answered by now never polled the interrupt handler.
const HANG_AFTER: Duration = Duration::from_secs(20);
const HEAP_ANSWER: &str = "error:memory-limit:script heap limit exceeded";

/// Child half of `run`: one `run_mode` call of `PJ_SCRIPT`, printing the answer on a marked line.
#[test]
#[ignore]
fn pj_child() {
    let Ok(script) = std::env::var("PJ_SCRIPT") else { return };
    no_core_record();
    let ticks: u32 = std::env::var("PJ_TICKS").ok().and_then(|t| t.parse().ok()).unwrap_or(MAX_INTERRUPT_TICKS);
    let http = std::env::var("PJ_HTTP").is_ok();
    let out = match run_mode(script.as_bytes(), b"", ticks, SCRIPT_HEAP_BYTES, http) {
        Ok(b) => format!("ok:{}", String::from_utf8_lossy(&b)),
        Err(e) => format!("error:{}:{}", e.code, e.message),
    };
    println!("PJ_RESULT={}", out.lines().next().unwrap_or(""));
}

/// One call in a child: `ok:<body>`, `error:<code>:<message>` (first line), `exit:<n>` for a clean exit with no answer (97 is the
/// runner's backstop), `crash:<status>` or `hung`.
pub(crate) fn run(script: &str, ticks: u32, http: bool) -> String {
    let mut cmd = Command::new("sh");
    cmd.args(["-c", "ulimit -c 0; exec \"$0\" --exact promise_jobs_tests::pj_child --ignored --nocapture"])
        .arg(std::env::current_exe().unwrap())
        .env("PJ_SCRIPT", script)
        .env("PJ_TICKS", ticks.to_string())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    if http {
        cmd.env("PJ_HTTP", "1");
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
    match text.lines().find_map(|l| l.strip_prefix("PJ_RESULT=")) {
        Some(a) => a.to_string(),
        None => match status.code() {
            Some(c) => format!("exit:{c}"),
            None => format!("crash:{status}"),
        },
    }
}

pub(crate) fn want_ok(what: &str, got: &str, body: &str) {
    assert_eq!(got, format!("ok:{body}"), "{what}");
}

pub(crate) fn want_err(what: &str, got: &str, code: &str) {
    assert!(got.starts_with(&format!("error:{code}:")), "{what}: wanted {code}, got {got}");
}

#[derive(Clone, Copy, Debug)]
pub(crate) enum Entry {
    Invoke,
    Handle,
}

pub(crate) const ENTRIES: [Entry; 2] = [Entry::Invoke, Entry::Handle];

impl Entry {
    pub(crate) fn name(self) -> &'static str {
        match self {
            Entry::Invoke => "invoke",
            Entry::Handle => "handle",
        }
    }

    fn http(self) -> bool {
        matches!(self, Entry::Handle)
    }

    /// The statement that ends an entry normally with the body `ok`.
    fn ret(self) -> &'static str {
        match self {
            Entry::Invoke => "return 'ok';",
            Entry::Handle => "return { body: 'ok' };",
        }
    }

    /// A synchronous entry that runs `pre` and returns normally.
    pub(crate) fn sync(self, pre: &str) -> String {
        format!("function {}(i) {{ {pre} {} }}", self.name(), self.ret())
    }

    /// An entry whose whole body is `body`, with `prefix` (`async` or nothing) before `function`.
    pub(crate) fn custom(self, prefix: &str, body: &str) -> String {
        format!("{prefix} function {}(i) {{ {body} }}", self.name())
    }

    pub(crate) fn run(self, script: &str, ticks: u32) -> String {
        run(script, ticks, self.http())
    }
}

/// The three stops the engine raises, each with the answer it ends the call with.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Stop {
    Trip,
    Overflow,
    Refuse,
}

pub(crate) const STOPS: [Stop; 3] = [Stop::Trip, Stop::Overflow, Stop::Refuse];

impl Stop {
    pub(crate) fn stmt(self) -> &'static str {
        match self {
            Stop::Trip => "for (;;) {}",
            Stop::Overflow => "(function r() { r(); })();",
            Stop::Refuse => "new ArrayBuffer(64 * 1048576);",
        }
    }

    /// An overflow reaches its limit only after more handler calls than a small cap allows.
    pub(crate) fn ticks(self) -> u32 {
        match self {
            Stop::Trip => SPIN_TICKS,
            _ => MAX_INTERRUPT_TICKS,
        }
    }

    pub(crate) fn check(self, what: &str, got: &str) {
        match self {
            Stop::Trip => want_err(what, got, "cpu-budget"),
            Stop::Overflow => assert_eq!(got, format!("error:memory-limit:{STACK_LIMIT_DETAIL}"), "{what}"),
            Stop::Refuse => assert_eq!(got, HEAP_ANSWER, "{what}"),
        }
    }
}

/// Where a body of script runs: in the entry frame (jobs it queues run after), as a microtask, as a `.then` reaction, or after an await.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Place {
    Direct,
    Microtask,
    Then,
    AfterAwait,
}

pub(crate) const PLACES: [Place; 4] = [Place::Direct, Place::Microtask, Place::Then, Place::AfterAwait];

pub(crate) fn placed(entry: Entry, place: Place, body: &str) -> String {
    let (n, ret) = (entry.name(), entry.ret());
    match place {
        Place::Direct => format!("function {n}(i) {{ {body} {ret} }}"),
        Place::Microtask => format!("function {n}(i) {{ queueMicrotask(function () {{ {body} }}); {ret} }}"),
        Place::Then => format!("function {n}(i) {{ Promise.resolve().then(function () {{ {body} }}); {ret} }}"),
        Place::AfterAwait => format!("async function {n}(i) {{ await null; {body} {ret} }}"),
    }
}

// ---- 1. queued jobs run to completion inside the call -------------------------------------------------------------------------

#[test]
fn an_async_entry_point_runs_to_completion_and_its_value_is_the_answer() {
    for e in ENTRIES {
        let ret = match e {
            Entry::Invoke => "return 'ain';",
            Entry::Handle => "return { body: 'ain' };",
        };
        want_ok("async, await null", &e.run(&e.custom("async", &format!("await null; {ret}")), MAX_INTERRUPT_TICKS), "ain");
        want_ok("async, no await", &e.run(&e.custom("async", ret), MAX_INTERRUPT_TICKS), "ain");
        let chained = match e {
            Entry::Invoke => "var a = await Promise.resolve(2); var b = await new Promise(function (r) { queueMicrotask(function () { r(3); }); }); return 'v' + a + b;",
            Entry::Handle => "var a = await Promise.resolve(2); var b = await new Promise(function (r) { queueMicrotask(function () { r(3); }); }); return { body: 'v' + a + b };",
        };
        want_ok("async, several awaits", &e.run(&e.custom("async", chained), MAX_INTERRUPT_TICKS), "v23");
        // The code after the await is a job: spinning there must run.
        want_err("async, spin after await", &e.run(&e.custom("async", "await null; for (;;) {}"), SPIN_TICKS), "cpu-budget");
    }
}

#[test]
fn an_async_invoke_that_returns_an_object_answers_its_json() {
    want_ok("async object", &run("async function invoke(i) { var a = await 1; return { a: a }; }", MAX_INTERRUPT_TICKS, false), "{\"a\":1}");
}

#[test]
fn a_returned_promise_answers_its_settled_value() {
    for e in ENTRIES {
        let wrap = |v: &str| match e {
            Entry::Invoke => v.to_string(),
            Entry::Handle => format!("{v}.then(function (b) {{ return {{ body: b }}; }})"),
        };
        want_ok("resolved", &e.run(&e.custom("", &format!("return {};", wrap("Promise.resolve('ok')"))), MAX_INTERRUPT_TICKS), "ok");
        want_ok("then chain", &e.run(&e.custom("", &format!("return {};", wrap("Promise.resolve(1).then(function (v) { return 't' + v; })"))), MAX_INTERRUPT_TICKS), "t1");
        want_ok(
            "settled by a later job",
            &e.run(&e.custom("", &format!("return {};", wrap("new Promise(function (res) { queueMicrotask(function () { res('late'); }); })"))), MAX_INTERRUPT_TICKS),
            "late",
        );
    }
}

/// The answer of a synchronous entry is read after the queue ran, so a conversion hook sees the final state.
#[test]
fn a_synchronous_entrys_answer_is_read_after_the_queue_has_run() {
    let script = "var seen = ''; function invoke(i) { queueMicrotask(function () { seen += 'm'; }); Promise.resolve().then(function () { seen += 'p'; }); return { toJSON: function () { return seen; } }; }";
    want_ok("toJSON after the drain", &run(script, MAX_INTERRUPT_TICKS, false), "\"mp\"");
}

// ---- 2. no drain after a throw -----------------------------------------------------------------------------------------------

#[test]
fn a_throw_from_the_entry_runs_no_queued_job() {
    for e in ENTRIES {
        // A job that ran would spin and answer cpu-budget; the throw answers as it does today.
        for queued in [format!("Promise.resolve().then({SPIN});"), format!("queueMicrotask({SPIN});")] {
            let got = e.run(&e.custom("", &format!("{queued} throw new Error('boom-marker');")), SPIN_TICKS);
            want_err(&format!("{} {queued}", e.name()), &got, "script-error");
            assert!(got.contains("boom-marker"), "{}: the throw is the answer, got {got}", e.name());
        }
    }
}

// ---- 3. an unhandled rejection fails the call -----------------------------------------------------------------------------------

#[test]
fn a_promise_still_rejected_and_unhandled_when_the_queue_empties_fails_the_call() {
    let cases = [
        ("a rejected promise nobody handles", "Promise.reject(new Error('unh-marker'));"),
        ("a non-error reason", "Promise.reject(1);"),
        ("an undefined reason", "Promise.reject();"),
        ("an async function that throws and is never awaited", "(async function () { throw new Error('unh-marker'); })();"),
        ("the derived promise of a then with no catch", "Promise.reject(new Error('unh-marker')).then(function () {});"),
        ("a rejection created inside a job", "Promise.resolve().then(function () { Promise.reject(new Error('unh-marker')); });"),
        ("a then handler that throws", "Promise.resolve().then(function () { throw new Error('unh-marker'); });"),
        ("a rejection created in a microtask", "queueMicrotask(function () { Promise.reject(new Error('unh-marker')); });"),
    ];
    for e in ENTRIES {
        for (what, pre) in cases {
            let got = e.run(&e.sync(pre), MAX_INTERRUPT_TICKS);
            want_err(&format!("{} {what}", e.name()), &got, "script-error");
            assert!(!got.contains(super::pending_jobs_tests::REFUSAL), "{what}: answered the refusal sentence");
        }
    }
}

#[test]
fn an_async_entry_that_rejects_fails_like_a_throw() {
    for e in ENTRIES {
        let got = e.run(&e.custom("async", "await null; throw new Error('rej-marker');"), MAX_INTERRUPT_TICKS);
        want_err(e.name(), &got, "script-error");
        assert!(got.contains("rej-marker"), "{}: the rejection reason is the answer, got {got}", e.name());
        let got = e.run(&e.custom("", "return Promise.reject(new Error('rej-marker'));"), MAX_INTERRUPT_TICKS);
        want_err(e.name(), &got, "script-error");
        assert!(got.contains("rej-marker"), "{}: a returned rejected promise answers its reason, got {got}", e.name());
    }
}

#[test]
fn a_rejection_handled_before_the_queue_empties_is_no_failure() {
    let cases = [
        ("caught at once", "Promise.reject(new Error('x')).catch(function () {});"),
        ("a two-argument then", "Promise.reject(new Error('x')).then(null, function () {});"),
        ("handled by a later microtask", "var p = Promise.reject(new Error('x')); queueMicrotask(function () { p.catch(function () {}); });"),
        ("handled by a later reaction", "var p = Promise.reject(new Error('x')); Promise.resolve().then(function () { p.catch(function () {}); });"),
        ("handled inside a job that rejected it", "Promise.resolve().then(function () { Promise.reject(new Error('x')).catch(function () {}); });"),
    ];
    for e in ENTRIES {
        for (what, pre) in cases {
            want_ok(&format!("{} {what}", e.name()), &e.run(&e.sync(pre), MAX_INTERRUPT_TICKS), "ok");
        }
    }
    want_ok(
        "an async entry that awaits a rejected promise after another await",
        &run("async function invoke(i) { var p = Promise.reject(new Error('x')); await null; try { await p; } catch (e) {} return 'ok'; }", MAX_INTERRUPT_TICKS, false),
        "ok",
    );
}

#[test]
fn an_unhandled_rejection_does_not_hide_a_stop() {
    for e in ENTRIES {
        want_err("entry spins", &e.run(&e.sync("Promise.reject(1); for (;;) {}"), SPIN_TICKS), "cpu-budget");
        want_err("a job spins", &e.run(&e.sync(&format!("Promise.reject(1); queueMicrotask({SPIN});")), SPIN_TICKS), "cpu-budget");
    }
}

// ---- 4. an entry promise that never settles ---------------------------------------------------------------------------------------

#[test]
fn an_entry_promise_still_pending_when_the_queue_is_empty_fails_with_one_fixed_message() {
    let mut msgs = Vec::new();
    for e in ENTRIES {
        let scripts = [
            e.custom("async", "/* never-marker */ await new Promise(function () {});"),
            e.custom("", "/* never-marker */ return new Promise(function () {});"),
            e.custom("async", "await null; await new Promise(function () {}); return 'unreachable';"),
            e.custom("async", "queueMicrotask(function () {}); await new Promise(function () {});"),
        ];
        for s in scripts {
            let got = e.run(&s, MAX_INTERRUPT_TICKS);
            want_err(&format!("{} {s}", e.name()), &got, "script-error");
            msgs.push(got);
        }
    }
    assert!(msgs.windows(2).all(|w| w[0] == w[1]), "the never-settled message is fixed: {msgs:?}");
    assert!(!msgs[0].contains("never-marker") && !msgs[0].contains(super::pending_jobs_tests::REFUSAL), "{}", msgs[0]);
    assert!(msgs[0].len() > "error:script-error:".len(), "the message is not empty: {}", msgs[0]);
}

#[test]
fn a_never_settling_entry_does_not_hide_a_stop_or_a_throw() {
    for e in ENTRIES {
        want_err("a job spins first", &e.run(&e.custom("async", &format!("queueMicrotask({SPIN}); await new Promise(function () {{}});")), SPIN_TICKS), "cpu-budget");
        let got = e.run(&e.custom("async", "queueMicrotask(function () { throw new Error('first-marker'); }); await new Promise(function () {});"), MAX_INTERRUPT_TICKS);
        want_err("a microtask throws first", &got, "script-error");
        assert!(got.contains("first-marker"), "the job's throw is the answer, got {got}");
    }
}

// ---- jobs that throw end the drain -----------------------------------------------------------------------------------------------

#[test]
fn a_microtask_that_throws_ends_the_drain_and_the_call_fails_as_an_uncaught_throw() {
    for e in ENTRIES {
        // The second microtask would spin (cpu-budget) if the drain went on.
        let got = e.run(&e.sync(&format!("queueMicrotask(function () {{ throw new Error('job-marker'); }}); queueMicrotask({SPIN});")), SPIN_TICKS);
        want_err(e.name(), &got, "script-error");
        assert!(got.contains("job-marker"), "{}: got {got}", e.name());
    }
}

// ---- 5. stops inside jobs ----------------------------------------------------------------------------------------------------------

#[test]
fn a_stop_inside_a_job_ends_the_call_with_the_stops_own_answer() {
    for e in ENTRIES {
        for place in [Place::Microtask, Place::Then, Place::AfterAwait] {
            for stop in STOPS {
                let got = e.run(&placed(e, place, stop.stmt()), stop.ticks());
                stop.check(&format!("{} {place:?} {stop:?}", e.name()), &got);
            }
        }
    }
}

#[test]
fn a_job_ping_pong_ends_cpu_budget_and_never_hangs() {
    for e in ENTRIES {
        want_err("then re-queues itself", &e.run(&e.sync("var n = 0; function f() { n++; Promise.resolve().then(f); } f();"), SPIN_TICKS), "cpu-budget");
        want_err("microtask re-queues itself", &e.run(&e.sync("function f() { queueMicrotask(f); } f();"), SPIN_TICKS), "cpu-budget");
        want_err("two jobs feed each other", &e.run(&e.sync("function a() { queueMicrotask(b); } function b() { Promise.resolve().then(a); } a();"), SPIN_TICKS), "cpu-budget");
    }
    want_err("an async loop that awaits forever", &run("async function invoke(i) { for (;;) { await null; } }", SPIN_TICKS, false), "cpu-budget");
}

/// The cap counts across jobs, not per job: many short jobs add up to a trip no single job reaches.
#[test]
fn the_tick_cap_spans_jobs() {
    let many = "var n = 0; function f() { if (++n < 200000) { queueMicrotask(f); } } f();";
    want_err("many short jobs", &run(&format!("function invoke(i) {{ {many} return 'ok'; }}"), SPIN_TICKS, false), "cpu-budget");
    want_ok("the same work under the default cap", &run("function invoke(i) { var n = 0; function f() { if (++n < 200) { queueMicrotask(f); } } f(); return 'ok'; }", MAX_INTERRUPT_TICKS, false), "ok");
}

/// A builtin that swallows the stop inside a job hands the job a value; the answer is still the stop's.
#[test]
fn a_stop_a_job_swallowed_still_ends_the_call_as_the_stop() {
    for stop in STOPS {
        let s = stop.stmt();
        let cases = [
            ("absorbed in a then, later job spins", format!("Promise.resolve().then(function () {{ __absorb(function () {{ {s} }}); }}); Promise.resolve().then({SPIN});")),
            ("absorbed in a microtask, later microtask spins", format!("queueMicrotask(function () {{ __absorb(function () {{ {s} }}); }}); queueMicrotask({SPIN});")),
            ("absorbed in the entry frame, a queued job spins", format!("queueMicrotask({SPIN}); __absorb(function () {{ {s} }});")),
            ("a constructor absorbs it in a job", format!("Promise.resolve().then(function () {{ new __AbsorbCtor(function () {{ {s} }}); }}); queueMicrotask({SPIN});")),
            ("a catch after the absorbing job", format!("Promise.resolve().then(function () {{ __absorb(function () {{ {s} }}); }}).catch({SPIN});")),
        ];
        for (what, pre) in cases {
            for e in ENTRIES {
                stop.check(&format!("{} {what} {stop:?}", e.name()), &e.run(&e.sync(&pre), stop.ticks()));
            }
        }
    }
}

/// A native cell sees only the answer: a job that caught the refusal and went on still ends memory-limit. That no host call follows
/// the refusal is the claim of the host cells (`js_runner_promise_jobs`), which record every import.
#[test]
fn a_job_that_caught_a_refusal_and_went_on_still_answers_memory_limit() {
    let script = "function invoke(i) { Promise.resolve().then(function () { try { new ArrayBuffer(64 * 1048576); } catch (e) {} obj.setAt('p/q', 'k', 'after-refusal'); }); return 'ok'; }";
    assert_eq!(run(script, MAX_INTERRUPT_TICKS, false), HEAP_ANSWER);
}

/// The stop wins over pending work and over an entry that returned normally: the first stop's code, whatever the queue holds.
#[test]
fn a_stop_in_the_entry_frame_wins_over_a_queued_job() {
    for e in ENTRIES {
        for stop in STOPS {
            let got = e.run(&e.sync(&format!("Promise.resolve().then(function () {{}}); {}", stop.stmt())), stop.ticks());
            stop.check(&format!("{} {stop:?}", e.name()), &got);
        }
    }
}

/// An entry that swallowed a stop in its own frame and returned: no queued job starts. The job here would spin, and a job that started
/// after the stop would run script and reach the backstop (`exit:97`).
#[test]
fn a_stop_swallowed_in_the_entry_frame_starts_no_queued_job() {
    for stop in STOPS {
        for e in ENTRIES {
            let got = e.run(&e.sync(&format!("queueMicrotask({SPIN}); Promise.resolve().then({SPIN}); __absorb(function () {{ {} }});", stop.stmt())), stop.ticks());
            stop.check(&format!("{} {stop:?}", e.name()), &got);
        }
    }
}

// ---- 6. the re-audit list, under the runner's own drain -----------------------------------------------------------------------------

/// Each scenario puts the stop (`{S}`) at the site an audit named; the body runs in the entry frame, as a microtask, as a reaction and
/// after an await. Every one ends with the stop's own answer, and none hangs, crashes or reaches the runner's backstop.
const POISON: &str = "Object.defineProperty(Object.prototype, 'then', { get: function () { {S} }, configurable: true });";

pub(crate) fn audit_scenarios(group: &str) -> Vec<(String, String)> {
    let s = |a: &str, b: String| (a.to_string(), b);
    match group {
        "async generator poisoned then" => vec![
            s("async generator next", format!("{POISON} (async function* () {{}})().next();")),
            s("async generator yield", format!("{POISON} (async function* () {{ yield 1; }})().next();")),
        ],
        "async generator return and throw" => vec![s(
            "return and throw on a completed generator",
            format!("var it = (async function* () {{}})(); it.next().then(function () {{ {POISON} it.return(1); it.throw(new Error('x')).catch(function () {{ for (;;) {{}} }}); }});"),
        )],
        "for await" => vec![s("for await over a sync iterator", format!("(async function () {{ {POISON} for await (var x of [1, 2]) {{}} }})();"))],
        "thenable" => vec![
            s("thenable that stops", "Promise.resolve({ then: function (r) { {S} } }).catch(function () { for (;;) {} });".into()),
            s("thenable with a catch behind a then", "Promise.resolve({ then: function (r) { {S} } }).then(function () {}).catch(function () { for (;;) {} });".into()),
        ],
        "import" => vec![
            s("import rejects, the catch stops", "import('no-such-module-x').catch(function () { {S} });".into()),
            s("import rejects, a then stops", "import('no-such-module-x').then(function () {}, function () { {S} });".into()),
        ],
        "using" => vec![
            s("using", "try { using a = { [Symbol.dispose]() { {S} } }; } catch (e) { for (;;) {} }".into()),
            s("two using, the later throws", "try { using a = { [Symbol.dispose]() { {S} } }; using b = { [Symbol.dispose]() { throw 1; } }; } catch (e) { for (;;) {} }".into()),
        ],
        "DisposableStack" => vec![s("DisposableStack", "var s = new DisposableStack(); s.defer(function () { {S} }); try { s.dispose(); } catch (e) { for (;;) {} }".into())],
        "AsyncDisposableStack" => vec![
            s("AsyncDisposableStack", "var s = new AsyncDisposableStack(); s.defer(function () { {S} }); s.disposeAsync().catch(function () { for (;;) {} });".into()),
            s("await using", "(async function () { try { await using a = { async [Symbol.asyncDispose]() { {S} } }; } catch (e) { for (;;) {} } })();".into()),
        ],
        "FinalizationRegistry" => vec![s("cleanup callback stops", "var reg = new FinalizationRegistry(function () { {S} }); var t = {}; reg.register(t, 'held'); t = null;".into())],
        _ => panic!("no audit group {group}"),
    }
}

fn audit(group: &str) {
    for (what, body) in audit_scenarios(group) {
        for place in PLACES {
            for stop in STOPS {
                let script = placed(Entry::Invoke, place, &body.replace("{S}", stop.stmt()));
                stop.check(&format!("{what} / {place:?} / {stop:?}"), &run(&script, stop.ticks(), false));
            }
        }
    }
}

#[test]
fn audit_an_async_generator_resolution_under_a_poisoned_then_getter() {
    audit("async generator poisoned then");
}

#[test]
fn audit_async_generator_return_and_throw_after_completion() {
    audit("async generator return and throw");
}

#[test]
fn audit_for_await_over_a_sync_iterator() {
    audit("for await");
}

#[test]
fn audit_a_thenable_job_with_a_catch() {
    audit("thenable");
}

#[test]
fn audit_an_import_whose_loader_rejects() {
    audit("import");
}

#[test]
fn audit_using_declarations_in_a_job() {
    audit("using");
}

#[test]
fn audit_a_disposable_stack_in_a_job() {
    audit("DisposableStack");
}

#[test]
fn audit_an_async_disposable_stack_in_a_job() {
    audit("AsyncDisposableStack");
}

#[test]
fn audit_a_finalization_registry_cleanup() {
    audit("FinalizationRegistry");
}

// ---- FinalizationRegistry cleanup is an ordinary job -----------------------------------------------------------------------------------

/// A target the script dropped queues its cleanup, which runs as a job under the same stops: the spinning callback trips the cap.
#[test]
fn a_dropped_registry_target_runs_its_cleanup_as_a_job() {
    for e in ENTRIES {
        let freed = format!("var reg = new FinalizationRegistry({SPIN}); var t = {{}}; reg.register(t, 'held'); t = null;");
        want_err(e.name(), &e.run(&e.sync(&freed), SPIN_TICKS), "cpu-budget");
    }
}

#[test]
fn a_registry_cleanup_that_returns_is_no_failure_and_sees_its_held_value() {
    let script = "var seen = ''; function invoke(i) { var reg = new FinalizationRegistry(function (h) { seen += h; }); var t = {}; reg.register(t, 'held'); t = null; return { toJSON: function () { return seen; } }; }";
    want_ok("cleanup ran with the held value", &run(script, MAX_INTERRUPT_TICKS, false), "\"held\"");
}

// ---- an async handle's return goes through the same checks ---------------------------------------------------------------------------

#[test]
fn an_async_handle_return_is_checked_like_a_sync_one() {
    let bad = run("async function handle(i) { await null; return 7; }", MAX_INTERRUPT_TICKS, true);
    want_err("a number is no response", &bad, "invalid-verb-response");
    let bad_status = run("async function handle(i) { await null; return { status: 99999 }; }", MAX_INTERRUPT_TICKS, true);
    want_err("a status out of range", &bad_status, "invalid-verb-response");
    want_ok("a body", &run("async function handle(i) { await null; return { body: 'hb' }; }", MAX_INTERRUPT_TICKS, true), "hb");
    want_ok("undefined is an empty response", &run("async function handle(i) { await null; }", MAX_INTERRUPT_TICKS, true), "");
}

// ---- the per-job stop check ---------------------------------------------------------------------------------------------------------

/// Twelve queued microtasks each swallow their own spin. Only the check before each job keeps the second from running script after the
/// trip: without it the child ends in the runner's backstop (`exit:97`).
#[test]
fn no_job_starts_after_a_stop_that_every_job_swallows() {
    let jobs = "queueMicrotask(function () { __absorb(function () { for (;;) {} }); });".repeat(12);
    for e in ENTRIES {
        want_err(e.name(), &e.run(&e.sync(&jobs), SPIN_TICKS), "cpu-budget");
    }
}

// ---- the queue is empty before the entry is called -------------------------------------------------------------------------------

/// Work the script's top level queued runs before the entry (a microtask checkpoint), as in any host that evaluates a script.
#[test]
fn work_queued_at_the_scripts_top_level_runs_before_the_entry() {
    let top = "var ready = 'no'; Promise.resolve().then(function () { ready = 'yes'; }); queueMicrotask(function () { ready += '!'; });";
    want_ok("invoke", &run(&format!("{top} function invoke(i) {{ return ready; }}"), MAX_INTERRUPT_TICKS, false), "yes!");
    want_ok("handle", &run(&format!("{top} function handle(i) {{ return {{ body: ready }}; }}"), MAX_INTERRUPT_TICKS, true), "yes!");
}

/// A top-level job fails the call like any other: a spin ends cpu-budget, a throw or an unhandled rejection script-error.
#[test]
fn top_level_work_runs_under_the_same_stops_and_failures() {
    for e in ENTRIES {
        let entry = e.sync("");
        want_err("a spinning top-level microtask", &e.run(&format!("queueMicrotask({SPIN}); {entry}"), SPIN_TICKS), "cpu-budget");
        let got = e.run(&format!("queueMicrotask(function () {{ throw new Error('top-marker'); }}); {entry}"), MAX_INTERRUPT_TICKS);
        want_err("a throwing top-level microtask", &got, "script-error");
        assert!(got.contains("top-marker"), "the job's throw is the answer, got {got}");
        want_err("a top-level rejection nobody handles", &e.run(&format!("Promise.reject(new Error('top-marker')); {entry}"), MAX_INTERRUPT_TICKS), "script-error");
        want_ok("a top-level rejection handled before the queue empties", &e.run(&format!("Promise.reject(1).catch(function () {{}}); {entry}"), MAX_INTERRUPT_TICKS), "ok");
        for stop in STOPS {
            stop.check(&format!("{} top-level {stop:?}", e.name()), &e.run(&format!("queueMicrotask(function () {{ {} }}); {entry}", stop.stmt()), stop.ticks()));
        }
    }
}

// ---- work queued while the answer is read ---------------------------------------------------------------------------------------

/// Reading the answer runs script (a `toJSON`, a getter). Whatever it queues runs before the call answers, under the same stops.
#[test]
fn work_queued_while_the_answer_is_read_runs_under_the_stops() {
    let cases = [
        ("invoke toJSON queues a spin", "function invoke(i) { return { toJSON: function () { queueMicrotask(function () { for (;;) {} }); return 'x'; } }; }", false, "cpu-budget"),
        ("invoke toJSON queues a spinning then", "function invoke(i) { return { toJSON: function () { Promise.resolve().then(function () { for (;;) {} }); return 'x'; } }; }", false, "cpu-budget"),
        ("invoke toJSON leaves a rejection unhandled", "function invoke(i) { return { toJSON: function () { Promise.reject(new Error('read-marker')); return 'x'; } }; }", false, "script-error"),
        ("invoke toJSON queues a throwing job", "function invoke(i) { return { toJSON: function () { queueMicrotask(function () { throw new Error('read-marker'); }); return 'x'; } }; }", false, "script-error"),
        ("handle body getter queues a spin", "function handle(i) { return { get body() { queueMicrotask(function () { for (;;) {} }); return 'b'; } }; }", true, "cpu-budget"),
        ("handle body toJSON leaves a rejection unhandled", "function handle(i) { return { body: { toJSON: function () { Promise.reject(new Error('read-marker')); return 'x'; } } }; }", true, "script-error"),
        ("handle status getter queues a spin", "function handle(i) { return { get status() { queueMicrotask(function () { for (;;) {} }); return 200; }, body: 'b' }; }", true, "cpu-budget"),
        ("async invoke, resolved value's toJSON queues a then", "async function invoke(i) { return { toJSON: function () { Promise.resolve().then(function () { for (;;) {} }); return 'y'; } }; }", false, "cpu-budget"),
        ("async handle, body toJSON queues a spin", "async function handle(i) { return { body: { toJSON: function () { queueMicrotask(function () { for (;;) {} }); return 'y'; } } }; }", true, "cpu-budget"),
    ];
    for (what, script, http, code) in cases {
        let got = run(script, SPIN_TICKS, http);
        want_err(what, &got, code);
        if code == "script-error" {
            assert!(got.contains("read-marker"), "{what}: the failure is the job's own, got {got}");
        }
    }
}

/// The bytes read before the second drain are the answer, and what the read queued has run by then.
#[test]
fn a_read_that_queues_work_keeps_its_bytes_and_the_work_runs() {
    want_ok(
        "invoke",
        &run("function invoke(i) { return { toJSON: function () { queueMicrotask(function () { var n = 0; for (var k = 0; k < 1000; k++) n += k; }); return 'x'; } }; }", MAX_INTERRUPT_TICKS, false),
        "\"x\"",
    );
    want_ok(
        "handle",
        &run("function handle(i) { return { get body() { Promise.resolve().then(function () {}); return 'b'; } }; }", MAX_INTERRUPT_TICKS, true),
        "b",
    );
    // A rejection the read left behind and a job then handled is no failure.
    want_ok(
        "handled before the queue empties",
        &run("function invoke(i) { return { toJSON: function () { var p = Promise.reject(1); queueMicrotask(function () { p.catch(function () {}); }); return 'x'; } }; }", MAX_INTERRUPT_TICKS, false),
        "\"x\"",
    );
}

/// A read that throws ends the call as a throw does: what it queued before throwing runs no job, so the failure is its own and not the
/// spin's.
#[test]
fn a_read_that_queues_work_and_then_throws_runs_no_job() {
    let spin = "queueMicrotask(function () { for (;;) {} }); throw new Error('read');";
    for (what, script, http) in [
        ("invoke", format!("function invoke(i) {{ return {{ toJSON: function () {{ {spin} }} }}; }}"), false),
        ("handle", format!("function handle(i) {{ return {{ body: {{ toJSON: function () {{ {spin} }} }} }}; }}"), true),
    ] {
        let got = run(&script, SPIN_TICKS, http);
        want_err(what, &got, "script-error");
    }
}

/// The bytes the read produced are the answer: a job it queued that changes what the read returned does not change them.
#[test]
fn a_read_is_not_repeated_after_the_work_it_queued_runs() {
    let read = "var n = 'a'; var o = { toJSON: function () { queueMicrotask(function () { n = 'b'; }); return n; } };";
    want_ok("invoke", &run(&format!("{read} function invoke(i) {{ return o; }}"), MAX_INTERRUPT_TICKS, false), "\"a\"");
    want_ok("handle", &run(&format!("{read} function handle(i) {{ return {{ body: o }}; }}"), MAX_INTERRUPT_TICKS, true), "\"a\"");
}

/// A cleanup the collector queued during the read is a job like any other.
#[test]
fn a_registry_cleanup_queued_while_the_answer_is_read_runs() {
    let freed = format!("var reg = new FinalizationRegistry({SPIN}); var t = {{}}; reg.register(t, 'held'); t = null;");
    want_err("invoke", &run(&format!("function invoke(i) {{ return {{ toJSON: function () {{ {freed} return 'x'; }} }}; }}"), SPIN_TICKS, false), "cpu-budget");
    want_err("handle", &run(&format!("function handle(i) {{ return {{ get body() {{ {freed} return 'b'; }} }}; }}"), SPIN_TICKS, true), "cpu-budget");
}

// ---- the rejection tracker's cost --------------------------------------------------------------------------------------------------

fn handled_in_order(order: &str) {
    let script = format!(
        "function invoke(i) {{ var ps = []; for (var k = 0; k < 20000; k++) ps.push(Promise.reject(k)); \
         {order} return 'ok'; }}"
    );
    let got = run_mode(script.as_bytes(), b"", MAX_INTERRUPT_TICKS, SCRIPT_HEAP_BYTES, false);
    assert_eq!(got.map(|b| String::from_utf8_lossy(&b).into_owned()).map_err(|e| format!("{}:{}", e.code, e.message)), Ok("ok".to_string()));
}

/// Handling twenty thousand unhandled rejections, oldest first or newest first, compares keys a few times per rejection at most: a
/// handled rejection is taken off the tracker's list by its key, so a script cannot make the runner's own bookkeeping quadratic.
/// A scan from either end would compare about n squared over two.
#[test]
fn handling_rejections_in_either_order_compares_keys_linearly() {
    const N: u64 = 20000;
    let oldest_first = "var h = function () {}; for (var k = 0; k < ps.length; k++) ps[k].catch(h);";
    let newest_first = "var h = function () {}; for (var k = ps.length - 1; k >= 0; k--) ps[k].catch(h);";
    for (name, order) in [("oldest first", oldest_first), ("newest first", newest_first)] {
        KEY_COMPARISONS.set(0);
        handled_in_order(order);
        let compared = KEY_COMPARISONS.get();
        assert!(compared <= 4 * N, "{name}: {compared} key comparisons for {N} rejections");
    }
}

// ---- a registered target in a cycle ----------------------------------------------------------------------------------------------

/// A target only the cycle collector can free is collected during the call, and its cleanup runs as a job that sees the held value.
#[test]
fn a_registered_target_in_a_cycle_is_collected_mid_call_and_its_cleanup_runs() {
    let script = "var seen = ''; function invoke(i) { var reg = new FinalizationRegistry(function (h) { seen += h; }); \
        (function () { var a = {}, b = { a: a }; a.b = b; reg.register(a, 'held'); })(); \
        for (var k = 0; k < 200000; k++) { var c = {}; c.self = c; } \
        return { toJSON: function () { return seen; } }; }";
    want_ok("cleanup of a cyclic target", &run(script, MAX_INTERRUPT_TICKS, false), "\"held\"");
    let spin = format!("function invoke(i) {{ var reg = new FinalizationRegistry({SPIN}); (function () {{ var a = {{}}, b = {{ a: a }}; a.b = b; reg.register(a, 'held'); }})(); \
        for (var k = 0; k < 200000; k++) {{ var c = {{}}; c.self = c; }} return 'ok'; }}");
    want_err("the cleanup of a cyclic target runs under the stops", &run(&spin, SPIN_TICKS, false), "cpu-budget");
}
