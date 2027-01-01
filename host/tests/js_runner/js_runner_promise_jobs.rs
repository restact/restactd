//! Queued promise work runs inside the call, with every host import recorded (ADR-0024, restactd#2111). The real runner under wasmtime
//! with recording stubs for each import: a job's write, log or response setter must reach the host; a call that threw, a job after a
//! job that threw, and every job after a stop (trip, stack overflow, heap refusal) must not. Each stop cell has a control that swaps the
//! stop for a plain throw or no-op and must reach its marker, so a script that never gets there cannot pass vacuously. A `DENY` value
//! makes the `set` stub answer `forbidden`, for the cells on a host error's code. Skipped when the runner is not built, a panic under
//! RESTACT_REQUIRE_JS=1.
use std::path::PathBuf;
use std::sync::OnceLock;
use wasmtime::component::{Component, Linker, Val};
use wasmtime::{Config, Engine, Store};
use wasmtime_wasi::{ResourceTable, WasiCtx, WasiCtxView, WasiView};

use crate::js_runner_support;
use js_runner_support::pinned_wasi;

const FUEL: u64 = 3_000_000_000;
const INVOKE: u8 = 1;
const HTTP: u8 = 3;

struct St {
    wasi: WasiCtx,
    table: ResourceTable,
    calls: Vec<String>,
}
impl WasiView for St {
    fn ctx(&mut self) -> WasiCtxView<'_> {
        WasiCtxView { ctx: &mut self.wasi, table: &mut self.table }
    }
}

struct Shared {
    engine: Engine,
    component: Component,
}

fn shared() -> Option<&'static Shared> {
    static S: OnceLock<Option<Shared>> = OnceLock::new();
    S.get_or_init(|| {
        let p = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm");
        let wasm = match std::fs::read(&p) {
            Ok(b) => b,
            Err(_) if std::env::var("RESTACT_REQUIRE_JS").as_deref() != Ok("1") => {
                eprintln!("skipping: js runner not built at {}", p.display());
                return None;
            }
            Err(e) => panic!("RESTACT_REQUIRE_JS=1 but js_runner.wasm unavailable: {e}"),
        };
        let mut cfg = Config::new();
        // nextest runs each test in its own process, so a parallel compile per process oversubscribes the CPUs (#1967).
        cfg.parallel_compilation(false);
        cfg.consume_fuel(true);
        let engine = Engine::new(&cfg).unwrap();
        let component = Component::new(&engine, &wasm).unwrap();
        Some(Shared { engine, component })
    })
    .as_ref()
}

fn ok_unit() -> Val {
    Val::Result(Ok(None))
}

fn err_record(code: &str) -> Val {
    Val::Result(Err(Some(Box::new(Val::Record(vec![
        ("code".into(), Val::String(code.into())),
        ("message".into(), Val::String("stub".into())),
    ])))))
}

struct Ran {
    answer: String,
    calls: Vec<String>,
}

/// One call of "script" in frame mode "mode" under a tick cap. Every import the runner can make is a stub that records its
/// name and arguments.
fn run(sh: &Shared, script: &str, ticks: Option<u32>, mode: u8) -> Ran {
    run_with_heap(sh, script, ticks, mode, None)
}

