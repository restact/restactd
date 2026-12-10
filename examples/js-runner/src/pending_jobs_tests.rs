//! Queued promise work at the end of a call (ADR-0024). `invoke` and `handle` run synchronously: the runner never runs
//! the job queue, so a continuation queued during the call would be dropped with its writes while the call answered
//! success. A call that ends with a promise return or a pending job answers `script-error` instead, and no job runs.
//! A job body that spins forever tells a run from a refusal: running it would trip the tick cap (`cpu-budget`).

use super::{run_mode, InvocationError, SCRIPT_HEAP_BYTES};

/// Small enough that a spinning job trips fast, large enough for the one-line scripts here.
const SPIN_TICKS: u32 = 20;
const SPIN: &str = "function () { while (true) {} }";
/// The one sentence every refusal carries.
pub(crate) const REFUSAL: &str = "invoke and handle run synchronously; this verb queued promise work the runner does not run";

#[derive(Clone, Copy)]
enum Entry {
    Invoke,
    Handle,
}

const ENTRIES: [Entry; 2] = [Entry::Invoke, Entry::Handle];

impl Entry {
    fn name(self) -> &'static str {
        match self {
            Entry::Invoke => "invoke",
            Entry::Handle => "handle",
        }
    }

    /// A synchronous entry point that runs `pre` and then returns normally.
    fn sync(self, pre: &str) -> String {
        match self {
            Entry::Invoke => format!("function invoke(i) {{ {pre} return 'ok'; }}"),
            Entry::Handle => format!("function handle(i) {{ {pre} return {{ body: 'ok' }}; }}"),
        }
    }

    /// An entry point written as `body` (a full function expression body after the signature), `async` or not.
    fn custom(self, prefix: &str, body: &str) -> String {
        format!("{prefix} function {}(i) {{ {body} }}", self.name())
    }

    fn run(self, script: &str, ticks: u32) -> Result<Vec<u8>, InvocationError> {
        let http = matches!(self, Entry::Handle);
        run_mode(script.as_bytes(), b"", ticks, SCRIPT_HEAP_BYTES, http)
    }
}

/// Every cell must end `script-error` with the one fixed sentence; returns the sentence so a caller can compare across cells.
fn refused(what: &str, entry: Entry, script: &str, ticks: u32) -> String {
    match entry.run(script, ticks) {
        Err(e) if e.code == "script-error" => {
            assert_eq!(e.message, REFUSAL, "{what} ({}): the refusal sentence is fixed", entry.name());
            e.message
        }
        other => panic!("{what} ({}): wanted script-error, got {:?}", entry.name(), other.map(|b| String::from_utf8_lossy(&b).into_owned()).map_err(|e| format!("{}: {}", e.code, e.message))),
    }
}

fn ok_body(what: &str, entry: Entry, script: &str, ticks: u32) {
    match entry.run(script, ticks) {
        Ok(b) => assert_eq!(b, b"ok", "{what} ({})", entry.name()),
        Err(e) => panic!("{what} ({}): wanted success, got {}: {}", entry.name(), e.code, e.message),
    }
}

#[test]
fn a_queued_then_continuation_ends_the_call_script_error_and_never_runs() {
    let mut msgs = Vec::new();
    for e in ENTRIES {
        // The spinning body proves it never ran: running it would answer cpu-budget.
        msgs.push(refused("then", e, &e.sync(&format!("Promise.resolve().then({SPIN});")), SPIN_TICKS));
        msgs.push(refused("then (default cap)", e, &e.sync("Promise.resolve(1).then(function (v) { return v; });"), super::MAX_INTERRUPT_TICKS));
        msgs.push(refused("catch", e, &e.sync(&format!("Promise.reject(new Error('x')).catch({SPIN});")), SPIN_TICKS));
    }
    assert!(msgs.windows(2).all(|w| w[0] == w[1]), "the refusal sentence is fixed: {msgs:?}");
}

#[test]
fn a_queued_microtask_ends_the_call_script_error_and_never_runs() {
    for e in ENTRIES {
        refused("queueMicrotask", e, &e.sync(&format!("queueMicrotask({SPIN});")), SPIN_TICKS);
        refused("queueMicrotask (default cap)", e, &e.sync("queueMicrotask(function () {});"), super::MAX_INTERRUPT_TICKS);
    }
}

