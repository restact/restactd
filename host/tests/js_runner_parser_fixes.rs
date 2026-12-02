//! Parser and teardown bugs fixed in TelegramMessenger/quickjs and quickjs-ng that valid verb code, or a verb that
//! compiles a caller-supplied snippet, reaches on the wasm32 build of the runner (stackumi/restactd#1880). Each
//! cell runs the real js_runner.wasm under wasmtime. A parser fault there is an uncatchable InternalError that ends
//! the call, so a red cell shows as an error answer; a teardown that finds live objects shows as the runner's
//! `unreachable` backstop. The three out-of-memory leaks (a prototype, an element function and an assigned value
//! dropped on a refused allocation) are native-only cells in memlimit-asan.c: which allocation is refused depends
//! on the heap in use. Skipped when the runner is not built; a panic under `RESTACT_REQUIRE_JS=1`.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod js_runner_support;
use js_runner_support::{run, shared, Opts, Outcome};

/// Runs `script` with `input` and answers the returned text, or the outcome when the call did not return.
fn answer(script: &str, input: &str) -> String {
    let Some(sh) = shared() else { return String::new() };
    let opts = Opts { fuel: 40_000_000_000, input: input.as_bytes().to_vec(), ..Opts::default() };
    match run(sh, script, &opts).outcome {
        Outcome::Returned(dump) => {
            let bytes: Vec<u8> = dump
                .split("U8(")
                .skip(1)
                .filter_map(|p| p.split(')').next()?.parse().ok())
                .collect();
            if dump.contains("List(") {
                String::from_utf8_lossy(&bytes).into_owned()
            } else {
                dump
            }
        }
        other => format!("{other:?}"),
    }
}

/// A verb that compiles the snippet its caller sends, as an expression-evaluating or templating verb does.
const COMPILE: &str = r##"function invoke(i){ var src = JSON.parse(i).src; try { new Function(src); return 'accepted'; } catch (e) { return e.name; } }"##;

fn compile_answer(src: &str) -> String {
    let input = format!("{{\"src\":{}}}", serde_json::to_string(src).unwrap());
    answer(COMPILE, &input)
}

// ports TelegramMessenger/quickjs@d128cac: a symbol-keyed WeakMap value is a counted reference the final collection
// never sees, so the runner's teardown found live objects and ended the call
#[test]
fn a_verb_that_keys_a_weakmap_by_a_live_symbol_answers() {
    let verb = r##"
var s = Symbol("key"), wm = new WeakMap();
wm.set(s, {});
function invoke(i) { return "done"; }"##;
    assert_eq!(answer(verb, ""), "done");
}

// ports TelegramMessenger/quickjs@b163d1c: scope 65536 was emitted as scope 0 and resolved names in an unrelated block
#[test]
fn a_snippet_with_more_than_65535_scopes_is_refused_as_a_syntax_error() {
    let blocks = "{;}".repeat(65536);
    assert_eq!(compile_answer(&format!("{blocks}{{ let x = 1; return x; }}")), "SyntaxError");
    assert_eq!(compile_answer(&"{;}".repeat(70000)), "SyntaxError");
}

#[test]
fn a_snippet_within_the_scope_limit_still_compiles() {
    let blocks = "{;}".repeat(65000);
    assert_eq!(compile_answer(&format!("{blocks}{{ let x = 1; {{ let y = 2; return x + y; }} }}")), "accepted");
}

// ports TelegramMessenger/quickjs@481af72: the short-circuit path of `f?.()` through `with` was one value deeper
#[test]
fn an_optional_call_through_a_with_scope_runs_in_a_verb() {
    let verb = r##"
function invoke(i) {
    var call = new Function("o", "with (o) { var r = f?.(1, 2); } return r;");
    return [call({ f: null }), call({ f: undefined }), call({ f(a, b) { return this.k + a + b; }, k: 10 })].join();
}"##;
    assert_eq!(answer(verb, ""), ",,13");
}

#[test]
fn a_plain_call_through_a_with_scope_runs_in_a_verb() {
    let verb = r##"
function invoke(i) {
    return String(new Function("o", "with (o) { return f(1, 2); }")({ f(a, b) { return this.k + a + b; }, k: 10 }));
}"##;
    assert_eq!(answer(verb, ""), "13");
}

// ports TelegramMessenger/quickjs@2e52302: any token was swallowed where the ':' of a pattern key belongs
#[test]
fn a_pattern_key_without_a_colon_is_refused_as_a_syntax_error() {
    for src in [
        r#"var {"a" + x} = {};"#,
        "var {if + x} = {};",
        "var {0 ...x} = [];",
        "var x; ({[0] ...x} = []);",
        "function f({if { b, ...rest}) {}",
    ] {
        assert_eq!(compile_answer(src), "SyntaxError", "{src}");
    }
}

#[test]
fn a_pattern_with_string_numeric_computed_and_keyword_keys_still_compiles() {
    assert_eq!(compile_answer(r#"var { "a": a, 0: b, [1 + 1]: c, if: d, e, f = 6, ...rest } = {};"#), "accepted");
}

// ports TelegramMessenger/quickjs@c5ae9de: the verb itself is valid code; a `yield` in the first `using` of a scope
// made the runner refuse the whole script with "inconsistent stack size"
const USING_VERB: &str = r##"
var log = [];
function res(name) { return { [Symbol.dispose]() { log.push("dispose " + name); } }; }
function* in_try() { try { { using a = yield 1; } } finally { log.push("finally"); } }
function* block() { { using a = res("a"), b = yield 1; log.push("body"); } }
function invoke(i) {
    var out = [];
    [in_try, block].forEach(function (gen) {
        var g = gen(); log = [];
        g.next();
        var r = g.return(7);
        out.push(r.done + " " + r.value + ": " + log.join());
    });
    return out.join(" | ");
}"##;

#[test]
fn a_generator_that_yields_in_its_first_using_declaration_is_disposed_on_return() {
    assert_eq!(answer(USING_VERB, ""), "true 7: finally | true 7: dispose a");
}

// ports quickjs-ng@25a005b4c (ng#1844): freeing a WeakMap whose values are symbols that are also its keys
#[test]
fn a_verb_that_drops_a_weakmap_of_symbol_keys_and_values_answers() {
    let verb = r##"
function invoke(i) {
    var o = {}, m = new WeakMap(), a = Symbol("a"), b = Symbol("b"), c = Symbol("c");
    m.set(o, a); m.set(a, b); m.set(b, c); m.set(c, 1);
    a = b = c = undefined;
    m = undefined;
    return "done";
}"##;
    assert_eq!(answer(verb, ""), "done");
}
