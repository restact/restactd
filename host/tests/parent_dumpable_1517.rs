//! Under `RESTACT_ISOLATION=process` the serving parent is non-dumpable, so a same-uid worker that
//! escapes its sandbox cannot read the parent's `/proc/<pid>/environ` (the HS256 key) or memory. The
//! in-process executor and the `RESTACT_PARENT_DUMPABLE=1` opt-out stay dumpable. Observed black-box
//! on a spawned host: the kernel's answer to an `environ` read is the dumpable flag's effect.
#![cfg(target_os = "linux")]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

const SECRET: &str = "dumpable-1517-secret-padding-to-32-bytes!";

struct Host {
    child: Child,
    port: u16,
    _dir: tempfile::TempDir,
}

impl Drop for Host {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port()
}

fn spawn(env: &[(&str, &str)]) -> (Child, u16, std::path::PathBuf, tempfile::TempDir) {
    let port = free_port();
    let td = tempfile::tempdir().unwrap();
    let dir = td.path().to_path_buf();
    let log = dir.join("host.log");
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_restactd"));
    cmd.env_clear()
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env("RESTACT_BIND", format!("127.0.0.1:{port}"))
        .env("RESTACT_DATA_DIR", dir.join("data"))
        .env("RESTACT_JWT_SECRET", SECRET)
        .env("RESTACT_COMPILE_CACHE_DIR", dir.join("cc"))
        .stdout(Stdio::null())
        .stderr(std::fs::File::create(&log).unwrap());
    for (k, v) in env {
        cmd.env(k, v);
    }
    (cmd.spawn().expect("spawn restactd"), port, log, td)
}

fn healthz(port: u16) -> bool {
    let Ok(mut s) = TcpStream::connect(("127.0.0.1", port)) else { return false };
    s.set_read_timeout(Some(Duration::from_secs(2))).ok();
    if s.write_all(format!("GET /healthz HTTP/1.1\r\nHost: localhost:{port}\r\nConnection: close\r\n\r\n").as_bytes()).is_err() {
        return false;
    }
    let mut out = String::new();
    s.read_to_string(&mut out).ok();
    out.starts_with("HTTP/1.1 200")
}

/// Start a host and wait until it answers `/healthz`; panics (with the log) when it exits first.
fn start(env: &[(&str, &str)]) -> (Host, std::path::PathBuf) {
    let (child, port, log, dir) = spawn(env);
    let mut h = Host { child, port, _dir: dir };
    let end = Instant::now() + Duration::from_secs(60);
    while Instant::now() < end {
        if let Some(st) = h.child.try_wait().unwrap() {
            panic!("host exited early ({st}): {}", std::fs::read_to_string(&log).unwrap_or_default());
        }
        if healthz(port) {
            return (h, log);
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    panic!("host never answered /healthz: {}", std::fs::read_to_string(&log).unwrap_or_default());
}

/// `Ok(contains_secret)` when the same-uid read succeeds, `Err(kind)` when the kernel refuses it.
fn read_environ(pid: u32) -> Result<bool, std::io::ErrorKind> {
    match std::fs::read(format!("/proc/{pid}/environ")) {
        Ok(b) => Ok(b.windows(SECRET.len()).any(|w| w == SECRET.as_bytes())),
        Err(e) => Err(e.kind()),
    }
}

#[test]
fn process_isolation_parent_environ_is_unreadable_and_it_still_serves() {
    let (h, _) = start(&[("RESTACT_ISOLATION", "process")]);
    assert_eq!(
        read_environ(h.child.id()),
        Err(std::io::ErrorKind::PermissionDenied),
        "a same-uid read of the isolating parent's /proc/<pid>/environ must be refused"
    );
    assert!(healthz(h.port), "a non-dumpable parent still serves");
}

#[test]
fn process_isolation_explicit_zero_opt_out_value_keeps_it_non_dumpable() {
    let (h, _) = start(&[("RESTACT_ISOLATION", "process"), ("RESTACT_PARENT_DUMPABLE", "0")]);
    assert_eq!(read_environ(h.child.id()), Err(std::io::ErrorKind::PermissionDenied));
}

#[test]
fn in_process_parent_stays_dumpable() {
    let (h, _) = start(&[]);
    assert_eq!(read_environ(h.child.id()), Ok(true), "the in-process executor keeps today's dumpable parent");
}

#[test]
fn dumpable_opt_out_keeps_the_parent_dumpable_and_warns() {
    let (h, log) = start(&[("RESTACT_ISOLATION", "process"), ("RESTACT_PARENT_DUMPABLE", "1")]);
    assert_eq!(read_environ(h.child.id()), Ok(true), "RESTACT_PARENT_DUMPABLE=1 leaves the parent dumpable");
    let text = std::fs::read_to_string(log).unwrap();
    assert!(text.contains("RESTACT_PARENT_DUMPABLE"), "the boot log warns about the opt-out; log: {text}");
}

#[test]
fn a_junk_value_refuses_to_start_naming_the_variable() {
    for junk in ["banana", "2", ""] {
        let (mut child, _port, log, _dir) = spawn(&[("RESTACT_ISOLATION", "process"), ("RESTACT_PARENT_DUMPABLE", junk)]);
        let end = Instant::now() + Duration::from_secs(10);
        let st = loop {
            if let Some(st) = child.try_wait().unwrap() {
                break st;
            }
            assert!(Instant::now() < end, "RESTACT_PARENT_DUMPABLE={junk:?} must refuse to start, but the host is still running");
            std::thread::sleep(Duration::from_millis(100));
        };
        let _ = child.wait();
        assert!(!st.success(), "RESTACT_PARENT_DUMPABLE={junk:?} must exit non-zero");
        let text = std::fs::read_to_string(log).unwrap();
        assert!(text.contains("RESTACT_PARENT_DUMPABLE"), "the refusal names the variable for {junk:?}; log: {text}");
    }
}

#[test]
fn a_junk_value_refuses_to_start_in_process_too() {
    let (mut child, _port, log, _dir) = spawn(&[("RESTACT_PARENT_DUMPABLE", "banana")]);
    let end = Instant::now() + Duration::from_secs(10);
    let st = loop {
        if let Some(st) = child.try_wait().unwrap() {
            break st;
        }
        assert!(Instant::now() < end, "an in-process host must refuse a bad RESTACT_PARENT_DUMPABLE too");
        std::thread::sleep(Duration::from_millis(100));
    };
    let _ = child.wait();
    assert!(!st.success());
    let text = std::fs::read_to_string(log).unwrap();
    assert!(text.contains("RESTACT_PARENT_DUMPABLE"), "the refusal names the variable; log: {text}");
}