/// "heap" is the frame's own cap (it only lowers the runner's), so a sweep of it moves the heap level at which an
/// allocation is refused.
fn run_with_heap(sh: &Shared, script: &str, ticks: Option<u32>, mode: u8, heap: Option<u32>) -> Ran {
    let mut linker = Linker::<St>::new(&sh.engine);
    wasmtime_wasi::p2::add_to_linker_sync(&mut linker).unwrap();
    let mut host = linker.instance("rest-act:plugin/host@0.1.0").unwrap();
    host.func_new("log", |mut c, _ty, args, _res| {
        c.data_mut().calls.push(format!("log {:?}", args.last()));
        Ok(())
    })
    .unwrap();
    let mut obj = linker.instance("rest-act:plugin/object@0.1.0").unwrap();
    for name in ["set", "set-at", "set-at-if", "remove", "remove-at", "set-subject", "set-subject-at"] {
        obj.func_new(name, move |mut c, _ty, args, res| {
            let line = format!("{name} {args:?}");
            res[0] = if line.contains("DENY") { err_record("forbidden") } else { ok_unit() };
            c.data_mut().calls.push(line);
            Ok(())
        })
        .unwrap();
    }
    for name in ["get", "get-at"] {
        obj.func_new(name, move |mut c, _ty, args, res| {
            c.data_mut().calls.push(format!("{name} {args:?}"));
            res[0] = Val::Option(None);
            Ok(())
        })
        .unwrap();
    }
    obj.func_new("query", |mut c, _ty, args, res| {
        c.data_mut().calls.push(format!("query {args:?}"));
        res[0] = Val::Record(vec![("objects".into(), Val::List(vec![])), ("cursor".into(), Val::Option(None))]);
        Ok(())
    })
    .unwrap();
    let mut llm = linker.instance("rest-act:plugin/llm@0.1.0").unwrap();
    llm.func_new("complete", |mut c, _ty, args, res| {
        c.data_mut().calls.push(format!("llm {args:?}"));
        res[0] = err_record("invalid-input");
        Ok(())
    })
    .unwrap();
    let mut event = linker.instance("rest-act:plugin/event@0.1.0").unwrap();
    for name in ["publish", "publish-ephemeral"] {
        event
            .func_new(name, move |mut c, _ty, args, res| {
                c.data_mut().calls.push(format!("{name} {args:?}"));
                res[0] = ok_unit();
                Ok(())
            })
            .unwrap();
    }
    let mut compose = linker.instance("rest-act:plugin/compose@0.1.0").unwrap();
    compose
        .func_new("invoke", |mut c, _ty, args, res| {
            c.data_mut().calls.push(format!("compose {args:?}"));
            res[0] = err_record("invalid-input");
            Ok(())
        })
        .unwrap();
    let mut identity = linker.instance("rest-act:plugin/identity@0.1.0").unwrap();
    identity
        .func_new("claim", |mut c, _ty, args, res| {
            c.data_mut().calls.push(format!("claim {args:?}"));
            res[0] = Val::Option(None);
            Ok(())
        })
        .unwrap();
    let mut resp = linker.instance("rest-act:plugin/response@0.1.0").unwrap();
    for name in ["set-status", "set-header", "set-content-type"] {
        resp.func_new(name, move |mut c, _ty, args, res| {
            c.data_mut().calls.push(format!("{name} {args:?}"));
            res[0] = ok_unit();
            Ok(())
        })
        .unwrap();
    }
    linker.define_unknown_imports_as_traps(&sh.component).unwrap();
    let mut wasi = pinned_wasi();
    if let Some(t) = ticks {
        wasi.env("RESTACT_JS_MAX_TICKS", t.to_string());
    }
    let st = St { wasi: wasi.build(), table: ResourceTable::new(), calls: Vec::new() };
    let mut store = Store::new(&sh.engine, st);
    store.set_fuel(FUEL).unwrap();
    let instance = linker.instantiate(&mut store, &sh.component).expect("instantiate runner");
    let invoke = instance.get_func(&mut store, "invoke").expect("runner exports invoke");
    let mut frame = vec![0x52, 0x41, if heap.is_some() { mode | 0x80 } else { mode }];
    if let Some(h) = heap {
        frame.extend_from_slice(&h.to_le_bytes());
    }
    frame.extend_from_slice(&(script.len() as u32).to_le_bytes());
    frame.extend_from_slice(script.as_bytes());
    let payload = Val::List(frame.into_iter().map(Val::U8).collect());
    let mut out = [Val::Bool(false)];
    let answer = match invoke.call(&mut store, &[payload], &mut out) {
        Ok(()) => format!("returned {:?}", out[0]),
        Err(e) => format!("trap {e:?}"),
    };
    Ran { answer, calls: store.into_data().calls }
}

fn bytes_of(r: &Ran) -> Option<String> {
    let rest = r.answer.strip_prefix("returned Result(Ok(Some(List([")?;
    let list = rest.split("])").next()?;
    let b: Vec<u8> = list.split(", ").filter_map(|t| t.strip_prefix("U8(")?.strip_suffix(')')?.parse().ok()).collect();
    Some(String::from_utf8_lossy(&b).into_owned())
}

fn answered(r: &Ran, body: &str) -> bool {
    bytes_of(r).as_deref() == Some(body)
}

fn code(r: &Ran, c: &str) -> bool {
    r.answer.contains("Err(") && r.answer.contains(&format!("String(\"{c}\")"))
}

