//! restact#391: the per-owner object-count cap at the process boundary. A set-but-unusable
//! `RESTACT_QUOTA_OBJECTS` refuses boot, the posture line shows the cap, and an isolation worker
//! takes the resolved value only from its parent. Spawns the REAL `restactd` binary.
//!
//! Run with `cargo test -p restactd --test admin_durable -- object_count_391::`.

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

fn spawn(data: &std::path::Path, env: &[(&str, &str)]) -> KillOnDrop {
    let mut c = Command::new(env!("CARGO_BIN_EXE_restactd"));
    for v in [
        "RESTACT_QUOTA_OBJECTS",
        "RESTACT_QUOTA_FUEL",
        "RESTACT_QUOTA_CALLS",
        "RESTACT_QUOTA_STORAGE_BYTES",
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
    assert!(e.contains("RESTACT_QUOTA_OBJECTS"), "stderr must name the variable; stderr:\n{e}");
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

fn an_unusable_cap_refuses_boot_and_names_the_variable() {
    for bad in ["-1", "abc", "10k", "1e4"] {
        assert_refuses_boot(&[("RESTACT_QUOTA_OBJECTS", bad)]);
    }
}

fn a_usable_cap_boots_and_the_posture_line_shows_it() {
    let e = boot_stderr(&[("RESTACT_QUOTA_OBJECTS", "3")]);
    assert!(
        e.lines().any(|l| l.contains("quota:") && l.contains("objects=3")),
        "the posture line shows objects=3; stderr:\n{e}"
    );
}

fn the_posture_line_stays_absent_when_no_quota_is_set() {
    for env in [vec![], vec![("RESTACT_QUOTA_OBJECTS", "off")], vec![("RESTACT_QUOTA_OBJECTS", "")]] {
        let e = boot_stderr(&env);
        assert!(!e.lines().any(|l| l.contains("quota:")), "{env:?}: no quota set, no posture line; stderr:\n{e}");
    }
}

fn the_posture_line_says_off_for_objects_when_another_quota_is_set() {
    let e = boot_stderr(&[("RESTACT_QUOTA_FUEL", "1000")]);
    assert!(
        e.lines().any(|l| l.contains("quota:") && l.contains("objects=off")),
        "the line names the objects dimension as off; stderr:\n{e}"
    );
}

fn worker(cap: Option<&str>) -> std::process::Output {
    let dir = std::env::temp_dir().join(format!("restact-oc-worker-{}-{}", std::process::id(), cap.unwrap_or("none")));
    std::fs::create_dir_all(&dir).expect("data dir");
    let mut c = Command::new(env!("CARGO_BIN_EXE_restactd"));
    c.env("RESTACT_WORKER", "1")
        .env("RESTACT_DATA_DIR", &dir)
        .env("RESTACT_ANCESTRY_GUARD", "off")
        .env("RESTACT_OBJECT_BINDING", "implicit")
        .envs(WASI_CAP_ENV)
        .env_remove("RESTACT_DATABASE_URL")
        .env_remove("RESTACT_QUOTA_OBJECTS");
    if let Some(v) = cap {
        c.env("RESTACT_QUOTA_OBJECTS", v);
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

fn a_worker_without_the_cap_value_refuses_to_start() {
    let out = worker(None);
    assert!(!out.status.success(), "must exit non-zero");
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("RESTACT_QUOTA_OBJECTS"), "stderr names the variable: {err}");
    assert!(out.stdout.is_empty(), "worker stdout carries only a response: {:?}", String::from_utf8_lossy(&out.stdout));
}

fn a_worker_with_an_unusable_cap_value_refuses_to_start() {
    let out = worker(Some("abc"));
    assert!(!out.status.success(), "must exit non-zero");
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("RESTACT_QUOTA_OBJECTS"), "stderr names the variable: {err}");
    assert!(out.stdout.is_empty());
}

fn a_worker_handed_the_value_gets_past_the_check() {
    // The control: with the value set the worker goes on to read its request, which here is
    // garbage, so it fails on that and not on the variable.
    for v in ["off", "3"] {
        let out = worker(Some(v));
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(!err.contains("RESTACT_QUOTA_OBJECTS"), "{v}: {err}");
    }
}

#[test]
fn object_count_391_batch_01() {
    batch!(
        an_unusable_cap_refuses_boot_and_names_the_variable,
        a_usable_cap_boots_and_the_posture_line_shows_it,
        the_posture_line_stays_absent_when_no_quota_is_set,
        the_posture_line_says_off_for_objects_when_another_quota_is_set,
    );
}

#[test]
fn object_count_391_batch_02() {
    batch!(
        a_worker_without_the_cap_value_refuses_to_start,
        a_worker_with_an_unusable_cap_value_refuses_to_start,
        a_worker_handed_the_value_gets_past_the_check,
    );
}
