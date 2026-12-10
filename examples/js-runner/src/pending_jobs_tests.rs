//! Queued promise work at the end of a call (ADR-0024). `invoke` and `handle` run to completion with every job they queue: a continuation
//! that wrote something is not dropped, and a call that ends with queued work answers like any other. The cells in
//! `promise_jobs_tests.rs` hold the stops and the re-audit; these keep the shape of the call's own answer.
//! A job body that spins forever tells a run from a skip: running it trips the tick cap (`cpu-budget`).

use super::promise_jobs_tests::{want_err, want_ok, Entry, Stop, ENTRIES, SPIN, SPIN_TICKS};
use super::{MAX_INTERRUPT_TICKS, SCRIPT_HEAP_BYTES};

/// The sentence an earlier runner refused a queued-work call with. The runner runs that work, so no call answers it, and a cell asserts the answer never contains it.
pub(crate) const REFUSAL: &str = "invoke and handle run synchronously; this verb queued promise work the runner does not run";

#[test]
fn a_queued_then_continuation_runs_and_its_answer_is_the_calls() {
    for e in ENTRIES {
        // The spinning body proves it ran: running it answers cpu-budget; a refusal would answer script-error.
        want_err("then", &e.run(&e.sync(&format!("Promise.resolve().then({SPIN});")), SPIN_TICKS), "cpu-budget");
        want_err("catch", &e.run(&e.sync(&format!("Promise.reject(new Error('x')).catch({SPIN});")), SPIN_TICKS), "cpu-budget");
        want_ok("then (default cap)", &e.run(&e.sync("Promise.resolve(1).then(function (v) { return v; });"), MAX_INTERRUPT_TICKS), "ok");
    }
}

#[test]
fn a_queued_microtask_runs_and_its_answer_is_the_calls() {
    for e in ENTRIES {
        want_err("queueMicrotask", &e.run(&e.sync(&format!("queueMicrotask({SPIN});")), SPIN_TICKS), "cpu-budget");
        want_ok("queueMicrotask (default cap)", &e.run(&e.sync("queueMicrotask(function () {});"), MAX_INTERRUPT_TICKS), "ok");
    }
}

#[test]
fn an_async_entry_point_runs_and_answers_its_value() {
    for e in ENTRIES {
        want_ok("async, no await", &e.run(&e.custom("async", e_ret(e)), MAX_INTERRUPT_TICKS), "ok");
        want_ok("async, await", &e.run(&e.custom("async", &format!("await null; {}", e_ret(e))), MAX_INTERRUPT_TICKS), "ok");
        want_err("async, spin after await", &e.run(&e.custom("async", "await null; for (;;) {}"), SPIN_TICKS), "cpu-budget");
    }
}

fn e_ret(e: Entry) -> &'static str {
    match e {
        Entry::Invoke => "return 'ok';",
        Entry::Handle => "return { body: 'ok' };",
    }
}

#[test]
fn a_returned_promise_answers_its_value_or_its_failure() {
    for e in ENTRIES {
        let wrap = |p: &str| match e {
            Entry::Invoke => p.to_string(),
            Entry::Handle => format!("{p}.then(function (b) {{ return {{ body: b }}; }})"),
        };
        want_ok("resolved", &e.run(&e.custom("", &format!("return {};", wrap("Promise.resolve('ok')"))), MAX_INTERRUPT_TICKS), "ok");
        want_err("rejected", &e.run(&e.custom("", "return Promise.reject(new Error('no'));"), MAX_INTERRUPT_TICKS), "script-error");
        want_err("pending forever", &e.run(&e.custom("", "return new Promise(function () {});"), MAX_INTERRUPT_TICKS), "script-error");
    }
}

#[test]
fn a_plain_synchronous_verb_still_succeeds() {
    for e in ENTRIES {
        want_ok("control", &e.run(&e.sync(""), MAX_INTERRUPT_TICKS), "ok");
        want_ok("control with loop", &e.run(&e.sync("var s = 0; for (var k = 0; k < 100; k++) s += k;"), MAX_INTERRUPT_TICKS), "ok");
    }
}

#[test]
fn promises_that_queue_no_reaction_are_not_pending_work() {
    for e in ENTRIES {
        want_ok("resolved promise, no then", &e.run(&e.sync("var p = Promise.resolve(1);"), MAX_INTERRUPT_TICKS), "ok");
        want_ok("never-settled promise, unreturned", &e.run(&e.sync("var p = new Promise(function () {});"), MAX_INTERRUPT_TICKS), "ok");
        want_ok("executor-resolved promise, no then", &e.run(&e.sync("var p = new Promise(function (res) { res(2); });"), MAX_INTERRUPT_TICKS), "ok");
    }
}

