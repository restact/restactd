//! Plain-script QuickJS defects fixed in TelegramMessenger/quickjs (restact/restactd#1880) and quickjs-ng. Each case
//! runs the upstream regression test as a global script on the runner's engine, in a child process with core dumps off,
//! so an engine crash is a named failure and not a dead harness. A case passes when the script finishes without
//! a thrown assertion; the controls (still-valid shapes) pass on an unfixed engine too.

use super::{install_globals, new_runtime, EngineGuard, MAX_INTERRUPT_TICKS, SCRIPT_HEAP_BYTES};
use rquickjs::{CatchResultExt, Context, Value};
use std::os::unix::process::ExitStatusExt;
use std::process::Command;

const CHILD: &str = "QJS_FORK_FIX_CHILD";
/// A case that must enter a frame the runner's 192 KiB script stack cannot hold asks for a larger one.
const BIG_STACK: &str = "QJS_FORK_FIX_BIG_STACK";
const BIG_STACK_BYTES: usize = 8 * 1024 * 1024;

const PRELUDE: &str = r##"
function assert(actual, expected, message) {
    if (arguments.length < 2) expected = true;
    if (actual !== expected)
        throw new Error("assertion failed: got " + String(actual) + ", expected " + String(expected) +
                        (message ? " (" + message + ")" : ""));
}
"##;

/// The body runs in an async function so a case may await; promise jobs are drained after the script.
fn asyncify(body: &str) -> String {
    format!(
        "(async () => {{\n{body}\n}})().then(() => {{ globalThis.__done = true; }}, \
         (e) => {{ globalThis.__err = String(e && e.stack || e); }});"
    )
}

fn run_script(script: &str) -> Result<(), String> {
    let _probe = super::EngineProbe::enter();
    let (rt, _tripped, _refused) =
        new_runtime(MAX_INTERRUPT_TICKS, SCRIPT_HEAP_BYTES).map_err(|e| format!("{}: {}", e.code, e.message))?;
    if std::env::var_os(BIG_STACK).is_some() {
        rt.set_max_stack_size(BIG_STACK_BYTES);
    }
    let ctx = Context::full(&rt).map_err(|e| e.to_string())?;
    let _engine = EngineGuard::new(&ctx);
    let source = format!("{PRELUDE}\n{script}");
    let outcome = ctx
        .with(|ctx| {
            install_globals(&ctx).map_err(|e| e.to_string())?;
            ctx.eval::<(), _>(source).catch(&ctx).map_err(|e| e.to_string())
        })
        .and_then(|()| {
            ctx.with(|c| c.drain_jobs().map_err(|_| "a promise job threw".to_string()))?;
            check_outcome(&ctx, script)
        });
    if outcome.is_err() {
        // A leak the script just detected also trips the engine's teardown assertion; keep the script's message.
        std::mem::forget(ctx);
        std::mem::forget(rt);
    }
    outcome
}

fn check_outcome(ctx: &Context, script: &str) -> Result<(), String> {
    ctx.with(|ctx| {
        let g = ctx.globals();
        let err: Value = g.get("__err").map_err(|e| e.to_string())?;
        if let Some(s) = err.as_string() {
            return Err(s.to_string().map_err(|e| e.to_string())?);
        }
        let done: Value = g.get("__done").map_err(|e| e.to_string())?;
        if script.starts_with("(async") && done.as_bool() != Some(true) {
            return Err("the async body never finished".to_string());
        }
        Ok(())
    })
}

/// In the parent: re-run this test in a child with core dumps off and turn a crash into a named failure.
pub(super) fn case_with_stack(test: &str, script: String, big_stack: bool) {
    if std::env::var_os(CHILD).is_some() {
        if let Err(e) = run_script(&script) {
            panic!("{e}");
        }
        return;
    }
    let exe = std::env::current_exe().expect("test binary path");
    let out = Command::new("sh")
        .args(["-c", "ulimit -c 0; exec \"$0\" \"$@\""])
        .arg(exe)
        .args([test, "--exact", "--nocapture", "--test-threads=1"])
        .env(CHILD, "1")
        .env("RUST_MIN_STACK", if big_stack { "67108864" } else { "2097152" })
        .envs(big_stack.then_some((BIG_STACK, "1")))
        .output()
        .expect("spawn the child");
    // A filter that matches no test exits 0, so the child must report its one test ran and passed.
    let stdout = String::from_utf8_lossy(&out.stdout);
    if out.status.success()
        && stdout.lines().any(|l| l.trim() == "running 1 test")
        && stdout.contains("1 passed; 0 failed")
    {
        return;
    }
    let text = format!("{}{}", stdout, String::from_utf8_lossy(&out.stderr));
    let tail: Vec<&str> = text.lines().rev().take(6).collect();
    let tail = tail.into_iter().rev().collect::<Vec<_>>().join("\n");
    match out.status.signal() {
        Some(sig) => panic!("{test}: the engine crashed with signal {sig}\n{tail}"),
        None => panic!("{test}: failed\n{tail}"),
    }
}

macro_rules! fork_case {
    ($name:ident, $script:expr) => {
        fork_case!($name, $script, false);
    };
    ($name:ident, $script:expr, $big_stack:expr) => {
        #[test]
        fn $name() {
            let path = module_path!().split_once("::").map(|(_, rest)| rest).unwrap_or(module_path!());
            case_with_stack(&format!("{path}::{}", stringify!($name)), $script, $big_stack);
        }
    };
}

// ports TelegramMessenger/quickjs@db22ea7's test
fork_case!(
    new_super_is_a_syntax_error_and_super_property_new_still_works,
    r##"
function is_syntax_error(src) {
    try { (0, eval)(src); } catch (e) { return e instanceof SyntaxError; }
    return false;
}
assert(is_syntax_error(
    "class A extends Object { constructor() { super();" +
    " try { throw 1; } finally { switch (Object) { case new super(): } } } }"));
assert(is_syntax_error("class A extends Object { constructor() { new super(); } }"));
assert(is_syntax_error("class A extends Object { constructor() { super(); new super(1, 2); } }"));
assert(is_syntax_error("class A extends Object { constructor() { super(); new super; } }"));
assert(is_syntax_error("class A extends Object { constructor() { (() => new super())(); } }"));
assert(is_syntax_error("class A extends Object { constructor(a = new super()) { } }"));
class K { constructor(v) { this.v = v; } }
class B {}
B.prototype.K = K;
class C extends B {
    constructor() {
        super();
        this.a = new super.K(1);
        this.b = new super["K"](2);
        this.c = new super.K;
    }
}
var c = new C();
assert(c.a.v, 1);
assert(c.b.v, 2);
assert(c.c instanceof K);
"##
    .to_string()
);

