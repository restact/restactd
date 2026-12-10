//! Native stack and interrupt bypasses in the engine, one cell per Telegram quickjs fork or quickjs-ng commit
//! that closes one (quickjs-ng/quickjs#1917, section C). A recursion the engine does not guard exhausts the native
//! stack and faults; an interpreter branch that never polls lets a script outrun the tick cap. Each cell runs the
//! script in a child process with core dumps off, so a fault or a hang is a named red assertion instead of a dead
//! harness.
//! A stack the engine refuses ends the call as `memory-limit` (ADR-0186); a recursion the fix makes
//! iterative returns its answer.

use super::refusal_backstop_tests::probe;
use super::{run_mode, MIN_SCRIPT_HEAP_BYTES, STACK_LIMIT_DETAIL};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// Room for the fork's 100000..300000-link chains: the cells test the stack, not the heap cap.
pub(crate) const BIG_HEAP: usize = 1 << 30;
/// A child that has not answered by now never polled the interrupt handler.
const HANG_AFTER: Duration = Duration::from_secs(8);

/// A red cell dies by SIGABRT or SIGSEGV; `ulimit -c 0` stops the core file but systemd-coredump still logs the crash, so the
/// child makes itself non-dumpable.
#[cfg(target_os = "linux")]
pub(crate) fn no_core_record() {
    extern "C" {
        fn prctl(option: std::ffi::c_int, ...) -> std::ffi::c_int;
    }
    const PR_SET_DUMPABLE: std::ffi::c_int = 4;
    // SAFETY: PR_SET_DUMPABLE takes one integer argument; the others are ignored and passed as zero.
    unsafe {
        prctl(PR_SET_DUMPABLE, 0 as std::ffi::c_ulong, 0 as std::ffi::c_ulong, 0 as std::ffi::c_ulong, 0 as std::ffi::c_ulong);
    }
}

#[cfg(not(target_os = "linux"))]
pub(crate) fn no_core_record() {}

/// Child half: runs `SI_SCRIPT` under the heap and tick cap in the environment and prints the answer on a marked line.
#[test]
#[ignore]
fn si_child() {
    let Ok(script) = std::env::var("SI_SCRIPT") else { return };
    no_core_record();
    let heap: usize = std::env::var("SI_HEAP").ok().and_then(|h| h.parse().ok()).unwrap_or(MIN_SCRIPT_HEAP_BYTES);
    let ticks: u32 = std::env::var("SI_TICKS").ok().and_then(|t| t.parse().ok()).unwrap_or(super::MAX_INTERRUPT_TICKS);
    if std::env::var("SI_JOBS").is_ok() {
        println!("SI_RESULT={}", run_jobs(&script, heap, ticks));
        return;
    }
    let _probe = super::EngineProbe::enter();
    let out = match run_mode(script.as_bytes(), b"", ticks, heap, false) {
        Ok(b) => format!("ok:{}", String::from_utf8_lossy(&b)),
        Err(e) => format!("error:{}:{}", e.code, e.message),
    };
    println!("SI_RESULT={out}");
}

/// Runs `script` at the top level, then drains the promise job queue the way an embedder does (the runner never does):
/// `jobs-error` when a job ends with an exception, `jobs-done` when the queue empties; `tripped` is the tick cap's flag.
fn run_jobs(script: &str, heap: usize, ticks: u32) -> String {
    let (rt, tripped, _refused) = match super::new_runtime(ticks, heap) {
        Ok(r) => r,
        Err(e) => return format!("error:{}:{}", e.code, e.message),
    };
    let ctx = rquickjs::Context::full(&rt).unwrap();
    let _engine = super::EngineGuard::new(&ctx);
    ctx.with(|c| {
        let _ = super::install_test_absorber(&c);
    });
    if ctx.with(|c| c.eval::<(), _>(script.to_string()).is_err()) {
        return "eval-error".to_string();
    }
    match ctx.with(|c| c.drain_jobs().is_ok()) {
        true => {
            let marker: String = ctx.with(|c| c.eval("typeof __marker === 'undefined' ? '' : String(__marker)").unwrap_or_default());
            let marker = if marker.is_empty() { String::new() } else { format!(" marker={marker}") };
            format!("jobs-done tripped={}{marker}", tripped.get())
        }
        false => format!("jobs-error tripped={}", tripped.get()),
    }
}

/// One call in a child process. `ok:<text>`, `error:<code>:<message>`, `crash:<status>` for a fault,
/// `exit:<code>` for a clean exit with no answer (the runner's backstop), or `hung`.
pub(crate) fn answer(script: &str, heap: usize, ticks: Option<u32>) -> String {
    answer_in(script, heap, ticks, false)
}

/// `answer`, with the job queue drained after the script when `jobs` (see `run_jobs`).
fn answer_in(script: &str, heap: usize, ticks: Option<u32>, jobs: bool) -> String {
    let mut cmd = Command::new("sh");
    cmd.args(["-c", "ulimit -c 0; exec \"$0\" --exact stack_interrupt_tests::si_child --ignored --nocapture"])
        .arg(std::env::current_exe().unwrap())
        .env("SI_SCRIPT", script)
        .env("SI_HEAP", heap.to_string())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    if let Some(t) = ticks {
        cmd.env("SI_TICKS", t.to_string());
    }
    if jobs {
        cmd.env("SI_JOBS", "1");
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
        std::thread::sleep(Duration::from_millis(50));
    };
    let mut text = String::new();
    std::io::Read::read_to_string(child.stdout.as_mut().unwrap(), &mut text).unwrap();
    match text.lines().find_map(|l| l.strip_prefix("SI_RESULT=")) {
        Some(a) => a.to_string(),
        None => match status.code() {
            Some(c) => format!("exit:{c}"),
            None => format!("crash:{status:?}"),
        },
    }
}

pub(crate) fn stack_limit_answer() -> String {
    format!("error:memory-limit:{STACK_LIMIT_DETAIL}")
}

/// Runs every `(name, script)` and panics with all the answers that differ from `want`, so one red run names each
/// variant that is still unguarded.
pub(crate) fn all_answer(cells: &[(&str, String)], heap: usize, ticks: Option<u32>, want: &dyn Fn(&str) -> bool, expected: &str) {
    let bad: Vec<String> = cells
        .iter()
        .filter_map(|(name, script)| {
            let a = answer(script, heap, ticks);
            (!want(&a)).then(|| format!("  {name}: {a}"))
        })
        .collect();
    assert!(bad.is_empty(), "expected {expected}:\n{}", bad.join("\n"));
}

/// 57f61a1: a chain of iterator helpers steps the one below it through the built-in iterator fast path, which
/// calls the native step without a stack check, so a long chain recursed until the native stack ended.
#[test]
fn c57f61a1_iterator_helper_chains_end_as_the_stack_limit() {
    let chain = |step: &str| {
        format!(
            "function invoke(i){{ var it = [1, 2].values(); for (var k = 0; k < 100000; k++) it = {step}; return String(it.next().done); }}"
        )
    };
    let wrap = "function invoke(i){ var it = [1, 2].values(); for (var k = 0; k < 100000; k++) { var next = it.next; \
        Object.setPrototypeOf(it, null); it.next = next; it = Iterator.from(it); } return String(it.next().done); }"
        .to_string();
    let cells = [
        ("map", chain("it.map(function (x) { return x; })")),
        ("filter", chain("it.filter(function (x) { return true; })")),
        ("take", chain("it.take(1)")),
        ("drop", chain("it.drop(0)")),
        ("flatMap", chain("it.flatMap(function (x) { return [x]; })")),
        ("Iterator.from wrapper", wrap),
    ];
    let limit = stack_limit_answer();
    all_answer(&cells, BIG_HEAP, None, &|a| a == limit, &limit);
}

/// Control for 57f61a1: a short chain steps to its end.
#[test]
fn c57f61a1_a_short_iterator_helper_chain_still_steps() {
    let script = "function invoke(i){ var it = [1, 2].values(); for (var k = 0; k < 100; k++) it = it.map(function (x) { return x; }); \
        return String(it.next().value) + String(it.next().value) + String(it.next().done); }";
    assert_eq!(answer(script, BIG_HEAP, None), "ok:12true");
}