fn called(r: &Ran, needle: &str) -> bool {
    r.calls.iter().any(|c| c.contains(needle))
}

fn hosted(script: &str) -> Option<Ran> {
    let sh = shared()?;
    Some(run(sh, script, None, INVOKE))
}

// ---- a job's effects land ---------------------------------------------------------------------------------------------------

fn a_then_continuations_host_calls_land_and_the_call_answers() {
    let Some(sh) = shared() else { return };
    let r = run(sh, "function invoke(i){ Promise.resolve().then(function(){ obj.set('k', 'then-write'); obj.setAt('p/q', 'k', 'then-at'); log('then-log'); }); return 'done'; }", None, INVOKE);
    assert!(answered(&r, "done"), "{:?}", r.answer);
    for m in ["then-write", "then-at", "then-log"] {
        assert!(called(&r, m), "a .then's {m} must reach the host: {:?}", r.calls);
    }
}

fn a_queue_microtasks_host_calls_land_in_queue_order() {
    let Some(sh) = shared() else { return };
    let r = run(sh, "function invoke(i){ obj.set('k', 'first'); queueMicrotask(function(){ obj.set('k', 'second'); }); Promise.resolve().then(function(){ obj.set('k', 'third'); }); obj.set('k', 'entry-end'); return 'done'; }", None, INVOKE);
    assert!(answered(&r, "done"), "{:?}", r.answer);
    let order: Vec<usize> = ["first", "entry-end", "second", "third"]
        .iter()
        .map(|m| r.calls.iter().position(|c| c.contains(m)).unwrap_or(usize::MAX))
        .collect();
    assert!(
        order.iter().all(|p| *p != usize::MAX) && order.windows(2).all(|w| w[0] < w[1]),
        "the entry's writes, then the jobs in queue order: {:?}",
        r.calls
    );
}

fn an_async_invokes_writes_after_an_await_land_and_its_value_is_the_answer() {
    let Some(sh) = shared() else { return };
    let r = run(sh, "async function invoke(i){ obj.set('k', 'before'); await null; obj.set('k', 'after-await'); await Promise.resolve(); log('after-two'); return 'ain'; }", None, INVOKE);
    assert!(answered(&r, "ain"), "{:?}", r.answer);
    assert!(called(&r, "before") && called(&r, "after-await") && called(&r, "after-two"), "{:?}", r.calls);
}

fn an_async_handle_sets_its_response_after_an_await() {
    let Some(sh) = shared() else { return };
    let r =
        run(sh, "async function handle(i){ await null; response.setStatus(201); return { body: 'hb' }; }", None, HTTP);
    assert!(answered(&r, "hb"), "{:?}", r.answer);
    assert!(called(&r, "U16(201)"), "the status set after the await must reach the host: {:?}", r.calls);
    let r = run(sh, "function handle(i){ Promise.resolve().then(function(){ obj.set('k', 'handle-job'); }); return { body: 'x' }; }", None, HTTP);
    assert!(answered(&r, "x") && called(&r, "handle-job"), "{:?} {:?}", r.answer, r.calls);
}

fn an_async_handle_with_a_bad_status_sets_no_response() {
    let Some(sh) = shared() else { return };
    let r = run(
        sh,
        "async function handle(i){ await null; return { status: 99999, headers: { 'x-a': 'after-await' } }; }",
        None,
        HTTP,
    );
    assert!(r.answer.contains("invalid-verb-response"), "{:?}", r.answer);
    assert!(
        !called(&r, "after-await") && !called(&r, "U16(99999)"),
        "a bad return is checked before it is set: {:?}",
        r.calls
    );
}

fn a_finalization_registry_cleanup_reaches_the_host() {
    let Some(sh) = shared() else { return };
    let r = run(sh, "function invoke(i){ var reg = new FinalizationRegistry(function(h){ obj.set('k', 'cleanup-' + h); }); var t = {}; reg.register(t, 'held'); t = null; return 'done'; }", None, INVOKE);
    assert!(answered(&r, "done") && called(&r, "cleanup-held"), "{:?} {:?}", r.answer, r.calls);
}

// ---- no drain after a throw; a job that throws ends the drain --------------------------------------------------------------

