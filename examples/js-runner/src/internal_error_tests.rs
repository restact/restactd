//! A script can build an uncatchable error with `throw new InternalError()` (the engine marks every InternalError it
//! builds so that out-of-memory and its kin cannot be caught). That grants no authority: it skips the script's own
//! catch, finally and disposal, and the call ends `script-error`. The runner's codes come only from its own records, never from
//! an error's class, so a forged tag stays forged (ADR-0147); the runner runs no JavaScript of its own that a skipped
//! `finally` could leave undone. The composed-callee cell is the `jie:caller` rows of `scripts/spike-smoke.sh`.

use super::refusal_backstop_tests::{probe, HEAP};
use super::stack_interrupt_tests::answer;

/// `throw new InternalError()` inside try/catch/finally skips both clauses and ends the call `script-error`.
#[test]
fn a_thrown_internal_error_skips_catch_and_finally_and_ends_script_error() {
    let script = "var trace = ''; function invoke(i) { try { throw new InternalError('boom'); } catch (e) { trace += 'c'; } finally { trace += 'f'; } return 'escaped'; }";
    let got = answer(script, HEAP, None);
    assert!(got.starts_with("error:script-error:"), "want script-error, got {got}");
    assert_eq!(probe(script, HEAP, None, false, false), "refused=false tripped=false trace=", "a catch or finally ran");
}

/// Control: an ordinary Error runs both clauses, so the cell above reaches its try.
#[test]
fn a_thrown_error_runs_catch_and_finally() {
    let script = "var trace = ''; function invoke(i) { try { throw new Error('boom'); } catch (e) { trace += 'c'; } finally { trace += 'f'; } return 'escaped'; }";
    assert_eq!(answer(script, HEAP, None), "ok:escaped");
    assert_eq!(probe(script, HEAP, None, false, false), "refused=false tripped=false trace=cf");
}

/// A Promise executor no longer absorbs it: an uncatchable error passes through every builtin that catches errors, so the call
/// ends `script-error` as it does outside one.
#[test]
fn an_internal_error_in_a_promise_executor_ends_the_call_as_script_error() {
    let script = "function invoke(i) { new Promise(function () { throw new InternalError('boom'); }); return 'escaped'; }";
    let got = answer(script, HEAP, None);
    assert!(got.starts_with("error:script-error:"), "want script-error, got {got}");
}

/// Building one runs no `Error.prepareStackTrace` (the engine builds an uncatchable error with no script running). An ordinary
/// Error does run it, so the hook is reachable.
#[test]
fn constructing_an_internal_error_runs_no_prepare_stack_trace_hook() {
    let make = |class: &str| format!("var trace = ''; Error.prepareStackTrace = function () {{ trace += 'p'; return ''; }}; function invoke(i) {{ new {class}('x'); return 'escaped'; }}");
    assert_eq!(probe(&make("Error"), HEAP, None, false, false), "refused=false tripped=false trace=p", "control: the hook must run for an Error");
    assert_eq!(probe(&make("InternalError"), HEAP, None, false, false), "refused=false tripped=false trace=", "the hook ran for an InternalError");
}

/// A host-error tag in the message of a script-built InternalError is the script's own text: never a runner code, never
/// attested as the host's (memory-limit 507, cpu-budget 429).
#[test]
fn a_forged_runner_code_in_an_internal_errors_message_stays_forged() {
    for code in ["memory-limit", "cpu-budget", "internal"] {
        let script = format!("function invoke(i) {{ throw new InternalError('\\x01restact-host-error\\x01{code}\\x01x'); }}");
        let got = answer(&script, HEAP, None);
        assert!(got.starts_with("error:invalid-input:"), "{code}: want invalid-input, got {got}");
    }
}