// ports TelegramMessenger/quickjs@08a83c9's test; it passes on an unfixed engine too, so it only pins the fix
fork_case!(finally_blocks_return_to_the_address_their_gosub_pushed, r##"
var log = [];
function run(f) { log = []; var r; try { r = f(); } catch (e) { r = "threw " + e; } return r + ":" + log.join(); }
function drive(gen, how) {
    log = [];
    var g = gen(), out = [], r;
    try {
        out.push(g.next().value);
        r = how == "return" ? g.return("R") : how == "throw" ? g.throw("T") : g.next();
        out.push(r.value + (r.done ? "!" : ""));
        while (!r.done) { r = g.next(); out.push(r.value + (r.done ? "!" : "")); }
    } catch (e) { out.push("threw " + e); }
    return out.join() + ":" + log.join();
}
var cases = [
  () => run(function () { try { try { log.push(1); } finally { log.push(2); return "a"; } } finally { log.push(3); } }),
  () => run(function () { try { log.push(1); } finally { for (var i = 0; i < 3; i++) { try { log.push("t" + i); } finally { if (i == 1) break; log.push("f" + i); } } log.push("after"); } return "b"; }),
  () => run(function () { for (var i = 0; i < 3; i++) { try { if (i == 0) throw "x"; log.push(i); } finally { if (i < 2) continue; log.push("last"); } } return "c"; }),
  () => run(function () { try { throw "e"; } finally { try { return "d"; } finally { log.push("inner"); } } }),
  () => run(function () { out: try { try { log.push(1); } finally { try { break out; } finally { log.push(2); } } } finally { log.push(3); } return "e"; }),
  () => run(function () { try { return "lost"; } finally { switch (1) { case 1: log.push("s"); break; default: log.push("no"); } } }),
  () => run(function () { try { try { throw 1; } finally { log.push("f1"); } } catch (e) { try { return "g" + e; } finally { log.push("f2"); } } finally { log.push("f3"); } }),
  () => drive(function* () { try { yield 1; } finally { log.push("a"); yield 2; log.push("b"); } }, "return"),
  () => drive(function* () { try { yield 1; } finally { try { yield 2; } finally { log.push("in"); } log.push("out"); } }, "throw"),
  () => drive(function* () { for (var i = 0; i < 2; i++) { try { yield i; } finally { if (i == 0) continue; log.push("end"); } } return "h"; }, "return"),
];
var expected = [
    "a:1,2,3", "b:1,t0,f0,t1,after", "c:1,2,last", "d:inner", "e:1,2,3", "lost:s", "g1:f1,f2,f3",
    "1,2,R!:a,b", "1,2,threw T:in,out", "0,1,h!:end",
];
for (var i = 0; i < cases.length; i++)
    assert(cases[i](), expected[i], "case " + i);
"##.to_string());

// ports TelegramMessenger/quickjs@4a8f435's test
fork_case!(
    a_callsite_function_of_an_async_generator_continuation_is_not_exposed,
    asyncify(
        r##"
function collect(seen) {
    return (_, frames) => {
        for (const f of frames) { if (f.isNative()) seen.push(f.getFunction()); }
        return "";
    };
}
function callAll(seen, arg) {
    for (const f of seen) { if (typeof f === "function") f(arg); }
}
{
    const seen = [];
    let steps = 0;
    async function* gen() {
        await 0;
        new Error().stack;
        callAll(seen, 1);
        steps++;
        try { await Promise.reject(1); } catch { new Error().stack; callAll(seen, 2); }
        steps++;
        yield 3;
    }
    Error.prepareStackTrace = collect(seen);
    const it = gen();
    const r = await it.next();
    Error.prepareStackTrace = undefined;
    assert(r.value, 3);
    assert(r.done, false);
    assert(steps, 2);
    assert(seen.length, 2);
    assert(seen.every((f) => f === undefined), true);
}
{
    const seen = [];
    let armed = false;
    async function* empty() {}
    const it = empty();
    await it.next();
    Object.defineProperty(Object.prototype, "then", {
        configurable: true,
        get() { if (armed) { armed = false; new Error().stack; } return undefined; },
    });
    Error.prepareStackTrace = collect(seen);
    const p = it.return(1);
    armed = true;
    const r = await p;
    Error.prepareStackTrace = undefined;
    delete Object.prototype.then;
    assert(r.value, 1);
    assert(r.done, true);
    assert(armed, false);
    callAll(seen, 5);
    assert(seen.length, 1);
    assert(seen[0], undefined);
}
{
    Error.prepareStackTrace = (_, frames) => frames;
    const frames = [1].map(function m() { return new Error().stack; })[0];
    Error.prepareStackTrace = undefined;
    const native = frames.find((f) => f.isNative());
    assert(native.getFunction(), Array.prototype.map);
}
"##
    )
);

// ports TelegramMessenger/quickjs@11a4fba's test
fork_case!(
    an_async_generator_resumed_during_a_pending_await_keeps_its_order,
    asyncify(
        r##"
let armed = null;
Object.defineProperty(Object.prototype, "then", {
    configurable: true,
    get() { const f = armed; armed = null; if (f) f(); return undefined; },
});
async function ticks() { for (let i = 0; i < 10; i++) await null; }
{
    const log = [];
    let release;
    const pending = new Promise((resolve) => { release = resolve; });
    async function* gen() {
        const x = yield 1;
        log.push("yield:" + x);
        const y = await pending;
        log.push("await:" + y);
    }
    const it = gen();
    armed = () => { it.next("A"); };
    it.next();
    await ticks();
    assert(log.join(), "yield:A");
    release("B");
    await ticks();
    assert(log.join(), "yield:A,await:B");
}
{
    const log = [];
    const pending = new Promise(() => {});
    let caught = "none";
    async function* gen() {
        try { yield 1; } catch (e) { log.push("catch:" + e); }
        try { await pending; log.push("resumed"); } catch (e) { caught = typeof e; }
    }
    const it = gen();
    armed = () => { it.throw("T"); };
    const first = it.next();
    await ticks();
    assert(log.join(), "catch:T");
    assert(caught, "none");
    assert((await first).value, 1);
}
{
    const log = [];
    const pending = new Promise(() => {});
    async function* gen() {
        try { yield 1; } finally { log.push("finally"); await pending; log.push("resumed"); }
    }
    const it = gen();
    armed = () => { it.return(7); };
    it.next();
    await ticks();
    assert(log.join(), "finally");
}
{
    const result = Promise.resolve({ value: 1, done: false });
    const inner = { [Symbol.asyncIterator]() { return this; }, next() { return result; } };
    async function* gen() { yield* inner; }
    const it = gen();
    let second;
    armed = () => { second = it.next(); };
    it.next();
    await ticks();
    assert((await second).value, 1);
}
delete Object.prototype.then;
"##
    )
);

// ports TelegramMessenger/quickjs@ca3594d's test: the fork checks it in api-test.c as parse-only cases
fork_case!(await_using_in_a_for_head_outside_an_async_function_is_a_syntax_error, r##"
function compiles(src) {
    try { new Function(src); return true; } catch (e) { assert(e instanceof SyntaxError, true, String(e)); return false; }
}
assert(compiles("class C { static { for (await using x of []) {} } }"), false, "static block, for-of");
assert(compiles("class C { static { for (await using x in {}) {} } }"), false, "static block, for-in");
"##.to_string());

// The still-valid shapes of the ca3594d test; they hold on an unfixed engine and must keep holding.
fork_case!(
    await_using_where_await_is_allowed_still_compiles,
    r##"
function compiles(src) {
    try { new Function(src); return true; } catch (e) { return false; }
}
assert(compiles("async function f() { for (await using x of []) {} }"));
assert(compiles("return async () => { for (await using x of []) {} }"));
assert(compiles("async function* g() { for (await using x of []) {} }"));
assert(compiles("function f() { for (using x of []) {} }"));
"##
    .to_string()
);

// ports TelegramMessenger/quickjs@d86b4b8's test
fork_case!(
    a_direct_eval_in_an_empty_argument_scope_stays_in_bounds,
    r##"
var outer = 42, seen;
var f = ({} = eval("1")) => 1;
assert(f(), 1);
assert(f({}), 1);
class C { m([] = eval("[]")) { return 2; } }
assert(new C().m(), 2);
function g({} = eval("1")) { return 3; }
assert(g(), 3);
var h = (...[{} = eval("1")]) => 4;
assert(h(), 4);
var k = ({} = eval(...["1"])) => 5;
assert(k(), 5);
var r = ({} = eval("seen = outer + 1")) => seen;
assert(r(), 43);
function t({} = eval("seen = this.v + new.target.length")) {}
t.prototype.v = 10;
new t();
assert(seen, 10);
var n = (a, {} = eval("a")) => a;
assert(n(6), 6);
var names = [];
for (var i = 0; i < 65534; i++) names.push("_" + i.toString(36));
function compileEvalInLastScope(count) {
    try {
        return typeof (0, eval)("(() => { 'use strict'; var " + names.slice(0, count).join(",") +
                                "; { let z = 7; return eval('z'); } })");
    } catch (e) { return e; }
}
assert(compileEvalInLastScope(65533), "function");
assert(compileEvalInLastScope(65534) instanceof SyntaxError, true,
       "an eval whose scope starts at the last local slot must be rejected");
"##
    .to_string()
);

// ports TelegramMessenger/quickjs@bd35e59's test
fork_case!(
    a_symbol_description_made_from_an_interned_slice_reads_only_the_slice,
    r##"
function symbolDescriptionOfInternedSlice() {
    const parent = "0".repeat(1999) + "1" + "7".repeat(1000);
    const slice = parent.substring(0, 2000);
    const holder = {};
    holder[slice] = 1;
    const desc = Symbol(slice).description;
    assert(desc.length, 2000);
    assert(desc === slice);
    assert(parseFloat(desc), 1);
    assert(parseInt(desc, 10), 1);
    assert(Number(desc), 1);
    assert(BigInt(desc), 1n);
    assert(Object.keys(holder)[0] === slice);
}
symbolDescriptionOfInternedSlice();
function otherAtomKinds() {
    const parent = "0".repeat(1999) + "1" + "7".repeat(1000);
    const slice = parent.substring(0, 2000);
    const holder = {};
    holder[slice] = 1;
    const desc = Symbol.for(slice).description;
    assert(parseFloat(desc), 1);
    assert(Symbol.keyFor(Symbol.for(slice)) === slice);
    const wide = (String.fromCharCode(0x431).repeat(1999) + "1" + "7".repeat(1000)).substring(0, 2000);
    const holder2 = {};
    holder2[wide] = 1;
    assert(Symbol(wide).description === wide);
    assert(Object.keys(holder2)[0].length, 2000);
}
otherAtomKinds();
function sliceAsSymbolAndKey() {
    const parent = "k".repeat(1500) + "0".repeat(1100) + "5" + "9".repeat(900);
    const slice = parent.substring(1500, 2601);
    const sym = Symbol(slice);
    assert(sym.description === slice);
    assert(parseFloat(sym.description), 5);
    const o = { [slice]: 1 };
    assert(o[parent.substring(1500, 2601)], 1);
    assert(parseFloat(Object.keys(o)[0]), 5);
}
sliceAsSymbolAndKey();
"##
    .to_string()
);

// The parent string of an interned slice must be released once the slice is. ports the heap-usage half of
// TelegramMessenger/quickjs@bd35e59's api-test slice_atom_releases_parent (it runs under a 16 MiB limit there).
fork_case!(
    an_interned_slice_does_not_keep_its_parent_string_alive,
    r##"
for (var i = 0; i < 100; i++) {
    var p = String(i).padStart(7, "0") + "x".repeat(1000000);
    var s = p.substring(0, 500000);
    var o = {};
    o[s] = 1;
    Symbol(p.substring(1, 500000));
}
"##
    .to_string()
);

// ports TelegramMessenger/quickjs@3ad65ad's test
fork_case!(
    map_and_set_clear_with_iterator_values_frees_no_cached_record,
    r##"
function clearFreesCachedNextRecord() {
    const m = new Map();
    m.set('a', 0);
    m.set('b', 1);
    let it = m.keys();
    it.next();
    it.next();
    m.set('a', it);
    it = null;
    m.delete('b');
    m.clear();
    assert(m.size, 0);
}
clearFreesCachedNextRecord();
function setClearFreesCachedNextRecord() {
    const s = new Set();
    let it = s.values();
    s.add(it);
    s.add('b');
    it.next();
    it.next();
    it = null;
    s.delete('b');
    s.clear();
    assert(s.size, 0);
}
setClearFreesCachedNextRecord();
function clearFreesChainedRecords() {
    const m = new Map();
    m.set('a', 0);
    m.set('b', 1);
    m.set('c', 2);
    let it = m.entries();
    it.next();
    it.next();
    it.next();
    m.set('a', it);
    it = null;
    m.delete('b');
    m.delete('c');
    m.clear();
    assert(m.size, 0);
}
clearFreesChainedRecords();
function iteratorAfterClear() {
    const m = new Map([['a', 1], ['b', 2]]);
    const it = m.keys();
    assert(it.next().value, 'a');
    m.clear();
    assert(it.next().done, true);
    assert(m.size, 0);
}
iteratorAfterClear();
"##
    .to_string()
);

// ports TelegramMessenger/quickjs@7ca4ac5's test
fork_case!(
    finalization_registry_unregister_survives_a_held_value_that_is_the_next_target,
    r##"
function heldValueIsNextTarget() {
    const registry = new FinalizationRegistry(() => {});
    const token = {};
    const first = {};
    let second = {};
    registry.register(first, second, token);
    registry.register(second, 42, token);
    second = undefined;
    assert(registry.unregister(token), true);
    assert(registry.unregister(token), false);
}
heldValueIsNextTarget();
function heldValueChain() {
    const registry = new FinalizationRegistry(() => {});
    const token = {};
    const first = {};
    let second = {}, third = {}, fourth = Symbol("fourth");
    registry.register(first, second, token);
    registry.register(second, third, token);
    registry.register(third, fourth, token);
    registry.register(fourth, 42, token);
    second = third = fourth = undefined;
    assert(registry.unregister(token), true);
    assert(registry.unregister(token), false);
}
heldValueChain();
function heldValueIsOtherTokenTarget() {
    const registry = new FinalizationRegistry(() => {});
    const token = {}, other = {};
    const first = {};
    let second = {};
    registry.register(first, second, token);
    registry.register(second, 42, other);
    second = undefined;
    assert(registry.unregister(token), true);
    assert(registry.unregister(other), false);
    const third = {};
    registry.register(third, 42, other);
    assert(registry.unregister(other), true);
}
heldValueIsOtherTokenTarget();
"##
    .to_string()
);

// ports TelegramMessenger/quickjs@8f0d3b6's test
fork_case!(
    a_mapped_arguments_function_with_too_many_captured_variables_is_a_syntax_error,
    r##"
var threw = null;
try {
    Function("a,".repeat(65534) + "a", "var x;(()=>x);return arguments");
} catch (e) {
    threw = e;
}
assert(threw instanceof SyntaxError, true,
       "the oversized captured-variable set must be rejected with a SyntaxError, got " + threw);
"##
    .to_string()
);

// The still-valid shapes of the 8f0d3b6 test.
fork_case!(
    a_mapped_arguments_function_within_the_capture_limit_still_compiles_and_aliases,
    r##"
assert(typeof Function("a,".repeat(65534) + "a", "return arguments"), "function");
var f = Function("a", "var x; (() => x); arguments[0] = 7; return a;");
assert(f.call(null, 1), 7, "mapped arguments must still alias the parameter");
"##
    .to_string()
);

// ports TelegramMessenger/quickjs@3e236cb's test; the 32768-argument frames need more than the runner's 192 KiB stack
// (a verb cannot enter them), so the engine is given 8 MiB here.
fork_case!(
    a_direct_eval_with_too_many_closure_variables_is_a_syntax_error,
    r##"
var n = 32768;
var inner = Function("a,".repeat(n - 1) + "a",
    "return function(" + "a,".repeat(1000) + "z," + "a,".repeat(n - 1002) + "a" +
    "){return eval('z')}")();
var threw = null;
try { inner(); } catch (e) { threw = e; }
assert(threw instanceof SyntaxError, true,
       "the oversized direct-eval environment must be rejected with a SyntaxError, got " + threw);
"##
    .to_string(),
    true
);

// The still-valid shape of the 3e236cb test.
fork_case!(
    a_direct_eval_within_the_closure_limit_still_resolves,
    r##"
assert((function (z) { return eval("z"); })(42), 42);
"##
    .to_string()
);

// ports TelegramMessenger/quickjs@e9a41e4's test
fork_case!(a_closure_variable_lookup_past_the_limit_fails_the_compile, r##"
var n = 32768;
function nested(inner_body) {
    return "(function outer(" + "a,".repeat(n - 1) + "a) { if (0) eval('');" +
        " return function mid(" + "b,".repeat(n - 1) + "b) { if (0) eval('');" +
        "  return function inner() { " + inner_body + " }; }; })";
}
function compile_and_run(src) {
    try { return (0, eval)(src)()()(); } catch (e) { return e; }
}
var free_variable = compile_and_run(nested("var t = typeof x; if (0) eval(''); return t;"));
assert(free_variable instanceof SyntaxError, true, "a lookup through the eval variable objects must be rejected, got " + free_variable);
var with_scope = compile_and_run(nested("with ({}) { var t = typeof x; } if (0) eval(''); return t;"));
assert(with_scope instanceof SyntaxError, true, "a lookup through a with scope must be rejected, got " + with_scope);
var no_lookup = compile_and_run(nested("if (0) eval(''); return 1;"));
assert(no_lookup instanceof SyntaxError, true, "an eval environment past the limit must be rejected, got " + no_lookup);
"##.to_string());

// The still-valid shapes of the e9a41e4 test.
fork_case!(
    closure_variable_lookups_within_the_limit_still_compile_and_run,
    r##"
var n = 4;
function nested(inner_body) {
    return "(function outer(" + "a,".repeat(n - 1) + "a) { if (0) eval('');" +
        " return function mid(" + "b,".repeat(n - 1) + "b) { if (0) eval('');" +
        "  return function inner() { " + inner_body + " }; }; })";
}
function compile_and_run(src) {
    try { return (0, eval)(src)()()(); } catch (e) { return e; }
}
assert(compile_and_run(nested("var t = typeof x; if (0) eval(''); return t;")), "undefined");
assert(compile_and_run(nested("var t = typeof a + typeof b; if (0) eval(''); return t;")), "undefinedundefined");
"##
    .to_string()
);

// ports TelegramMessenger/quickjs@08c81d7's test
fork_case!(a_destructuring_parameter_past_the_parameter_limit_is_a_syntax_error, r##"
var names = [];
for (var i = 0; i < 65535; i++) names.push("_" + i.toString(36));
function compile(count, last) {
    try {
        return (0, eval)("(function (" + names.slice(0, count).join(",") + ", " + last + ") { return 1; })");
    } catch (e) { return e; }
}
for (var last of ["x", "[x]", "{x}", "{}"]) {
    var full = compile(65535, last);
    assert(full instanceof SyntaxError, true, "a parameter " + last + " past the limit must be rejected, got " + typeof full);
}
"##.to_string());

// The still-valid shapes of the 08c81d7 test.
fork_case!(
    parameters_within_the_limit_still_compile_and_destructure,
    r##"
var names = [];
for (var i = 0; i < 65535; i++) names.push("_" + i.toString(36));
function compile(count, last) {
    try {
        return (0, eval)("(function (" + names.slice(0, count).join(",") + ", " + last + ") { return 1; })");
    } catch (e) { return e; }
}
for (var last of ["x", "[x]", "{x}", "{}"])
    assert(typeof compile(65534, last), "function", "a parameter " + last + " within the limit must compile");
assert(typeof compile(65535, "...[x]"), "function", "a rest parameter takes no slot");
assert((0, eval)("(function (a, [b], {c}) { return a + b + c; })")(1, [2], {c: 3}), 6);
"##
    .to_string()
);

// ports TelegramMessenger/quickjs@e18e8f5's test: the script half; its allocator-failure half over-reads only, which shows under ASan alone
fork_case!(
    a_function_that_needs_an_implicit_binding_with_no_slot_left_is_a_syntax_error,
    r##"
var names = [];
for (var i = 0; i < 65535; i++) names.push("_" + i.toString(36));
function compile(count, head, tail) {
    try { return (0, eval)(head + " var " + names.slice(0, count).join(",") + "; " + tail); } catch (e) { return e; }
}
var cases = [
    ["(function f() {", "return arguments; })"],
    ["(function f() {", "return this; })"],
    ["(function f() {", "return new.target; })"],
    ["(function f() {", "return f; })"],
    ["(function f() {", "return () => arguments; })"],
    ["(function f() {", "return () => this; })"],
    ["(function f() {", "return () => new.target; })"],
    ["(function f() {", "return () => f; })"],
    ["(function f() {", "return () => () => arguments; })"],
    ["({ m() {", "return super.x; } }).m"],
    ["({ m() {", "return () => super.x; } }).m"],
    ["(class extends Object { constructor() {", "super(); } })"],
    ["(class extends Object { constructor() {", "(() => super())(); } })"],
];
for (var c of cases) {
    var full = compile(65535, c[0], c[1]);
    assert(full instanceof SyntaxError, true,
           c[0] + " " + c[1] + " needs a local slot and has none left: it must be rejected, got " + typeof full);
}
"##
    .to_string()
);

// The still-valid shapes of the e18e8f5 test.
fork_case!(implicit_bindings_within_the_variable_limit_still_compile_and_resolve, r##"
var names = [];
for (var i = 0; i < 65535; i++) names.push("_" + i.toString(36));
function compile(count, head, tail) {
    try { return (0, eval)(head + " var " + names.slice(0, count).join(",") + "; " + tail); } catch (e) { return e; }
}
assert(typeof compile(65000, "(function f() {", "return arguments; })"), "function");
assert(typeof compile(65535, "(function f() {", "return 1; })"), "function", "no implicit binding needs no slot");
assert(typeof compile(65534, "(function f() {", "return arguments; })"), "function", "one free slot is enough for arguments");
assert(compile(3, "(function f() {", "return [arguments.length, this, typeof f, (() => this)()]; })")
       .call(7, 1, 2).join(), "2,7,function,7");
"##.to_string());

// ports TelegramMessenger/quickjs@624540d's test
fork_case!(
    error_stack_trace_limit_setter_releases_the_value_it_replaces,
    r##"
function isLeaked(install) {
    let o = {};
    const ref = new WeakRef(o);
    install(o);
    o = null;
    return ref.deref() !== undefined;
}
const saved = Error.stackTraceLimit;
assert(isLeaked((o) => { Error.stackTraceLimit = o; Error.stackTraceLimit = 10; }), false);
assert(isLeaked((o) => {
    for (let i = 0; i < 100; i++) Error.stackTraceLimit = o;
    Error.stackTraceLimit = 10;
}), false);
assert(isLeaked((o) => { Error.stackTraceLimit = o; }), true);
Error.stackTraceLimit = saved;
{
    let calls = 0;
    Error.stackTraceLimit = {
        valueOf() { calls++; Error.stackTraceLimit = 3; return 2; },
    };
    let e;
    try { null.x; } catch (err) { e = err; }
    assert(calls, 1);
    assert(typeof e.stack, "string");
    assert(Error.stackTraceLimit, 3);
}
Error.stackTraceLimit = saved;
"##
    .to_string()
);

// ports TelegramMessenger/quickjs@ea1d0f5's test
fork_case!(
    a_non_callable_prepare_stack_trace_releases_its_value_on_every_path,
    r##"
function isLeaked(use) {
    let o = {};
    const ref = new WeakRef(o);
    Error.prepareStackTrace = o;
    use();
    Error.prepareStackTrace = undefined;
    o = null;
    return ref.deref() !== undefined;
}
assert(isLeaked(() => {}), false);
assert(isLeaked(() => { try { null.x; } catch {} }), false);
assert(isLeaked(() => { new Error("x"); }), false);
assert(isLeaked(() => { Error.captureStackTrace({}); }), false);
assert(isLeaked(() => {
    const limit = Error.stackTraceLimit;
    Error.stackTraceLimit = 0;
    for (let i = 0; i < 100; i++) Error.captureStackTrace({});
    Error.stackTraceLimit = limit;
}), false);
{
    let calls = 0;
    let f = () => { calls++; return "trace"; };
    const ref = new WeakRef(f);
    Error.prepareStackTrace = f;
    assert(new Error("x").stack, "trace");
    Error.prepareStackTrace = undefined;
    f = null;
    assert(calls, 1);
    assert(ref.deref(), undefined);
}
"##
    .to_string()
);

// ports TelegramMessenger/quickjs@6d30cf2's test
fork_case!(
    private_in_followed_by_an_escaped_identifier_is_a_syntax_error,
    r##"
var BS = String.fromCharCode(92);
function parseError(src, how) {
    try {
        if (how === "eval") (0, eval)(src); else new Function(src);
    } catch (e) { return e; }
    return undefined;
}
for (const how of ["function", "eval"]) {
    for (const src of [
        "#x in" + BS + "u0061",
        "#x in" + BS + "u{61}",
        "#x in" + BS + "u",
        "class C { #x; static m(o) { return #x in" + BS + "u0062 } }",
        "class C { #x; static m(o) { return #x i" + BS + "u006e o } }",
    ]) {
        var e = parseError(src, how);
        assert(typeof e, "object", src);
        assert(e instanceof SyntaxError, true, src);
        let n = 0;
        for (const k in e) n++;
        assert(n, 0, src);
    }
}
class C {
    #x = 1;
    static has(o) { return #x in o; }
}
assert(C.has(new C()), true);
assert(C.has({}), false);
"##
    .to_string()
);

// ports TelegramMessenger/quickjs@45c5b9b's test
fork_case!(
    a_weakref_stored_as_a_weakmap_value_of_its_own_target_does_not_abort,
    r##"
function symbolTargetWeakMapValue() {
    let key = Symbol("key");
    let ref = new WeakRef(key);
    const map = new WeakMap();
    map.set(key, ref);
    ref = undefined;
    key = undefined;
}
symbolTargetWeakMapValue();
function symbolTargetMapRecordFirst() {
    let key = Symbol("key");
    const map = new WeakMap();
    map.set(key, {});
    let ref = new WeakRef(key);
    map.set(key, ref);
    ref = undefined;
    key = undefined;
}
symbolTargetMapRecordFirst();
function symbolTargetHeldValue() {
    let key = Symbol("key");
    let ref = new WeakRef(key);
    const registry = new FinalizationRegistry(() => {});
    registry.register(key, ref);
    ref = undefined;
    key = undefined;
}
symbolTargetHeldValue();
function symbolTargetSurvivingWeakRef() {
    let key = Symbol("key");
    const ref = new WeakRef(key);
    const map = new WeakMap();
    map.set(key, ref);
    assert(ref.deref(), key);
    key = undefined;
    assert(ref.deref(), undefined);
}
symbolTargetSurvivingWeakRef();
function objectTargetWeakMapValue() {
    let key = {};
    let ref = new WeakRef(key);
    const map = new WeakMap();
    map.set(key, ref);
    ref = undefined;
    key = undefined;
}
objectTargetWeakMapValue();
function objectTargetSurvivingWeakRef() {
    let key = {};
    const ref = new WeakRef(key);
    const map = new WeakMap();
    map.set(key, ref);
    assert(ref.deref(), key);
    key = undefined;
    assert(ref.deref(), undefined);
}
objectTargetSurvivingWeakRef();
"##
    .to_string()
);

// ports TelegramMessenger/quickjs@d128cac's test: a symbol-keyed WeakMap value must not survive the runtime
fork_case!(
    a_weakmap_entry_keyed_by_a_live_symbol_does_not_keep_the_heap_at_teardown,
    r##"
var big = new Uint8Array(1 << 16);
var s = Symbol("key");
var wm = new WeakMap();
wm.set(s, {});
var wm2 = new WeakMap();
wm2.set(Symbol.iterator, [big]);
(function () { var own = Symbol("own"); wm.set(own, { own, big }); })();
"##
    .to_string()
);

// ports TelegramMessenger/quickjs@b163d1c's test: every scope operand is 16 bits wide, so a function with more than
// 65536 scopes is a SyntaxError and no scope number can alias another
fork_case!(
    a_function_with_more_than_65536_scopes_is_a_syntax_error,
    r##"
const blocks = n => "{;}".repeat(n);
function rejected(body) {
    try { Function(body); } catch (e) { return e instanceof SyntaxError; }
    return false;
}
assert(rejected(blocks(65536) + "{ let x = 1; return x; }"), true);
assert(rejected(blocks(65536) + "{ class C { #p = 1; static t(o) { return o.#p; } } return C.t(new C); }"), true);
assert(rejected(blocks(70000)), true);
// loop heads and catch clauses push scopes through other callers of push_scope; these forms declare too few
// variables to reach the variable limit first, so only the scope limit refuses them
assert(rejected("for (;;) ;".repeat(70000)), true);
assert(rejected("try {} catch (e) {}".repeat(40000)), true);
"##
    .to_string()
);

// a function body holds two scopes of its own, so 65534 empty blocks reach the limit exactly
fork_case!(
    the_scope_limit_is_exact_at_65534_blocks_in_a_function_body,
    r##"
const blocks = n => "{;}".repeat(n);
function rejected(body) {
    try { Function(body); } catch (e) { return e instanceof SyntaxError; }
    return false;
}
assert(rejected(blocks(65534)), false);
assert(rejected(blocks(65535)), true);
"##
    .to_string()
);

fork_case!(
    a_function_within_the_scope_limit_still_compiles_and_closes_over_its_blocks,
    r##"
const blocks = n => "{;}".repeat(n);
assert(Function(blocks(65000) + "{ let x = 1; { let y = 2; return (() => x + y)(); } }")(), 3);
"##
    .to_string()
);

// ports TelegramMessenger/quickjs@481af72's test: the short-circuit path of `f?.()` through a `with` object leaves the same stack depth as the call path
fork_case!(
    an_optional_call_through_a_with_scope_compiles_and_short_circuits,
    r##"
var call = new Function("o", "with (o) { var r = f?.(1, 2); } return r;");
assert(call({ f: null }), undefined);
assert(call({ f: undefined }), undefined);
assert(call({ f(a, b) { return this.k + a + b; }, k: 10 }), 13);

var chain = new Function("o", "with (o) { return [f?.(), g?.(3)?.x, typeof h?.()]; }");
var r = chain({ f() { return 1; }, g(v) { return { x: v }; }, h: null });
assert(r[0], 1);
assert(r[1], 3);
assert(r[2], "undefined");

var outer = new Function("o", "var f = null; with (o) { for (var i = 0; i < 3; i++) f?.(); } return i;");
assert(outer({}), 3);

var ev = new Function("o", "with (o) { return eval?.('1 + 1'); }");
assert(ev({}), 2);
"##
    .to_string()
);

fork_case!(
    a_plain_call_through_a_with_scope_still_works,
    r##"
var call = new Function("o", "with (o) { return f(1, 2); }");
assert(call({ f(a, b) { return this.k + a + b; }, k: 10 }), 13);
"##
    .to_string()
);

// ports TelegramMessenger/quickjs@2e52302's test: the ':' of a pattern key is required, so no other token stands in for it
fork_case!(
    a_destructuring_pattern_key_without_a_colon_is_a_syntax_error,
    r##"
function compile_error(src) {
    try { new Function(src); } catch (e) { return e.name; }
    return "none";
}
assert(compile_error('var {"a" + x} = {};'), "SyntaxError");
assert(compile_error('var {if + x} = {};'), "SyntaxError");
assert(compile_error('var {0 ...x} = [];'), "SyntaxError");
assert(compile_error('var x; ({[0] ...x} = []);'), "SyntaxError");
assert(compile_error('for (var {0 ...x} of []) ;'), "SyntaxError");
assert(compile_error('try {} catch ({0 ...x}) {}'), "SyntaxError");
assert(compile_error('function f({if { b, ...rest}) {}'), "SyntaxError");
// the look-ahead takes this regexp for a division and misses the rest element: an error a script can catch
var r = compile_error('function f({ a = function(){ if (x) /{/.test(y); }, ...r }) {}');
assert(r === "none" || r === "SyntaxError");
"##
    .to_string()
);

fork_case!(
    destructuring_patterns_with_string_numeric_computed_and_keyword_keys_still_bind,
    r##"
var { "a": a, 0: b, [1 + 1]: c, if: d, e, f = 6, ...rest } =
    { a: 1, 0: 2, 2: 3, if: 4, e: 5, z: 7 };
assert(a, 1);
assert(b, 2);
assert(c, 3);
assert(d, 4);
assert(e, 5);
assert(f, 6);
assert(rest.z, 7);
function g({ "k": [k0, ...ks], while: w = 9 }) { return k0 + ks.length + w; }
assert(g({ k: [1, 2, 3] }), 12);
"##
    .to_string()
);

/// The 0093 cells' shared script: the `log` array and the helpers that push to it.
const USING_HELPERS: &str = r##"
var log = [];
function res(name) { return { [Symbol.dispose]() { log.push("dispose " + name); } }; }
function closable() {
    return { [Symbol.iterator]() { return {
        next() { return { value: 1, done: false }; },
        return() { log.push("closed"); return {}; },
    }; } };
}
// each generator is suspended in the first `using` statement of a scope, then left with return(), throw() or next()
function leave(gen, how) {
    var g = gen(), r;
    log = [];
    g.next();
    try {
        r = how == "throw" ? g.throw("thrown") : how == "return" ? g.return(7) : g.next(res("b"));
        r = r.done + " " + r.value;
    } catch (e) { r = "caught " + e; }
    return r + ": " + log.join();
}
"##;

// ports TelegramMessenger/quickjs@c5ae9de's test: a `yield` in the first `using` of a scope still disposes and closes
// through return(), throw() and next()
fork_case!(
    a_yield_in_the_first_using_of_a_block_disposes_the_earlier_resources,
    [
        USING_HELPERS,
        r##"
function* block() { { using a = res("a"), b = yield 1; log.push("body"); } }
assert(leave(block, "return"), "true 7: dispose a");
assert(leave(block, "throw"), "caught thrown: dispose a");
assert(leave(block, "next"), "true undefined: body,dispose b,dispose a");

function* body() { using a = res("a"), b = yield 1; log.push("body"); }
assert(leave(body, "return"), "true 7: dispose a");
assert(leave(body, "next"), "true undefined: body,dispose b,dispose a");

function* for_head() { for (using a = res("a"), b = yield 1; ; ) { log.push("body"); break; } }
assert(leave(for_head, "return"), "true 7: dispose a");
assert(leave(for_head, "next"), "true undefined: body,dispose b,dispose a");

function* later() { { using a = res("a"); using b = yield 1; log.push("body"); } }
assert(leave(later, "return"), "true 7: dispose a");
"##
    ]
    .concat()
);
fork_case!(
    a_yield_in_a_using_inside_for_of_still_closes_the_iterator,
    [
        USING_HELPERS,
        r##"
function* in_for_of() { for (var x of closable()) { using a = yield 1; } }
assert(leave(in_for_of, "return"), "true 7: closed");
assert(leave(in_for_of, "throw"), "caught thrown: closed");
"##
    ]
    .concat()
);
fork_case!(
    a_yield_in_a_using_inside_try_finally_compiles_and_runs_the_finally,
    [
        USING_HELPERS,
        r##"
function* in_try() { try { { using a = yield 1; } } finally { log.push("finally"); } }
assert(leave(in_try, "return"), "true 7: finally");
assert(leave(in_try, "throw"), "caught thrown: finally");
"##
    ]
    .concat()
);
fork_case!(
    a_yield_in_a_using_inside_for_of_in_try_disposes_closes_and_finalizes,
    [
        USING_HELPERS,
        r##"
function* nested() {
    try {
        for (var x of closable()) { using a = res("a"), b = yield 1; }
    } finally {
        log.push("finally");
    }
}
assert(leave(nested, "return"), "true 7: dispose a,closed,finally");
"##
    ]
    .concat()
);

// ports quickjs-ng@25a005b4c's test (tests/bug1835.js, ng#1844): freeing a WeakMap whose values are symbols that are also its keys
fork_case!(
    freeing_a_weakmap_whose_values_are_symbols_that_are_also_its_keys_is_sound,
    r##"
function f() {
    var o = {};
    var m = new WeakMap(), b = Symbol("b");
    m.set(o, b);
    m.set(b, 1);
    assert(m.get(o), b);
    assert(m.get(b), 1);
    b = undefined;
    m = undefined;
}
f();
function g() {
    var o = {};
    var m = new WeakMap(), a = Symbol("a"), b = Symbol("b"), c = Symbol("c");
    m.set(o, a);
    m.set(a, b);
    m.set(b, c);
    m.set(c, 1);
    a = b = c = undefined;
    m = undefined;
}
g();
// freed when the runtime is freed
const m = new WeakMap();
const a = Symbol("a"), b = Symbol("b");
m.set(a, b);
m.set(b, a);
assert(m.get(a), b);
assert(m.get(b), a);
"##
    .to_string()
);

// ports quickjs-ng@3d5cb148a's test (tests/regexp-delete-lastindex-recompile.js, ng#1827): a global regexp whose lastIndex
// recompiles it frees the bytecode a replace had already read, and the unrelated regexp takes the freed block, so a
// replace that still reads it deletes the wrong text
fork_case!(
    a_regexp_recompiled_by_its_own_last_index_does_not_delete_with_freed_bytecode,
    r##"
const regexp = new RegExp("a", "g");
let unrelated;
Object.defineProperty(regexp, "constructor", {
    get() {
        regexp.lastIndex = {
            valueOf() {
                regexp.compile("b", "g");
                unrelated = new RegExp("c", "g");
                return 0;
            },
        };
        return RegExp;
    },
});
assert("ccc".replace(regexp, ""), "ccc");
assert(regexp.source, "b");
assert(unrelated.source, "c");
"##
    .to_string()
);

/// Cycle garbage past the engine's collection threshold, so a collection runs in the middle of a script. The
/// runner exposes no gc(); the reclaimed-generator control below proves the churn collects.
const GC_CHURN: &str = r##"
function gc() { for (var i = 0; i < 60000; i++) { var c = {}; c.self = c; } }
var leaked = null;
function alive(ref, what) {
    gc();
    assert(ref.deref() !== undefined, true, what + ": the frame value was collected while a closure still reads it");
}
"##;

macro_rules! gc_case {
    ($name:ident, $body:expr) => {
        fork_case!($name, format!("{GC_CHURN}\n{}", $body));
    };
}

// ports TelegramMessenger/quickjs@5e4785a's test (quickjs-ng#1910): a closure opened by a generator's parameter
// initialiser keeps the generator's frame values alive.
gc_case!(
    a_generator_parameter_initialiser_closure_over_this_keeps_this_alive,
    r##"
var ref;
(function () {
    function* gen(a = (leaked = () => this)) { yield 1; }
    const o = { tag: "this" };
    ref = new WeakRef(o);
    o.g = gen.call(o);
})();
alive(ref, "this in a parameter initialiser");
assert(leaked().tag, "this");
assert(leaked().g.next().value, 1);
"##
);

gc_case!(
    an_async_generator_parameter_initialiser_closure_over_this_keeps_this_alive,
    r##"
var ref;
(function () {
    async function* gen(a = (leaked = () => this)) { yield 1; }
    const o = { tag: "async this" };
    ref = new WeakRef(o);
    o.g = gen.call(o);
})();
alive(ref, "this in an async generator parameter initialiser");
assert(leaked().tag, "async this");
leaked().g.next().then(
    (r) => { if (r.value !== 1) globalThis.__err = "async this: the generator yielded " + r.value; },
    (e) => { globalThis.__err = "async this: " + String(e); });
"##
);

gc_case!(
    a_generator_parameter_initialiser_closure_over_its_own_name_keeps_the_frame_alive,
    r##"
var ref;
(function () {
    const gen = function* self(o, a = (leaked = () => self)) {};
    const o = { tag: "name" };
    ref = new WeakRef(o);
    o.g = gen(o);
})();
alive(ref, "the function name in a parameter initialiser");
assert(typeof leaked(), "function");
"##
);

gc_case!(
    a_generator_parameter_initialiser_closure_over_arguments_keeps_them_alive,
    r##"
var ref;
(function () {
    function* gen(a = (leaked = () => arguments)) {}
    const g = gen(undefined, 2);
    const args = leaked();
    ref = new WeakRef(args);
    args.g = g;
})();
alive(ref, "arguments in a parameter initialiser");
assert(leaked().length, 2);
"##
);

gc_case!(
    a_mapped_argument_shared_with_a_generator_body_closure_survives_a_collection,
    r##"
var GeneratorFunction = (function* () {}).constructor;
var AsyncGeneratorFunction = (async function* () {}).constructor;
[GeneratorFunction, AsyncGeneratorFunction].forEach(function (ctor) {
    var ref;
    (function () {
        const gen = ctor("a", "arguments; leaked = (v) => (v ? (a = v) : a); yield;");
        const g = gen(0);
        g.next();
        const o = { g, tag: "mapped" };
        ref = new WeakRef(o);
        leaked(o);
    })();
    alive(ref, "a mapped argument shared with a closure of the body");
    assert(leaked().tag, "mapped");
});
"##
);

gc_case!(
    a_mapped_arguments_object_outliving_its_generator_survives_a_collection,
    r##"
var GeneratorFunction = (function* () {}).constructor;
var ref;
(function () {
    const gen = GeneratorFunction("a", "leaked = arguments; yield;");
    const g = gen(0);
    g.next();
    const o = { g, tag: "arguments" };
    ref = new WeakRef(o);
    leaked[0] = o;
})();
alive(ref, "the mapped arguments object");
assert(leaked[0].tag, "arguments");
assert(leaked[0].g.next().done, true);
"##
);

gc_case!(
    a_generator_held_only_by_its_own_frame_survives_a_collection,
    r##"
var GeneratorFunction = (function* () {}).constructor;
var ref;
(function () {
    const gen = GeneratorFunction("self", "leaked = arguments; self = yield 1; yield 2;");
    const g = gen(0);
    ref = new WeakRef(g);
    g.next();
    g.next(g);
})();
alive(ref, "a generator held by its own frame");
assert(leaked[0].next().done, true);
"##
);

// Controls: the shapes the fix must keep working.
gc_case!(
    a_generator_whose_initialiser_closure_reads_a_parameter_still_runs_after_a_collection,
    r##"
(function () {
    function* gen(a = (leaked = () => a)) { yield a; }
    const g = gen();
    leaked = null;
    gc();
    assert(g.next().done, false);
})();
"##
);

gc_case!(
    a_generator_whose_prologue_throws_leaves_its_initialiser_closure_usable,
    r##"
const o = { tag: "throw" };
(function () {
    function* gen(a = (leaked = () => this), b = (() => { throw o; })()) {}
    let thrown;
    try { gen.call(o); } catch (e) { thrown = e; }
    assert(thrown, o);
})();
gc();
assert(leaked().tag, "throw");
"##
);

gc_case!(
    a_dropped_generator_with_an_initialiser_closure_is_still_reclaimed,
    r##"
var ref;
(function () {
    function* gen(a = (leaked = () => this)) {}
    const o = {};
    ref = new WeakRef(o);
    o.g = gen.call(o);
})();
leaked = null;
gc();
assert(ref.deref(), undefined, "the cycle is garbage once nothing reads it, so the churn collected it");
"##
);

// A string that became a property name stays an atom while any value holds it, even once the object is gone, so
// appending to the function's only reference to it must copy. Lengths run over the allocator's size classes, where the
// string has room to spare.
fork_case!(concatenating_onto_a_string_that_was_a_property_name_leaves_the_name_alone, r##"
function holder(n, ch) { var o = {}; var t = ch.repeat(n); o[t] = 1; return t; }
var bad = [];
for (var n = 1; n <= 400; n++) {
    for (var ch of ["k", "Ā"]) {
        var u = holder(n, ch) + "b";
        var fresh = ch.repeat(n) + "b";
        var o = {};
        o[u] = 1;
        o[fresh] = 2;
        var keys = Object.keys(o);
        if (u !== fresh || keys.length !== 1 || keys[0] !== fresh || o[u] !== 2 || o[fresh] !== 2 || keys[0].length !== n + 1)
            bad.push(n + (ch === "k" ? "" : "w"));
    }
}
assert(bad.length, 0, "the name is not the same property for lengths " + bad.slice(0, 12).join(","));
"##.to_string());
