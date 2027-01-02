//! The one engine configuration both builds use. An artifact is compatible with an engine only when
//! the settings and the Cargo feature set match, so the compiler and the runner call this function
//! and nothing else. `wasm-runner.json` records every value below and a unit test holds the two
//! together, so neither can change alone.
use wasmtime::{Config, Engine, WasmFeatures};

use crate::codes::{err, Failure, INTERNAL};

pub const TARGET: &str = "pulley32";
pub const CONSUME_FUEL: bool = true;
/// The host's own deadline stands in for epoch interruption.
pub const EPOCH_INTERRUPTION: bool = false;
// Pulley's generated code must bounds-check every access: `platform.rs` makes `mprotect` a no-op, so
// a guard page would turn a would-be trap into a silent read of the runner's own heap.
pub const SIGNALS_BASED_TRAPS: bool = false;
pub const MEMORY_RESERVATION: u64 = 0;
pub const MEMORY_GUARD_SIZE: u64 = 0;
pub const MEMORY_RESERVATION_FOR_GROWTH: u64 = 0;
pub const MEMORY_INIT_COW: bool = false;
/// Debug info and address maps off keep artifacts deterministic and small.
pub const DEBUG_INFO: bool = false;
pub const GENERATE_ADDRESS_MAP: bool = false;
/// Compilation is single-threaded because the `parallel-compilation` Cargo feature is absent, not
/// because of a call: `Config::parallel_compilation` does not exist without it.
#[cfg(test)]
pub const PARALLEL_COMPILATION: bool = false;
pub const MAX_WASM_STACK: usize = 1024 * 1024;

/// restactd's pinned proposal surface (ADR-0082), name for name.
pub const PROPOSALS: [(&str, bool); 8] = [
    ("wasm_component_model", true),
    ("wasm_gc", false),
    ("wasm_function_references", false),
    ("wasm_exceptions", false),
    ("wasm_wide_arithmetic", false),
    ("wasm_component_model_async", false),
    ("wasm_component_model_map", false),
    ("wasm_threads", false),
];

/// Every proposal goes through `wasm_features`, never a skipped call: Wasmtime's defaults leave
/// typed function references on, and their own setter needs a Cargo feature this crate leaves out.
fn set_proposal(config: &mut Config, name: &str, on: bool) -> Result<(), Failure> {
    let flag = match name {
        "wasm_component_model" => WasmFeatures::COMPONENT_MODEL,
        "wasm_gc" => WasmFeatures::GC,
        "wasm_function_references" => WasmFeatures::FUNCTION_REFERENCES,
        "wasm_exceptions" => WasmFeatures::EXCEPTIONS,
        "wasm_wide_arithmetic" => WasmFeatures::WIDE_ARITHMETIC,
        "wasm_component_model_async" => WasmFeatures::CM_ASYNC,
        "wasm_component_model_map" => WasmFeatures::CM_MAP,
        "wasm_threads" => WasmFeatures::THREADS,
        other => return Err(err(INTERNAL, format!("unknown proposal {other}"))),
    };
    config.wasm_features(flag, on);
    Ok(())
}

pub fn engine_config() -> Result<Config, Failure> {
    let mut c = Config::new();
    c.target(TARGET).map_err(|e| err(INTERNAL, format!("{e:#}")))?;
    c.consume_fuel(CONSUME_FUEL);
    c.epoch_interruption(EPOCH_INTERRUPTION);
    c.signals_based_traps(SIGNALS_BASED_TRAPS);
    c.memory_reservation(MEMORY_RESERVATION);
    c.memory_guard_size(MEMORY_GUARD_SIZE);
    c.memory_reservation_for_growth(MEMORY_RESERVATION_FOR_GROWTH);
    c.memory_init_cow(MEMORY_INIT_COW);
    c.debug_info(DEBUG_INFO);
    c.generate_address_map(GENERATE_ADDRESS_MAP);
    c.max_wasm_stack(MAX_WASM_STACK);
    for (name, on) in PROPOSALS {
        set_proposal(&mut c, name, on)?;
    }
    Ok(c)
}

