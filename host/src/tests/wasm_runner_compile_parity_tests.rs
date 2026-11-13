//! restactd's compile child and the wasm-runner's compiler build answer the same memory breach in the
//! same words. The runner's `wasm-runner.json` is the contract; this holds restactd's side to it, so a
//! changed sentence, ceiling or status on either side fails here instead of drifting.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::path::PathBuf;

use serde_json::Value;

use crate::compile_child::{ChildConfig, Class};

fn runner_json() -> Value {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../examples/wasm-runner/wasm-runner.json");
    serde_json::from_str(&std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()))).expect("JSON")
}

/// The sentence restactd's compile child gives a memory breach, with its ceiling filled in.
fn restactd_memory_sentence(mem_mb: u64) -> String {
    let src = std::fs::read_to_string(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("src/compile_child.rs")).expect("compile_child.rs");
    let at = src.find("compiling the component needs more memory").expect("restactd's memory sentence");
    let line = src[at..].lines().next().expect("a line");
    let text = line.split('"').next().expect("the sentence ends at a quote").replace("{mem_mb}", &mem_mb.to_string());
    text.trim_end_matches(')').to_string() + ")"
}

#[test]
fn restactds_default_compile_ceiling_is_the_compilers_declared_maximum() {
    let (mem_mb, _, _) = ChildConfig::new(PathBuf::from("restactd")).limits();
    assert_eq!(mem_mb << 20, runner_json()["limits"]["compiler_max_memory"].as_u64().expect("limits.compiler_max_memory is in wasm-runner.json"));
}

#[test]
fn the_runners_memory_refusal_is_restactds_memory_text_byte_for_byte() {
    let (mem_mb, _, _) = ChildConfig::new(PathBuf::from("restactd")).limits();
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
    let src = std::fs::read_to_string(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("src/compile_child.rs")).expect("compile_child.rs");
    assert!(src.contains(r#"to_string().contains("out of memory")"#), "restactd's panic-hook marker moved; update this vector");
    let markers = runner_json()["validate_trap"]["markers"].clone();
    assert!(markers.as_array().expect("validate_trap.markers is in wasm-runner.json").iter().any(|m| m == "out of memory"));
}
