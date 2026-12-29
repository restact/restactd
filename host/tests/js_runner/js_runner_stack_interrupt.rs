//! Native stack and interrupt bypasses on the real JS runner under wasmtime, the wasm half of
//! `examples/js-runner/src/stack_interrupt_tests.rs`. A native recursion the engine does not guard runs off the
//! wasm stack and traps the instance instead of ending the call as the runner's `memory-limit` answer; a branch that
//! never polls the interrupt handler never reads the clock, so a host with no fuel cannot end the script. Chain depths
//! fit the 24 MiB script heap, and each deep chain has a build-only control at the same depth. Skipped when the runner
//! is not built; a panic under `RESTACT_REQUIRE_JS=1`.
use crate::js_runner_support;
use js_runner_support::{run, shared, Opts, Outcome, Run};

const STACK_LIMIT: &str = "error:memory-limit:script stack limit exceeded";
/// Reads after the `hot` marker at which the test's clock import ends the call.
const TRAP_AT: u64 = 20;
const TICKS: u32 = 3;

/// The call's answer as `ok:<text>`, `error:<code>:<message>` or the way the instance ended (`trap:<outcome>`).
fn answer(r: &Run) -> String {
    let Outcome::Returned(s) = &r.outcome else { return format!("trap:{:?}", r.outcome) };
    if s.starts_with("Result(Ok") {
        let bytes: Vec<u8> = s.split("U8(").skip(1).map(|p| p.split(')').next().unwrap().parse().unwrap()).collect();
        return format!("ok:{}", String::from_utf8_lossy(&bytes));
    }
    let field = |name: &str| {
        let key = format!("(\"{name}\", String(\"");
        let rest = s.split(&key).nth(1).unwrap_or("");
        rest.split("\")").next().unwrap_or("").to_string()
    };
    format!("error:{}:{}", field("code"), field("message"))
}

fn call(script: &str, opts: Opts) -> Option<Run> {
    let sh = shared()?;
    Some(run(sh, script, &opts))
}

fn check(name: &str, script: &str, want: &str) {
    let Some(r) = call(script, Opts::default()) else { return };
    let a = answer(&r);
    assert_eq!(a, want, "{name}: the call ended as {a} (fuel used {})", r.fuel_used);
}

const CHAINS: [(&str, &str); 3] = [
    (
        "iterator helper chain",
        "var it = [1, 2].values(); for (var k = 0; k < 20000; k++) it = it.map(function (x) { return x; });",
    ),
    (
        "bound chain",
        "var bind = Function.prototype.bind; var f = function () {}; for (var k = 0; k < 30000; k++) { f = bind.call(f); delete f.name; Object.setPrototypeOf(f, null); }",
    ),
    (
        "proxy chain",
        "var f = function () {}; f.prototype = null; for (var k = 0; k < 30000; k++) f = new Proxy(f, {});",
    ),
];

/// Control: every chain below builds and is dropped at its depth, so a red cell is the recursing call.
fn the_deep_chains_build_and_drop_without_the_recursing_call() {
    for (name, build) in CHAINS {
        check(name, &format!("function invoke(i){{ {build} return 'built'; }}"), "ok:built");
    }
}

/// 57f61a1: stepping a long chain of iterator helpers recurses in the engine without a stack check.
fn c57f61a1_iterator_helper_chain_ends_as_the_stack_limit() {
    check("map chain", &format!("function invoke(i){{ {} return String(it.next().done); }}", CHAINS[0].1), STACK_LIMIT);
}

/// a4727f8: `instanceof` through a long bound chain with no `Symbol.hasInstance` recurses once per link.
fn ca4727f8_instanceof_through_a_long_bound_chain_ends_as_the_stack_limit() {
    check(
        "instanceof",
        &format!("function invoke(i){{ {} return String({{}} instanceof f); }}", CHAINS[1].1),
        STACK_LIMIT,
    );
}