#[test]
fn an_async_entry_point_ends_the_call_script_error() {
    for e in ENTRIES {
        refused("async, no await", e, &e.custom("async", "return 'ok';"), super::MAX_INTERRUPT_TICKS);
        refused("async, await", e, &e.custom("async", "await null; return 'ok';"), super::MAX_INTERRUPT_TICKS);
        // The code after the await is a job: spinning there must not run.
        refused("async, spin after await", e, &e.custom("async", "await null; while (true) {}"), SPIN_TICKS);
    }
}

#[test]
fn a_returned_promise_ends_the_call_script_error() {
    for e in ENTRIES {
        // Already resolved, with no reaction queued: the return itself is the refusal.
        refused("returned resolved promise", e, &e.custom("", "return Promise.resolve('ok');"), super::MAX_INTERRUPT_TICKS);
        // Pending forever.
        refused("returned pending promise", e, &e.custom("", "return new Promise(function () {});"), super::MAX_INTERRUPT_TICKS);
        refused("returned rejected promise", e, &e.custom("", "return Promise.reject(new Error('no'));"), super::MAX_INTERRUPT_TICKS);
    }
}

#[test]
fn a_plain_synchronous_verb_still_succeeds() {
    for e in ENTRIES {
        ok_body("control", e, &e.sync(""), super::MAX_INTERRUPT_TICKS);
        ok_body("control with loop", e, &e.sync("var s = 0; for (var k = 0; k < 100; k++) s += k;"), super::MAX_INTERRUPT_TICKS);
    }
}

#[test]
fn promises_that_queue_no_reaction_are_not_pending_work() {
    for e in ENTRIES {
        ok_body("resolved promise, no then", e, &e.sync("var p = Promise.resolve(1);"), super::MAX_INTERRUPT_TICKS);
        ok_body("never-settled promise, unreturned", e, &e.sync("var p = new Promise(function () {});"), super::MAX_INTERRUPT_TICKS);
        // A promise settled inside the executor with nothing attached queues nothing either.
        ok_body("executor-resolved promise, no then", e, &e.sync("var p = new Promise(function (res) { res(2); });"), super::MAX_INTERRUPT_TICKS);
    }
}

/// A FinalizationRegistry cleanup never makes a call fail: the runner keeps each registered target alive until the call
/// ends, so the engine queues no cleanup job, whether the target would die by refcount or in a cycle the collector frees,
/// which depends on allocation volume. The spinning callback proves it never ran.
#[test]
fn a_finalization_registry_target_dropped_during_the_call_does_not_fail_it_and_the_callback_never_runs() {
    for e in ENTRIES {
        // Dropped by refcount at the assignment.
        let freed = format!(
            "var reg = new FinalizationRegistry({SPIN}); var t = {{}}; reg.register(t, 'held'); t = null;"
        );
        ok_body("target dropped by refcount", e, &e.sync(&freed), SPIN_TICKS);
        // In a cycle, with allocation pressure that makes the collector run inside the call.
        let cyclic = format!(
            "var reg = new FinalizationRegistry({SPIN}); \
             (function () {{ var t = {{}}; t.self = t; reg.register(t, 'held'); }})(); \
             for (var k = 0; k < 20000; k++) {{ var a = {{}}; a.self = a; }}"
        );
        ok_body("target in a cycle, collector forced", e, &e.sync(&cyclic), SPIN_TICKS);
    }
}

/// The registry holds a dropped target until the call ends.
#[test]
fn a_registered_target_the_script_dropped_is_still_alive_for_the_call() {
    for e in ENTRIES {
        let script = e.sync("var reg = new FinalizationRegistry(function () {}); var w; (function () { var t = {}; w = new WeakRef(t); reg.register(t, 'held'); })(); \
            for (var k = 0; k < 2000; k++) { var a = {}; a.self = a; } if (w.deref() === undefined) throw new Error('collected');");
        ok_body("weakref of a registered target", e, &script, super::MAX_INTERRUPT_TICKS);
    }
}

/// A registry whose targets are all still alive when the call returns has queued nothing.
#[test]
fn a_registry_with_live_targets_queues_nothing_and_succeeds() {
    for e in ENTRIES {
        let live = format!("var reg = new FinalizationRegistry({SPIN}); var t = {{}}; reg.register(t, 'held'); globalThis.t = t;");
        ok_body("live registered target", e, &e.sync(&live), SPIN_TICKS);
    }
}

/// A registry alongside a queued continuation is still refused.
#[test]
fn a_finalization_registry_does_not_hide_a_queued_continuation() {
    for e in ENTRIES {
        let script = e.sync("var reg = new FinalizationRegistry(function () {}); var t = {}; reg.register(t, 1); t = null; Promise.resolve().then(function () {});");
        refused("registry plus then", e, &script, super::MAX_INTERRUPT_TICKS);
    }
}

