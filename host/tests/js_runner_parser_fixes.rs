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