/// 5dfe7c8: the realm of a long bound or proxy chain is found by recursion; the fix walks it in a loop, so the
/// answer is the ordinary one. The recursion is a tail call, which wasm compiles away, so on the runner this cell is a
/// control for the loop; the native cell is the one that goes red without the patch.
fn c5dfe7c8_function_realm_of_a_long_chain_is_found_without_recursion() {
    // A plain proxy chain is not a cell: reading `prototype` through one recurses in the proxy paths, which no patch here
    // changes. The proxy branch of the realm walk is reached through bound functions that wrap proxies.
    let plain = CHAINS[1].1.replace("Object.setPrototypeOf(f, null);", "");
    let proxied = "var bind = Function.prototype.bind; var f = function () {}; for (var k = 0; k < 20000; k++) { f = bind.call(new Proxy(f, {})); delete f.name; }";
    for (name, body) in [("bound chain", plain.as_str()), ("bound chain through proxies", proxied)] {
        check(
            name,
            &format!("function invoke(i){{ {body} return String(Object.getPrototypeOf(Reflect.construct(Object, [], f)) === Object.prototype); }}"),
            "ok:true",
        );
    }
}

/// cfb7229: freeing a symbol that is the last reference to the next, through a WeakMap value or a FinalizationRegistry
/// token, recurses once per link; the fix queues the weak records.
fn ccfb7229_freeing_a_long_symbol_chain_does_not_overflow_the_stack() {
    let map = "function invoke(i){ var map = new WeakMap(); var first = Symbol('first'); var last = first; var middle; \
        for (var k = 0; k < 20000; k++) { var next = Symbol(); map.set(last, next); if (k == 10000) middle = new WeakRef(next); last = next; next = undefined; } \
        var held = typeof middle.deref(); last = undefined; first = undefined; return held + ':' + middle.deref(); }";
    let registry = "function invoke(i){ var registry = new FinalizationRegistry(function () {}); var first = Symbol('first'); var last = first; var middle; \
        for (var k = 0; k < 20000; k++) { var next = Symbol(); registry.register(last, undefined, next); if (k == 10000) middle = new WeakRef(next); last = next; next = undefined; } \
        var held = typeof middle.deref(); last = undefined; first = undefined; var v = held + ':' + typeof middle.deref(); log('value:' + v); return v; }";
    // The registry is the engine's own, so both chains are freed mid-call. The logged value is written before the return.
    let failed: Vec<String> = [("WeakMap value chain", map), ("FinalizationRegistry token chain", registry)]
        .into_iter()
        .filter_map(|(name, script)| {
            let r = call(script, Opts::default())?;
            let a = answer(&r);
            let ok = if name == "WeakMap value chain" {
                a == "ok:symbol:undefined"
            } else {
                a == "ok:symbol:undefined" && r.logged("value:symbol:undefined")
            };
            (!ok).then(|| format!("{name}: the call ended as {a} (fuel used {}, logs {:?})", r.fuel_used, r.logs))
        })
        .collect();
    assert!(failed.is_empty(), "{}", failed.join("\n"));
}

/// cfb7229: a registry's held values stay reachable for its cleanup callback while the registry lives, so a chain of them is
/// freed only when the runtime is, with the registry still held by a global: that free recurses once per link without the fix.
fn ccfb7229_a_held_value_chain_freed_with_the_runtime_does_not_overflow_the_stack() {
    let script = "function invoke(i){ var registry = new FinalizationRegistry(function () {}); var first = Symbol('first'); var last = first; \
        for (var k = 0; k < 20000; k++) { var next = Symbol(); registry.register(last, next); last = next; next = undefined; } \
        globalThis.keepFirst = first; globalThis.keepRegistry = registry; return 'built'; }";
    check("held-value chain", script, "ok:built");
}

/// cfb7229, the fork's `mixedRecords` control: a key that is a WeakMap key, a WeakSet member and a registry target at once, and
/// whose value is a WeakMap key and the registry's held value and token. The key's weak reference clears when the key goes,
/// and the held value survives for the cleanup callback.
fn ccfb7229_mixed_weak_records_clear_the_key_and_keep_the_held_value() {
    let script = "function invoke(i){ var map = new WeakMap(); var set = new WeakSet(); var registry = new FinalizationRegistry(function () {}); \
        var key = Symbol('key'); var value = Symbol('value'); var ref = new WeakRef(key); var valueRef = new WeakRef(value); \
        map.set(key, value); map.set(value, {}); set.add(key); registry.register(key, value, value); \
        value = undefined; var before = typeof valueRef.deref(); key = undefined; \
        var v = before + ':' + typeof ref.deref() + ':' + typeof valueRef.deref(); log('value:' + v); return v; }";
    let Some(r) = call(script, Opts::default()) else { return };
    let a = answer(&r);
    assert!(
        a == "ok:symbol:undefined:symbol" && r.logged("value:symbol:undefined:symbol"),
        "mixed records: the call ended as {a} (fuel used {}, logs {:?})",
        r.fuel_used,
        r.logs
    );
}

