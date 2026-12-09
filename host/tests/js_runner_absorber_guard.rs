//! The native runner tests call a global `__absorb(f)` that drops what `f` threw (see `install_test_absorber` in the runner crate).
//! It is compiled only into test builds: a verb on the shipped runner has no such global, and the component carries no trace of it.
//! Skipped when the runner is not built; a panic under `RESTACT_REQUIRE_JS=1`.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod js_runner_support;
use js_runner_support::{run, runner_path, shared, Opts, Outcome};

#[test]
fn a_verb_on_the_shipped_runner_has_no_absorber_global() {
    let Some(sh) = shared() else { return };
    let r = run(sh, "function invoke(i) { return typeof __absorb + ',' + typeof log; }", &Opts::default());
    match &r.outcome {
        Outcome::Returned(s) => assert!(s.contains("undefined,function"), "want the absorber undefined and log defined, got {s}"),
        other => panic!("the call must return, got {other:?}"),
    }
    let r = run(sh, "function invoke(i) { __absorb(function () {}); return 'ran'; }", &Opts::default());
    match &r.outcome {
        Outcome::Returned(s) => assert!(!s.contains("ran") && s.contains("ReferenceError"), "calling the absorber must fail as an unknown name, got {s}"),
        other => panic!("the call must return, got {other:?}"),
    }
}

#[test]
fn the_shipped_runner_component_does_not_contain_the_absorbers_name() {
    if shared().is_none() {
        return;
    }
    let wasm = std::fs::read(runner_path()).unwrap();
    let has = |needle: &[u8]| wasm.windows(needle.len()).any(|w| w == needle);
    assert!(has(b"isAnonymous"), "control: a global the runner installs must be visible to this search");
    assert!(!has(b"__absorb"), "the test absorber's name is in the runner component");
}
