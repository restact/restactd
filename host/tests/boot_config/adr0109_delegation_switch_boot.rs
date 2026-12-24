//! ADR-0109 D12 - the stock binary's `RESTACT_DELEGATION` boot wiring, which
//! `serve()` (`host/src/lib.rs`) must call before the first request. The unit
//! tests call `grants::boot_delegation_switch` directly, so deleting the call
//! site would survive them; these spawn the REAL `restactd` binary
//! (`env!("CARGO_BIN_EXE_restactd")`), like `no_builtin_site.rs`.
//!
//! - an unrecognised value (`maybe`) refuses boot: non-zero exit, stderr names
//!   the variable;
//! - `off` over an fs data dir that holds a grant leaves the grant gone once the
//!   host is healthy; `on` over the same kind of dir keeps it.
//!
//! Run with `cargo test -p restactd --test boot_config -- adr0109_delegation_switch_boot::`.

use crate::kill_on_drop::{KillOnDrop, SpawnOwned};
use crate::private_tempdir;

use std::io::Read;
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::bound_port;
use bound_port::wait_for_bound_port;

type Log = Arc<Mutex<Vec<u8>>>;

fn spawn(data: &std::path::Path, delegation: &str) -> KillOnDrop {
    Command::new(env!("CARGO_BIN_EXE_restactd"))
        .env("RESTACT_JWT_SECRET", "serve-wiring-test-secret-0123456789abcdef")
        .env("RESTACT_BIND", "127.0.0.1:0")
        .env("RESTACT_DATA_DIR", data)
        .env("RESTACT_DELEGATION", delegation)
        .env_remove("RESTACT_DATABASE_URL")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn_owned()
        .expect("spawn restactd")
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
    let text = std::fs::read_to_string(data.join("store").join("grants.json")).unwrap_or_else(|_| "[]".into());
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

fn an_unrecognised_restact_delegation_refuses_boot() {
    let data = private_tempdir::private_tempdir();
    let (status, stderr) = run_to_exit(data.path(), "maybe");
    let status = status.expect("a bad RESTACT_DELEGATION must exit, not serve");
    assert!(!status.success(), "must exit non-zero; stderr:\n{stderr}");
    assert!(stderr.contains("RESTACT_DELEGATION"), "stderr names the variable:\n{stderr}");
}

fn off_revokes_every_stored_grant_before_serving_and_on_keeps_them() {
    // Seed: boot once so the store stamps its layout, then write a grant.
    let data = private_tempdir::private_tempdir();
    let _ = run_to_boot_line(data.path(), "on");
    std::fs::write(data.path().join("store").join("grants.json"), grants_json()).expect("seed a grant");
    assert_eq!(stored_grant_count(data.path()), 1);

    let _ = run_to_boot_line(data.path(), "on");
    assert_eq!(stored_grant_count(data.path()), 1, "an on boot revokes nothing");

    let log = run_to_boot_line(data.path(), "off");
    assert_eq!(stored_grant_count(data.path()), 0, "an off boot revokes every stored grant; stderr:\n{log}");

    let _ = run_to_boot_line(data.path(), "on");
    assert_eq!(stored_grant_count(data.path()), 0, "booting on again revives none");
}

/// One bare HTTP/1.1 exchange; returns (status, body).
fn http(port: u16, method: &str, path: &str, body: &str) -> (u16, String) {
    use std::io::Write;
    let mut s = std::net::TcpStream::connect(("127.0.0.1", port)).expect("connect");
    s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    write!(
        s,
        "{method} {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    )
    .unwrap();
    let mut raw = String::new();
    let _ = s.read_to_string(&mut raw);
    let status = raw.split_whitespace().nth(1).and_then(|c| c.parse().ok()).unwrap_or(0);
    let body = raw.split("\r\n\r\n").nth(1).unwrap_or("").to_string();
    (status, body)
}

/// `serve()` must hand the parsed switch to the state it builds the router,
/// discovery and recognition from (fix round 1, M2): an `off` boot WITH a JWT
/// secret advertises neither token nor the `delegation` member and answers 404
/// on the grants API; an `on` boot advertises both (the control).
fn serve_wires_the_switch_into_discovery_and_the_routes() {
    for (mode, live) in [("off", false), ("on", true)] {
        let data = private_tempdir::private_tempdir();
        let mut child = spawn(data.path(), mode);
        let (stdout, r1) = drain(child.stdout.take().expect("piped stdout"));
        let (stderr, r2) = drain(child.stderr.take().expect("piped stderr"));
        let port = wait_for_bound_port(&mut child, &stdout, &stderr, Duration::from_secs(30));
        let (ds, disc) = http(port, "GET", "/.well-known/restact", "");
        let (gs, _) = http(port, "POST", "/act/tokens/grants", "{}");
        let _ = child.kill();
        let _ = child.wait();
        let _ = r1.join();
        let _ = r2.join();
        assert_eq!(ds, 200, "{mode}: {disc}");
        assert_eq!(disc.contains("delegated-tokens"), live, "{mode} token: {disc}");
        assert_eq!(disc.contains("\"delegation\""), live, "{mode} member: {disc}");
        if live {
            assert_ne!(gs, 404, "on: the grants API must be mounted");
        } else {
            assert_eq!(gs, 404, "off: the grants API must not be mounted");
        }
    }
}

#[test]
fn adr0109_delegation_switch_boot_batch_01() {
    batch!(
        an_unrecognised_restact_delegation_refuses_boot,
        off_revokes_every_stored_grant_before_serving_and_on_keeps_them,
        serve_wires_the_switch_into_discovery_and_the_routes,
    );
}
