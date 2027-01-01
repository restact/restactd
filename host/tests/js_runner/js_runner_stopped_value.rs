//! No value computed after the engine stopped a call reaches a host import, the response status or the answer. The imports are
//! recording stubs, and every cell fails if a stub saw a value the script computed after the stop, or if the call did not end with
//! the stop's own code. Each cell has a control (no stop) that must see the same value, so a script that never reaches its import
//! cannot pass vacuously. The refusal cells use an allocation refusal the engine ignores (memory-limit), found at the heap edge; the
//! trip cells use a tick-cap trip raised while an async generator's request is resolved (every import, and the getters, Proxy trap
//! and header values a handle's return supplies). The real runner under wasmtime; skipped when it is not built, a panic under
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
            c.data_mut().calls.push(format!("{name} {args:?}"));
            res[0] = ok_unit();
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

fn entry(mode: u8) -> &'static str {
    if mode == HTTP {
        "handle"
    } else {
        "invoke"
    }
}

fn seen(calls: &[String], bad: &[&str]) -> Vec<String> {
    calls.iter().filter(|c| bad.iter().any(|b| c.contains(b))).cloned().collect()
}

/// One heap cap, and a closure count N: the script makes N closures and then the statement under test. The smallest N that
/// refuses puts the refusal at the last allocation of the call, which is inside the statement.
const EDGE_HEAP: u32 = 1024 * 1024;
const EDGE_MAX: u32 = 30000;

fn edge_script(mode: u8, closures: u32, stmt: &str) -> String {
    format!("var keep = new Array({EDGE_MAX}).fill(0); function {}(i){{ for (var k = 0; k < {closures}; k++) {{ keep[k] = function () {{}}; }} {stmt} }}", entry(mode))
}

fn refuses(r: &Ran) -> bool {
    r.answer.contains("memory-limit")
}

/// A refused allocation some opcode ignores (a closure's own prototype) leaves the callback running, and it returns a value
/// that says so: a function with no "prototype". The smallest closure count that refuses puts the refusal in the
/// statement's last closure, so the callback returns normally after it. That run and the next few must end memory-limit
/// with no stub call carrying a marker; the run one closure short has no refusal and does make the call, so the marker is
/// reachable.
fn refusal_value(name: &str, mode: u8, stmt: &str, bad: &[&str]) {
    let Some(sh) = shared() else { return };
    let go = |n: u32| run_with_heap(sh, &edge_script(mode, n, stmt), None, mode, Some(EDGE_HEAP));
    assert!(refuses(&go(EDGE_MAX)), "{name}: {EDGE_MAX} closures do not fill the heap");
    let (mut lo, mut hi) = (0u32, EDGE_MAX);
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        if refuses(&go(mid)) {
            hi = mid;
        } else {
            lo = mid + 1;
        }
    }
    let before = go(lo - 1);
    assert!(
        !refuses(&before) && !before.calls.is_empty(),
        "{name}: control: the call one closure short must finish and reach its import ({:?})",
        before.answer
    );
    let mut bad_runs = Vec::new();
    for n in lo..lo + 6 {
        let r = go(n);
        let hit = seen(&r.calls, bad);
        if !refuses(&r) || !hit.is_empty() {
            bad_runs.push(format!(
                "{n} closures: {} / {}",
                r.answer.chars().take(100).collect::<String>(),
                hit.first().map_or("no bad call", String::as_str)
            ));
        }
    }
    assert!(bad_runs.is_empty(), "{name}: want memory-limit and no call with {bad:?}:\n{}", bad_runs.join("\n"));
}

macro_rules! refusal_value_cases {
    ($($name:ident => $mode:expr, $stmt:expr, $bad:expr;)*) => {$(
        fn $name() { refusal_value(stringify!($name), $mode, $stmt, $bad); }
    )*};
}

refusal_value_cases! {
    set_at_to_json_after_an_ignored_refusal => INVOKE, "obj.setAt('p/q', 'k', { toJSON() { var f = function () {}; return ['ok', 'REFUSED'][+!('prototype' in f)]; } });", &["REFUSED"];
    set_to_json_after_an_ignored_refusal => INVOKE, "obj.set('k', { toJSON() { var f = function () {}; return ['ok', 'REFUSED'][+!('prototype' in f)]; } });", &["REFUSED"];
    query_prefix_after_an_ignored_refusal => INVOKE, "obj.query({ get prefix() { var f = function () {}; return ['ok/', 'REFUSED/'][+!('prototype' in f)]; } });", &["REFUSED"];
    llm_content_after_an_ignored_refusal => INVOKE, "try { llm.complete({ connector: 'c', messages: [{ role: 'user', get content() { var f = function () {}; return ['ok', 'REFUSED'][+!('prototype' in f)]; } }] }); } catch (e) {}", &["REFUSED"];
    http_status_after_an_ignored_refusal => HTTP, "var f = function () {}; return { status: 200 + 218 * !('prototype' in f) };", &["U16(418)"];
}