fn a_throw_from_the_entry_runs_no_queued_job() {
    let Some(sh) = shared() else { return };
    let script = |end: &str| {
        format!("function invoke(i){{ obj.set('k', 'pre'); Promise.resolve().then(function(){{ obj.set('k', 'late-then'); }}); queueMicrotask(function(){{ obj.set('k', 'late-micro'); }}); {end} }}")
    };
    let control = run(sh, &script("return 'done';"), None, INVOKE);
    assert!(
        called(&control, "late-then") && called(&control, "late-micro"),
        "control: the jobs must run when the entry returns: {:?}",
        control.calls
    );
    let r = run(sh, &script("throw new Error('boom-marker');"), None, INVOKE);
    assert!(code(&r, "script-error"), "{:?}", r.answer);
    assert!(
        called(&r, "pre") && !called(&r, "late-then") && !called(&r, "late-micro"),
        "the throw runs no job: {:?}",
        r.calls
    );
}

fn a_microtask_that_throws_ends_the_drain() {
    let Some(sh) = shared() else { return };
    let script = |first: &str| {
        format!("function invoke(i){{ queueMicrotask(function(){{ {first} }}); queueMicrotask(function(){{ obj.set('k', 'second-job'); }}); return 'done'; }}")
    };
    let control = run(sh, &script("log('first');"), None, INVOKE);
    assert!(called(&control, "second-job"), "control: {:?}", control.calls);
    let r = run(sh, &script("throw new Error('job-marker');"), None, INVOKE);
    assert!(code(&r, "script-error") && !called(&r, "second-job"), "{:?} {:?}", r.answer, r.calls);
}

// ---- a host error keeps its code through a job, a rejection and an async entry ---------------------------------------------------

fn a_host_error_keeps_its_code_when_it_surfaces_through_a_job() {
    let Some(sh) = shared() else { return };
    let cases = [
        ("async entry rejects", "async function invoke(i){ await null; obj.set('k', 'DENY'); }"),
        (
            "queueMicrotask throws it",
            "function invoke(i){ queueMicrotask(function(){ obj.set('k', 'DENY'); }); return 'x'; }",
        ),
        (
            "a caught error rejected again unhandled",
            "function invoke(i){ try { obj.set('k', 'DENY'); } catch (e) { Promise.reject(e); } return 'x'; }",
        ),
        (
            "a then handler throws it",
            "function invoke(i){ Promise.resolve().then(function(){ obj.set('k', 'DENY'); }); return 'x'; }",
        ),
        (
            "a returned rejected promise",
            "function invoke(i){ return Promise.resolve().then(function(){ obj.set('k', 'DENY'); }); }",
        ),
    ];
    for (what, s) in cases {
        let r = run(sh, s, None, INVOKE);
        assert!(code(&r, "forbidden"), "{what}: the host error keeps its code, got {:?}", r.answer);
    }
    // A host error the script replaced is an ordinary script error.
    let r = run(sh, "function invoke(i){ try { obj.set('k', 'DENY'); } catch (e) { Promise.reject(new Error('replaced')); } return 'x'; }", None, INVOKE);
    assert!(code(&r, "script-error") && !code(&r, "forbidden"), "{:?}", r.answer);
}

// ---- an unhandled rejection and a pending entry fail the call ------------------------------------------------------------------

fn an_unhandled_rejection_fails_the_call_but_its_jobs_effects_stay() {
    let Some(sh) = shared() else { return };
    let r = run(sh, "function invoke(i){ Promise.resolve().then(function(){ obj.set('k', 'ran'); Promise.reject(new Error('unh')); }); return 'done'; }", None, INVOKE);
    assert!(code(&r, "script-error") && called(&r, "ran"), "{:?} {:?}", r.answer, r.calls);
    let r = run(sh, "function invoke(i){ var p = Promise.reject(new Error('x')); queueMicrotask(function(){ p.catch(function(){}); obj.set('k', 'handled'); }); return 'done'; }", None, INVOKE);
    assert!(
        answered(&r, "done") && called(&r, "handled"),
        "a rejection handled before the queue empties is no failure: {:?} {:?}",
        r.answer,
        r.calls
    );
}

