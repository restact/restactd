//! A malformed script frame is a host fault, so both runners answer `internal`.
//!
//! Only the host builds a frame, so no HTTP request can deliver a malformed one. These tests hand
//! the registered runner components a payload the host would never build, through the same
//! `run_runtime` seam that validates an upload, and read the guest's answer. The invoke path maps
//! that code to 500 (pinned in `http_util`); this seam only hands the runner a payload.
//!
//! Process isolation shares this path: a source deploy validates in the parent's
//! `WasmtimeExecutor` under either backend, and a worker frames with the same `frame()`.

use std::path::PathBuf;

use super::*;
use crate::store::MemStore;
use crate::wasm_exec::frame::{frame, VALIDATE_LIMITS};

fn runner(rel: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("..").join(rel)
}

/// A header-valid frame whose mode byte no mode uses: run is 0x01, validate 0x02, an HTTP verb's run 0x03.
fn unknown_mode() -> Vec<u8> {
    frame(0x04, b"def invoke(i): return 1\n", b"")
}

/// The script length claims more bytes than the payload holds.
fn length_out_of_bounds() -> Vec<u8> {
    let mut f = vec![0x52, 0x41, 0x01];
    f.extend_from_slice(&1000u32.to_le_bytes());
    f.extend_from_slice(b"short");
    f
}

fn malformed_payloads() -> Vec<(&'static str, Vec<u8>)> {
    vec![
        ("empty payload", Vec::new()),
        ("shorter than the header", b"RA\x01\x00\x00".to_vec()),
        ("wrong magic", b"XX\x01\x00\x00\x00\x00".to_vec()),
        ("script length out of bounds", length_out_of_bounds()),
        ("unknown mode", unknown_mode()),
    ]
}

fn check_tier(tier: &str, media: &str, wasm: PathBuf, artifact: crate::tests::require_artifact::Artifact) {
    if !wasm.exists() {
        crate::tests::require_artifact::missing(artifact, &format!("{tier} runner"));
        return;
    }
    let exec = WasmtimeExecutor::new(Arc::new(MemStore::new())).expect("executor");
    let bytes = std::fs::read(&wasm).expect("read runner");
    let sha = exec.register_script_runtime(media, &bytes).expect("register runner");
    for (label, payload) in malformed_payloads() {
        let (res, _fuel) = exec.run_runtime(&sha, payload, VALIDATE_LIMITS);
        match res {
            Err(InvokeError::Guest { code, message }) => {
                assert_eq!(code, "internal", "{tier}, {label}: a malformed frame is a host fault (message: {message})");
                assert!(!message.is_empty(), "{tier}, {label}: detail keeps saying which part failed");
            }
            other => panic!("{tier}, {label}: expected a guest `internal` error, got {other:?}"),
        }
    }
}

#[test]
fn js_runner_answers_internal_for_a_malformed_frame() {
    check_tier(
        "js",
        "text/javascript",
        runner("examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm"),
        crate::tests::require_artifact::Artifact::Js,
    );
}

#[test]
fn py_runner_answers_internal_for_a_malformed_frame() {
    check_tier(
        "py",
        "text/x-python",
        runner("examples/py-runner/target/wasm32-wasip2/release/py_runner.wasm"),
        crate::tests::require_artifact::Artifact::Py,
    );
}