/// A target the script dropped queues its cleanup, a job like any other: a returning callback fails nothing.
#[test]
fn a_finalization_registry_target_dropped_during_the_call_does_not_fail_it() {
    for e in ENTRIES {
        let by_refcount = "var reg = new FinalizationRegistry(function () {}); var t = {}; reg.register(t, 'held'); t = null;";
        want_ok("target dropped by refcount", &e.run(&e.sync(by_refcount), MAX_INTERRUPT_TICKS), "ok");
    }
}

/// A registered target the script dropped is collected during the call, as an unregistered one is: nothing holds it for the call.
#[test]
fn a_registered_target_the_script_dropped_is_collected_and_fails_nothing() {
    let churn = "for (var k = 0; k < 2000; k++) { var a = {}; a.self = a; }";
    let target = "var reg = new FinalizationRegistry(function () {}); var w; (function () { var t = {}; w = new WeakRef(t); reg.register(t, 'held'); })();";
    want_ok("registered", &super::promise_jobs_tests::run(&format!("function invoke(i) {{ {target} {churn} return String(w.deref() === undefined); }}"), MAX_INTERRUPT_TICKS, false), "true");
}

/// A registry whose targets are all still alive when the call returns has queued nothing.
#[test]
fn a_registry_with_live_targets_queues_nothing_and_succeeds() {
    for e in ENTRIES {
        let live = format!("var reg = new FinalizationRegistry({SPIN}); var t = {{}}; reg.register(t, 'held'); globalThis.t = t;");
        want_ok("live registered target", &e.run(&e.sync(&live), SPIN_TICKS), "ok");
        let off = format!("var reg = new FinalizationRegistry({SPIN}); var t = {{}}, tok = {{}}; reg.register(t, 'held', tok); reg.unregister(tok); t = null;");
        want_ok("unregistered target", &e.run(&e.sync(&off), SPIN_TICKS), "ok");
    }
}

/// A registry alongside a queued continuation: the continuation still runs.
#[test]
fn a_finalization_registry_does_not_hide_a_queued_continuation() {
    for e in ENTRIES {
        let script = e.sync(&format!("var reg = new FinalizationRegistry(function () {{}}); var t = {{}}; reg.register(t, 1); t = null; Promise.resolve().then({SPIN});"));
        want_err("registry plus then", &e.run(&script, SPIN_TICKS), "cpu-budget");
    }
}

#[test]
fn an_uncaught_trip_in_a_call_that_queued_work_keeps_cpu_budget() {
    for e in ENTRIES {
        want_err(e.name(), &e.run(&e.sync("Promise.resolve().then(function () {}); while (true) {}"), SPIN_TICKS), "cpu-budget");
    }
}

// A Promise executor swallows the tick-cap trip, so the entry returns normally with the trip flag set and a job queued;
// the trip wins, and the queued job never starts. The overflow and heap-refusal cells end in an error on this engine
// (it stops the script at the overflow or refusal), so they pin that the stop keeps its own code.

#[test]
fn a_swallowed_trip_in_a_call_that_queued_work_is_still_cpu_budget() {
    for e in ENTRIES {
        let script = e.sync(&format!("Promise.resolve().then({SPIN}); new Promise(function () {{ while (true) {{}} }});"));
        want_err(e.name(), &e.run(&script, SPIN_TICKS), "cpu-budget");
    }
}

#[test]
fn an_overflow_in_a_call_that_queued_work_keeps_the_stack_limit() {
    for e in ENTRIES {
        let script = e.sync(&format!("Promise.resolve().then({SPIN}); function r() {{ new Promise(r); }} r();"));
        Stop::Overflow.check(e.name(), &e.run(&script, MAX_INTERRUPT_TICKS));
    }
}

#[test]
fn a_heap_refusal_in_a_call_that_queued_work_keeps_memory_limit() {
    for e in ENTRIES {
        let script = e.sync(&format!("Promise.resolve().then({SPIN}); new Promise(function () {{ new ArrayBuffer(64 * 1048576); }});"));
        Stop::Refuse.check(e.name(), &e.run(&script, MAX_INTERRUPT_TICKS));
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