/// A fresh engine for one frame; nothing is shared between frames.
pub fn engine() -> Result<Engine, Failure> {
    Engine::new(&engine_config()?).map_err(|e| err(INTERNAL, format!("{e:#}")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::frame;
    use crate::limits;
    use serde_json::Value;

    pub(crate) fn json() -> Value {
        serde_json::from_str(include_str!("../wasm-runner.json")).unwrap()
    }

    #[test]
    fn the_engine_settings_equal_wasm_runner_json() {
        let j = json();
        let e = j["engine"].as_object().unwrap();
        let want: Vec<(&str, Value)> = vec![
            ("target", TARGET.into()),
            ("consume_fuel", CONSUME_FUEL.into()),
            ("epoch_interruption", EPOCH_INTERRUPTION.into()),
            ("signals_based_traps", SIGNALS_BASED_TRAPS.into()),
            ("memory_reservation", MEMORY_RESERVATION.into()),
            ("memory_guard_size", MEMORY_GUARD_SIZE.into()),
            ("memory_reservation_for_growth", MEMORY_RESERVATION_FOR_GROWTH.into()),
            ("memory_init_cow", MEMORY_INIT_COW.into()),
            ("parallel_compilation", PARALLEL_COMPILATION.into()),
            ("debug_info", DEBUG_INFO.into()),
            ("generate_address_map", GENERATE_ADDRESS_MAP.into()),
        ];
        for (k, v) in &want {
            assert_eq!(&e[*k], v, "engine.{k}");
        }
        // A setting added to the JSON with no constant here would go unchecked.
        let mut keys: Vec<&str> = e.keys().map(String::as_str).filter(|k| *k != "proposals").collect();
        let mut expect: Vec<&str> = want.iter().map(|(k, _)| *k).collect();
        keys.sort_unstable();
        expect.sort_unstable();
        assert_eq!(keys, expect);
    }

    #[test]
    fn the_proposal_table_equals_wasm_runner_json() {
        let j = json();
        let got: Vec<(String, bool)> = j["engine"]["proposals"]
            .as_object()
            .unwrap()
            .iter()
            .map(|(k, v)| (k.clone(), v.as_bool().unwrap()))
            .collect();
        let mut want: Vec<(String, bool)> = PROPOSALS.iter().map(|(k, v)| (k.to_string(), *v)).collect();
        let mut got = got;
        got.sort();
        want.sort();
        assert_eq!(got, want);
    }

    #[test]
    fn the_limits_equal_wasm_runner_json() {
        let l = &json()["limits"];
        assert_eq!(l["max_inner_fuel"], frame::MAX_INNER_FUEL);
        assert_eq!(l["max_inner_memory"], frame::MAX_INNER_MEMORY);
        assert_eq!(l["min_inner_memory"], frame::MIN_INNER_MEMORY);
        assert_eq!(l["max_component_bytes"], frame::MAX_COMPONENT_BYTES);
        assert_eq!(l["max_wasm_stack"], MAX_WASM_STACK);
        assert_eq!(l["max_component_functions"], 50_000);
        assert_eq!(l["max_component_instances"], 2048);
        #[cfg(feature = "compiler")]
        {
            use crate::component_count::{DEFAULT_MAX_COMPONENT_FUNCTIONS, MAX_COMPONENT_INSTANCES};
            assert_eq!(l["max_component_functions"], DEFAULT_MAX_COMPONENT_FUNCTIONS);
            assert_eq!(l["max_component_instances"], MAX_COMPONENT_INSTANCES);
        }
        let s = &l["store"];
        assert_eq!(s["table_elements"], limits::TABLE_ELEMENTS);
        assert_eq!(s["total_component_instances"], limits::TOTAL_COMPONENT_INSTANCES);
        assert_eq!(s["total_core_instances"], limits::TOTAL_CORE_INSTANCES);
        assert_eq!(s["total_memories"], limits::TOTAL_MEMORIES);
        assert_eq!(s["total_tables"], limits::TOTAL_TABLES);
    }

    #[test]
    fn each_build_declares_its_memory_maximum_in_wasm_runner_json() {
        let l = &json()["limits"];
        assert_eq!(
            l["compiler_max_memory"], 1_073_741_824u64,
            "the compiler build's maximum is restactd's compile ceiling"
        );
        assert_eq!(l["runner_max_memory"], 2_214_592_512u64);
    }

    /// A trapped VALIDATE has no frame to carry a code, so the host maps it by the compiler's stderr; this
    /// block is the consumer's machine-readable form of that mapping, and its text is restactd's own.
    #[test]
    fn the_validate_trap_mapping_is_recorded_in_wasm_runner_json() {
        let j = json();
        let t = j["validate_trap"].as_object().expect("wasm-runner.json has a validate_trap object");
        let mut keys: Vec<&str> = t.keys().map(String::as_str).collect();
        keys.sort_unstable();
        assert_eq!(keys, ["markers", "other", "out_of_memory", "recompile", "stderr_capture_bytes"]);
        assert_eq!(t["stderr_capture_bytes"], 4096);
        assert_eq!(t["markers"], serde_json::json!(["memory allocation of ", "out of memory", "capacity overflow"]));
        let mib = j["limits"]["compiler_max_memory"].as_u64().expect("compiler_max_memory") / (1024 * 1024);
        let oom = &t["out_of_memory"];
        let text = format!(
            "compiling the component needs more memory than this host allows (RESTACT_COMPILE_MAX_MEMORY_MB = {mib})"
        );
        assert_eq!(oom["code"], "invalid-component");
        assert_eq!(oom["status"], 400);
        assert_eq!(oom["message"], text.as_str());
        for k in ["other", "recompile"] {
            assert_eq!(t[k]["code"], "internal", "{k}");
            assert_eq!(t[k]["status"], 500, "{k}");
            assert_eq!(t[k]["message"], "the host could not compile the component", "{k}");
        }
        for k in ["out_of_memory", "other", "recompile"] {
            let mut inner: Vec<&str> = t[k].as_object().expect("an object").keys().map(String::as_str).collect();
            inner.sort_unstable();
            assert_eq!(inner, ["code", "message", "status"], "{k}");
        }
    }

    #[test]
    fn the_frame_section_equals_the_frame_constants() {
        let f = &json()["frame"];
        assert_eq!(f["magic"], serde_json::json!(frame::MAGIC));
        assert_eq!(f["mode_run"], frame::MODE_RUN);
        assert_eq!(f["mode_validate"], frame::MODE_VALIDATE);
        assert_eq!(f["mode_http"], frame::MODE_HTTP);
        assert_eq!(f["header_version"], frame::HEADER_VERSION);
        assert_eq!(f["envelope_version"], frame::ENVELOPE_VERSION);
        assert_eq!(f["header_len"], frame::HEADER_LEN);
    }

    /// The runtime build serves a world of its own, so a consumer finds both its name and its package in
    /// the JSON and they must be the ones `wit-runner/` declares.
    #[test]
    fn the_runtime_world_equals_wit_runner_and_wasm_runner_json() {
        let wit = include_str!("../wit-runner/fuel.wit");
        let package = wit
            .lines()
            .find_map(|l| l.strip_prefix("package "))
            .map(|p| p.trim_end_matches(';').trim())
            .expect("wit-runner/fuel.wit declares a package");
        assert!(wit.contains("\nworld runner {"), "wit-runner/fuel.wit declares the runtime world");
        let j = json();
        assert_eq!(j["runner_wit_package"], package);
        let name = package.split('@').next().expect("a package name");
        assert_eq!(j["worlds"]["runner"], format!("{name}/runner"));
        assert_eq!(j["wit_package"], "rest-act:plugin@0.1.0", "the verbs' package is unchanged");
        assert_eq!(j["worlds"]["compiler"], "plugin", "the compiler build still serves the standard world");
    }

    #[test]
    fn the_http_mode_is_recorded_in_wasm_runner_json() {
        let j = json();
        assert_eq!(j["frame"]["mode_http"], frame::MODE_HTTP, "0x03 is the script runners' FRAME_HTTP");
    }

    #[test]
    fn the_runner_codes_equal_wasm_runner_json() {
        let j = json();
        let got: Vec<&str> = j["runner_codes"].as_array().unwrap().iter().map(|v| v.as_str().unwrap()).collect();
        assert_eq!(got, crate::codes::MINTED);
    }

    /// The Cargo features are part of an artifact's compatibility, so the manifest's table and the
    /// JSON's two lists must agree.
    #[test]
    fn the_cargo_features_equal_wasm_runner_json() {
        let manifest: toml::Table = include_str!("../Cargo.toml").parse().unwrap();
        let dep = manifest["dependencies"]["wasmtime"].as_table().unwrap();
        assert_eq!(dep["default-features"].as_bool(), Some(false));
        let want_version = format!("={}", json()["wasmtime"].as_str().unwrap());
        assert_eq!(dep["version"].as_str(), Some(want_version.as_str()));
        let mut runner: Vec<String> =
            dep["features"].as_array().unwrap().iter().map(|f| f.as_str().unwrap().to_string()).collect();
        assert_eq!(manifest["features"]["compiler"].as_array().unwrap()[0].as_str(), Some("wasmtime/cranelift"));
        let mut compiler = runner.clone();
        compiler.push("cranelift".to_string());
        runner.sort();
        compiler.sort();
        let list = |k: &str| -> Vec<String> {
            let mut v: Vec<String> =
                json()["features"][k].as_array().unwrap().iter().map(|f| f.as_str().unwrap().to_string()).collect();
            v.sort();
            v
        };
        assert_eq!(list("runner"), runner);
        assert_eq!(list("compiler"), compiler);
        assert!(!runner.iter().chain(&compiler).any(|f| f == "parallel-compilation"));
    }

    #[test]
    fn the_config_builds_an_engine() {
        // The runtime build has no compiler, so only the compiler build can also compile with it.
        assert!(engine().is_ok());
    }

    /// A core-module-only component: the proposal under test lives in `module_body`.
    #[cfg(feature = "compiler")]
    fn with_module(module_body: &str) -> Vec<u8> {
        wat::parse_str(format!("(component (core module {module_body}))")).unwrap()
    }

    /// The engine the runner builds, not the constants, is what decides which proposals a verb may
    /// use: a pinned-off proposal that Wasmtime leaves on by default must still be refused.
    #[cfg(feature = "compiler")]
    #[test]
    fn the_engine_refuses_every_pinned_off_proposal_a_module_can_express() {
        let engine = engine().unwrap();
        let control = with_module("(memory 1) (func (result i32) i32.const 0)");
        // pulley32 code cannot be loaded on a 64-bit host, so the check cross-compiles only.
        engine.precompile_component(&control).expect("the control compiles");
        let cases = [
            (
                "function references",
                "(type $t (func (result i32))) (func $f (type $t) i32.const 7) (elem declare func $f)
                 (func (result i32) (call_ref $t (ref.func $f)))",
            ),
            (
                "typed function reference table type",
                "(type $t (func)) (func $f (type $t)) (table 1 (ref null $t)) (elem declare func $f)",
            ),
            ("exceptions", "(tag $e) (func (block $b (try_table (catch_all $b) (throw $e))))"),
            (
                "wide arithmetic",
                "(func (result i32) i64.const 0 i64.const 0 i64.const 0 i64.const 0 i64.add128 drop drop i32.const 0)",
            ),
            ("threads: shared memory", "(memory 1 1 shared)"),
            ("threads: atomics", "(memory 1) (func (result i32) (i32.atomic.load (i32.const 0)))"),
        ];
        for (name, body) in cases {
            let wasm = with_module(body);
            assert!(
                engine.precompile_component(&wasm).is_err(),
                "the runner's engine compiled a component that uses {name}"
            );
        }
    }

    /// `map<K, V>` is a component type, which no core module can express.
    #[cfg(feature = "compiler")]
    #[test]
    fn the_engine_refuses_the_component_model_map_type() {
        let engine = engine().unwrap();
        let compile = |wat: &str| engine.precompile_component(&wat::parse_str(wat).unwrap());
        compile("(component (type (list u32)))").expect("the control compiles");
        assert!(
            compile("(component (type (map string u32)))").is_err(),
            "the runner's engine compiled a component that uses the map type"
        );
    }
}
