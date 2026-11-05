//! #1088 (R4): a malformed script frame is a host fault, so the runner answers `internal`.
//!
//! Only the host builds a frame, so no HTTP request can deliver a malformed one. These tests hand
//! the registered runner components a payload the host would never build, through the same
//! `run_runtime` seam that validates an upload, and read the guest's answer. The HTTP status of
//! that code is pinned alongside, so "answers 500 `internal`" holds end to end.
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

/// A header-valid frame whose mode byte is neither run (0x01) nor validate (0x02).
fn unknown_mode() -> Vec<u8> {
    frame(0x7f, b"def invoke(i): return 1\n", b"")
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

fn check_tier(tier: &str, media: &str, wasm: PathBuf, artifact: crate::require_artifact::Artifact) {
    if !wasm.exists() {
        crate::require_artifact::missing(artifact, &format!("{tier} runner"));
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
        crate::require_artifact::Artifact::Js,
    );
}

#[test]
fn py_runner_answers_internal_for_a_malformed_frame() {
    check_tier(
        "py",
        "text/x-python",
        runner("examples/py-runner/target/wasm32-wasip2/release/py_runner.wasm"),
        crate::require_artifact::Artifact::Py,
    );
}

/// The code the runner raises reaches the client as 500, and the retired names no longer do.
#[test]
fn internal_is_500_and_the_retired_runner_codes_are_not_host_faults() {
    use axum::http::StatusCode;
    assert_eq!(crate::http_util::restact_status_for("internal"), StatusCode::INTERNAL_SERVER_ERROR);
    for retired in ["script-runtime", "script-frame"] {
        assert_eq!(
            crate::http_util::restact_status_for(retired),
            StatusCode::UNPROCESSABLE_ENTITY,
            "{retired} is not a code any component raises any more; it falls to the 422 default"
        );
    }
}
