//! Cells for the engine rebase onto rquickjs 0.15 (restactd#2035) that no other suite names: a native-frame error built
//! while it is already uncatchable runs no script, an in-place string append keeps the hash caches and the atom table
//! honest, iterator-helper drops keep their poll and their stack bound, and the bridge never makes an error the engine
//! treats as its own. Each cell says whether it is red (a defect the rebase must remove) or a guard that stays green.

use super::{install_globals, new_runtime, run, EngineGuard, MAX_INTERRUPT_TICKS, SCRIPT_HEAP_BYTES};
use rquickjs::{CatchResultExt, Context, Function, Value};

fn ok(script: &str, what: &str) -> String {
    match run(script.as_bytes(), b"") {
        Ok(out) => String::from_utf8_lossy(&out).into_owned(),
        Err(e) => panic!("{what}: the call ended {}: {}", e.code, e.message),
    }
}

/// A string of 2**29 characters built by doubling (a rope, a few kilobytes of heap). A flat empty receiver that
/// concatenates two of them is one character over the limit and raises "string too long" from the builtin's own frame
/// before any flattening, and so does the interpreter's own addition.
const BIG: &str = "var s = 'a'; for (var k = 0; k < 29; k++) { s = s + s; }";

mod native_frame_error_runs_no_script {
    use super::*;

    /// Runs invoke(), which provokes the error and counts every call of the hook. The call may end as an uncatchable
    /// error or return; the counters are read through the globals object, which runs no script. Returns the hook count.
    /// Red while the engine builds the error's backtrace (and so calls the hook) before it marks the error uncatchable.
    fn hook_calls(setup: &str, trigger: &str) -> i32 {
        let script = format!(
            "{setup}\nfunction invoke(i){{ {BIG} globalThis.reached = 1; \
             try {{ {trigger}; globalThis.nothrow = 1; }} catch (e) {{ globalThis.caught = String(e && e.message); }} return 'done'; }}"
        );
        let (rt, _tripped, _) = new_runtime(MAX_INTERRUPT_TICKS, SCRIPT_HEAP_BYTES).unwrap();
        let ctx = Context::full(&rt).unwrap();
        let _engine = EngineGuard::new(&ctx);
        ctx.with(|ctx| {
            install_globals(&ctx).unwrap();
            ctx.eval::<(), _>(script).catch(&ctx).unwrap();
            let f: Function = ctx.globals().get("invoke").unwrap();
            let outcome = f.call::<_, Value>((String::new(),)).catch(&ctx);
            let g = ctx.globals();
            let int = |name: &str| g.get::<_, Option<i32>>(name).unwrap().unwrap_or(0);
            assert_eq!(int("reached"), 1, "the script never reached the trigger ({trigger})");
            assert_eq!(int("nothrow"), 0, "the trigger raised nothing ({trigger}); the cell proves nothing");
            // The engine's own message, whether the script caught it or the call ended with it.
            let message = match outcome {
                Err(e) => e.to_string(),
                Ok(_) => g.get::<_, Option<String>>("caught").unwrap().unwrap_or_default(),
            };
            assert!(
                message.contains("string too long"),
                "the trigger must raise 'string too long', not another error ({trigger}): {message}"
            );
            int("cb")
        })
    }

    const PREPARE: &str = "Error.prepareStackTrace = function(){ globalThis.cb = (globalThis.cb | 0) + 1; return ''; };";
    const LIMIT: &str =
        "Error.stackTraceLimit = { valueOf(){ globalThis.cb = (globalThis.cb | 0) + 1; return 5; } };";

    const TRIGGERS: [(&str, &str); 2] = [
        ("String.prototype.concat on a flat receiver", "''.concat(s, s)"),
        ("the interpreter's addition", "s + s"),
    ];

    #[test]
    fn a_prepare_stack_trace_hook_is_not_called_while_string_too_long_is_raised() {
        let bad: Vec<String> = TRIGGERS
            .iter()
            .filter_map(|(name, trigger)| {
                let n = hook_calls(PREPARE, trigger);
                (n != 0).then(|| format!("  {name}: the hook ran {n} time(s)"))
            })
            .collect();
        assert!(bad.is_empty(), "script ran while an engine error was built:\n{}", bad.join("\n"));
    }

    #[test]
    fn a_stack_trace_limit_that_coerces_is_not_called_while_string_too_long_is_raised() {
        let bad: Vec<String> = TRIGGERS
            .iter()
            .filter_map(|(name, trigger)| {
                let n = hook_calls(LIMIT, trigger);
                (n != 0).then(|| format!("  {name}: valueOf ran {n} time(s)"))
            })
            .collect();
        assert!(bad.is_empty(), "script ran while an engine error was built:\n{}", bad.join("\n"));
    }

    /// Control, green throughout: an error the script makes itself still builds its trace through the hook.
    #[test]
    fn a_script_made_error_still_calls_the_hook() {
        let script = format!(
            "{PREPARE}\nfunction invoke(i){{ new Error('mine').stack; return String(globalThis.cb | 0); }}"
        );
        assert_eq!(ok(&script, "script-made error"), "1");
    }
}

mod in_place_append {
    use super::*;