fn an_entry_promise_that_never_settles_fails_with_one_message_and_keeps_its_earlier_effects() {
    let Some(sh) = shared() else { return };
    let a = run(
        sh,
        "async function invoke(i){ obj.set('k', 'before-wait'); await new Promise(function(){}); log('unreachable'); }",
        None,
        INVOKE,
    );
    let b =
        run(sh, "function invoke(i){ obj.set('k', 'before-wait'); return new Promise(function(){}); }", None, INVOKE);
    assert!(code(&a, "script-error") && code(&b, "script-error"), "{:?} {:?}", a.answer, b.answer);
    assert!(called(&a, "before-wait") && !called(&a, "unreachable"), "{:?}", a.calls);
    assert_eq!(a.answer, b.answer, "the never-settled message is fixed");
    assert!(!a.answer.contains("queued promise work"), "the refusal sentence is not the answer: {:?}", a.answer);
}

// ---- stops inside jobs: no host call after the stop -----------------------------------------------------------------------------

#[derive(Clone, Copy, Debug)]
enum Stop {
    Trip,
    Overflow,
    Refuse,
}
const STOPS: [Stop; 3] = [Stop::Trip, Stop::Overflow, Stop::Refuse];

impl Stop {
    fn stmt(self) -> &'static str {
        match self {
            Stop::Trip => "for (;;) {}",
            Stop::Overflow => "(function r() { r(); })();",
            Stop::Refuse => "new ArrayBuffer(1073741824);",
        }
    }
    fn ticks(self) -> Option<u32> {
        matches!(self, Stop::Trip).then_some(20)
    }
    fn ended(self, r: &Ran) -> bool {
        r.answer.contains(if matches!(self, Stop::Trip) { "cpu-budget" } else { "memory-limit" })
    }
}

/// "template" holds {S}, the stop, and a marker call ("after-stop") that only script run after the stop can reach; "ctl" replaces {S} in the
/// control, which must reach the marker.
fn after_stop(name: &str, mode: u8, template: &str, ctl: &str) {
    let Some(sh) = shared() else { return };
    let c = run(sh, &template.replace("{S}", ctl), None, mode);
    assert!(called(&c, "after-stop"), "{name}: control: the marker was not reached ({:?}, {:?})", c.answer, c.calls);
    let mut bad = Vec::new();
    for stop in STOPS {
        let r = run(sh, &template.replace("{S}", stop.stmt()), stop.ticks(), mode);
        if !stop.ended(&r) || called(&r, "after-stop") {
            bad.push(format!(
                "{stop:?}: {} / {:?}",
                r.answer.chars().take(100).collect::<String>(),
                r.calls.iter().find(|c| c.contains("after-stop"))
            ));
        }
    }
    assert!(bad.is_empty(), "{name}: want the stop's code and no call after it:\n{}", bad.join("\n"));
}

macro_rules! after_stop_cases {
    ($($name:ident => $mode:expr, $ctl:expr, $tpl:expr;)*) => {$(
        fn $name() { after_stop(stringify!($name), $mode, $tpl, $ctl); }
    )*};
}

after_stop_cases! {
    a_later_then_does_not_run_after_a_stop_in_a_then => INVOKE, "log('c');",
        "function invoke(i){ Promise.resolve().then(function(){ {S} }); Promise.resolve().then(function(){ log('after-stop'); }); return 'x'; }";
    a_catch_does_not_see_a_stop_in_a_then => INVOKE, "throw new Error('c');",
        "function invoke(i){ Promise.resolve().then(function(){ {S} }).catch(function(){ log('after-stop'); }); return 'x'; }";
    a_later_microtask_does_not_run_after_a_stop_in_a_microtask => INVOKE, "log('c');",
        "function invoke(i){ queueMicrotask(function(){ {S} }); queueMicrotask(function(){ log('after-stop'); }); return 'x'; }";
    a_catch_clause_does_not_run_after_a_stop_in_an_async_entry => INVOKE, "throw new Error('c');",
        "async function invoke(i){ await null; try { {S} } catch (e) { log('after-stop'); } log('after-stop'); return 'x'; }";
    a_second_await_is_not_reached_after_a_stop_between_awaits => INVOKE, "log('c');",
        "async function invoke(i){ await null; {S} await null; log('after-stop'); return 'x'; }";
    a_handle_job_stop_runs_no_later_handle_job => HTTP, "log('c');",
        "function handle(i){ Promise.resolve().then(function(){ {S} }); Promise.resolve().then(function(){ log('after-stop'); }); return { body: 'x' }; }";
    an_async_handle_sets_no_response_after_a_stop => HTTP, "log('c');",
        "async function handle(i){ await null; {S} response.setHeader('x-a', 'after-stop'); return { body: 'x' }; }";
    a_getter_after_the_stop_in_a_job_is_not_read => INVOKE, "log('c');",
        "function invoke(i){ queueMicrotask(function(){ {S} }); queueMicrotask(function(){ obj.set('k', { toJSON: function(){ log('after-stop'); return 1; } }); }); return 'x'; }";
}