/// A tick-cap trip raised while an async generator's first request is resolved. "TRIP" in a statement below is this text,
/// and the control run drops it.
const TRIP: &str = "Object.defineProperty(Object.prototype, 'then', { get() { while (true) { n++; } }, configurable: true }); (async function* () {})().next();";

/// Tick caps small enough that the trip lands in the statement under test whatever the runner's setup costs.
const TRIP_CAPS: std::ops::RangeInclusive<u32> = 1..=8;

fn trip_script(mode: u8, stmt: &str, trip: bool) -> String {
    format!("var n = 0; function {}(i){{ {} }}", entry(mode), stmt.replace("TRIP", if trip { TRIP } else { "" }))
}

/// "stmt" holds a TRIP and then a host call carrying a "bad" marker. After the trip no call may be made and the answer is
/// cpu-budget at every cap; the control, without the trip and with no cap, must make the call.
fn trip_value(name: &str, mode: u8, stmt: &str, bad: &[&str]) {
    let Some(sh) = shared() else { return };
    let c = run(sh, &trip_script(mode, stmt, false), None, mode);
    assert!(
        !seen(&c.calls, bad).is_empty(),
        "{name}: control: no stub call carried {bad:?} ({:?}, calls {:?})",
        c.answer,
        c.calls
    );
    let mut bad_runs = Vec::new();
    for ticks in TRIP_CAPS {
        let r = run(sh, &trip_script(mode, stmt, true), Some(ticks), mode);
        let hit = seen(&r.calls, bad);
        if !r.answer.contains("cpu-budget") || !hit.is_empty() {
            let short: String = r.answer.chars().take(120).collect();
            bad_runs.push(format!("cap {ticks}: {short} / {}", hit.first().map_or("no bad call", String::as_str)));
        }
    }
    assert!(bad_runs.is_empty(), "{name}: want cpu-budget and no call with {bad:?}:\n{}", bad_runs.join("\n"));
}

macro_rules! trip_value_cases {
    ($($name:ident => $mode:expr, $stmt:expr, $bad:expr;)*) => {$(
        fn $name() { trip_value(stringify!($name), $mode, $stmt, $bad); }
    )*};
}

trip_value_cases! {
    set_at_after_a_trip_in_the_resolve_path => INVOKE, "TRIP obj.setAt('p/q', 'k', 'after-trip-' + n); return 'done';", &["after-trip"];
    set_after_a_trip_in_the_resolve_path => INVOKE, "TRIP obj.set('k', 'after-trip-' + n); return 'done';", &["after-trip"];
    set_at_if_after_a_trip_in_the_resolve_path => INVOKE, "TRIP obj.setAtIf('p/q', 'k', 'after-trip-' + n); return 'done';", &["after-trip"];
    publish_after_a_trip_in_the_resolve_path => INVOKE, "TRIP publish('t', 'after-trip', '' + n); return 'done';", &["after-trip"];
    publish_ephemeral_after_a_trip_in_the_resolve_path => INVOKE, "TRIP publishEphemeral('t', 'after-trip', '' + n); return 'done';", &["after-trip"];
    compose_after_a_trip_in_the_resolve_path => INVOKE, "TRIP try { compose('v:after-trip', '' + n); } catch (e) {} return 'done';", &["after-trip"];
    llm_after_a_trip_in_the_resolve_path => INVOKE, "TRIP try { llm.complete({ connector: 'c', messages: [{ role: 'user', content: 'after-trip-' + n }] }); } catch (e) {} return 'done';", &["after-trip"];
    log_after_a_trip_in_the_resolve_path => INVOKE, "TRIP log('after-trip-' + n); return 'done';", &["after-trip"];
    set_status_after_a_trip_in_the_resolve_path => HTTP, "TRIP response.setStatus(418); return {};", &["U16(418)"];
    // A trip inside a getter the runner reads while it applies a handle's return.
    http_status_getter_after_a_trip_in_the_resolve_path => HTTP, "return { get status() { TRIP return 418; } };", &["U16(418)"];
    http_header_getter_after_a_trip_in_the_resolve_path => HTTP, "return { headers: { get 'x-a'() { TRIP return 'after-trip'; } } };", &["after-trip"];
    http_content_type_getter_after_a_trip_in_the_resolve_path => HTTP, "return { headers: { get 'content-type'() { TRIP return 'after-trip/x'; } } };", &["after-trip"];
    http_proxy_trap_after_a_trip_in_the_resolve_path => HTTP, "return new Proxy({ status: 1 }, { get() { TRIP return 418; } });", &["U16(418)"];
}