/// a4727f8: `instanceof` through a chain of bound functions with no prototype (so no `Symbol.hasInstance` to call)
/// recurses once per link in the engine without a stack check.
#[test]
fn ca4727f8_instanceof_through_a_long_bound_chain_ends_as_the_stack_limit() {
    let script = "function invoke(i){ var bind = Function.prototype.bind; var f = function () {}; \
        for (var k = 0; k < 200000; k++) { f = bind.call(f); delete f.name; Object.setPrototypeOf(f, null); } \
        return String({} instanceof f); }";
    assert_eq!(answer(script, BIG_HEAP, None), stack_limit_answer());
}

/// Control for a4727f8: short chains answer, and the answer is right.
#[test]
fn ca4727f8_short_bound_chains_answer_instanceof() {
    let script = "function invoke(i){ var bind = Function.prototype.bind; function Base() {} \
        var bound = bind.call(Base); Object.setPrototypeOf(bound, null); bound = bind.call(bound); Object.setPrototypeOf(bound, null); \
        var f = function () {}; for (var k = 0; k < 100; k++) { f = bind.call(f); delete f.name; Object.setPrototypeOf(f, null); } \
        return [new Base() instanceof bound, {} instanceof bound, {} instanceof f, 1 instanceof f].join(); }";
    assert_eq!(answer(script, BIG_HEAP, None), "ok:true,false,false,false");
}

/// 5dfe7c8: `Reflect.construct` with a `newTarget` that is a long chain of bound functions or proxies looks up its realm
/// recursively. The fix walks the chain in a loop, so a long chain answers instead of ending the call.
#[test]
fn c5dfe7c8_function_realm_of_a_long_chain_is_found_without_recursion() {
    let bound = |n: u32, proxied: bool| {
        format!(
            "function invoke(i){{ var bind = Function.prototype.bind; var f = function () {{}}; \
            for (var k = 0; k < {n}; k++) {{ f = bind.call({p}); delete f.name; }} \
            return String(Object.getPrototypeOf(Reflect.construct(Object, [], f)) === Object.prototype); }}",
            p = if proxied { "new Proxy(f, {})" } else { "f" }
        )
    };
    // A plain proxy chain is not a cell: reading `prototype` or `name` through one recurses in the proxy paths, which no patch here changes.
    // The proxy branch of the realm walk is reached through bound functions that wrap proxies.
    let cells = [("bound chain", bound(300000, false)), ("bound chain through proxies", bound(100000, true))];
    all_answer(&cells, BIG_HEAP, None, &|a| a == "ok:true", "ok:true");
}

/// Control for 5dfe7c8: short chains give the same answer, and a revoked proxy in the chain still throws a TypeError.
#[test]
fn c5dfe7c8_short_chains_and_a_revoked_proxy_in_the_chain() {
    let script = "function invoke(i){ var bind = Function.prototype.bind; var f = function () {}; \
        for (var k = 0; k < 3; k++) { f = bind.call(new Proxy(f, {})); delete f.name; } \
        var ok = Object.getPrototypeOf(Reflect.construct(Object, [], f)) === Object.prototype; \
        var r = Proxy.revocable(function () {}, {}); var through = bind.call(r.proxy); r.revoke(); \
        var err; try { Reflect.construct(Object, [], through); } catch (e) { err = e; } \
        return ok + ':' + (err instanceof TypeError); }";
    assert_eq!(answer(script, BIG_HEAP, None), "ok:true:true");
}

/// cfb7229: freeing a symbol that is the last reference to the next one, through a WeakMap value or a
/// FinalizationRegistry token, frees them all by recursion, once a link. The fix queues the weak records.
#[test]
fn ccfb7229_freeing_a_long_symbol_chain_does_not_overflow_the_stack() {
    let map = "function invoke(i){ var map = new WeakMap(); var first = Symbol('first'); var last = first; var middle; \
        for (var k = 0; k < 100000; k++) { var next = Symbol(); map.set(last, next); if (k == 50000) middle = new WeakRef(next); last = next; next = undefined; } \
        var held = typeof middle.deref(); last = undefined; first = undefined; return held + ':' + middle.deref(); }";
    let registry = "function invoke(i){ var registry = new FinalizationRegistry(function () {}); var first = Symbol('first'); var last = first; var middle; \
        for (var k = 0; k < 100000; k++) { var next = Symbol(); registry.register(last, undefined, next); if (k == 50000) middle = new WeakRef(next); last = next; next = undefined; } \
        var held = typeof middle.deref(); last = undefined; first = undefined; return held + ':' + middle.deref(); }";
    let cells = [("WeakMap value chain", map.to_string()), ("FinalizationRegistry token chain", registry.to_string())];
    all_answer(&cells, BIG_HEAP, None, &|a| a == "ok:symbol:undefined", "ok:symbol:undefined (the chain is released)");
}

/// cfb7229, the fork's `mixedRecords` control: a key that is a WeakMap key, a WeakSet member and a registry target at once, and
/// whose value is a WeakMap key and the registry's held value and token. The key's weak reference clears when the key goes,
/// and the held value survives for the cleanup callback.
#[test]
fn ccfb7229_mixed_weak_records_clear_the_key_and_keep_the_held_value() {
    let script = "function invoke(i){ var map = new WeakMap(); var set = new WeakSet(); var registry = new FinalizationRegistry(function () {}); \
        var key = Symbol('key'); var value = Symbol('value'); var ref = new WeakRef(key); var valueRef = new WeakRef(value); \
        map.set(key, value); map.set(value, {}); set.add(key); registry.register(key, value, value); \
        value = undefined; var before = typeof valueRef.deref(); key = undefined; \
        return before + ':' + ref.deref() + ':' + typeof valueRef.deref(); }";
    assert_eq!(answer(script, BIG_HEAP, None), "ok:symbol:undefined:symbol");
}

/// cfb7229: a registry's held values are kept for its cleanup callback while it lives, so a chain of them held by the runtime's
/// globals is freed when the runtime is, which runs past the call's answer.
#[test]
fn ccfb7229_a_symbol_chain_freed_with_the_runtime_does_not_overflow_the_stack() {
    let script = "function invoke(i){ var registry = new FinalizationRegistry(function () {}); var first = Symbol('first'); var last = first; \
        for (var k = 0; k < 100000; k++) { var next = Symbol(); registry.register(last, next); last = next; next = undefined; } \
        globalThis.keepFirst = first; globalThis.keepRegistry = registry; return 'built'; }";
    assert_eq!(answer(script, BIG_HEAP, None), "ok:built");
}

/// Control for cfb7229: a short chain frees and the weak references clear.
#[test]
fn ccfb7229_a_short_symbol_chain_is_released() {
    let script = "function invoke(i){ var map = new WeakMap(); var first = Symbol('first'); var last = first; var middle; \
        for (var k = 0; k < 100; k++) { var next = Symbol(); map.set(last, next); if (k == 50) middle = new WeakRef(next); last = next; next = undefined; } \
        last = undefined; first = undefined; return String(middle.deref()); }";
    assert_eq!(answer(script, BIG_HEAP, None), "ok:undefined");
}

/// Control for the deep cells above: each chain builds to the same depth and is dropped without the call that recurses,
/// so a red cell is the recursion and not the heap or the build.
#[test]
fn the_deep_chains_build_and_drop_without_the_recursing_call() {
    let cells = [
        (
            "iterator helper chain",
            "function invoke(i){ var it = [1, 2].values(); for (var k = 0; k < 100000; k++) it = it.map(function (x) { return x; }); return 'built'; }",
        ),
        (
            "bound chain",
            "function invoke(i){ var bind = Function.prototype.bind; var f = function () {}; \
             for (var k = 0; k < 300000; k++) { f = bind.call(f); delete f.name; } return 'built'; }",
        ),
        (
            "proxy chain",
            "function invoke(i){ var f = function () {}; for (var k = 0; k < 200000; k++) f = new Proxy(f, {}); return 'built'; }",
        ),
    ];
    let cells: Vec<(&str, String)> = cells.into_iter().map(|(n, s)| (n, s.to_string())).collect();
    all_answer(&cells, BIG_HEAP, None, &|a| a == "ok:built", "ok:built");
}