/// Sloppy code (a `with` object, a variable a direct eval declares) is reachable through the `Function` constructor.
fn sloppy(body: &str) -> String {
    format!("function invoke(i){{ log('hot'); return new Function({body:?})(); }}")
}

/// 5fd1959: a loop whose only backward branch is a taken `OP_with_*` never reads the clock, so a host with no fuel
/// cannot end it by trapping in the clock import.
fn c5fd1959_a_with_branch_loop_reads_the_clock() {
    let script = sloppy("eval('for(;;) var x = 0;')");
    let Some(r) = call(&script, Opts { trap_after_marker: Some(TRAP_AT), fuel: 1_500_000_000, ..Opts::default() })
    else {
        return;
    };
    assert!(r.marker.is_some(), "the hot marker never fired ({:?})", r.outcome);
    assert_eq!(
        r.outcome,
        Outcome::ClockTrap,
        "the clock import must end the call within {TRAP_AT} reads ({} reads after the marker)",
        r.reads_after_marker()
    );
}

/// 5fd1959: the tick cap ends the same loop with `cpu-budget`.
fn c5fd1959_a_with_branch_loop_is_stopped_by_the_tick_cap() {
    let script = sloppy("eval('for(;;) var x = 0;')");
    let Some(r) = call(&script, Opts { ticks: Some(TICKS), ..Opts::default() }) else { return };
    let a = answer(&r);
    assert!(a.starts_with("error:cpu-budget:"), "the loop outran the tick cap: {a} (fuel used {})", r.fuel_used);
}

/// Control for 5fd1959: bounded loops over the same branches finish, so the cells above reach them.
fn c5fd1959_bounded_loops_over_the_same_branches_finish() {
    let script = sloppy("eval('for (var j = 0; j < 1000; j++) var x = j;'); var o = { y: 0 }; with (o) { for (var k = 0; k < 1000; k++) y = k; } return String(x + o.y);");
    check("bounded", &script, "ok:1998");
}

/// Patch 0085: an interrupt in an async-generator resume ends the call as `cpu-budget`. Without the patch the engine rejects a
/// promise with the interrupt, the loop starts the next spin, and the runner's backstop trap ends the call instead. The
/// runner's own drain stops before each job once the call has stopped, so the thenable-job half of the patch is what protects an embedder that drains without that check.
fn an_interrupt_in_an_async_generator_resume_ends_the_call_as_cpu_budget() {
    let script = "function invoke(i){ for(;;){ (async function*(){ for(;;){} })().next(); } }";
    let Some(r) = call(script, Opts { ticks: Some(TICKS), ..Opts::default() }) else { return };
    let a = answer(&r);
    assert!(a.starts_with("error:cpu-budget:"), "the interrupt was swallowed ({:?}): {a}", r.outcome);
}

/// The tick cap's trip can be raised inside `Error.prepareStackTrace`, and
/// it must reach the embedder as `cpu-budget`; an error being built must not replace it, which would end the call in the
/// backstop trap (restactd#1470).
fn a_trip_inside_prepare_stack_trace_ends_the_call_as_cpu_budget() {
    let cells = [
        ("new Error", "function invoke(i){ Error.prepareStackTrace = function (e, s) { return 'x'; }; for (;;) new Error('x'); }"),
        ("throw and catch", "function invoke(i){ Error.prepareStackTrace = function (e, s) { return 'x'; }; for (;;) { try { throw new Error('x'); } catch (e) {} } }"),
        ("a hook that never returns", "function invoke(i){ Error.prepareStackTrace = function () { for (;;) {} }; for (;;) new Error('x'); }"),
        ("a capture target's trap", "function invoke(i){ var p = new Proxy({}, { defineProperty() { for (;;) {} } }); for (;;) Error.captureStackTrace(p); }"),
        ("a limit that never returns", "function invoke(i){ Error.stackTraceLimit = { valueOf() { for (;;) {} } }; for (;;) new Error('x'); }"),
    ];
    let bad: Vec<String> = cells
        .iter()
        .filter_map(|(name, script)| {
            let r = call(script, Opts { ticks: Some(20), ..Opts::default() })?;
            let a = answer(&r);
            (!a.starts_with("error:cpu-budget:")).then(|| format!("  {name}: {a} (fuel used {})", r.fuel_used))
        })
        .collect();
    assert!(bad.is_empty(), "want error:cpu-budget:\n{}", bad.join("\n"));
}

