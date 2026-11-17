//! A set-but-unusable `RESTACT_LOADED_COMPONENTS_MAX_BYTES` refuses boot and names the variable (ADR-0168).
//! Spawns the REAL `restactd` binary, so the check is on the process, not on a parser.
//!
//! Run with `cargo test -p restactd --test loaded_components_boot_1393`.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

#[path = "common/private_tempdir.rs"]
mod private_tempdir;

use std::io::Read;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

type Log = Arc<Mutex<Vec<u8>>>;

const VAR: &str = "RESTACT_LOADED_COMPONENTS_MAX_BYTES";
/// The floor: twice the artifact cap.
const FLOOR: u64 = 134_217_728;

fn spawn(data: &std::path::Path, value: &std::ffi::OsStr) -> Child {
    let mut c = Command::new(env!("CARGO_BIN_EXE_restactd"));
    for v in [VAR, "RESTACT_JWT_SECRET", "RESTACT_DATABASE_URL"] {
        c.env_remove(v);
    }
    c.env("RESTACT_BIND", "127.0.0.1:0").env("RESTACT_DATA_DIR", data).env(VAR, value);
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

/// Boot with the variable set to `value`; it must exit 1 by itself with a `fatal:` line naming the variable.
fn assert_refuses_boot(value: &str) -> String {
    assert_refuses_boot_os(std::ffi::OsStr::new(value))
}

fn assert_refuses_boot_os(value: &std::ffi::OsStr) -> String {
    let data = private_tempdir::private_tempdir();
    let mut child = spawn(data.path(), value);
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
    let e = String::from_utf8_lossy(&err.lock().expect("log")).into_owned();
    let status = status.unwrap_or_else(|| panic!("{VAR}={value:?} must refuse boot, not serve; stderr:\n{e}"));
    assert_eq!(status.code(), Some(1), "{VAR}={value:?} must exit 1; stderr:\n{e}");
    assert!(e.contains(&format!("fatal: {VAR}")), "{VAR}={value:?}: stderr must carry one `fatal: {VAR}` line; stderr:\n{e}");
    e
}

#[test]
fn an_unusable_loaded_components_bound_refuses_boot_and_names_the_variable() {
    // Text, empty, zero, signed, padded, fractional and `off` are not whole numbers.
    for bad in ["abc", "", "0", "-1", "+1", "1.5", "off", "1e9", "99999999999999999999999999"] {
        assert_refuses_boot(bad);
    }
}

#[test]
fn a_loaded_components_bound_below_the_floor_refuses_boot_and_names_the_floor() {
    for low in ["1000".to_string(), (FLOOR - 1).to_string()] {
        let e = assert_refuses_boot(&low);
        assert!(e.contains(&FLOOR.to_string()), "{VAR}={low}: the line must name the floor, {FLOOR}; stderr:\n{e}");
    }
}

#[cfg(unix)]
#[test]
fn a_non_utf8_loaded_components_bound_refuses_boot_and_names_the_variable() {
    use std::os::unix::ffi::OsStrExt;
    assert_refuses_boot_os(std::ffi::OsStr::from_bytes(b"\xff"));
}

/// Boot with `value` (or the default when `None`) and return what the host printed before it was killed, once the
/// boot line is out or ten seconds pass.
fn boot_output(value: Option<&str>, isolation: bool) -> String {
    let data = private_tempdir::private_tempdir();
    let mut c = Command::new(env!("CARGO_BIN_EXE_restactd"));
    for v in [VAR, "RESTACT_JWT_SECRET", "RESTACT_DATABASE_URL", "RESTACT_ISOLATION"] {
        c.env_remove(v);
    }
    c.env("RESTACT_BIND", "127.0.0.1:0").env("RESTACT_DATA_DIR", data.path());
    if let Some(v) = value {
        c.env(VAR, v);
    }
    if isolation {
        c.env("RESTACT_ISOLATION", "process");
    }
    let mut child = c.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().expect("spawn restactd");
    let out = drain(child.stdout.take().expect("stdout"));
    let err = drain(child.stderr.take().expect("stderr"));
    let text = || {
        let mut t = String::from_utf8_lossy(&out.lock().expect("log")).into_owned();
        t.push_str(&String::from_utf8_lossy(&err.lock().expect("log")));
        t
    };
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline && !text().contains("loaded components:") && child.try_wait().ok().flatten().is_none() {
        std::thread::sleep(Duration::from_millis(50));
    }
    let _ = child.kill();
    let _ = child.wait();
    std::thread::sleep(Duration::from_millis(100));
    text()
}

fn boot_line(output: &str) -> Option<&str> {
    output.lines().find(|l| l.contains("loaded components:"))
}

#[test]
fn a_default_boot_prints_the_loaded_components_line_with_the_default_bound_and_the_pinned_bytes() {
    for isolation in [false, true] {
        let o = boot_output(None, isolation);
        let line = boot_line(&o).unwrap_or_else(|| panic!("isolation={isolation}: no `loaded components:` boot line; output:\n{o}"));
        let rest = line.split("loaded components: up to 536870912 bytes per process; runners pinned: ").nth(1);
        let pinned = rest.and_then(|r| r.split(" bytes").next());
        assert!(
            pinned.is_some_and(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit())),
            "isolation={isolation}: the line names the 512 MiB default and a pinned byte count; got: {line}"
        );
    }
}

#[test]
fn a_set_loaded_components_bound_is_the_one_the_boot_line_prints() {
    let o = boot_output(Some("268435456"), false);
    let line = boot_line(&o).unwrap_or_else(|| panic!("no `loaded components:` boot line; output:\n{o}"));
    assert!(line.contains("up to 268435456 bytes per process"), "{line}");
}