/// Tick cap for the interrupt cells: small, so a script that polls is stopped within a moment.
const TICKS: u32 = 3;

fn cpu_budget(a: &str) -> bool {
    a.starts_with("error:cpu-budget:")
}

/// A script runs as strict code, where `with` and an eval that declares variables in its caller do not exist; sloppy code
/// is reachable through the `Function` constructor, so a hostile script builds its loop there.
fn sloppy(body: &str) -> String {
    format!("function invoke(i){{ return new Function({body:?})(); }}")
}

/// 5fd1959: a taken `OP_with_*` branch (a `with` object, or a variable the direct eval declared) jumps without
/// polling the interrupt handler, so a loop whose only backward branch it is runs past the tick cap.
#[test]
fn c5fd1959_a_loop_on_a_with_branch_is_stopped_by_the_tick_cap() {
    let cells = [
        ("eval var store", sloppy("eval('for(;;) var x = 0;')")),
        ("eval var store, indexed", sloppy("var a = [{v:1}]; eval('var j = 0; for(;;) var x = a[j++ & 0].v;')")),
        ("eval var read", sloppy("eval('var x = 0; for(;;) x;')")),
        ("with store", sloppy("var o = { x: 0 }; with (o) { for(;;) x = 1; }")),
        ("with read", sloppy("var o = { x: 0 }; with (o) { for(;;) x; }")),
        ("with call", sloppy("var o = { f: function () {} }; with (o) { for(;;) f(); }")),
        ("with delete", sloppy("var o = { x: 0 }; with (o) { for(;;) delete x; }")),
    ];
    all_answer(&cells, MIN_SCRIPT_HEAP_BYTES, Some(TICKS), &|a| cpu_budget(a), "error:cpu-budget (the loop polls)");
}

/// Control for 5fd1959: the same shapes with a bounded loop finish with their answer under the cap, so the cells above
/// reach the branches they name.
#[test]
fn c5fd1959_bounded_loops_over_the_same_branches_finish() {
    let script = sloppy(
        "eval('for (var j = 0; j < 1000; j++) var x = j;'); var o = { y: 0 }; with (o) { for (var k = 0; k < 1000; k++) y = k; } return String(x + o.y);",
    );
    assert_eq!(answer(&script, MIN_SCRIPT_HEAP_BYTES, Some(TICKS)), "ok:1998");
}

/// Every place where QuickJS takes the pending error and turns it into a promise rejection, a `SuppressedError`, a `false` or
/// a kept earlier error (the sites of quickjs-ng#1776, quickjs-ng#1777 and quickjs-ng#1871). Each hands an
/// uncatchable error on (patches 0085 and 0104, ADR-0182). `{B}` is the body that throws; each group's comment names the C site its entries reach.
pub(crate) fn swallowing_paths() -> Vec<(&'static str, String)> {
    const POISONED: &str = "var p = Promise.resolve(1); Object.defineProperty(p, 'constructor', { get() { {B} } });";
    const THEN_POISONED: &str = "var p = Promise.resolve(1); Object.defineProperty(p, 'then', { get() { {B} } });";
    const AIP: &str = "var AIP = Object.getPrototypeOf(Object.getPrototypeOf((async function* () {}).prototype));";
    const RESOLVE_HOOK: &str = "Object.defineProperty(Object.prototype, 'then', { get() { {B} }, configurable: true });";
    vec![
        // js_promise_constructor, js_promise_try
        ("Promise constructor executor", "new Promise(function () { {B} });".into()),
        ("Promise.try", "Promise.try(function () { {B} });".into()),
        // js_promise_resolve: the capability's constructor
        ("Promise.resolve with a spinning constructor", "try { Promise.resolve.call(function () { {B} }, 1); } catch (e) {}".into()),
        // js_promise_resolve_function_call: the then getter of a resolution value
        ("resolve() of a thenable, then getter", "new Promise(function (r) { r({ get then() { {B} } }); });".into()),
        ("Promise.resolve of a thenable, then getter", "Promise.resolve({ get then() { {B} } });".into()),
        ("Promise.withResolvers resolve, then getter", "Promise.withResolvers().resolve({ get then() { {B} } });".into()),
        ("async return of a thenable, then getter", "(async function () { return { get then() { {B} } }; })();".into()),
        ("await of a thenable, then getter", "(async function () { await { get then() { {B} } }; })();".into()),
        ("for await over a sync value thenable", "(async function () { for await (var x of [{ get then() { {B} } }]) {} })();".into()),
        // js_promise_all, js_promise_race: iterator setup and step, C.resolve, and the fail_reject1 branch
        ("Promise.all iterator", "Promise.all({ [Symbol.iterator]() { {B} } });".into()),
        ("Promise.allSettled iterator", "Promise.allSettled({ [Symbol.iterator]() { {B} } });".into()),
        ("Promise.any iterator", "Promise.any({ [Symbol.iterator]() { {B} } });".into()),
        ("Promise.race iterator", "Promise.race({ [Symbol.iterator]() { {B} } });".into()),
        ("Promise.all iterator next", "Promise.all({ [Symbol.iterator]() { return { next() { {B} } }; } });".into()),
        ("Promise.race iterator next", "Promise.race({ [Symbol.iterator]() { return { next() { {B} } }; } });".into()),
        ("Promise.all element then getter", "Promise.all([{ get then() { {B} } }]);".into()),
        ("Promise.allSettled element then getter", "Promise.allSettled([{ get then() { {B} } }]);".into()),
        ("Promise.any element then getter", "Promise.any([{ get then() { {B} } }]);".into()),
        ("Promise.race element then getter", "Promise.race([{ get then() { {B} } }]);".into()),
        ("Promise.all resolve getter", "var C = function (ex) { return new Promise(ex); }; Object.defineProperty(C, 'resolve', { get() { {B} } }); Promise.all.call(C, [1]);".into()),
        ("Promise.all promise element, then getter", format!("{THEN_POISONED} Promise.all([p]);")),
        ("Promise.race promise element, then getter", format!("{THEN_POISONED} Promise.race([p]);")),
        ("Promise.all promise element, constructor getter", format!("{POISONED} Promise.all([p]);")),
        // js_async_generator_resume_next (patch 0085), js_async_generator_completed_return
        ("async generator body", "(async function* () { {B} })().next();".into()),
        ("async generator completed return, constructor getter", format!("{POISONED} (async function* () {{}})().return(p);")),
        // js_async_from_sync_iterator_next: the sync step and the wrap of its value
        ("for await over a sync iterator", "(async function () { for await (var x of { [Symbol.iterator]() { return { next() { {B} } }; } }) {} })();".into()),
        ("for await over a sync promise, constructor getter", format!("{POISONED} (async function () {{ for await (var x of [p]) {{}} }})();")),
        // js_async_iterator_proto_dispose
        ("AsyncIterator dispose, return()", format!("{AIP} AIP[Symbol.asyncDispose].call({{ return() {{ {{B}} }} }});")),
        ("AsyncIterator dispose, return getter", format!("{AIP} AIP[Symbol.asyncDispose].call({{ get return() {{ {{B}} }} }});")),
        // Array.fromAsync is bytecode: an async function's own handling
        ("Array.fromAsync sync iterator", "Array.fromAsync({ [Symbol.iterator]() { {B} } });".into()),
        ("Array.fromAsync async iterator", "Array.fromAsync({ [Symbol.asyncIterator]() { {B} } });".into()),
        // js_dispose_resources, js_disposable_stack_dispose, js_async_dispose_step: a SuppressedError or a rejection
        ("using disposal", "try { using x = { [Symbol.dispose]() { {B} } }; throw 1; } catch (e) {}".into()),
        ("DisposableStack.dispose", "try { var s = new DisposableStack(); s.defer(function () { {B} }); s.defer(function () { throw 1; }); s.dispose(); } catch (e) {}".into()),
        ("AsyncDisposableStack.disposeAsync", "var s = new AsyncDisposableStack(); s.defer(function () { {B} }); s.disposeAsync();".into()),
        ("await using disposal", "(async function () { await using x = { [Symbol.asyncDispose]() { {B} } }; })();".into()),
        // js_dynamic_import: the specifier conversion (the runner registers no module loader)
        ("import() specifier", "import({ toString() { {B} } });".into()),
        // JS_IteratorClose on a throw completion keeps the earlier error over the one from return()
        ("for-of close on throw, return()", "try { for (var x of { [Symbol.iterator]() { return { next() { return { done: false }; }, return() { {B} } }; } }) { throw 1; } } catch (e) {}".into()),
        ("Array.from close on throw, return()", "try { Array.from({ [Symbol.iterator]() { return { next() { return { done: false }; }, return() { {B} } }; } }, function () { throw 1; }); } catch (e) {}".into()),
        ("destructuring close on throw, return()", "try { var [a = (function () { throw 1; })()] = { [Symbol.iterator]() { return { next() { return { done: false }; }, return() { {B} } }; } }; } catch (e) {}".into()),
        // build_backtrace restores the original error over the one Error.prepareStackTrace raised
        ("Error.prepareStackTrace", "Error.prepareStackTrace = function () { {B} }; new Error('x').stack;".into()),
        // JS_SetPropertyValue for Reflect.defineProperty on a typed array: the conversion error becomes false
        ("Reflect.defineProperty on a typed array", "Reflect.defineProperty(new Uint8Array(1), 0, { value: { valueOf() { {B} } } });".into()),
        // js_async_generator_resolve_or_reject (the paths that resolve within the call)
        ("async generator resolution, end of the body", format!("{RESOLVE_HOOK} (async function* () {{}})().next(); delete Object.prototype.then;")),
        (
            "async generator resolution, finished generator",
            format!("var g = (async function* () {{}})(); g.next(); {RESOLVE_HOOK} g.next(); delete Object.prototype.then;"),
        ),
    ]
}

