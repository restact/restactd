//! ADR-0109 D12 - the stock binary's `RESTACT_DELEGATION` boot wiring, which
//! `serve()` (`host/src/lib.rs`) must call before the first request. The unit
//! tests call `grants::boot_delegation_switch` directly, so deleting the call
//! site would survive them; these spawn the REAL `restact-host` binary
//! (`env!("CARGO_BIN_EXE_restact-host")`), like `adr0106_builtin_site_env.rs`.
//!
//! - an unrecognised value (`maybe`) refuses boot: non-zero exit, stderr names
//!   the variable;
//! - `off` over an fs data dir that holds a grant leaves the grant gone once the
//!   host is healthy; `on` over the same kind of dir keeps it.
//!
//! Run with `umask 022 && cargo test -p restact-host --test adr0109_delegation_switch_boot`.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::io::Read;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

#[path = "support/bound_port.rs"]
mod bound_port;
use bound_port::wait_for_bound_port;

type Log = Arc<Mutex<Vec<u8>>>;

fn spawn(data: &std::path::Path, delegation: &str) -> Child {
    Command::new(env!("CARGO_BIN_EXE_restact-host"))
        .env("RESTACT_BIND", "127.0.0.1:0")
        .env("RESTACT_DATA_DIR", data)
        .env("RESTACT_DELEGATION", delegation)
        .env_remove("RESTACT_DATABASE_URL")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn restact-host")
}

fn drain(mut stream: impl Read + Send + 'static) -> (Log, std::thread::JoinHandle<()>) {
    let log: Log = Arc::new(Mutex::new(Vec::new()));
    let log2 = log.clone();
    let h = std::thread::spawn(move || {
        let mut buf = [0u8; 8192];
        loop {
            match stream.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => log2.lock().expect("log").extend_from_slice(&buf[..n]),
            }
        }
    });
    (log, h)
}

fn text(log: &Log) -> String {
    String::from_utf8_lossy(&log.lock().expect("log")).into_owned()
}

/// A grant record in the fs store's `grants.json` shape (every other member is
/// serde-defaulted).
fn grants_json() -> String {
    r#"[{"id":"g-boot-test","subject":"alice","actor":{"kind":"principal","sub":"bob"},"read_only":false,"snapshot":{},"created_at":1,"expires_at":9999999999}]"#.to_string()
}

fn stored_grant_count(data: &std::path::Path) -> usize {
    let text = std::fs::read_to_string(data.join("grants.json")).unwrap_or_else(|_| "[]".into());
    serde_json::from_str::<Vec<serde_json::Value>>(&text).expect("grants.json").len()
}

/// Boot a host and wait (bounded, sleeping between checks) for its boot line,
/// which `serve()` prints only after the delegation switch has run; then stop
/// it. Returns its stderr.
fn run_to_boot_line(data: &std::path::Path, delegation: &str) -> String {
    let mut child = spawn(data, delegation);
    let (stdout, r1) = drain(child.stdout.take().expect("piped stdout"));
    let (stderr, r2) = drain(child.stderr.take().expect("piped stderr"));
    let _port = wait_for_bound_port(&mut child, &stdout, &stderr, Duration::from_secs(30));
    let _ = child.kill();
    let _ = child.wait();
    let _ = r1.join();
    let _ = r2.join();
    text(&stderr)
}

/// Boot a host that is expected to exit by itself (a pre-bind refusal).
/// Returns (its exit status, its stderr); kills it if it outlives the bound.
fn run_to_exit(data: &std::path::Path, delegation: &str) -> (Option<std::process::ExitStatus>, String) {
    let mut child = spawn(data, delegation);
    let (_stdout, r1) = drain(child.stdout.take().expect("piped stdout"));
    let (stderr, r2) = drain(child.stderr.take().expect("piped stderr"));
    let deadline = Instant::now() + Duration::from_secs(30);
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
    let _ = r1.join();
    let _ = r2.join();
    (status, text(&stderr))
}

#[test]
fn an_unrecognised_restact_delegation_refuses_boot() {
    let data = tempfile::tempdir().expect("data dir");
    let (status, stderr) = run_to_exit(data.path(), "maybe");
    let status = status.expect("a bad RESTACT_DELEGATION must exit, not serve");
    assert!(!status.success(), "must exit non-zero; stderr:\n{stderr}");
    assert!(stderr.contains("RESTACT_DELEGATION"), "stderr names the variable:\n{stderr}");
}

#[test]
fn off_revokes_every_stored_grant_before_serving_and_on_keeps_them() {
    // Seed: boot once so the store stamps its layout, then write a grant.
    let data = tempfile::tempdir().expect("data dir");
    let _ = run_to_boot_line(data.path(), "on");
    std::fs::write(data.path().join("grants.json"), grants_json()).expect("seed a grant");
    assert_eq!(stored_grant_count(data.path()), 1);

    let _ = run_to_boot_line(data.path(), "on");
    assert_eq!(stored_grant_count(data.path()), 1, "an on boot revokes nothing");

    let log = run_to_boot_line(data.path(), "off");
    assert_eq!(stored_grant_count(data.path()), 0, "an off boot revokes every stored grant; stderr:\n{log}");

    let _ = run_to_boot_line(data.path(), "on");
    assert_eq!(stored_grant_count(data.path()), 0, "booting on again revives none");
}