    /// Strings built by the paths that write into a fresh block (repeat, pad, join, concat, slice) hash like the
    /// same characters written as a literal, before and after they are appended to. Guard. The in-place append is
    /// not reached from here (the runner's allocator reports the exact block size, so no string has room to grow);
    /// memlimit-asan.c runs those cells on an allocator that rounds blocks up.
    #[test]
    fn strings_built_by_the_copying_builtins_hash_like_their_characters() {
        let script = "function invoke(i){ var bad = [];
            var n = 1500, lit = 'ab'.repeat(n / 2);
            var routes = {
              repeat: function(){ return 'ab'.repeat(n / 2); },
              padEnd: function(){ return 'a'.padEnd(n, 'ba').slice(0, n); },
              padStart: function(){ return 'ab'.padStart(n, 'ab'); },
              join: function(){ return new Array(n / 2 + 1).join('ab'); },
              concat: function(){ return 'ab'.concat('ab'.repeat(n / 2 - 1)); },
              slice: function(){ return ('c' + 'ab'.repeat(n / 2)).slice(1); },
              plus: function(){ var t = ''; for (var k = 0; k < n / 2; k++) t += 'ab'; return t; },
            };
            for (var name in routes) {
              var m = new Map(); m.set(routes[name](), 1); m.set(routes[name]() + 'z', 2);
              var hashed = function(){ var t = routes[name](); m.get(t); return t; };
              if (m.get(routes[name]()) !== 1) bad.push(name + ' before');
              if (m.get(hashed() + 'z') !== 2) bad.push(name + ' after');
              if (new Set([routes[name]()]).has(lit) !== true) bad.push(name + ' set');
            }
            return bad.length ? bad.join() : 'ok'; }";
        assert_eq!(ok(script, "builder routes"), "ok");
    }
}

mod iterator_drop {
    use crate::builtin_abort_tests::expect_abort;
    use crate::stack_interrupt_tests::{all_answer, answer, stack_limit_answer, BIG_HEAP};

    /// 2**53-1 steps of the drop loop over a built-in iterator, the shape whose loop sits in the shared
    /// next-and-drop function, end as cpu-budget under a tick cap, bare and caught. Guard.
    #[test]
    fn dropping_the_longest_count_from_a_built_in_iterator_ends_as_cpu_budget() {
        let cells = [
            ("keys, 2**53-1", "Array.prototype.keys.call({ length: 2 ** 53 - 1 }).drop(2 ** 53 - 1).next()"),
            ("values, 2**53-1", "Array.prototype.values.call({ length: 2 ** 53 - 1 }).drop(2 ** 53 - 1).next()"),
            ("entries, 2**53-1", "Array.prototype.entries.call({ length: 2 ** 53 - 1 }).drop(2 ** 53 - 1).next()"),
            ("keys, Infinity", "Array.prototype.keys.call({ length: 2 ** 53 - 1 }).drop(Infinity).next()"),
            (
                "two drops",
                "Array.prototype.values.call({ length: 2 ** 53 - 1 }).drop(2 ** 52).drop(2 ** 52).next()",
            ),
            (
                "a map between",
                "Array.prototype.values.call({ length: 2 ** 53 - 1 }).map(function (x) { return x; }).drop(2 ** 53 - 1).next()",
            ),
        ];
        for (name, body) in cells {
            expect_abort(&format!("drop: {name} bare"), &format!("function invoke(i){{ {body}; return 'done'; }}"));
            expect_abort(
                &format!("drop: {name} caught"),
                &format!("function invoke(i){{ try {{ {body}; }} catch (e) {{ return 'caught'; }} return 'done'; }}"),
            );
        }
    }

    /// A chain of drop helpers that each skip one item steps the helper below through the drop loop, one native frame per
    /// link, so the chain ends as the stack limit and never faults. Guard.
    #[test]
    fn a_deep_chain_of_drop_helpers_ends_as_the_stack_limit() {
        let chain = |step: &str| {
            format!(
                "function invoke(i){{ var it = [1, 2].values(); for (var k = 0; k < 100000; k++) it = {step}; return String(it.next().done); }}"
            )
        };
        let cells = [
            ("drop(1)", chain("it.drop(1)")),
            ("drop(1) over take", chain("(k % 2 ? it.drop(1) : it.take(5))")),
            ("drop(1) over map", chain("(k % 2 ? it.drop(1) : it.map(function (x) { return x; }))")),
        ];
        let limit = stack_limit_answer();
        all_answer(&cells, BIG_HEAP, None, &|a| a == limit, &limit);
    }

    /// Control: a short chain of drops answers.
    #[test]
    fn a_short_chain_of_drop_helpers_still_steps() {
        let script = "function invoke(i){ var it = [1, 2, 3, 4, 5].values(); for (var k = 0; k < 3; k++) it = it.drop(1); \
            return String(it.next().value) + String(it.next().done); }";
        assert_eq!(answer(script, BIG_HEAP, None), "ok:4false");
    }
}

/// The bridge throws through Exception::throw_message, a plain Error. An rquickjs::Error::Unknown or a throw_internal makes
/// an InternalError, which the engine treats as uncatchable, so no runner path may produce either.
#[test]
fn no_runner_path_makes_an_unknown_error_or_an_internal_throw() {
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut scanned = 0;
    let mut anchor = false;
    let mut hits = Vec::new();
    for entry in std::fs::read_dir(&dir).unwrap() {
        let path = entry.unwrap().path();
        let name = path.file_name().unwrap().to_string_lossy().into_owned();
        if !name.ends_with(".rs") || name.ends_with("_tests.rs") {
            continue;
        }
        let text = std::fs::read_to_string(&path).unwrap();
        scanned += 1;
        anchor |= text.contains("throw_message(");
        for (n, line) in text.lines().enumerate() {
            let code = line.split("//").next().unwrap_or("");
            if code.contains("Error::Unknown") || code.contains("throw_internal") || code.contains("Unknown =>") {
                hits.push(format!("{name}:{}: {}", n + 1, line.trim()));
            }
        }
    }
    assert!(scanned >= 3, "scanned only {scanned} source files: the gate no longer looks at the runner");
    assert!(anchor, "the bridge's throw_message anchor is gone: update this gate with the new way errors are thrown");
    assert!(hits.is_empty(), "a runner path makes an error the engine treats as its own:\n{}", hits.join("\n"));
}