/// Runs each swallowing path with `{B}` replaced by `body`, wrapped by `wrap`, and fails naming every path whose answer
/// `want` rejects.
fn all_paths_answer(body: &str, wrap: &dyn Fn(&str) -> String, want: &dyn Fn(&str) -> bool, expected: &str) {
    let cells: Vec<(&str, String)> = swallowing_paths().into_iter().map(|(n, s)| (n, wrap(&s.replace("{B}", body)))).collect();
    all_answer(&cells, MIN_SCRIPT_HEAP_BYTES, Some(TICKS), want, expected);
}

/// A path entered again and again, each entry spinning until the interrupt: wherever the builtin swallows it the loop goes
/// on, and the call must still end as `cpu-budget`, not through the backstop.
#[test]
fn builtins_that_swallow_the_interrupt_still_end_the_call() {
    all_paths_answer("for (;;) {}", &|s| format!("function invoke(i) {{ for (;;) {{ {s} }} }}"), &|a| cpu_budget(a), "error:cpu-budget (no backstop)");
}

/// One swallowed trip, then the script answers: a tripped call is `cpu-budget` whatever it returns. A path whose body never
/// ran would answer `ok:escaped`, so this also shows each cell reaches its spin.
#[test]
fn an_answer_after_a_swallowed_interrupt_is_cpu_budget() {
    all_paths_answer("for (;;) {}", &|s| format!("function invoke(i) {{ {s} return 'escaped'; }}"), &cpu_budget, "cpu-budget");
}

/// A script that holds the swallowed interrupt (the `error` of a caught `SuppressedError`, the `false` of
/// `Reflect.defineProperty`) and returns it still ends `cpu-budget`.
#[test]
fn a_held_swallowed_interrupt_is_cpu_budget() {
    for script in [
        "function invoke(i) { try { using x = { [Symbol.dispose]() { for (;;) {} } }; throw 1; } catch (e) { return String(e.error); } }",
        "function invoke(i) { return String(Reflect.defineProperty(new Uint8Array(1), 0, { value: { valueOf() { for (;;) {} } } })); }",
    ] {
        let got = answer(script, MIN_SCRIPT_HEAP_BYTES, Some(TICKS));
        assert!(cpu_budget(&got), "want cpu-budget, got {got}\n  {script}");
    }
}

/// Control: with an ordinary error each body runs exactly once and the call answers, so every cell reaches its builtin.
#[test]
fn an_ordinary_error_on_each_swallowing_path_runs_its_body_once() {
    all_paths_answer(
        "ran++; throw new Error('x');",
        &|s| format!("var ran = 0; function invoke(i) {{ {s} return 'answered:' + ran; }}"),
        &|a| a == "ok:answered:1",
        "ok:answered:1",
    );
}

/// Patch 0085: an interrupt in an async-generator resume or a thenable job (the `finally` of an async generator's `return()`,
/// the `then` of a thenable that a `for await` awaits) comes out of the job, as it does for a plain `then` handler, and the
/// queue does not run on. The runner never runs jobs, so these cells drain the queue as an embedder does.
#[test]
fn an_interrupt_in_an_async_generator_resume_or_a_thenable_job_ends_the_job_queue() {
    let cells = [
        ("async generator return", "var g = (async function*(){ try { yield 1; } finally { for(;;){} } })(); g.next(); g.return(1);"),
        ("for await", "(async function(){ for await (var x of [{ then(){ for(;;){} } }]) {} })();"),
        ("await of a thenable", "(async function(){ await { then(){ for(;;){} } }; })();"),
        ("then handler (control)", "Promise.resolve().then(function(){ for(;;){} });"),
    ];
    let bad: Vec<String> = cells
        .iter()
        .map(|(name, s)| (name, answer_in(s, MIN_SCRIPT_HEAP_BYTES, Some(TICKS), true)))
        .filter(|(_, a)| a != "jobs-error tripped=true")
        .map(|(name, a)| format!("  {name}: {a}"))
        .collect();
    assert!(bad.is_empty(), "want jobs-error tripped=true\n{}", bad.join("\n"));
}

/// Patch 0085: an async generator that spins in its first run, from `next()`, ends the call as `cpu-budget` itself, not through
/// the runner's backstop after a promise was rejected with the interrupt for each spin.
#[test]
fn an_interrupt_in_an_async_generator_resume_ends_the_call_as_cpu_budget() {
    let script = "function invoke(i){ for(;;){ (async function*(){ for(;;){} })().next(); } }";
    let got = answer(script, MIN_SCRIPT_HEAP_BYTES, Some(TICKS));
    assert!(cpu_budget(&got), "want cpu-budget, got {got}");
}

/// Patch 0085, the thenable half alone: a thenable that `Promise.resolve` resolves with spins in its `then`, and the promise has
/// a catch handler. Rejecting the promise with the interrupt would hand it to the handler and the queue would empty; the job
/// must end with the interrupt instead. The cells above reach the same job but end in `jobs-error` either way.
#[test]
fn an_interrupt_in_a_thenable_job_is_not_a_rejection_a_catch_handler_sees() {
    let script = "Promise.resolve({ then(){ for(;;){} } }).catch(function(e){});";
    let got = answer_in(script, MIN_SCRIPT_HEAP_BYTES, Some(TICKS), true);
    assert_eq!(got, "jobs-error tripped=true");
}

