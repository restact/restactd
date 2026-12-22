//! The native runner tests call globals `__absorb(f)` and `new __AbsorbCtor(f)` that drop what `f` threw, and `__stopped()`, which reports
//! the runner's own stop check (see `install_test_absorber` in the runner crate). They are compiled only into test builds: a verb on the
//! shipped runner has none of them, and the component carries no trace of them.
//! Skipped when the runner is not built; a panic under `RESTACT_REQUIRE_JS=1`.
use crate::js_runner_support;
use js_runner_support::{run, runner_path, shared, Opts};

fn a_verb_on_the_shipped_runner_has_no_absorber_global() {
    let Some(sh) = shared() else { return };
    let r = run(sh, "function invoke(i) { return typeof __absorb + ',' + typeof __AbsorbCtor + ',' + typeof __stopped + ',' + typeof log; }", &Opts::default());
    let answer = r.returned.as_deref().map(String::from_utf8_lossy);
    assert_eq!(
        answer.as_deref(),
        Some("undefined,undefined,undefined,function"),
        "want the test globals undefined and log defined ({:?})",
        r.outcome
    );
    for call in ["__absorb(function () {});", "new __AbsorbCtor(function () {});", "__stopped();"] {
        let r = run(sh, &format!("function invoke(i) {{ {call} return 'ran'; }}"), &Opts::default());
        assert!(r.returned.is_none(), "calling {call} must fail as an unknown name ({:?})", r.outcome);
    }
}

fn the_shipped_runner_component_does_not_contain_the_absorbers_name() {
    if shared().is_none() {
        return;
    }
    let wasm = std::fs::read(runner_path()).unwrap();
    let has = |needle: &[u8]| wasm.windows(needle.len()).any(|w| w == needle);
    assert!(has(b"isAnonymous"), "control: a global the runner installs must be visible to this search");
    assert!(!has(b"__absorb"), "the test absorber's name is in the runner component");
    assert!(!has(b"__AbsorbCtor"), "the test constructor absorber's name is in the runner component");
    assert!(!has(b"__stopped"), "the test stop probe's name is in the runner component");
}

#[test]
fn js_runner_absorber_guard_batch_01() {
    batch!(
        a_verb_on_the_shipped_runner_has_no_absorber_global,
        the_shipped_runner_component_does_not_contain_the_absorbers_name,
    );
}
