//! restactd#183 (ADR-0152 D5/D6): the per-owner storage residency cap at the process boundary. A
//! set-but-unusable `RESTACT_QUOTA_STORAGE_BYTES` refuses boot, the posture line shows
//! `storage_bytes=`, and an isolation worker takes the resolved value only from its parent
//! (a worker without it refuses to start). Spawns the REAL `restactd` binary; the pattern of
//! `object_count_391.rs`.
//!
//! Run with `cargo test -p restactd --test boot_config -- storage_quota_183::`.

use crate::drained;
use crate::kill_on_drop::{KillOnDrop, SpawnOwned};
use crate::private_tempdir;

use std::io::Write;
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::bound_port;
use bound_port::wait_for_bound_port;

type Log = Arc<Mutex<Vec<u8>>>;

const VAR: &str = "RESTACT_QUOTA_STORAGE_BYTES";

fn spawn(data: &std::path::Path, env: &[(&str, &str)]) -> KillOnDrop {
    let mut c = Command::new(env!("CARGO_BIN_EXE_restactd"));
    for v in [
        "RESTACT_QUOTA_OBJECTS",
        "RESTACT_QUOTA_FUEL",
        "RESTACT_QUOTA_CALLS",
        VAR,
        "RESTACT_QUOTA_WINDOW_SECS",
        "RESTACT_JWT_SECRET",
        "RESTACT_DATABASE_URL",
    ] {
        c.env_remove(v);
    }
    c.env("RESTACT_BIND", "127.0.0.1:0").env("RESTACT_DATA_DIR", data);
    for (k, v) in env {
        c.env(k, v);
    }
    c.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn_owned().expect("spawn restactd")
}

fn text(log: &Log) -> String {
    String::from_utf8_lossy(&log.lock().expect("log")).into_owned()
}

/// Boot with `env`; assert it exits non-zero by itself and names the variable on stderr.
fn assert_refuses_boot(env: &[(&str, &str)]) {
    let data = private_tempdir::private_tempdir();
    let mut child = spawn(data.path(), env);
    let (out, mut out_reader) = drained::spawn_reader(child.stdout.take().expect("stdout"));
    let (err, mut err_reader) = drained::spawn_reader(child.stderr.take().expect("stderr"));
    let deadline = Instant::now() + Duration::from_secs(20);
    let mut status = None;
    while Instant::now() < deadline {
        if let Ok(Some(st)) = child.try_wait() {
            status = Some(st);
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    if status.is_none() {
        let _ = child.kill();
    }
    let _ = child.wait();
    drained::finish(&mut out_reader, &out, "stdout");
    drained::finish(&mut err_reader, &err, "stderr");
    let e = text(&err);
    let status = status.unwrap_or_else(|| panic!("{env:?} must refuse boot, not serve; stderr:\n{e}"));
    assert!(!status.success(), "{env:?} must exit non-zero; stderr:\n{e}");
    assert!(e.contains(VAR), "stderr must name the variable; stderr:\n{e}");
}

/// Boot, wait until bound, return the stderr seen by then (the posture line is printed before the bind).
fn boot_stderr(env: &[(&str, &str)]) -> String {
    let data = private_tempdir::private_tempdir();
    let mut child = spawn(data.path(), env);
    let (out, mut out_reader) = drained::spawn_reader(child.stdout.take().expect("stdout"));
    let (err, mut err_reader) = drained::spawn_reader(child.stderr.take().expect("stderr"));
    let _port = wait_for_bound_port(&mut child, &out, &err, Duration::from_secs(30));
    let _ = child.kill();
    let _ = child.wait();
    drained::finish(&mut out_reader, &out, "stdout");
    drained::finish(&mut err_reader, &err, "stderr");
    text(&err)
}

/// A malformed value refuses boot naming the variable (ADR-0152 D5): `10GB` has no unit suffix
/// support, a sign or an exponent is not a whole number, and none is read as "something near".
fn an_unusable_storage_cap_refuses_boot_and_names_the_variable() {
    for bad in ["10GB", "-1", "+3", "abc", "1e4", "3.5"] {
        assert_refuses_boot(&[(VAR, bad)]);
    }
}

fn a_usable_storage_cap_boots_and_the_posture_line_shows_it() {
    let e = boot_stderr(&[(VAR, "1048576")]);
    assert!(
        e.lines().any(|l| l.contains("quota:") && l.contains("storage_bytes=1048576")),
        "the posture line shows storage_bytes=1048576; stderr:\n{e}"
    );
}

fn a_storage_cap_of_zero_is_a_cap_not_off() {
    let e = boot_stderr(&[(VAR, "0")]);
    assert!(
        e.lines().any(|l| l.contains("quota:") && l.contains("storage_bytes=0")),
        "0 is a cap of zero and the posture line says so; stderr:\n{e}"
    );
}

fn the_posture_line_stays_absent_when_no_quota_is_set() {
    for env in [vec![], vec![(VAR, "off")], vec![(VAR, "")]] {
        let e = boot_stderr(&env);
        assert!(!e.lines().any(|l| l.contains("quota:")), "{env:?}: no quota set, no posture line; stderr:\n{e}");
    }
}

fn worker(cap: Option<&str>) -> std::process::Output {
    let dir = std::env::temp_dir().join(format!("restact-sq-worker-{}-{}", std::process::id(), cap.unwrap_or("none")));
    std::fs::create_dir_all(&dir).expect("data dir");
    let mut c = Command::new(env!("CARGO_BIN_EXE_restactd"));
    // The object cap is handed over (valid) so only the storage hand-over is under test.
    c.env("RESTACT_WORKER", "1")
        .env("RESTACT_DATA_DIR", &dir)
        .env("RESTACT_ANCESTRY_GUARD", "off")
        .env("RESTACT_OBJECT_BINDING", "implicit")
        .env("RESTACT_QUOTA_OBJECTS", "off")
        .env_remove("RESTACT_DATABASE_URL")
        .env_remove(VAR);
    if let Some(v) = cap {
        c.env(VAR, v);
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

fn a_worker_without_the_storage_cap_value_refuses_to_start() {
    let out = worker(None);
    assert!(!out.status.success(), "must exit non-zero");
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains(VAR), "stderr names the variable: {err}");
    assert!(out.stdout.is_empty(), "worker stdout carries only a response: {:?}", String::from_utf8_lossy(&out.stdout));
}

fn a_worker_with_an_unusable_storage_cap_value_refuses_to_start() {
    let out = worker(Some("10GB"));
    assert!(!out.status.success(), "must exit non-zero");
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains(VAR), "stderr names the variable: {err}");
    assert!(out.stdout.is_empty());
}

fn a_worker_handed_the_storage_cap_value_gets_past_the_check() {
    // The control: with the value set the worker goes on to read its request, which here is
    // garbage, so it fails on that and not on the variable.
    for v in ["off", "0", "1048576"] {
        let out = worker(Some(v));
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(!err.contains(VAR), "{v}: {err}");
    }
}

#[test]
fn storage_quota_183_batch_01() {
    batch!(
        an_unusable_storage_cap_refuses_boot_and_names_the_variable,
        a_usable_storage_cap_boots_and_the_posture_line_shows_it,
        a_storage_cap_of_zero_is_a_cap_not_off,
        the_posture_line_stays_absent_when_no_quota_is_set,
    );
}

#[test]
fn storage_quota_183_batch_02() {
    batch!(
        a_worker_without_the_storage_cap_value_refuses_to_start,
        a_worker_with_an_unusable_storage_cap_value_refuses_to_start,
        a_worker_handed_the_storage_cap_value_gets_past_the_check,
    );
}