/// 081d50c: a Unicode script class (`\p{sc=...}`, `\p{scx=...}`) whose result set cannot be allocated sent the
/// builder's failure path back to itself, so compiling the regexp near the heap cap never returned. The script fills
/// the heap with a fixed set of strings and compiles; the heap is swept just below the least size at which the compile completes, so the
/// refusal falls inside the builder for some size (a refusal ends the call, so the fill itself cannot be stopped at the cap).
/// Every call must answer: a compiled regexp, or the memory limit.
#[test]
fn c081d50c_a_script_class_compiled_at_the_heap_cap_never_hangs() {
    let fill = "var keep = []; for (var k = 0; k < 5000; k++) keep.push('x'.repeat(200) + k);";
    let mut compiled = 0;
    let mut refused = 0;
    for property in ["sc=Latin", "scx=Latin", "scx=Common"] {
        let filled = format!("function invoke(i){{ {fill} return 'filled'; }}");
        let (mut lo, mut hi) = (MIN_SCRIPT_HEAP_BYTES, 4 * MIN_SCRIPT_HEAP_BYTES);
        while hi - lo > 64 {
            let mid = lo + (hi - lo) / 2;
            if answer(&filled, mid, None) == "ok:filled" { hi = mid } else { lo = mid }
        }
        let script = format!(
            "function invoke(i){{ {fill} try {{ new RegExp('\\\\p{{{property}}}', 'u'); return 'compiled'; }} catch (e) {{ return 'caught'; }} }}"
        );
        let (mut lo2, mut hi2) = (hi, hi + 2 * MIN_SCRIPT_HEAP_BYTES);
        while hi2 - lo2 > 64 {
            let mid = lo2 + (hi2 - lo2) / 2;
            if answer(&script, mid, None) == "ok:compiled" { hi2 = mid } else { lo2 = mid }
        }
        for heap in (hi2.saturating_sub(24 * 1024)..hi2 + 1024).step_by(256) {
            let got = answer(&script, heap, None);
            assert_ne!(got, "hung", "\\p{{{property}}} at a heap of {heap}: the compile never returned");
            assert!(
                got == "ok:compiled" || got == "ok:caught" || got.starts_with("error:memory-limit:"),
                "\\p{{{property}}} at a heap of {heap}: {got}"
            );
            if got == "ok:compiled" {
                compiled += 1;
            } else {
                refused += 1;
            }
        }
    }
    assert!(compiled > 0 && refused > 0, "the sweep never crossed the heap cap inside a compile ({compiled} compiled, {refused} refused)");
}

/// Error.prepareStackTrace is script that runs while an error is built, and it is polled like any other: the tick cap's trip
/// lands inside it when the work charged for the backtrace used up the tick. The trip is uncatchable, so the error being built
/// is replaced by it and the call ends as `cpu-budget`, never through the backstop.
fn prepare_loop(body: &str) -> String {
    format!("function invoke(i){{ Error.prepareStackTrace = function (e, s) {{ return 'x'; }}; for (;;) {{ {body} }} }}")
}

#[test]
fn a_trip_inside_prepare_stack_trace_ends_the_call_as_cpu_budget() {
    let cells = [
        ("new Error", prepare_loop("new Error('x');")),
        ("throw and catch", prepare_loop("try { throw new Error('x'); } catch (e) {}")),
        ("a failing eval", prepare_loop("try { (0, eval)('}'); } catch (e) {}")),
        ("a trace sixty frames deep", "function f(n) { return n ? f(n - 1) : new Error('x').stack; } function invoke(i){ Error.prepareStackTrace = function (e, s) { return 'x'; }; for (;;) f(60); }".to_string()),
        ("captureStackTrace", prepare_loop("Error.captureStackTrace({});")),
        ("an engine error", prepare_loop("try { null.x; } catch (e) {}")),
    ];
    all_answer(&cells, MIN_SCRIPT_HEAP_BYTES, Some(TICKS), &|a| cpu_budget(a), "error:cpu-budget (the trip is kept)");
}

/// A hook that never returns is stopped by the trip raised inside it, in a loop so that a dropped trip shows as the backstop (a
/// tripped call answers `cpu-budget` whatever it returns).
#[test]
fn a_prepare_stack_trace_that_never_returns_ends_as_cpu_budget() {
    let cells = [
        ("new Error", "function invoke(i){ Error.prepareStackTrace = function () { for (;;) {} }; for (;;) new Error('x'); }"),
        ("throw", "function invoke(i){ Error.prepareStackTrace = function () { for (;;) {} }; for (;;) { try { throw new Error('x'); } catch (e) {} } }"),
        ("captureStackTrace", "function invoke(i){ Error.prepareStackTrace = function () { for (;;) {} }; for (;;) Error.captureStackTrace({}); }"),
        ("an engine error", "function invoke(i){ Error.prepareStackTrace = function () { for (;;) {} }; for (;;) { try { null.x; } catch (e) {} } }"),
    ];
    let cells: Vec<(&str, String)> = cells.into_iter().map(|(n, s)| (n, s.to_string())).collect();
    all_answer(&cells, MIN_SCRIPT_HEAP_BYTES, Some(TICKS), &|a| cpu_budget(a), "error:cpu-budget");
}

/// The same for the limit's own coercion, which also runs script while an error is built.
#[test]
fn a_stack_trace_limit_that_never_returns_ends_as_cpu_budget() {
    let cells = [
        ("new Error", "function invoke(i){ Error.stackTraceLimit = { valueOf() { for (;;) {} } }; for (;;) new Error('x'); }"),
        ("throw", "function invoke(i){ Error.stackTraceLimit = { valueOf() { for (;;) {} } }; for (;;) { try { throw new Error('x'); } catch (e) {} } }"),
        ("captureStackTrace", "function invoke(i){ Error.stackTraceLimit = { valueOf() { for (;;) {} } }; for (;;) Error.captureStackTrace({}); }"),
    ];
    let cells: Vec<(&str, String)> = cells.into_iter().map(|(n, s)| (n, s.to_string())).collect();
    all_answer(&cells, MIN_SCRIPT_HEAP_BYTES, Some(TICKS), &|a| cpu_budget(a), "error:cpu-budget");
}

/// Control: a hook that throws an ordinary error is still caught, and the error being built is the one the script sees.
#[test]
fn an_ordinary_error_from_prepare_stack_trace_stays_catchable() {
    let script = "function invoke(i){ Error.prepareStackTrace = function () { throw new RangeError('hook'); }; \
        try { throw new TypeError('own'); } catch (e) { return e.name + ':' + e.message; } }";
    assert_eq!(answer(script, MIN_SCRIPT_HEAP_BYTES, Some(TICKS)), "ok:TypeError:own");
}

/// Error.captureStackTrace installs the trace on its target with a define, and a Proxy target runs its defineProperty trap there:
/// the trip raised in the trap is kept too.
#[test]
fn a_trip_inside_a_capture_target_trap_ends_the_call_as_cpu_budget() {
    let script = "function invoke(i){ var p = new Proxy({}, { defineProperty() { for (;;) {} } }); for (;;) Error.captureStackTrace(p); }";
    let got = answer(script, MIN_SCRIPT_HEAP_BYTES, Some(TICKS));
    assert!(cpu_budget(&got), "want cpu-budget, got {got}");
}

/// A builtin that catches the error its callee raised must pass an uncatchable one on, not turn it into a rejection, a `false`
/// or a `SuppressedError`. Each site is entered in a loop whose callee does nothing, so the tick cap's trip lands inside the
/// builtin and not in a spinning body, and `k` extra native calls before the site move where in it the trip lands. A trip that
/// was swallowed shows as the runner's backstop (`exit:97`) instead of `cpu-budget`.
fn swallow_site_cells(sites: &[(&str, &str)], phases: &[usize]) -> Vec<(String, String)> {
    let mut cells = Vec::new();
    for (name, site) in sites {
        for k in phases {
            let pad = "Math.abs(0); ".repeat(*k);
            cells.push((format!("{name}, k={k}"), format!("function invoke(i) {{ for (;;) {{ {pad}{site} }} }}")));
        }
    }
    cells
}

fn all_swallow_cells(cells: &[(String, String)]) {
    let cells: Vec<(&str, String)> = cells.iter().map(|(n, s)| (n.as_str(), s.clone())).collect();
    // A loop of pending promises must reach the tick cap before it reaches the heap cap.
    all_answer(&cells, 1 << 26, Some(TICKS), &|a| cpu_budget(a), "error:cpu-budget (no backstop)");
}

