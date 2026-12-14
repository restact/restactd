//! Compiler 1024 MiB linear-memory maximum and VALIDATE trap classification.
use sha2::{Digest, Sha256};
use wasm_runner_harness::calibration_shapes as shapes;
use wasm_runner_harness::fixtures::repo_root;
use wasm_runner_harness::validate_trap::{CAPTURE_BYTES, CRASH_TEXT, MARKERS, MEMORY_TEXT};
use wasm_runner_harness::{artifact, Env, Pair, ValidateOpts};
use wasmparser::{Parser, Payload};

const PAGE: u64 = 65_536;
const COMPILER_MAX_PAGES: u64 = 1024 * 1024 * 1024 / PAGE;
const RUNNER_MAX_PAGES: u64 = 2_214_592_512 / PAGE;
const COMPILE_MEMORY: &str = "compiling the component needs more memory than this host allows (RESTACT_COMPILE_MAX_MEMORY_MB = 1024)";

fn json() -> serde_json::Value {
    let path = repo_root().join("examples/wasm-runner/wasm-runner.json");
    serde_json::from_str(&std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()))).expect("JSON")
}

fn defined_memory_maxima(file: &str) -> Vec<Option<u64>> {
    let bytes = artifact::load(file).unwrap_or_else(|e| panic!("{e}"));
    let mut out = Vec::new();
    for payload in Parser::new(0).parse_all(&bytes) {
        if let Payload::MemorySection(reader) = payload.unwrap_or_else(|e| panic!("{file}: {e}")) {
            for m in reader {
                out.push(m.unwrap_or_else(|e| panic!("{file}: {e}")).maximum);
            }
        }
    }
    out
}

fn has_marker(capture: &[u8]) -> bool {
    MARKERS.iter().any(|m| capture.windows(m.len()).any(|w| w == m.as_bytes()))
}

fn memory_refusal(what: &str, wasm: &[u8]) {
    let v = Pair::get().validate_traced(wasm, &Env::default(), ValidateOpts::default());
    let e = v.result.err().unwrap_or_else(|| panic!("{what}: VALIDATE accepted a component that outgrows the declared maximum"));
    assert_eq!((e.code.as_str(), e.message.as_str()), ("invalid-component", COMPILE_MEMORY), "{what}");
    assert!(has_marker(&v.capture), "{what}: the compiler's stderr holds no marker: {:?}", String::from_utf8_lossy(&v.capture));
    assert!(!v.denied, "{what}: the harness limiter refused the growth, so the declared maximum did not stop it");
    assert!(v.peak_pages <= COMPILER_MAX_PAGES, "{what}: the compiler committed {} pages, past its declared maximum", v.peak_pages);
}

#[test]
fn declared_memory_maxima_and_harness_trap_mapping() {
    assert_eq!(defined_memory_maxima(artifact::COMPILER_FILE), vec![Some(COMPILER_MAX_PAGES)]);
    assert_eq!(json()["limits"]["compiler_max_memory"].as_u64(), Some(COMPILER_MAX_PAGES * PAGE));
    assert_eq!(defined_memory_maxima(artifact::RUNNER_FILE), vec![Some(RUNNER_MAX_PAGES)]);
    assert_ne!(RUNNER_MAX_PAGES, COMPILER_MAX_PAGES);

    let j = json();
    let t = &j["validate_trap"];
    assert_eq!(t["stderr_capture_bytes"].as_u64(), Some(CAPTURE_BYTES as u64));
    assert_eq!(t["markers"], serde_json::json!(MARKERS));
    assert_eq!(t["out_of_memory"]["message"], MEMORY_TEXT);
    assert_eq!(t["other"]["message"], CRASH_TEXT);
    assert_eq!(t["recompile"]["message"], CRASH_TEXT);
    assert_eq!(MEMORY_TEXT, COMPILE_MEMORY);
}

#[test]
fn compile_memory_cap_refusals_and_just_under_acceptance() {
    let wasm = shapes::nested_br_table_one(15_000);
    assert_eq!(wasm.len(), 75_216, "the fixture changed, so the peak this cell relies on may have too");
    memory_refusal("nested_br_table_one depth 15000", &wasm);
    memory_refusal("tables_hostile x100", &shapes::tables_hostile(100));

    let (just_under, _) = shapes::scaled(&shapes::nested_br_table, 65_536);
    let env = Pair::get().validate(&just_under).unwrap_or_else(|e| panic!("refused a component under the maximum: {}: {}", e.code, e.message));
    let sha: [u8; 32] = Sha256::digest(&env.artifact).into();
    assert_eq!(env.sha256, sha);
}

#[test]
fn non_memory_trap_and_lower_host_limit_classification() {
    let wasm = shapes::nested_br_table_one(2);
    let v = Pair::get().validate_traced(&wasm, &Env::default(), ValidateOpts { max_wasm_stack: Some(1024), ..Default::default() });
    let trap = v.trap.as_deref().unwrap_or_else(|| panic!("the outer stack limit did not trap the compile: {:?}", v.result.as_ref().map(|e| e.artifact.len())));
    assert!(trap.contains("call stack exhausted"), "the trap is not the stack limit: {trap}");
    let e = v.result.expect_err("a trapped VALIDATE is refused");
    assert_eq!((e.code.as_str(), e.message.as_str()), ("internal", CRASH_TEXT));
    assert_ne!(e.message, COMPILE_MEMORY);
    assert!(!has_marker(&v.capture), "{:?}", String::from_utf8_lossy(&v.capture));

    let wasm = shapes::nested_br_table_one(10_000);
    let v = Pair::get().validate_traced(&wasm, &Env::default(), ValidateOpts { memory: Some(256 * 1024 * 1024), ..Default::default() });
    let e = v.result.expect_err("a compile over the host's limit is refused");
    assert_eq!((e.code.as_str(), e.message.as_str()), ("invalid-component", COMPILE_MEMORY));
    assert!(v.denied, "the host's limiter did not refuse the growth");
    assert!(has_marker(&v.capture), "{:?}", String::from_utf8_lossy(&v.capture));
}
