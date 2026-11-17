//! `RESTACT_WORKER_CONFINEMENT` at boot (ADR-0177): a junk value refuses to start, `required`
//! boots on a Landlock kernel and lists the enabled rights, `best-effort` boots, and a kernel without Landlock
//! refuses under `required` (and by default under process isolation) but not under `best-effort` or `off`.
//!
//! "Landlock unavailable" is forced with `RESTACT_TEST_CONFINEMENT_UNAVAILABLE=1`, a seam honoured by debug
//! builds only (the cargo test binary is a debug build); a release build must ignore it.
#![cfg(target_os = "linux")]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

const VAR: &str = "RESTACT_WORKER_CONFINEMENT";
const FORCE_UNAVAILABLE: (&str, &str) = ("RESTACT_TEST_CONFINEMENT_UNAVAILABLE", "1");

struct Host {
    child: Child,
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
        .env("RESTACT_JWT_SECRET", "confine-1512-secret-padding-to-32-bytes!!")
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

fn start(env: &[(&str, &str)]) -> (Host, String) {
    let (child, port, log, dir) = spawn(env);
    let mut h = Host { child, _dir: dir };
    let end = Instant::now() + Duration::from_secs(60);
    while Instant::now() < end {
        if let Some(st) = h.child.try_wait().unwrap() {
            panic!("host exited early ({st}): {}", std::fs::read_to_string(&log).unwrap_or_default());
        }
        if healthz(port) {
            let text = std::fs::read_to_string(&log).unwrap_or_default();
            return (h, text);
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    panic!("host never answered /healthz: {}", std::fs::read_to_string(&log).unwrap_or_default());
}

/// The host must exit 1 (not merely non-zero) and the log must name `needle`.
fn refuses(env: &[(&str, &str)], needle: &str) {
    let (mut child, _port, log, _dir) = spawn(env);
    let end = Instant::now() + Duration::from_secs(20);
    let st = loop {
        if let Some(st) = child.try_wait().unwrap() {
            break st;
        }
        if Instant::now() > end {
            let _ = child.kill();
            let _ = child.wait();
            panic!("{env:?} must refuse to start, but the host is still running");
        }
        std::thread::sleep(Duration::from_millis(100));
    };
    assert_eq!(st.code(), Some(1), "{env:?} must exit 1");
    let text = std::fs::read_to_string(log).unwrap();
    assert!(text.contains(needle), "the refusal names {needle:?} for {env:?}; log: {text}");
}

/// Landlock present on the machine running the test (the same probe the host uses, seen from outside).
fn landlock_here() -> bool {
    std::fs::read_to_string("/sys/kernel/security/lsm").map(|s| s.contains("landlock")).unwrap_or(false)
}

#[test]
fn a_junk_value_refuses_to_start_naming_the_variable() {
    for junk in ["banana", "", "REQUIRED", "1"] {
        refuses(&[("RESTACT_ISOLATION", "process"), (VAR, junk)], VAR);
    }
}

#[test]
fn a_junk_value_refuses_to_start_in_process_too() {
    refuses(&[(VAR, "banana")], VAR);
}

/// The workers' confinement line. The compile ceiling line also names a Landlock ABI, for the compile
/// child's own domain, which is confined independently of the workers.
fn worker_line(log: &str) -> Option<&str> {
    log.lines().find(|l| l.contains("landlock abi") && !l.starts_with("compile ceiling"))
}

#[test]
fn required_under_process_isolation_boots_and_the_boot_line_lists_the_rights() {
    if !landlock_here() {
        eprintln!("SKIP: Landlock is not enabled in /sys/kernel/security/lsm");
        return;
    }
    let (_h, log) = start(&[("RESTACT_ISOLATION", "process"), (VAR, "required")]);
    let line = log.lines().find(|l| l.to_lowercase().contains("worker confinement")).unwrap_or_else(|| panic!("no boot line naming `worker confinement`; log: {log}"));
    let l = line.to_lowercase();
    assert!(l.contains("landlock") && l.contains("abi"), "the boot line names the mechanism and the ABI: {line}");
    assert!(l.contains("tcp") && l.contains("signal"), "the boot line lists the enabled rights (ABI 6+ here): {line}");
    assert!(l.contains("no sockets") && !l.contains("udp open"), "a filesystem host's workers can open no socket, so the line names no network reach: {line}");
    assert!(line.trim_end().ends_with("=required)"), "the boot line ends with the mode: {line}");
}

#[test]
fn the_default_under_process_isolation_is_required() {
    if !landlock_here() {
        eprintln!("SKIP: Landlock is not enabled in /sys/kernel/security/lsm");
        return;
    }
    let (_h, log) = start(&[("RESTACT_ISOLATION", "process")]);
    let line = worker_line(&log).unwrap_or_else(|| panic!("the default confines and says so; log: {log}"));
    assert!(line.trim_end().ends_with("=required)"), "the default mode is `required`: {line}");
}

#[test]
fn best_effort_boots_under_process_isolation() {
    let (_h, _log) = start(&[("RESTACT_ISOLATION", "process"), (VAR, "best-effort")]);
}

#[test]
fn required_refuses_when_confinement_is_unavailable() {
    refuses(&[("RESTACT_ISOLATION", "process"), (VAR, "required"), FORCE_UNAVAILABLE], VAR);
}

#[test]
fn the_default_refuses_when_confinement_is_unavailable() {
    refuses(&[("RESTACT_ISOLATION", "process"), FORCE_UNAVAILABLE], VAR);
}

#[test]
fn best_effort_and_off_boot_when_confinement_is_unavailable() {
    let (_h, log) = start(&[("RESTACT_ISOLATION", "process"), (VAR, "best-effort"), FORCE_UNAVAILABLE]);
    assert!(log.contains(VAR) || log.to_lowercase().contains("unavailable"), "best-effort says it is running unconfined; log: {log}");
    let (_h2, _) = start(&[("RESTACT_ISOLATION", "process"), (VAR, "off"), FORCE_UNAVAILABLE]);
}

#[test]
fn the_unavailable_seam_does_not_leak_into_in_process_hosts() {
    // No worker, nothing to confine: the in-process executor boots with the seam set and no variable.
    let (_h, _) = start(&[FORCE_UNAVAILABLE]);
}

// ---- the boot probe applies the real plan ----
//
// `RESTACT_TEST_CONFINEMENT_UNAVAILABLE=probe-apply` leaves the kernel probe truthful (Landlock is present) but makes
// the plan's `apply` fail inside the boot probe's child, as a kernel that reports Landlock yet refuses the ruleset
// would. Debug builds only.
const PROBE_APPLY_FAILS: (&str, &str) = ("RESTACT_TEST_CONFINEMENT_UNAVAILABLE", "probe-apply");

#[test]
fn required_refuses_when_the_boot_probe_cannot_apply_the_real_plan() {
    if !landlock_here() {
        eprintln!("SKIP: Landlock is not enabled in /sys/kernel/security/lsm");
        return;
    }
    refuses(&[("RESTACT_ISOLATION", "process"), (VAR, "required"), PROBE_APPLY_FAILS], VAR);
    refuses(&[("RESTACT_ISOLATION", "process"), PROBE_APPLY_FAILS], VAR);
}

#[test]
fn best_effort_warns_and_boots_unconfined_when_the_boot_probe_cannot_apply() {
    if !landlock_here() {
        eprintln!("SKIP: Landlock is not enabled in /sys/kernel/security/lsm");
        return;
    }
    let (_h, log) = start(&[("RESTACT_ISOLATION", "process"), (VAR, "best-effort"), PROBE_APPLY_FAILS]);
    let l = log.to_lowercase();
    assert!(l.contains("warning") && l.contains("unconfined"), "best-effort says the workers run unconfined; log: {log}");
    assert!(worker_line(&log).is_none(), "no worker boot line claims rights that did not apply; log: {log}");
}

#[test]
fn off_skips_the_boot_probe_and_in_process_never_runs_it() {
    let (_h, _) = start(&[("RESTACT_ISOLATION", "process"), (VAR, "off"), PROBE_APPLY_FAILS]);
    let (_h2, _) = start(&[PROBE_APPLY_FAILS]);
}

// ---- the socket filter must install ----
//
// `RESTACT_TEST_CONFINEMENT_UNAVAILABLE=seccomp` leaves Landlock working and makes the seccomp socket filter fail to
// install, as on an architecture seccompiler does not cover or under a profile that refuses `seccomp(2)`. It reaches
// the boot probe and every worker. Debug builds only; it is a value of the existing seam, not a new variable.
const SECCOMP_UNAVAILABLE: (&str, &str) = ("RESTACT_TEST_CONFINEMENT_UNAVAILABLE", "seccomp");

#[test]
fn required_refuses_when_the_socket_filter_cannot_install() {
    if !landlock_here() {
        eprintln!("SKIP: Landlock is not enabled in /sys/kernel/security/lsm");
        return;
    }
    refuses(&[("RESTACT_ISOLATION", "process"), (VAR, "required"), SECCOMP_UNAVAILABLE], "seccomp");
    refuses(&[("RESTACT_ISOLATION", "process"), SECCOMP_UNAVAILABLE], VAR);
}

#[test]
fn best_effort_warns_about_the_missing_filter_and_boots_and_off_skips_it() {
    if !landlock_here() {
        eprintln!("SKIP: Landlock is not enabled in /sys/kernel/security/lsm");
        return;
    }
    let (_h, log) = start(&[("RESTACT_ISOLATION", "process"), (VAR, "best-effort"), SECCOMP_UNAVAILABLE]);
    let warned = log.lines().any(|l| l.to_lowercase().contains("warning") && l.to_lowercase().contains("seccomp"));
    assert!(warned, "best-effort names the missing socket filter in a warning; log: {log}");
    let line = worker_line(&log).unwrap_or_else(|| panic!("the fallback still prints its boot line; log: {log}"));
    assert!(line.contains("udp open") && !line.contains("seccomp"), "without the filter UDP really is open, and the line says so: {line}");
    let (_h2, log2) = start(&[("RESTACT_ISOLATION", "process"), (VAR, "off"), SECCOMP_UNAVAILABLE]);
    assert!(!log2.to_lowercase().contains("seccomp"), "off never probes the filter; log: {log2}");
}

#[test]
fn a_filter_that_installs_is_named_on_the_boot_line() {
    if !landlock_here() {
        eprintln!("SKIP: Landlock is not enabled in /sys/kernel/security/lsm");
        return;
    }
    let (_h, log) = start(&[("RESTACT_ISOLATION", "process"), (VAR, "required")]);
    let line = worker_line(&log).unwrap_or_else(|| panic!("no boot line; log: {log}"));
    assert!(line.to_lowercase().contains("seccomp"), "the boot line says the socket filter is on, so the network claim reads exactly: {line}");
}
