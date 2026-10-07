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
use std::time::{Duration, Instant};

/// Restact test hosts bind 28190-28199 only (one port per test: they run in
/// parallel).
const PORT_REFUSE: u16 = 28199;
const PORT_SERVE: u16 = 28198;

fn spawn(data: &std::path::Path, delegation: &str, port: u16) -> Child {
    Command::new(env!("CARGO_BIN_EXE_restact-host"))
        .env("RESTACT_BIND", format!("127.0.0.1:{port}"))
        .env("RESTACT_DATA_DIR", data)
        .env("RESTACT_DELEGATION", delegation)
        .env_remove("RESTACT_DATABASE_URL")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn restact-host")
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

/// Run a host to the point it is healthy (or has exited), then stop it.
/// Returns (exit status if it exited by itself, its stderr).
fn run_to_healthy_or_exit(data: &std::path::Path, delegation: &str, port: u16) -> (Option<std::process::ExitStatus>, String) {
    let mut child = spawn(data, delegation, port);
    let mut stderr = child.stderr.take().expect("piped stderr");
    let log = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let log2 = log.clone();
    let reader = std::thread::spawn(move || {
        let mut buf = [0u8; 8192];
        loop {
            match stderr.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => log2.lock().expect("log").extend_from_slice(&buf[..n]),
            }
        }
    });
    // Healthy is not observable without the port; the grants file is rewritten
    // (or not) before the listener binds, so waiting on the log's boot line is
    // enough: poll until the process exits or has been up for a settle period.
    let deadline = Instant::now() + Duration::from_secs(4);
    let mut status = None;
    while Instant::now() < deadline {
        if let Ok(Some(st)) = child.try_wait() {
            status = Some(st);
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    if status.is_none() {
        let _ = child.kill();
    }
    let _ = child.wait();
    let _ = reader.join();
    let text = String::from_utf8_lossy(&log.lock().expect("log")).into_owned();
    (status, text)
}

#[test]
fn an_unrecognised_restact_delegation_refuses_boot() {
    let data = tempfile::tempdir().expect("data dir");
    let (status, stderr) = run_to_healthy_or_exit(data.path(), "maybe", PORT_REFUSE);
    let status = status.expect("a bad RESTACT_DELEGATION must exit, not serve");
    assert!(!status.success(), "must exit non-zero; stderr:\n{stderr}");
    assert!(stderr.contains("RESTACT_DELEGATION"), "stderr names the variable:\n{stderr}");
}

#[test]
fn off_revokes_every_stored_grant_before_serving_and_on_keeps_them() {
    // Seed: boot once so the store stamps its layout, then write a grant.
    let data = tempfile::tempdir().expect("data dir");
    let (st, log) = run_to_healthy_or_exit(data.path(), "on", PORT_SERVE);
    assert!(st.is_none(), "the first boot serves; stderr:\n{log}");
    std::fs::write(data.path().join("grants.json"), grants_json()).expect("seed a grant");
    assert_eq!(stored_grant_count(data.path()), 1);

    let (st, log) = run_to_healthy_or_exit(data.path(), "on", PORT_SERVE);
    assert!(st.is_none(), "an on boot serves; stderr:\n{log}");
    assert_eq!(stored_grant_count(data.path()), 1, "an on boot revokes nothing");

    let (st, log) = run_to_healthy_or_exit(data.path(), "off", PORT_SERVE);
    assert!(st.is_none(), "an off boot serves; stderr:\n{log}");
    assert_eq!(stored_grant_count(data.path()), 0, "an off boot revokes every stored grant; stderr:\n{log}");

    let (st, log) = run_to_healthy_or_exit(data.path(), "on", PORT_SERVE);
    assert!(st.is_none(), "stderr:\n{log}");
    assert_eq!(stored_grant_count(data.path()), 0, "booting on again revives none");
}
