//! `wasm-runner.json` is the contract for the runner's engine settings, limits and Cargo features.
//! This file holds the JSON to plan 2.5 and to restactd's sources; tying the runner's
//! `Config` calls to the JSON is the runner crate's own job.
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

/// The `POOL_*` constant restactd's serving engine passes to `pool.<name>(..)`.
fn restactd_pool(name: &str) -> u64 {
    let src = std::fs::read_to_string(repo_root().join("host/src/wasm_exec/lifecycle.rs")).expect("lifecycle.rs");
    let konst = format!("POOL_{}", name.trim_start_matches("total_").to_uppercase());
    assert!(src.contains(&format!("pool.{name}({konst});")), "lifecycle.rs no longer sets pool.{name} from {konst}");
    let needle = format!("const {konst}: u32 =");
    let at = src.find(&needle).unwrap_or_else(|| panic!("lifecycle.rs no longer defines {konst}"));
    let rest = &src[at + needle.len()..];
    let lit = rest[..rest.find(';').expect("a semicolon")].trim().replace('_', "");
    lit.parse().unwrap_or_else(|_| panic!("{konst} is not a literal"))
}

/// `table_elements: N,` in the `Default` impl of restactd's `WasiLimits`.
fn restactd_default_table_elements() -> u64 {
    let path = repo_root().join("host/src/wasi_limits.rs");
    let src = std::fs::read_to_string(&path).expect("wasi_limits.rs");
    let at = src.find("impl Default for WasiLimits").expect("WasiLimits has a Default impl");
    let rest = &src[at..];
    let from = rest.find("table_elements:").expect("the Default impl sets table_elements") + "table_elements:".len();
    let lit = rest[from..].split(',').next().expect("a value").trim().replace('_', "");
    lit.parse().unwrap_or_else(|_| panic!("table_elements default '{lit}' is not a literal"))
}

#[test]
fn wasm_runner_json_engine_proposals_and_limits_match_restactd() {
    let j = json();
    let e = &j["engine"];
    assert_eq!(j["wasmtime"], "51.0.2");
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
    // Wasmtime's compatibility check ignores this setting, so no artifact test can notice it on.
    assert_eq!(e["generate_address_map"], false);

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

    let l = &j["limits"];
    assert_eq!(l["max_inner_fuel"], frame::MAX_INNER_FUEL);
    assert_eq!(l["max_inner_memory"], frame::MAX_INNER_MEMORY);
    assert_eq!(l["min_inner_memory"], frame::MIN_INNER_MEMORY);
    assert_eq!(l["max_component_bytes"], frame::MAX_COMPONENT_BYTES);
    assert_eq!(l["max_wasm_stack"], 1024 * 1024);

    let s = &l["store"];
    assert_eq!(s["table_elements"], restactd_default_table_elements());
    for (key, pool) in [
        ("total_component_instances", "total_component_instances"),
        ("total_core_instances", "total_core_instances"),
        ("total_memories", "total_memories"),
        ("total_tables", "total_tables"),
    ] {
        assert_eq!(s[key], restactd_pool(pool), "{key}");
    }
}

#[test]
fn wasm_runner_json_features_frame_and_worlds_match_contract() {
    let j = json();
    let set = |v: &serde_json::Value| -> Vec<String> {
        let mut out: Vec<String> = v.as_array().expect("a feature list").iter().map(|f| f.as_str().expect("a string").to_string()).collect();
        out.sort();
        out
    };
    let runner = set(&j["features"]["runner"]);
    let compiler = set(&j["features"]["compiler"]);
    let mut want_runner: Vec<String> =
        ["runtime", "component-model", "pulley", "std", "custom-virtual-memory"].iter().map(|s| s.to_string()).collect();
    want_runner.sort();
    let mut want_compiler = want_runner.clone();
    want_compiler.push("cranelift".into());
    want_compiler.sort();
    assert_eq!(runner, want_runner);
    assert_eq!(compiler, want_compiler);
    // That feature is what makes compilation parallel; the `parallel_compilation: false` entry rests on its absence.
    assert!(!compiler.iter().chain(&runner).any(|f| f == "parallel-compilation"));

    assert_eq!(j["frame"]["envelope_version"], 2);
    assert_eq!(j["frame"]["mode_run"], frame::MODE_RUN);
    assert_eq!(j["frame"]["mode_validate"], frame::MODE_VALIDATE);
    assert_eq!(j["frame"]["mode_http"], frame::MODE_HTTP);
    assert_eq!(frame::MODE_HTTP, 3);
    assert_eq!(j["worlds"]["runner"], "restactd:wasm-runner/runner");
    assert_eq!(j["worlds"]["compiler"], "plugin");
}