// A stop while the answer is read leaves the work that read queued unrun.
after_stop_cases! {
    a_job_queued_by_a_tojson_does_not_run_after_a_stop_in_it => INVOKE, "log('c');",
        "function invoke(i){ return { toJSON: function(){ queueMicrotask(function(){ log('after-stop'); }); {S} return 'x'; } }; }";
    a_job_queued_by_a_body_getter_does_not_run_after_a_stop_in_it => HTTP, "log('c');",
        "function handle(i){ return { get body(){ queueMicrotask(function(){ log('after-stop'); }); {S} return 'x'; } }; }";
}

/// What the read of the answer queued reaches the host before the call answers, with the bytes already read.
fn work_queued_while_the_answer_is_read_reaches_the_host() {
    let Some(sh) = shared() else { return };
    let r = run(sh, "function invoke(i){ return { toJSON: function(){ queueMicrotask(function(){ obj.set('k', 'read-job'); }); return 'x'; } }; }", None, INVOKE);
    assert!(answered(&r, "\"x\"") && called(&r, "read-job"), "{:?} {:?}", r.answer, r.calls);
    let r = run(sh, "function handle(i){ return { get body(){ Promise.resolve().then(function(){ obj.set('k', 'body-job'); }); return 'b'; } }; }", None, HTTP);
    assert!(answered(&r, "b") && called(&r, "body-job"), "{:?} {:?}", r.answer, r.calls);
}

/// Work the top level queued runs before the entry is called.
fn work_queued_at_the_top_level_reaches_the_host_before_the_entry() {
    let Some(sh) = shared() else { return };
    let r = run(sh, "Promise.resolve().then(function(){ obj.set('k', 'top-job'); }); function invoke(i){ log('entry'); return 'done'; }", None, INVOKE);
    assert!(answered(&r, "done"), "{:?}", r.answer);
    let at = |m: &str| r.calls.iter().position(|c| c.contains(m));
    assert!(at("top-job").is_some() && at("top-job") < at("entry"), "the top-level job runs first: {:?}", r.calls);
}

/// The import called from a job is gated like one called from the entry frame: every write function, every effect.
fn each_host_import_called_after_a_stop_in_a_job_is_refused() {
    let imports = [
        "obj.set('k', 'after-stop');",
        "obj.setAt('p/q', 'k', 'after-stop');",
        "obj.setAtIf('p/q', 'k', 'after-stop');",
        "publish('t', 'after-stop', '1');",
        "publishEphemeral('t', 'after-stop', '1');",
        "log('after-stop');",
        "try { compose('v:after-stop', '1'); } catch (e) {}",
        "try { llm.complete({ connector: 'c', messages: [{ role: 'user', content: 'after-stop' }] }); } catch (e) {}",
    ];
    for imp in imports {
        let tpl = format!("function invoke(i){{ Promise.resolve().then(function(){{ try {{ {{S}} }} catch (e) {{}} {imp} }}); return 'x'; }}");
        after_stop(imp, INVOKE, &tpl, "throw 1;");
    }
}

/// A refusal in a .then that then calls setAt: the memory-limit answer, no setAt (restactd#2111).
fn a_refusal_in_a_then_that_goes_on_to_set_at_makes_no_call() {
    let Some(sh) = shared() else { return };
    let r = run(sh, "function invoke(i){ Promise.resolve().then(function(){ try { new ArrayBuffer(1073741824); } catch (e) {} obj.setAt('p/q', 'k', 'after-refusal'); }); return 'x'; }", None, INVOKE);
    assert!(r.answer.contains("memory-limit") && !called(&r, "after-refusal"), "{:?} {:?}", r.answer, r.calls);
}

/// A job ping-pong ends cpu-budget through the host's own tick cap, as a returned answer and not a trap, and the writes it made before the
/// trip are the ones recorded.
fn a_job_ping_pong_ends_cpu_budget_not_a_trap() {
    let Some(sh) = shared() else { return };
    let r = run(sh, "var n = 0; function f(){ n++; if (n === 1) { obj.set('k', 'first-job'); } Promise.resolve().then(f); } function invoke(i){ f(); return 'x'; }", Some(20), INVOKE);
    assert!(r.answer.starts_with("returned") && r.answer.contains("cpu-budget"), "{:?}", r.answer);
    assert!(called(&r, "first-job"), "{:?}", r.calls);
}