/// The sites the review named, at sixteen phases each.
#[test]
fn a_trip_inside_a_promise_or_typed_array_builtin_ends_the_call_as_cpu_budget() {
    let sites = [
        ("Promise.all", "Promise.all([]);"),
        ("Promise.allSettled", "Promise.allSettled([]);"),
        ("Promise.any", "Promise.any([]);"),
        ("Promise.race", "Promise.race([]);"),
        ("Promise.try", "Promise.try(function () {});"),
        ("new Promise", "new Promise(function () {});"),
        ("for await over a sync iterable", "(async function () { for await (var x of [1]) {} })();"),
        (
            "Reflect.defineProperty on a Float64Array",
            "Reflect.defineProperty(new Float64Array(1), 0, { value: { valueOf() { return 1; } } });",
        ),
    ];
    let phases: Vec<usize> = (0..16).collect();
    all_swallow_cells(&swallow_site_cells(&sites, &phases));
}

/// The other builtins that caught an error and went on.
#[test]
fn a_trip_inside_a_disposal_close_or_import_builtin_ends_the_call_as_cpu_budget() {
    let aip = "Object.getPrototypeOf(Object.getPrototypeOf((async function* () {}).prototype))";
    let async_dispose = format!("{aip}[Symbol.asyncDispose].call({{ return() {{}} }});");
    let sites = [
        ("Promise.resolve of a thenable", "Promise.resolve({ get then() { return 1; } });"),
        ("using, after a throw", "try { using x = { [Symbol.dispose]() {} }; throw 1; } catch (e) {}"),
        (
            "DisposableStack, after a throw",
            "var s = new DisposableStack(); s.defer(function () {}); s.defer(function () { throw 1; }); try { s.dispose(); } catch (e) {}",
        ),
        ("AsyncDisposableStack", "var s = new AsyncDisposableStack(); s.defer(function () {}); s.disposeAsync();"),
        ("AsyncIterator dispose", async_dispose.as_str()),
        (
            "for-of close on throw",
            "try { for (var x of { [Symbol.iterator]() { return { next() { return { done: false }; }, return() {} }; } }) { throw 1; } } catch (e) {}",
        ),
        (
            "Array.from close on throw",
            "try { Array.from({ [Symbol.iterator]() { return { next() { return { done: false }; }, return() {} }; } }, function () { throw 1; }); } catch (e) {}",
        ),
        (
            "destructuring close on throw",
            "try { var [a = (function () { throw 1; })()] = { [Symbol.iterator]() { return { next() { return { done: false }; }, return() {} }; } }; } catch (e) {}",
        ),
        ("import() specifier", "import({ toString() { return 'x'; } });"),
    ];
    all_swallow_cells(&swallow_site_cells(&sites, &[0, 3, 7, 11]));
}

/// Control: an ordinary error in each of these callees is still caught, and the handler sees it: the handler stores the error in
/// `__marker`, which `run_jobs` reports after the queue is drained.
#[test]
fn an_ordinary_error_in_a_swallowing_builtin_is_still_a_rejection_the_handler_sees() {
    let h = ".catch(function (e) { __marker = 'seen:' + e; });";
    let cells = [
        ("Promise.try", format!("Promise.try(function () {{ throw 1; }}){h}")),
        ("new Promise", format!("new Promise(function () {{ throw 1; }}){h}")),
        ("Promise.all iterator", format!("Promise.all({{ [Symbol.iterator]() {{ throw 1; }} }}){h}")),
        ("Promise.allSettled iterator", format!("Promise.allSettled({{ [Symbol.iterator]() {{ throw 1; }} }}){h}")),
        ("Promise.any iterator", format!("Promise.any({{ [Symbol.iterator]() {{ throw 1; }} }}){h}")),
        ("Promise.race iterator", format!("Promise.race({{ [Symbol.iterator]() {{ throw 1; }} }}){h}")),
        ("Promise.all element", format!("Promise.all([{{ get then() {{ throw 1; }} }}]){h}")),
        ("Promise.resolve of a thenable", format!("Promise.resolve({{ get then() {{ throw 1; }} }}){h}")),
        (
            "for await over a sync iterator",
            format!("(async function () {{ for await (var x of {{ [Symbol.iterator]() {{ return {{ next() {{ throw 1; }} }}; }} }}) {{}} }})(){h}"),
        ),
    ];
    let bad: Vec<String> = cells
        .iter()
        .map(|(name, s)| (name, answer_in(&format!("var __marker; {s}"), MIN_SCRIPT_HEAP_BYTES, Some(TICKS), true)))
        .filter(|(_, a)| a != "jobs-done tripped=false marker=seen:1")
        .map(|(name, a)| format!("  {name}: {a}"))
        .collect();
    assert!(bad.is_empty(), "want jobs-done tripped=false marker=seen:1\n{}", bad.join("\n"));
}

/// Control: the conversion error of a typed-array define is still `false`, and the iterator's close keeps the error it was
/// closing for when `return()` throws.
#[test]
fn an_ordinary_error_in_a_define_or_a_close_keeps_its_answer() {
    let cases = [
        (
            "function invoke(i) { return String(Reflect.defineProperty(new Float64Array(1), 0, { value: { valueOf() { throw 1; } } })); }",
            "ok:false",
        ),
        (
            "function invoke(i) { try { for (var x of { [Symbol.iterator]() { return { next() { return { done: false }; }, return() { throw 2; } }; } }) { throw 1; } } catch (e) { return String(e); } }",
            "ok:1",
        ),
        (
            "function invoke(i) { try { using x = { [Symbol.dispose]() { throw 2; } }; throw 1; } catch (e) { return String(e.error) + String(e.suppressed); } }",
            "ok:21",
        ),
    ];
    for (script, want) in cases {
        assert_eq!(answer(script, MIN_SCRIPT_HEAP_BYTES, Some(TICKS)), want, "{script}");
    }
}

/// A trip in the stack-trace hook ends the call with no script after it: the cells below leave their marks in the global
/// `trace`, and a catch clause, a trap or a store that ran after the trip shows as text. `drain` runs the job queue afterwards,
/// an embedder's way (the runner never does).
fn nothing_ran_after_the_trip(cells: &[(&str, String)], drain: bool) {
    let bad: Vec<String> = cells
        .iter()
        .filter_map(|(name, script)| {
            let a = probe(script, MIN_SCRIPT_HEAP_BYTES, Some(TICKS), drain, false);
            (a != "refused=false tripped=true trace=").then(|| format!("  {name}: {a}"))
        })
        .collect();
    assert!(bad.is_empty(), "want refused=false tripped=true trace= (no script ran after the trip):\n{}", bad.join("\n"));
}

/// A hook that spins the first time an error of `class` is built, so the trip lands in the hook of exactly that error.
fn arm_once(class: &str) -> String {
    format!("var armed = false; Error.prepareStackTrace = function (e, s) {{ if (!armed && e instanceof {class}) {{ armed = true; for (;;) {{}} }} return 'x'; }};")
}

/// A SuppressedError is built when a second disposer throws, and building it runs the hook. A trip there is not a
/// `SuppressedError`: the call ends, and the catch clause never sees the interrupt as the `suppressed` field.
#[test]
fn a_trip_building_a_suppressed_error_ends_the_call_with_no_catch_run() {
    let arm = arm_once("SuppressedError");
    let cells = [
        (
            "using, two throwing disposers",
            format!(
                "var trace = ''; function invoke(i) {{ {arm} try {{ using a = {{ [Symbol.dispose]() {{ throw 2; }} }}; using b = {{ [Symbol.dispose]() {{ throw 1; }} }}; throw 0; }} catch (e) {{ trace += 'caught:' + (e && e.suppressed && e.suppressed.message); }} return 'r'; }}"
            ),
        ),
        (
            "using, three throwing disposers",
            format!(
                "var trace = ''; function invoke(i) {{ {arm} try {{ using a = {{ [Symbol.dispose]() {{ throw 3; }} }}; using b = {{ [Symbol.dispose]() {{ throw 2; }} }}; using c = {{ [Symbol.dispose]() {{ throw 1; }} }}; }} catch (e) {{ trace += 'caught'; }} return 'r'; }}"
            ),
        ),
        (
            "DisposableStack, three throwing disposers",
            format!(
                "var trace = ''; function invoke(i) {{ {arm} var s = new DisposableStack(); s.defer(function () {{ throw 3; }}); s.defer(function () {{ throw 2; }}); s.defer(function () {{ throw 1; }}); try {{ s.dispose(); }} catch (e) {{ trace += 'caught:' + (e && e.suppressed && e.suppressed.message); }} return 'r'; }}"
            ),
        ),
    ];
    nothing_ran_after_the_trip(&cells, false);
}

