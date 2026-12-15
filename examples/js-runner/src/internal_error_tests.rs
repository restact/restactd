//! A script can build an uncatchable error with `throw new InternalError()` (the engine marks every InternalError it
//! builds so that out-of-memory and its kin cannot be caught). That grants no authority: it skips the script's own
//! catch, finally and disposal, and the call ends `script-error`. The runner's codes come only from its own records, never from
//! an error's class, so a forged tag stays forged (ADR-0147); the runner runs no JavaScript of its own that a skipped
//! `finally` could leave undone. The composed-callee cell is the `jie:caller` rows of `scripts/spike-smoke.sh`.

use super::pending_jobs_tests::REFUSAL;
use super::refusal_backstop_tests::{probe, HEAP};
use super::stack_interrupt_tests::{all_answer, answer, swallowing_paths};
use super::MIN_SCRIPT_HEAP_BYTES;

/// The error the script threw, not the refusal of a call that ended with a job queued: both are `script-error`, and only the
/// first shows the uncatchable error got through the site under test.
fn threw_script_error(a: &str) -> bool {
    a.starts_with("error:script-error:") && !a.contains(REFUSAL)
}

/// `throw new InternalError()` inside try/catch/finally skips both clauses and ends the call `script-error`.
#[test]
fn a_thrown_internal_error_skips_catch_and_finally_and_ends_script_error() {
    let script = "var trace = ''; function invoke(i) { try { throw new InternalError('boom'); } catch (e) { trace += 'c'; } finally { trace += 'f'; } return 'escaped'; }";
    let got = answer(script, HEAP, None);
    assert!(threw_script_error(&got), "want script-error, got {got}");
    assert_eq!(probe(script, HEAP, None, false, false), "refused=false tripped=false trace=", "a catch or finally ran");
}

/// Control: an ordinary Error runs both clauses, so the cell above reaches its try.
#[test]
fn a_thrown_error_runs_catch_and_finally() {
    let script = "var trace = ''; function invoke(i) { try { throw new Error('boom'); } catch (e) { trace += 'c'; } finally { trace += 'f'; } return 'escaped'; }";
    assert_eq!(answer(script, HEAP, None), "ok:escaped");
    assert_eq!(probe(script, HEAP, None, false, false), "refused=false tripped=false trace=cf");
}

/// A Promise executor does not absorb it: an uncatchable error passes through every builtin that catches errors, so the call
/// ends `script-error` as it does outside one.
#[test]
fn an_internal_error_in_a_promise_executor_ends_the_call_as_script_error() {
    let script =
        "function invoke(i) { new Promise(function () { throw new InternalError('boom'); }); return 'escaped'; }";
    let got = answer(script, HEAP, None);
    assert!(threw_script_error(&got), "want script-error, got {got}");
}

/// Building one runs no `Error.prepareStackTrace` (the engine builds an uncatchable error with no script running). An ordinary
/// Error does run it, so the hook is reachable.
#[test]
fn constructing_an_internal_error_runs_no_prepare_stack_trace_hook() {
    let make = |class: &str| {
        format!("var trace = ''; Error.prepareStackTrace = function () {{ trace += 'p'; return ''; }}; function invoke(i) {{ new {class}('x'); return 'escaped'; }}")
    };
    assert_eq!(
        probe(&make("Error"), HEAP, None, false, false),
        "refused=false tripped=false trace=p",
        "control: the hook must run for an Error"
    );
    assert_eq!(
        probe(&make("InternalError"), HEAP, None, false, false),
        "refused=false tripped=false trace=",
        "the hook ran for an InternalError"
    );
}

/// A host-error tag in the message of a script-built InternalError is the script's own text: never a runner code, never
/// attested as the host's (memory-limit 507, cpu-budget 429).
#[test]
fn a_forged_runner_code_in_an_internal_errors_message_stays_forged() {
    for code in ["memory-limit", "cpu-budget", "internal"] {
        let script =
            format!("function invoke(i) {{ throw new InternalError('\\x01restact-host-error\\x01{code}\\x01x'); }}");
        let got = answer(&script, HEAP, None);
        assert!(got.starts_with("error:invalid-input:"), "{code}: want invalid-input, got {got}");
    }
}

/// Every site where a builtin catches the error its callee raised: a value shaped like an uncatchable error is still an
/// ordinary error there. The body runs once, the builtin takes the error as it does any other, and the call answers.
#[test]
fn values_shaped_like_an_internal_error_stay_catchable_at_every_swallowing_site() {
    let forged = [
        ("a plain object named InternalError", "throw { name: 'InternalError', message: 'interrupted' };"),
        (
            "an Error with the InternalError prototype",
            "throw Object.setPrototypeOf(new Error('x'), InternalError.prototype);",
        ),
        (
            "an Error constructed with InternalError as new.target",
            "throw Reflect.construct(Error, ['x'], InternalError);",
        ),
        ("a Proxy around an InternalError", "throw new Proxy(new InternalError('x'), {});"),
        ("a subclass of Error", "class E extends Error {} throw new E('x');"),
        ("a primitive", "throw 'interrupted';"),
    ];
    for (name, throw_it) in forged {
        let body = format!("ran++; {throw_it}");
        let cells: Vec<(&str, String)> = swallowing_paths()
            .into_iter()
            .map(|(n, s)| {
                (
                    n,
                    format!(
                        "var ran = 0; function invoke(i) {{ {} return 'answered:' + ran; }}",
                        s.replace("{B}", &body)
                    ),
                )
            })
            .collect();
        all_answer(
            &cells,
            MIN_SCRIPT_HEAP_BYTES,
            Some(3),
            &|a| a == "ok:answered:1",
            &format!("ok:answered:1 for {name}"),
        );
    }
}

/// A real InternalError a script built is uncatchable wherever it is raised, so it ends the call as `script-error` at every
/// swallowing site and runs no code after it.
#[test]
fn a_script_built_internal_error_ends_the_call_as_script_error_at_every_swallowing_site() {
    let cells: Vec<(&str, String)> = swallowing_paths()
        .into_iter()
        .map(|(n, s)| {
            (
                n,
                format!(
                    "function invoke(i) {{ {} return 'escaped'; }}",
                    s.replace("{B}", "throw new InternalError('x');")
                ),
            )
        })
        .collect();
    all_answer(
        &cells,
        MIN_SCRIPT_HEAP_BYTES,
        Some(3),
        &|a| threw_script_error(a),
        "error:script-error from the thrown InternalError, not the pending-work refusal",
    );
}