/// Swallowed stop inside a job through the engine's own builtins: a poisoned then getter during an async generator resolution, then a write.
fn a_stop_inside_an_async_generator_resolution_in_a_job_makes_no_later_call() {
    let tpl = "function invoke(i){ queueMicrotask(function(){ Object.defineProperty(Object.prototype, 'then', { get: function(){ {S} }, configurable: true }); (async function*(){})().next(); obj.setAt('p/q', 'k', 'after-stop'); }); return 'x'; }";
    // The control's getter is harmless, so the write is reached.
    after_stop("async generator resolution in a job", INVOKE, tpl, "log('c');");
}

fn a_freed_registry_target_whose_cleanup_spins_ends_cpu_budget_with_no_later_call() {
    let Some(sh) = shared() else { return };
    let r = run(sh, "function invoke(i){ var reg = new FinalizationRegistry(function(){ for (;;) {} }); var t = {}; reg.register(t, 'held'); t = null; Promise.resolve().then(function(){ log('after-stop'); }); return 'x'; }", Some(20), INVOKE);
    assert!(r.answer.contains("cpu-budget") && !called(&r, "after-stop"), "{:?} {:?}", r.answer, r.calls);
}

/// A synchronous verb is unchanged: its answer and its calls.
fn a_synchronous_verb_is_unchanged() {
    let Some(r) = hosted("function invoke(i){ obj.set('k', 'sync'); return 'done'; }") else { return };
    assert!(answered(&r, "done") && called(&r, "sync"), "{:?} {:?}", r.answer, r.calls);
}

#[test]
fn js_runner_promise_jobs_batch_01() {
    batch!(
        a_then_continuations_host_calls_land_and_the_call_answers,
        a_queue_microtasks_host_calls_land_in_queue_order,
        an_async_invokes_writes_after_an_await_land_and_its_value_is_the_answer,
        an_async_handle_sets_its_response_after_an_await,
        an_async_handle_with_a_bad_status_sets_no_response,
        a_finalization_registry_cleanup_reaches_the_host,
        a_throw_from_the_entry_runs_no_queued_job,
        a_microtask_that_throws_ends_the_drain,
    );
}

#[test]
fn js_runner_promise_jobs_batch_02() {
    batch!(
        a_host_error_keeps_its_code_when_it_surfaces_through_a_job,
        an_unhandled_rejection_fails_the_call_but_its_jobs_effects_stay,
        an_entry_promise_that_never_settles_fails_with_one_message_and_keeps_its_earlier_effects,
        a_later_then_does_not_run_after_a_stop_in_a_then,
        a_catch_does_not_see_a_stop_in_a_then,
        a_later_microtask_does_not_run_after_a_stop_in_a_microtask,
        a_catch_clause_does_not_run_after_a_stop_in_an_async_entry,
        a_second_await_is_not_reached_after_a_stop_between_awaits,
    );
}

#[test]
fn js_runner_promise_jobs_batch_03() {
    batch!(
        a_handle_job_stop_runs_no_later_handle_job,
        an_async_handle_sets_no_response_after_a_stop,
        a_getter_after_the_stop_in_a_job_is_not_read,
        a_job_queued_by_a_tojson_does_not_run_after_a_stop_in_it,
        a_job_queued_by_a_body_getter_does_not_run_after_a_stop_in_it,
        work_queued_while_the_answer_is_read_reaches_the_host,
        work_queued_at_the_top_level_reaches_the_host_before_the_entry,
        each_host_import_called_after_a_stop_in_a_job_is_refused,
    );
}

#[test]
fn js_runner_promise_jobs_batch_04() {
    batch!(
        a_refusal_in_a_then_that_goes_on_to_set_at_makes_no_call,
        a_job_ping_pong_ends_cpu_budget_not_a_trap,
        a_stop_inside_an_async_generator_resolution_in_a_job_makes_no_later_call,
        a_freed_registry_target_whose_cleanup_spins_ends_cpu_budget_with_no_later_call,
        a_synchronous_verb_is_unchanged,
    );
}