/// A builtin that catches the error its callee raised must pass the tick cap's trip on: a swallowed trip lets the loop run until the
/// instance's backstop traps, which answers a different error from `cpu-budget`. Each site is entered in a loop whose callee does
/// nothing, with `k` extra native calls before it to move where the trip lands. `Promise.try` is not a row: at this cap it passes
/// without the patch too, and `swallowing_builtins_hit_the_backstop` in the runner's tests covers it.
fn a_trip_inside_a_swallowing_builtin_ends_the_call_as_cpu_budget() {
    let sites = [
        ("Promise.all", "Promise.all([]);"),
        ("Promise.allSettled", "Promise.allSettled([]);"),
        ("Promise.any", "Promise.any([]);"),
        ("Promise.race", "Promise.race([]);"),
        ("for await", "(async function () { for await (var x of [1]) {} })();"),
        ("Reflect.defineProperty", "Reflect.defineProperty(new Float64Array(1), 0, { value: { valueOf() { return 1; } } });"),
        ("using", "try { using x = { [Symbol.dispose]() {} }; throw 1; } catch (e) {}"),
        (
            "iterator close on a throw",
            "try { for (var x of { [Symbol.iterator]() { return { next() { return { done: false }; }, return() {} }; } }) { throw 1; } } catch (e) {}",
        ),
    ];
    let mut bad = Vec::new();
    for (name, site) in sites {
        for k in [0usize, 1, 4, 9, 15] {
            let pad = "Math.abs(0); ".repeat(k);
            let script = format!("function invoke(i) {{ for (;;) {{ {pad}{site} }} }}");
            // A cap of 20 lets the for-await loop fill the heap and `using` run out of fuel before either reaches the trip.
            let Some(r) = call(&script, Opts { ticks: Some(3), ..Opts::default() }) else { continue };
            let a = answer(&r);
            if !a.starts_with("error:cpu-budget:") {
                bad.push(format!("  {name}, k={k}: {a}"));
            }
        }
    }
    assert!(bad.is_empty(), "want error:cpu-budget:\n{}", bad.join("\n"));
}

#[test]
fn js_runner_stack_interrupt_batch_01() {
    batch!(
        the_deep_chains_build_and_drop_without_the_recursing_call,
        c57f61a1_iterator_helper_chain_ends_as_the_stack_limit,
        ca4727f8_instanceof_through_a_long_bound_chain_ends_as_the_stack_limit,
        c5dfe7c8_function_realm_of_a_long_chain_is_found_without_recursion,
        ccfb7229_freeing_a_long_symbol_chain_does_not_overflow_the_stack,
        ccfb7229_a_held_value_chain_freed_with_the_runtime_does_not_overflow_the_stack,
    );
}

#[test]
fn js_runner_stack_interrupt_batch_02() {
    batch!(
        ccfb7229_mixed_weak_records_clear_the_key_and_keep_the_held_value,
        c5fd1959_a_with_branch_loop_reads_the_clock,
        c5fd1959_a_with_branch_loop_is_stopped_by_the_tick_cap,
        c5fd1959_bounded_loops_over_the_same_branches_finish,
        an_interrupt_in_an_async_generator_resume_ends_the_call_as_cpu_budget,
        a_trip_inside_prepare_stack_trace_ends_the_call_as_cpu_budget,
    );
}

#[test]
fn js_runner_stack_interrupt_batch_03() {
    batch!(a_trip_inside_a_swallowing_builtin_ends_the_call_as_cpu_budget,);
}
