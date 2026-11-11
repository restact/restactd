//! `wasm-runner.json` records the engine settings both builds share, and its proposal flags are
//! restactd's (ADR-0162 D4, ADR-0082). The runner's own constants are checked against it natively.
use std::collections::BTreeMap;

use wasm_runner_harness::fixtures::repo_root;
use wasm_runner_harness::frame;

fn json() -> serde_json::Value {
    let path = repo_root().join("examples/wasm-runner/wasm-runner.json");
    let text = std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{} is missing: {e}", path.display()));
    serde_json::from_str(&text).expect("wasm-runner.json is JSON")
}

/// Every `config.wasm_*(true|false)` call in restactd's engine setup.
fn restactd_proposals() -> BTreeMap<String, bool> {
    let src = std::fs::read_to_string(repo_root().join("host/src/wasm_exec/lifecycle.rs")).expect("lifecycle.rs");
    let mut out = BTreeMap::new();
    for line in src.lines() {
        let line = line.trim();
        if let Some(rest) = line.strip_prefix("config.wasm_") {
            if let Some((name, tail)) = rest.split_once('(') {
                if let Some(v) = tail.strip_prefix("true);").map(|_| true).or_else(|| tail.strip_prefix("false);").map(|_| false)) {
                    out.insert(format!("wasm_{name}"), v);
                }
            }
        }
    }
    out
}

#[test]
fn the_engine_object_holds_every_setting_the_plan_lists() {
    let j = json();
    let e = &j["engine"];
    assert_eq!(j["wasmtime"], "50.0.1");
    assert_eq!(e["target"], "pulley32");
    assert_eq!(e["consume_fuel"], true);
    assert_eq!(e["epoch_interruption"], false);
    assert_eq!(e["signals_based_traps"], false);
    for zero in ["memory_reservation", "memory_guard_size", "memory_reservation_for_growth"] {
        assert_eq!(e[zero], 0, "{zero}");
    }
    assert_eq!(e["memory_init_cow"], false);
    assert_eq!(e["parallel_compilation"], false);
    assert_eq!(e["debug_info"], false);
}

#[test]
fn the_proposal_flags_are_restactds_own() {
    let j = json();
    let got: BTreeMap<String, bool> = j["engine"]["proposals"]
        .as_object()
        .expect("engine.proposals is an object")
        .iter()
        .map(|(k, v)| (k.clone(), v.as_bool().unwrap_or_else(|| panic!("{k} is not a boolean"))))
        .collect();
    let want = restactd_proposals();
    assert!(want.len() >= 7, "restactd's proposal pins were not found in lifecycle.rs: {want:?}");
    assert_eq!(got, want);
    for off in ["wasm_gc", "wasm_function_references", "wasm_exceptions", "wasm_wide_arithmetic", "wasm_component_model_async", "wasm_threads"] {
        assert_eq!(got.get(off), Some(&false), "{off} must be pinned off");
    }
}

#[test]
fn the_recorded_limits_equal_the_frames_constants() {
    let j = json();
    let l = &j["limits"];
    assert_eq!(l["max_inner_fuel"], frame::MAX_INNER_FUEL);
    assert_eq!(l["max_inner_memory"], frame::MAX_INNER_MEMORY);
    assert_eq!(l["min_inner_memory"], frame::MIN_INNER_MEMORY);
    assert_eq!(l["max_component_bytes"], frame::MAX_COMPONENT_BYTES);
    assert_eq!(l["max_wasm_stack"], 1024 * 1024);
}
