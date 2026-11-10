//! The ancestor-creation guard's switch reaches an isolation worker only from its parent
//! (restact#292). A worker started without `RESTACT_ANCESTRY_GUARD` is a broken spawn: it
//! refuses to start with one stderr line and writes nothing to stdout.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::io::Write;
use std::process::{Command, Stdio};

fn worker(guard: Option<&str>) -> std::process::Output {
    let dir = std::env::temp_dir().join(format!("restact-anc-worker-{}-{}", std::process::id(), guard.unwrap_or("none")));
    std::fs::create_dir_all(&dir).expect("data dir");
    let mut c = Command::new(env!("CARGO_BIN_EXE_restactd"));
    c.env("RESTACT_WORKER", "1")
        .env("RESTACT_QUOTA_OBJECTS", "off")
        .env("RESTACT_QUOTA_STORAGE_BYTES", "off")
        .env("RESTACT_DATA_DIR", &dir)
        .env_remove("RESTACT_DATABASE_URL")
        .env_remove("RESTACT_ANCESTRY_GUARD");
    if let Some(g) = guard {
        c.env("RESTACT_ANCESTRY_GUARD", g);
    }
    let mut child = c.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().expect("spawn worker");
    child.stdin.take().expect("stdin").write_all(b"not a request").expect("write");
    let out = child.wait_with_output().expect("wait");
    let _ = std::fs::remove_dir_all(&dir);
    out
}

#[test]
fn a_worker_without_the_guard_value_refuses_to_start() {
    let out = worker(None);
    assert!(!out.status.success(), "must exit non-zero");
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("RESTACT_ANCESTRY_GUARD"), "stderr names the variable: {err}");
    assert!(out.stdout.is_empty(), "worker stdout carries only a response: {:?}", String::from_utf8_lossy(&out.stdout));
}

#[test]
fn a_worker_handed_the_value_gets_past_the_check() {
    // The control: with the value set the worker goes on to read its request, which here is
    // garbage, so it fails on that and not on the variable.
    let out = worker(Some("off"));
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(!err.contains("RESTACT_ANCESTRY_GUARD"), "{err}");
}