#[test]
fn an_uncaught_trip_in_a_call_that_queued_work_keeps_cpu_budget() {
    for e in ENTRIES {
        let script = e.sync("Promise.resolve().then(function () {}); while (true) {}");
        match e.run(&script, SPIN_TICKS) {
            Err(err) => assert_eq!(err.code, "cpu-budget", "{}: {}", e.name(), err.message),
            Ok(_) => panic!("{}: a spinning call succeeded", e.name()),
        }
    }
}

// A Promise executor swallows the tick-cap trip, so the entry returns normally with the trip flag set and a job queued;
// the trip must win over the queued-work refusal. Once the engine closes that swallow site the call ends in an error
// and a test-only absorber must replace this cell. The overflow and heap-refusal cells below end in an error on this
// engine (it stops the script at the overflow or refusal), so they pin that the stop keeps its own code.

#[test]
fn a_swallowed_trip_in_a_call_that_queued_work_is_still_cpu_budget() {
    for e in ENTRIES {
        let script = e.sync("Promise.resolve().then(function () {}); new Promise(function () { while (true) {} });");
        match e.run(&script, SPIN_TICKS) {
            Err(err) => assert_eq!(err.code, "cpu-budget", "{}: {}", e.name(), err.message),
            Ok(b) => panic!("{}: answered {:?}", e.name(), String::from_utf8_lossy(&b)),
        }
    }
}

#[test]
fn an_overflow_in_a_call_that_queued_work_keeps_the_stack_limit() {
    for e in ENTRIES {
        let script = e.sync("Promise.resolve().then(function () {}); function r() { new Promise(r); } r();");
        match e.run(&script, super::MAX_INTERRUPT_TICKS) {
            Err(err) => assert_eq!((err.code.as_str(), err.message.as_str()), ("memory-limit", super::STACK_LIMIT_DETAIL), "{}", e.name()),
            Ok(b) => panic!("{}: answered {:?}", e.name(), String::from_utf8_lossy(&b)),
        }
    }
}

#[test]
fn a_heap_refusal_in_a_call_that_queued_work_keeps_memory_limit() {
    for e in ENTRIES {
        let script = e.sync("Promise.resolve().then(function () {}); new Promise(function () { new ArrayBuffer(64 * 1048576); });");
        match e.run(&script, super::MAX_INTERRUPT_TICKS) {
            Err(err) => assert_eq!((err.code.as_str(), err.message.as_str()), ("memory-limit", "script heap limit exceeded"), "{}", e.name()),
            Ok(b) => panic!("{}: answered {:?}", e.name(), String::from_utf8_lossy(&b)),
        }
    }
}

#[test]
fn a_throw_in_a_call_that_queued_work_keeps_its_own_error() {
    for e in ENTRIES {
        let script = e.custom("", "Promise.resolve().then(function () {}); throw new Error('boom-marker');");
        match e.run(&script, super::MAX_INTERRUPT_TICKS) {
            Err(err) => {
                assert_eq!(err.code, "script-error", "{}", e.name());
                assert!(err.message.contains("boom-marker"), "{}: the throw is the answer, got {}", e.name(), err.message);
            }
            Ok(_) => panic!("{}: a throwing call succeeded", e.name()),
        }
    }
}

/// Evaluates `script` at the top level, then drains the job queue as an embedder would; true when a job ran (the
/// spinning cleanup callback trips the cap).
fn a_job_runs_when_drained(script: &str) -> bool {
    let (rt, tripped, _refused) = super::new_runtime(SPIN_TICKS, SCRIPT_HEAP_BYTES).unwrap();
    let ctx = rquickjs::Context::full(&rt).unwrap();
    let _engine = super::EngineGuard::new(&ctx);
    ctx.with(|c| c.eval::<(), _>(script.to_string()).unwrap());
    let _ = ctx.with(|c| c.drain_jobs());
    tripped.get()
}

/// Pins that freeing a registered target queues a cleanup job, which draining would run.
#[test]
fn a_freed_registry_target_does_queue_a_cleanup_job() {
    let freed = format!("var reg = new FinalizationRegistry({SPIN}); var t = {{}}; reg.register(t, 'held'); t = null;");
    assert!(a_job_runs_when_drained(&freed), "freeing a registered target queues its cleanup job");
    let kept = format!("var reg = new FinalizationRegistry({SPIN}); var t = {{}}; reg.register(t, 'held');");
    assert!(!a_job_runs_when_drained(&kept), "a live target queues nothing");
}
