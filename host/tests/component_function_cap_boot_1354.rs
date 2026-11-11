//! A set-but-unusable `RESTACT_MAX_COMPONENT_FUNCTIONS` refuses boot and names the variable; a usable
//! value boots. Spawns the REAL `restactd` binary, so the check is on the process, not on a parser.
//!
//! Run with `cargo test -p restactd --test component_function_cap_boot_1354`.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

#[path = "common/private_tempdir.rs"]
mod private_tempdir;

use std::io::Read;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

#[path = "support/bound_port.rs"]
mod bound_port;
use bound_port::wait_for_bound_port;

type Log = Arc<Mutex<Vec<u8>>>;

const VAR: &str = "RESTACT_MAX_COMPONENT_FUNCTIONS";
const VARS: [&str; 1] = [VAR];

fn spawn(data: &std::path::Path, env: &[(&str, &str)]) -> Child {
    let mut c = Command::new(env!("CARGO_BIN_EXE_restactd"));
    for v in VARS.iter().chain(["RESTACT_JWT_SECRET", "RESTACT_DATABASE_URL"].iter()) {
        c.env_remove(v);
    }
    c.env("RESTACT_BIND", "127.0.0.1:0").env("RESTACT_DATA_DIR", data);
    for (k, v) in env {
        c.env(k, v);
    }
    c.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().expect("spawn restactd")
}

fn drain(mut stream: impl Read + Send + 'static) -> Log {
    let log: Log = Arc::new(Mutex::new(Vec::new()));
    let log2 = log.clone();
    std::thread::spawn(move || {
        let mut buf = [0u8; 8192];
        while let Ok(n) = stream.read(&mut buf) {
            if n == 0 {
                break;
            }
            log2.lock().expect("log").extend_from_slice(&buf[..n]);
        }
    });
    log
}

fn text(log: &Log) -> String {
    String::from_utf8_lossy(&log.lock().expect("log")).into_owned()
}

/// Boot with `var=value`; assert it exits non-zero by itself and names `var` on stderr.
fn assert_refuses_boot(var: &str, value: &str) {
    let data = private_tempdir::private_tempdir();
    let mut child = spawn(data.path(), &[(var, value)]);
    let _out = drain(child.stdout.take().expect("stdout"));
    let err = drain(child.stderr.take().expect("stderr"));
    let deadline = Instant::now() + Duration::from_secs(10);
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
    std::thread::sleep(Duration::from_millis(100));
    let e = text(&err);
    let status = status.unwrap_or_else(|| panic!("{var}={value:?} must refuse boot, not serve; stderr:\n{e}"));
    assert_eq!(status.code(), Some(1), "{var}={value:?} must exit 1; stderr:\n{e}");
    assert!(e.contains(&format!("fatal: {var}")), "stderr must carry one `fatal: {var}` line; stderr:\n{e}");
}

#[test]
fn an_unusable_function_cap_refuses_boot_and_names_the_variable() {
    // Empty, zero, non-integer, signed or padded, and above wasmparser's 1,000,000 per-module bound.
    for bad in ["", "0", "abc", "-1", "+5", " 5", "5 ", "1.5", "1e4", "10k", "0x10", "1000001", "99999999999999999999999999"] {
        assert_refuses_boot(VAR, bad);
    }
}

#[test]
fn usable_function_caps_boot() {
    for ok in ["1", "100", "1000000"] {
        let data = private_tempdir::private_tempdir();
        let mut child = spawn(data.path(), &[(VAR, ok)]);
        let out = drain(child.stdout.take().expect("stdout"));
        let err = drain(child.stderr.take().expect("stderr"));
        let _port = wait_for_bound_port(&mut child, &out, &err, Duration::from_secs(30));
        let _ = child.kill();
        let _ = child.wait();
    }
}

#[test]
fn unset_boots_on_the_default() {
    let data = private_tempdir::private_tempdir();
    let mut child = spawn(data.path(), &[]);
    let out = drain(child.stdout.take().expect("stdout"));
    let err = drain(child.stderr.take().expect("stderr"));
    let _port = wait_for_bound_port(&mut child, &out, &err, Duration::from_secs(30));
    let _ = child.kill();
    let _ = child.wait();
}