/// The asynchronous disposal builds its SuppressedError in a job; the trip comes out of the job, and no handler runs.
#[test]
fn a_trip_building_a_suppressed_error_in_an_async_disposal_runs_no_handler() {
    let arm = arm_once("SuppressedError");
    let cells = [(
        "AsyncDisposableStack, three throwing disposers",
        format!(
            "var trace = ''; function invoke(i) {{ {arm} var s = new AsyncDisposableStack(); s.defer(function () {{ throw 3; }}); s.defer(function () {{ throw 2; }}); s.defer(function () {{ throw 1; }}); s.disposeAsync().catch(function (e) {{ trace += 'caught'; }}); return 'r'; }}"
        ),
    )];
    nothing_ran_after_the_trip(&cells, true);
}

/// A trip in the hook while the trace is installed on a Proxy or a revoked Proxy: the define does not run (a trap would run
/// script, and what it throws would replace the trip), and the trip is what the call ends with.
#[test]
fn a_trip_before_a_capture_target_define_runs_no_trap_and_no_catch() {
    let hook = "var armed = false; Error.prepareStackTrace = function (e, s) { if (!armed) { armed = true; for (;;) {} } return 'x'; };";
    let cells = [
        (
            "a revoked Proxy",
            format!("var trace = ''; function invoke(i) {{ {hook} var r = Proxy.revocable({{}}, {{}}); r.revoke(); try {{ Error.captureStackTrace(r.proxy); }} catch (e) {{ trace += 'caught:' + e.name; }} return 'r'; }}"),
        ),
        (
            "a trap that throws",
            format!("var trace = ''; function invoke(i) {{ {hook} var p = new Proxy({{}}, {{ defineProperty() {{ trace += 'T'; throw 1; }} }}); try {{ Error.captureStackTrace(p); }} catch (e) {{ trace += 'caught:' + e; }} return 'r'; }}"),
        ),
        (
            "a trap that returns",
            format!("var trace = ''; function invoke(i) {{ {hook} var p = new Proxy({{}}, {{ defineProperty() {{ trace += 'T'; return true; }} }}); Error.captureStackTrace(p); trace += 'after'; return 'r'; }}"),
        ),
        (
            "a limit coercion that trips, on a revoked Proxy",
            "var trace = ''; function invoke(i) { var armed = false; Error.stackTraceLimit = { valueOf() { if (!armed) { armed = true; for (;;) {} } return 10; } }; var r = Proxy.revocable({}, {}); r.revoke(); try { Error.captureStackTrace(r.proxy); } catch (e) { trace += 'caught:' + e.name; } return 'r'; }".to_string(),
        ),
    ];
    nothing_ran_after_the_trip(&cells, false);
}

/// The same trips in a loop end `cpu-budget`, never through the backstop.
#[test]
fn a_trip_in_the_hook_under_a_suppressed_error_or_a_capture_define_repeats_as_cpu_budget() {
    let cells = [
        (
            "using, two throwing disposers",
            "var trace = ''; function invoke(i) { Error.prepareStackTrace = function (e) { if (e instanceof SuppressedError) for (;;) {} return 'x'; }; for (;;) { try { using a = { [Symbol.dispose]() { throw 2; } }; using b = { [Symbol.dispose]() { throw 1; } }; throw 0; } catch (e) { trace = 'caught'; } } }".to_string(),
        ),
        (
            "captureStackTrace on a revoked Proxy",
            "var trace = ''; function invoke(i) { Error.prepareStackTrace = function () { for (;;) {} }; var r = Proxy.revocable({}, {}); r.revoke(); for (;;) { try { Error.captureStackTrace(r.proxy); } catch (e) { trace = 'caught:' + e.name; } } }".to_string(),
        ),
    ];
    all_answer(&cells, MIN_SCRIPT_HEAP_BYTES, Some(TICKS), &|a| cpu_budget(a), "error:cpu-budget (no backstop)");
}

/// Controls: with no trip the SuppressedError is built and caught as before, and the define on a Proxy target runs its trap and
/// answers as before, so the cells above reach the define.
#[test]
fn a_suppressed_error_and_a_capture_failure_stay_catchable_without_a_trip() {
    let cells = [
        (
            "using, two throwing disposers",
            "var trace = ''; function invoke(i) { try { using a = { [Symbol.dispose]() { throw 2; } }; using b = { [Symbol.dispose]() { throw 1; } }; throw 0; } catch (e) { trace += (e instanceof SuppressedError) + ':' + e.error + e.suppressed.error + e.suppressed.suppressed; } return 'r'; }",
            "refused=false tripped=false trace=true:210",
        ),
        (
            "DisposableStack, three throwing disposers",
            "var trace = ''; function invoke(i) { var s = new DisposableStack(); s.defer(function () { throw 3; }); s.defer(function () { throw 2; }); s.defer(function () { throw 1; }); try { s.dispose(); } catch (e) { trace += (e instanceof SuppressedError) + ':' + e.error; } return 'r'; }",
            "refused=false tripped=false trace=true:3",
        ),
        (
            "captureStackTrace on a revoked Proxy",
            "var trace = ''; function invoke(i) { var r = Proxy.revocable({}, {}); r.revoke(); Error.captureStackTrace(r.proxy); trace += 'ok'; return 'r'; }",
            "refused=false tripped=false trace=ok",
        ),
        (
            "captureStackTrace on a Proxy whose trap throws",
            "var trace = ''; function invoke(i) { var p = new Proxy({}, { defineProperty() { trace += 'T'; throw 7; } }); Error.captureStackTrace(p); trace += 'ok'; return 'r'; }",
            "refused=false tripped=false trace=Tok",
        ),
        (
            "captureStackTrace on a Proxy whose trap returns",
            "var trace = ''; function invoke(i) { var p = new Proxy({}, { defineProperty() { trace += 'T'; return true; } }); Error.captureStackTrace(p); trace += 'ok'; return 'r'; }",
            "refused=false tripped=false trace=Tok",
        ),
    ];
    let bad: Vec<String> = cells
        .iter()
        .filter_map(|(name, script, want)| {
            let a = probe(script, MIN_SCRIPT_HEAP_BYTES, Some(TICKS), false, false);
            (a != *want).then(|| format!("  {name}: {a} (want {want})"))
        })
        .collect();
    assert!(bad.is_empty(), "{}", bad.join("\n"));
}

/// A TypeError built in a native frame runs the hook, and a trip there is not a rejection or a thrown value: the call ends.
/// Each of these takes the TypeError of a wrong receiver.
#[test]
fn a_trip_building_the_type_error_of_a_wrong_receiver_ends_the_call() {
    let arm = arm_once("TypeError");
    let agp = "var AGP = Object.getPrototypeOf((async function* () {}).prototype);";
    let cells = [
        (
            "an async generator's next",
            format!("var trace = ''; function invoke(i) {{ {arm} {agp} AGP.next.call({{}}); trace += 'after'; return 'r'; }}"),
        ),
        (
            "an async generator's return",
            format!("var trace = ''; function invoke(i) {{ {arm} {agp} AGP.return.call({{}}); trace += 'after'; return 'r'; }}"),
        ),
        (
            "an async generator's throw",
            format!("var trace = ''; function invoke(i) {{ {arm} {agp} AGP.throw.call({{}}); trace += 'after'; return 'r'; }}"),
        ),
        (
            "an AsyncDisposableStack's disposeAsync",
            format!("var trace = ''; function invoke(i) {{ {arm} AsyncDisposableStack.prototype.disposeAsync.call({{}}); trace += 'after'; return 'r'; }}"),
        ),
        (
            "a DisposableStack's dispose",
            format!("var trace = ''; function invoke(i) {{ {arm} try {{ DisposableStack.prototype.dispose.call({{}}); }} catch (e) {{ trace += 'caught'; }} trace += 'after'; return 'r'; }}"),
        ),
    ];
    nothing_ran_after_the_trip(&cells, false);
}

