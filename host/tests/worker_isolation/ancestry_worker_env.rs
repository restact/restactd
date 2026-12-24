//! The ancestor-creation guard's switch and the resolved object-binding mode reach an isolation worker only
//! from its parent (restact#292, restactd#2234). A worker started without `RESTACT_ANCESTRY_GUARD`, or without
//! a valid `RESTACT_OBJECT_BINDING`, is a broken spawn: it refuses to start with one stderr line and writes
//! nothing to stdout.

use crate::kill_on_drop::SpawnOwned;
use std::io::Write;
use std::process::{Command, Stdio};

/// The six WASI and table caps a parent always hands a worker (the defaults); a worker spawned
/// without them refuses to start.
const WASI_CAP_ENV: [(&str, &str); 6] = [
    ("RESTACT_WASI_MAX_RANDOM_BYTES", "65536"),
    ("RESTACT_WASI_MAX_HANDLES", "10000"),
    ("RESTACT_WASI_MAX_POLL_LIST", "10000"),
    ("RESTACT_WASI_MAX_STREAM_WRITE_BYTES", "65536"),
    ("RESTACT_WASI_MAX_BLOCKING_WRITE_BYTES", "4096"),
    ("RESTACT_WASM_MAX_TABLE_ELEMENTS", "100000"),
];

fn worker(guard: Option<&str>, binding: Option<&str>) -> std::process::Output {
    let dir = std::env::temp_dir().join(format!(
        "restact-anc-worker-{}-{}-{}",
        std::process::id(),
        guard.unwrap_or("none"),
        binding.unwrap_or("none")
    ));
    std::fs::create_dir_all(&dir).expect("data dir");
    let mut c = Command::new(env!("CARGO_BIN_EXE_restactd"));
    c.env("RESTACT_WORKER", "1")
        .env("RESTACT_QUOTA_OBJECTS", "off")
        .env("RESTACT_QUOTA_STORAGE_BYTES", "off")
        .envs(WASI_CAP_ENV)
        .env("RESTACT_DATA_DIR", &dir)
        .env_remove("RESTACT_DATABASE_URL")
        .env_remove("RESTACT_ANCESTRY_GUARD")
        .env_remove("RESTACT_OBJECT_BINDING");
    if let Some(g) = guard {
        c.env("RESTACT_ANCESTRY_GUARD", g);
    }
    if let Some(b) = binding {
        c.env("RESTACT_OBJECT_BINDING", b);
    }
    let mut child =
        c.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn_owned().expect("spawn worker");
    // A worker that refuses at start exits before it reads its request, so a broken pipe is not a failure; the
    // exit status and stderr below decide the cell.
    if let Err(e) = child.stdin.take().expect("stdin").write_all(b"not a request") {
        assert_eq!(e.kind(), std::io::ErrorKind::BrokenPipe, "write to the worker's stdin: {e}");
    }
    let out = child.wait_with_output().expect("wait");
    let _ = std::fs::remove_dir_all(&dir);
    out
}

fn a_worker_without_the_guard_value_refuses_to_start() {
    let out = worker(None, Some("implicit"));
    assert!(!out.status.success(), "must exit non-zero");
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("RESTACT_ANCESTRY_GUARD"), "stderr names the variable: {err}");
    assert!(out.stdout.is_empty(), "worker stdout carries only a response: {:?}", String::from_utf8_lossy(&out.stdout));
}

fn a_worker_handed_the_value_gets_past_the_check() {
    // The control: with the value set the worker goes on to read its request, which here is
    // garbage, so it fails on that and not on the variable.
    let out = worker(Some("off"), Some("implicit"));
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(!err.contains("RESTACT_ANCESTRY_GUARD"), "{err}");
}

fn a_worker_without_a_valid_binding_value_refuses_to_start() {
    for binding in [None, Some(""), Some("bogus"), Some("auto-create")] {
        let out = worker(Some("off"), binding);
        assert!(!out.status.success(), "{binding:?}: must exit non-zero");
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(err.contains("RESTACT_OBJECT_BINDING"), "{binding:?}: stderr names the variable: {err}");
        assert!(
            out.stdout.is_empty(),
            "{binding:?}: worker stdout carries only a response: {:?}",
            String::from_utf8_lossy(&out.stdout)
        );
    }
}

fn a_worker_handed_a_resolved_binding_value_gets_past_the_check() {
    // The control: with a resolved mode the worker goes on to read its request, which here is garbage, so it
    // fails on that and not on the variable.
    for binding in ["implicit", "strict"] {
        let out = worker(Some("off"), Some(binding));
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(!err.contains("RESTACT_OBJECT_BINDING"), "{binding}: {err}");
    }
}

#[test]
fn ancestry_worker_env_batch_01() {
    batch!(
        a_worker_without_the_guard_value_refuses_to_start,
        a_worker_handed_the_value_gets_past_the_check,
        a_worker_without_a_valid_binding_value_refuses_to_start,
        a_worker_handed_a_resolved_binding_value_gets_past_the_check,
    );
}
