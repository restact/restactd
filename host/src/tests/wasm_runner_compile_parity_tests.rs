//! restactd's compile child and the wasm-runner's compiler build answer the same memory breach in the
//! same words. The runner's `wasm-runner.json` is the contract; this holds restactd's side to it, so a
//! changed sentence, ceiling or status on either side fails here instead of drifting.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::path::PathBuf;

use serde_json::Value;

use crate::compile_child::{failure, ChildConfig, Class, PANIC_OOM_MARKER};

fn runner_json() -> Value {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../examples/wasm-runner/wasm-runner.json");
    serde_json::from_str(&std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display())))
        .expect("JSON")
}

/// The sentence restactd's compile child gives a memory breach, with its ceiling filled in.
fn restactd_memory_sentence(mem_mb: u64) -> String {
    failure(Class::Memory, None, String::new(), mem_mb, 0, 0, None).detail
}

/// The ceiling restactd serves by default: what `serve.rs` feeds to `ChildConfig::memory_mb`.
fn served_default_mb() -> u64 {
    crate::wasm_exec::CompileLimits::default().memory_mb
}

#[test]
fn restactds_default_compile_ceiling_is_the_compilers_declared_maximum() {
    let mem_mb = served_default_mb();
    assert_eq!(
        ChildConfig::new(PathBuf::from("restactd")).limits().0,
        mem_mb,
        "the two restactd defaults must not part"
    );
    assert_eq!(
        mem_mb << 20,
        runner_json()["limits"]["compiler_max_memory"]
            .as_u64()
            .expect("limits.compiler_max_memory is in wasm-runner.json")
    );
}

#[test]
fn the_runners_memory_refusal_is_restactds_memory_text_byte_for_byte() {
    let mem_mb = served_default_mb();
    let want = &runner_json()["validate_trap"]["out_of_memory"]["message"];
    assert_eq!(want.as_str(), Some(restactd_memory_sentence(mem_mb).as_str()));
}

#[test]
fn the_runners_trap_statuses_are_restactds_deploy_and_recompile_statuses() {
    let j = runner_json();
    let t = &j["validate_trap"];
    assert_eq!(t["out_of_memory"]["status"], Class::Memory.deploy_status());
    assert_eq!(t["other"]["status"], Class::Crash.deploy_status());
    assert_eq!(t["recompile"]["status"], Class::Memory.lazy_status());
    assert_eq!(t["recompile"]["status"], Class::Crash.lazy_status());
}

/// restactd's child answers an out-of-memory panic as a memory refusal; the marker it matches is one
/// the runner's host looks for in the compiler's stderr.
#[test]
fn the_runners_markers_include_the_one_restactds_panic_hook_matches() {
    let markers = runner_json()["validate_trap"]["markers"].clone();
    assert!(markers
        .as_array()
        .expect("validate_trap.markers is in wasm-runner.json")
        .iter()
        .any(|m| m == PANIC_OOM_MARKER));
}

/// The crash answer is the runner's `other` and `recompile` text, byte for byte.
#[test]
fn the_runners_crash_text_is_restactds_crash_text_byte_for_byte() {
    let j = runner_json();
    let t = &j["validate_trap"];
    let crash = failure(Class::Crash, None, String::new(), 1024, 0, 0, None).detail;
    assert_eq!(t["other"]["message"].as_str(), Some(crash.as_str()));
    assert_eq!(t["recompile"]["message"].as_str(), Some(crash.as_str()));
}