/// The wrong receiver's loop: it ends `cpu-budget`, not at the backstop.
#[test]
fn a_wrong_receiver_in_a_loop_under_a_spinning_hook_ends_as_cpu_budget() {
    let cells = [
        (
            "an async generator's next",
            "var trace = ''; function invoke(i) { Error.prepareStackTrace = function (e) { if (e instanceof TypeError) for (;;) {} return 'x'; }; var AGP = Object.getPrototypeOf((async function* () {}).prototype); for (;;) { AGP.next.call({}); trace = 'after'; } }".to_string(),
        ),
        (
            "an AsyncDisposableStack's disposeAsync",
            "var trace = ''; function invoke(i) { Error.prepareStackTrace = function (e) { if (e instanceof TypeError) for (;;) {} return 'x'; }; for (;;) { AsyncDisposableStack.prototype.disposeAsync.call({}); trace = 'after'; } }".to_string(),
        ),
    ];
    all_answer(&cells, MIN_SCRIPT_HEAP_BYTES, Some(TICKS), &|a| cpu_budget(a), "error:cpu-budget (no backstop)");
}

/// The reject call of a wrong receiver or of an import() that fails before it queues anything is itself a call, so the tick cap
/// can trip there with no hook installed; a loop of them must end `cpu-budget`, not at the backstop.
#[test]
fn a_reject_call_in_a_loop_with_no_hook_ends_as_cpu_budget() {
    let agp = "var AGP = Object.getPrototypeOf((async function* () {}).prototype);";
    let cells = [
        ("an async generator's next", format!("{agp} function invoke(i) {{ for (;;) {{ AGP.next.call({{}}); }} }}")),
        ("an async generator's return", format!("{agp} function invoke(i) {{ for (;;) {{ AGP.return.call({{}}); }} }}")),
        ("an async generator's throw", format!("{agp} function invoke(i) {{ for (;;) {{ AGP.throw.call({{}}); }} }}")),
        (
            "an AsyncDisposableStack's disposeAsync",
            "function invoke(i) { for (;;) { AsyncDisposableStack.prototype.disposeAsync.call({}); } }".to_string(),
        ),
        ("import() of a symbol", "function invoke(i) { for (;;) { import(Symbol()); } }".to_string()),
        ("import() with options that are not an object", "function invoke(i) { for (;;) { import('x', 5); } }".to_string()),
    ];
    all_answer(&cells, MIN_SCRIPT_HEAP_BYTES, Some(TICKS), &|a| cpu_budget(a), "error:cpu-budget (no backstop)");
}

/// Controls: with no trip a wrong receiver is still a TypeError the script sees (a rejection for the async forms).
#[test]
fn a_wrong_receiver_is_still_a_type_error_the_script_sees() {
    let agp = "var AGP = Object.getPrototypeOf((async function* () {}).prototype);";
    let cells = [
        (
            "an async generator's next",
            format!("var trace = ''; function invoke(i) {{ {agp} AGP.next.call({{}}).catch(function (e) {{ trace += 'r:' + e.name; }}); return 'r'; }}"),
            true,
        ),
        (
            "an AsyncDisposableStack's disposeAsync",
            "var trace = ''; function invoke(i) { AsyncDisposableStack.prototype.disposeAsync.call({}).catch(function (e) { trace += 'r:' + e.name; }); return 'r'; }".to_string(),
            true,
        ),
        (
            "a DisposableStack's dispose",
            "var trace = ''; function invoke(i) { try { DisposableStack.prototype.dispose.call({}); } catch (e) { trace += 'c:' + e.name; } return 'r'; }".to_string(),
            false,
        ),
    ];
    let bad: Vec<String> = cells
        .iter()
        .filter_map(|(name, script, drain)| {
            let a = probe(script, MIN_SCRIPT_HEAP_BYTES, Some(TICKS), *drain, false);
            let want = if *drain { "refused=false tripped=false trace=r:TypeError" } else { "refused=false tripped=false trace=c:TypeError" };
            (a != want).then(|| format!("  {name}: {a} (want {want})"))
        })
        .collect();
    assert!(bad.is_empty(), "{}", bad.join("\n"));
}

/// A trip raised while a generator's request is resolved (the end of the body, a finished generator) ends the call:
/// nothing after the statement runs (a yield resolves in a later job, which `invoke` does not wait for). Ordinary errors in the same place stay rejections (`swallowing_paths`, the control cell).
#[test]
fn a_trip_while_a_generator_request_is_resolved_ends_the_call_with_nothing_after_it() {
    let spin = "Object.defineProperty(Object.prototype, 'then', { get() { for (;;) {} }, configurable: true });";
    let cells = [
        ("end of the body", format!("var trace = ''; function invoke(i) {{ {spin} (async function* () {{}})().next(); trace += 'after'; return 'r'; }}")),
        (
            "finished generator",
            format!("var trace = ''; function invoke(i) {{ var g = (async function* () {{}})(); g.next(); {spin} g.next(); trace += 'after'; return 'r'; }}"),
        ),
    ];
    nothing_ran_after_the_trip(&cells, false);
}

/// `return()` on a finished async generator looks up the `constructor` of a promise it is given; a getter that trips there ends the call, and
/// the error is no rejection. In a loop it ends `cpu-budget`, so the helper does not leave the error pending for the script to
/// run on.
#[test]
fn a_trip_in_the_constructor_lookup_of_a_completed_generators_return_ends_the_call() {
    let poisoned = "var p = Promise.resolve(1); Object.defineProperty(p, 'constructor', { get() { for (;;) {} } });";
    let once = format!("var trace = ''; function invoke(i) {{ {poisoned} (async function* () {{}})().return(p); trace += 'after'; return 'r'; }}");
    nothing_ran_after_the_trip(&[("a getter that spins", once)], false);
    let looping = [
        (
            "a getter that spins",
            format!("var trace = ''; function invoke(i) {{ {poisoned} for (;;) {{ (async function* () {{}})().return(p); trace = 'after'; }} }}"),
        ),
        (
            "no getter at all",
            "var trace = ''; function invoke(i) { for (;;) { (async function* () {})().return(1); trace = 'after'; } }".to_string(),
        ),
    ];
    // A loop of pending promises must reach the tick cap before it reaches the heap cap.
    all_answer(&looping, 1 << 26, Some(TICKS), &|a| cpu_budget(a), "error:cpu-budget (no backstop)");
}

/// A rope that shares its nodes (`u + u`, sixteen times) has 65,536 leaves behind sixteen nodes. The rebalance the 61st level starts
/// visits every leaf and builds nodes for it, so it polls: under a small tick cap the call ends as `cpu-budget` inside the
/// rebalance, whatever catch or finally surrounds it, and with no cap the same script finishes with the right length.
const SHARED_ROPE: &str = "var t = 'y'.repeat(600), u = t; for (var k = 0; k < 16; k++) u = u + u;";

#[test]
fn a_rope_rebalance_over_shared_leaves_is_stopped_by_the_tick_cap() {
    let grow = |wrap: &str| format!("function invoke(i) {{ {SHARED_ROPE} {wrap} return String(u.length); }}");
    let plain = grow("for (var i = 0; i < 50; i++) u = u + t;");
    let compound = grow("for (var i = 0; i < 50; i++) u += t;");
    let caught = grow("try { for (var i = 0; i < 50; i++) u = u + t; } catch (e) { return 'caught'; } finally { u = 'finally'; }");
    let prepend = grow("for (var i = 0; i < 50; i++) u = t + u;");
    let cells = [("append", plain.clone()), ("compound append", compound), ("inside try", caught), ("prepend", prepend)];
    for ticks in 1..=4 {
        all_answer(&cells, BIG_HEAP, Some(ticks), &|a| cpu_budget(a), "error:cpu-budget (the rebalance polls)");
    }
    // The control reaches the same rebalance and finishes: 2^16 leaves and fifty more, 600 characters each.
    assert_eq!(answer(&plain, BIG_HEAP, None), format!("ok:{}", (65_536 + 50) * 600));
}