/// The same path with a refused allocation in place of the trip: the call ends memory-limit and no call follows.
fn a_refusal_in_the_resolve_path_ends_memory_limit_with_no_host_call() {
    let Some(sh) = shared() else { return };
    let script = |with_then: bool| {
        let lines = if with_then {
            "Object.defineProperty(Object.prototype, 'then', { get() { new ArrayBuffer(1073741824); }, configurable: true }); (async function* () {})().next();"
        } else {
            ""
        };
        format!("function invoke(i){{ {lines} obj.setAt('p/q', 'k', 'after-refusal'); return 'done'; }}")
    };
    let c = run(sh, &script(false), None, INVOKE);
    assert!(!seen(&c.calls, &["after-refusal"]).is_empty(), "control: the call was not made ({:?})", c.answer);
    let r = run(sh, &script(true), None, INVOKE);
    assert!(
        refuses(&r) && seen(&r.calls, &["after-refusal"]).is_empty(),
        "want memory-limit and no call: {} / {:?}",
        r.answer.chars().take(120).collect::<String>(),
        r.calls
    );
}

/// A refusal inside a getter the runner reads while it applies a handle's return: the closure loop sits in the getter, so the
/// refused closure is the getter's last allocation and the getter returns normally after it.
fn refusal_inside(name: &str, stmt: &str, bad: &[&str]) {
    let Some(sh) = shared() else { return };
    let source = |closures: u32| {
        let body = format!("for (var k = 0; k < {closures}; k++) {{ keep[k] = function () {{}}; }} var f = function () {{}}; var R = +!('prototype' in f);");
        format!("var keep = new Array({EDGE_MAX}).fill(0); function handle(i){{ {} }}", stmt.replace("BODY", &body))
    };
    let go = |n: u32| run_with_heap(sh, &source(n), None, HTTP, Some(EDGE_HEAP));
    assert!(refuses(&go(EDGE_MAX)), "{name}: {EDGE_MAX} closures do not fill the heap");
    let (mut lo, mut hi) = (0u32, EDGE_MAX);
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        if refuses(&go(mid)) {
            hi = mid;
        } else {
            lo = mid + 1;
        }
    }
    let before = go(lo - 1);
    assert!(
        !refuses(&before) && !before.calls.is_empty(),
        "{name}: control: the call one closure short must finish and reach its import ({:?})",
        before.answer
    );
    let mut bad_runs = Vec::new();
    for n in lo..lo + 6 {
        let r = go(n);
        let hit = seen(&r.calls, bad);
        if !refuses(&r) || !hit.is_empty() {
            bad_runs.push(format!(
                "{n} closures: {} / {}",
                r.answer.chars().take(100).collect::<String>(),
                hit.first().map_or("no bad call", String::as_str)
            ));
        }
    }
    assert!(bad_runs.is_empty(), "{name}: want memory-limit and no call with {bad:?}:\n{}", bad_runs.join("\n"));
}

macro_rules! refusal_inside_cases {
    ($($name:ident => $stmt:expr, $bad:expr;)*) => {$(
        fn $name() { refusal_inside(stringify!($name), $stmt, $bad); }
    )*};
}

refusal_inside_cases! {
    http_status_getter_after_an_ignored_refusal_inside_it => "return { get status() { BODY return 200 + 218 * R; } };", &["U16(418)"];
    http_header_getter_after_an_ignored_refusal_inside_it => "return { headers: { get 'x-a'() { BODY return ['ok', 'REFUSED'][R]; } } };", &["REFUSED"];
    http_content_type_getter_after_an_ignored_refusal_inside_it => "return { headers: { get 'content-type'() { BODY return ['text/plain', 'REFUSED/x'][R]; } } };", &["REFUSED"];
    http_proxy_trap_after_an_ignored_refusal_inside_it => "return new Proxy({ status: 1 }, { get() { BODY return 200 + 218 * R; } });", &["U16(418)"];
}

#[test]
fn js_runner_stopped_value_batch_01() {
    batch!(
        set_at_to_json_after_an_ignored_refusal,
        set_to_json_after_an_ignored_refusal,
        query_prefix_after_an_ignored_refusal,
        llm_content_after_an_ignored_refusal,
        http_status_after_an_ignored_refusal,
        set_at_after_a_trip_in_the_resolve_path,
        set_after_a_trip_in_the_resolve_path,
        set_at_if_after_a_trip_in_the_resolve_path,
    );
}

#[test]
fn js_runner_stopped_value_batch_02() {
    batch!(
        publish_after_a_trip_in_the_resolve_path,
        publish_ephemeral_after_a_trip_in_the_resolve_path,
        compose_after_a_trip_in_the_resolve_path,
        llm_after_a_trip_in_the_resolve_path,
        log_after_a_trip_in_the_resolve_path,
        set_status_after_a_trip_in_the_resolve_path,
        http_status_getter_after_a_trip_in_the_resolve_path,
        http_header_getter_after_a_trip_in_the_resolve_path,
        http_content_type_getter_after_a_trip_in_the_resolve_path,
    );
}

#[test]
fn js_runner_stopped_value_batch_03() {
    batch!(
        http_proxy_trap_after_a_trip_in_the_resolve_path,
        a_refusal_in_the_resolve_path_ends_memory_limit_with_no_host_call,
        http_status_getter_after_an_ignored_refusal_inside_it,
        http_header_getter_after_an_ignored_refusal_inside_it,
        http_content_type_getter_after_an_ignored_refusal_inside_it,
        http_proxy_trap_after_an_ignored_refusal_inside_it,
    );
}
