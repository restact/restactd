//! Case 14 of the install-layout design (release.md 5.7): the baked pin, with the pin injected.
//!
//! The release workflow stamps the runner hashes into the binary at build time; a source build has
//! none. The lookup reads the pin through `Pin`, so a test injects `Pin::Release(..)` instead of
//! rebuilding the binary. The real stamped binary is covered by the release smoke (T6).

use crate::bootstrap::bootstrap_tier;
use crate::install_layout::{Pin, RunnerChoice, Tier};
use crate::store::{MemStore, Store};
use std::path::PathBuf;
use std::sync::Arc;

const JS_MEDIA: &str = "text/javascript";

fn js_runner_path() -> PathBuf {
    if let Ok(p) = std::env::var("RESTACT_JS_RUNNER_WASM") {
        let pb = PathBuf::from(p);
        if pb.exists() {
            return pb;
        }
    }
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm")
}

/// True when the JS runner exists; panics under `RESTACT_REQUIRE_JS=1` when it does not.
fn have_runner() -> bool {
    if js_runner_path().exists() {
        return true;
    }
    if std::env::var("RESTACT_REQUIRE_JS").as_deref() == Ok("1") {
        panic!("RESTACT_REQUIRE_JS=1 but js_runner.wasm is not built");
    }
    eprintln!("  (skip) js_runner.wasm unavailable");
    false
}

fn state() -> Arc<crate::AppState> {
    let store: Arc<dyn Store> = Arc::new(MemStore::new());
    crate::tests::grants_tests::state_on(store)
}

fn runner_sha(path: &PathBuf) -> String {
    crate::store::sha256_hex(&std::fs::read(path).expect("read runner"))
}

#[test]
fn case14_a_baked_pin_that_does_not_match_the_file_leaves_the_tier_off() {
    if !have_runner() {
        return;
    }
    let st = state();
    let wrong: &'static str = "0000000000000000000000000000000000000000000000000000000000000000";
    let registered =
        bootstrap_tier(&st, Tier::Js, &RunnerChoice::Explicit(js_runner_path()), &Pin::Release(wrong)).is_ok();
    assert!(!registered, "a runner whose hash is not the baked pin is not registered");
    assert!(
        !st.exec.script_languages().iter().any(|l| l == JS_MEDIA),
        "the tier is off: {:?}",
        st.exec.script_languages()
    );
}

#[test]
fn case14_a_matching_baked_pin_registers_the_runner() {
    if !have_runner() {
        return;
    }
    let st = state();
    let good: &'static str = Box::leak(runner_sha(&js_runner_path()).into_boxed_str());
    let registered =
        bootstrap_tier(&st, Tier::Js, &RunnerChoice::Explicit(js_runner_path()), &Pin::Release(good)).is_ok();
    assert!(registered, "the file matches the pin");
    assert!(st.exec.script_languages().iter().any(|l| l == JS_MEDIA), "the tier is on");
}

#[test]
fn case14_no_pin_registers_whatever_the_file_is() {
    if !have_runner() {
        return;
    }
    let st = state();
    let registered = bootstrap_tier(&st, Tier::Js, &RunnerChoice::Default(js_runner_path()), &Pin::None).is_ok();
    assert!(registered);
    assert!(st.exec.script_languages().iter().any(|l| l == JS_MEDIA));
}

#[test]
fn case14_an_env_pin_overrides_nothing_here_but_still_gates_the_file() {
    // The pin's source (env or release build) does not change the gate: a mismatch refuses.
    if !have_runner() {
        return;
    }
    let st = state();
    let registered =
        bootstrap_tier(&st, Tier::Js, &RunnerChoice::Default(js_runner_path()), &Pin::Env("0".repeat(64))).is_ok();
    assert!(!registered);
    assert!(!st.exec.script_languages().iter().any(|l| l == JS_MEDIA));
}

#[test]
fn case14_off_registers_nothing_and_withdraws_the_tier() {
    if !have_runner() {
        return;
    }
    let st = state();
    // The tier was registered earlier (a stored verb's runner would re-affirm it); `off` removes it.
    assert!(bootstrap_tier(&st, Tier::Js, &RunnerChoice::Default(js_runner_path()), &Pin::None).is_ok());
    assert!(st.exec.script_languages().iter().any(|l| l == JS_MEDIA), "precondition: the tier is on");
    let registered = bootstrap_tier(&st, Tier::Js, &RunnerChoice::Off, &Pin::None).is_ok();
    assert!(!registered);
    assert!(!st.exec.script_languages().iter().any(|l| l == JS_MEDIA), "off withdraws the tier");
}
