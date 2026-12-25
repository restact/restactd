//! `RESTACT_WORKER_CONFINEMENT` at boot (ADR-0177): a junk value refuses to start, `required`
//! boots on a Landlock kernel and lists the enabled rights, `best-effort` boots, and a kernel without Landlock
//! refuses under `required` (and by default under process isolation) but not under `best-effort` or `off`.
//!
//! "Landlock unavailable" is forced with `RESTACT_TEST_CONFINEMENT_UNAVAILABLE=1`, a seam honoured by debug
//! builds only (the cargo test binary is a debug build); a release build must ignore it.

use crate::kill_on_drop::{KillOnDrop, SpawnOwned};
use std::io::{Read, Write};
use std::net::TcpStream;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use crate::bound_port;

const VAR: &str = "RESTACT_WORKER_CONFINEMENT";
const FORCE_UNAVAILABLE: (&str, &str) = ("RESTACT_TEST_CONFINEMENT_UNAVAILABLE", "1");

struct Host {
    child: KillOnDrop,
    _dir: tempfile::TempDir,
}

impl Drop for Host {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Binds `:0`; a host that gets as far as binding reports the port the OS chose on its boot line, so no
/// port is reserved here and handed over after a window in which a parallel test could take it.
fn spawn(env: &[(&str, &str)]) -> (KillOnDrop, std::path::PathBuf, tempfile::TempDir) {
    let td = tempfile::tempdir().unwrap();
    let dir = td.path().to_path_buf();
    let log = dir.join("host.log");
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_restactd"));
    cmd.env_clear()
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env("RESTACT_BIND", "127.0.0.1:0")
        .env("RESTACT_DATA_DIR", dir.join("data"))
        .env("RESTACT_JWT_SECRET", "confine-1512-secret-padding-to-32-bytes!!")
        .env("RESTACT_COMPILE_CACHE_DIR", dir.join("cc"))
        .stdout(Stdio::piped())
        .stderr(std::fs::File::create(&log).unwrap());
    for (k, v) in env {
        cmd.env(k, v);
    }
    (cmd.spawn_owned().expect("spawn restactd"), log, td)
}

fn healthz(port: u16) -> bool {
    let Ok(mut s) = TcpStream::connect(("127.0.0.1", port)) else { return false };
    s.set_read_timeout(Some(Duration::from_secs(2))).ok();
    if s.write_all(format!("GET /healthz HTTP/1.1\r\nHost: localhost:{port}\r\nConnection: close\r\n\r\n").as_bytes())
        .is_err()
    {
        return false;
    }
    let mut out = String::new();
    s.read_to_string(&mut out).ok();
    out.starts_with("HTTP/1.1 200")
}

fn start(env: &[(&str, &str)]) -> (Host, String) {
    let (child, log, dir) = spawn(env);
    let mut h = Host { child, _dir: dir };
    let (stdout, _reader) = bound_port::spawn_reader(h.child.stdout.take().unwrap());
    let port = bound_port::wait_for_bound_port_logged(&mut h.child, &stdout, &log, Duration::from_secs(60));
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
    refuses_all(env, &[needle]);
}

/// [`refuses`] with several needles, all of which the log must carry.
fn refuses_all(env: &[(&str, &str)], needles: &[&str]) {
    let (mut child, log, _dir) = spawn(env);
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
    for needle in needles {
        assert!(text.contains(needle), "the refusal names {needle:?} for {env:?}; log: {text}");
    }
}

/// Landlock present on the machine running the test.
fn landlock_here() -> bool {
    // Asks the kernel, as the host's own probe does, rather than reading securityfs, which a container rarely mounts.
    use landlock::{Access, AccessFs, CompatLevel, Compatible, Ruleset, RulesetAttr, ABI};
    Ruleset::default()
        .set_compatibility(CompatLevel::HardRequirement)
        .handle_access(AccessFs::from_all(ABI::V1))
        .is_ok()
}

fn a_junk_value_refuses_to_start_naming_the_variable() {
    for junk in ["banana", "", "REQUIRED", "1"] {
        refuses(&[("RESTACT_ISOLATION", "process"), (VAR, junk)], VAR);
    }
}

fn a_junk_value_refuses_to_start_in_process_too() {
    refuses(&[(VAR, "banana")], VAR);
}

/// The workers' confinement line. The compile ceiling line also names a Landlock ABI, for the compile
/// child's own domain, which is confined independently of the workers.
fn worker_line(log: &str) -> Option<&str> {
    log.lines().find(|l| l.contains("worker confinement:") && l.contains("landlock abi"))
}

fn required_under_process_isolation_boots_and_the_boot_line_lists_the_rights() {
    if !landlock_here() {
        eprintln!("SKIP: the kernel does not support Landlock");
        return;
    }
    let (_h, log) = start(&[("RESTACT_ISOLATION", "process"), (VAR, "required")]);
    let line = log
        .lines()
        .find(|l| l.to_lowercase().contains("worker confinement"))
        .unwrap_or_else(|| panic!("no boot line naming `worker confinement`; log: {log}"));
    let l = line.to_lowercase();
    assert!(l.contains("landlock") && l.contains("abi"), "the boot line names the mechanism and the ABI: {line}");
    assert!(l.contains("tcp") && l.contains("signal"), "the boot line lists the enabled rights (ABI 6+ here): {line}");
    assert!(
        l.contains("no sockets") && !l.contains("udp open"),
        "a filesystem host's workers can open no socket, so the line names no network reach: {line}"
    );
    assert!(line.trim_end().ends_with("=required)"), "the boot line ends with the mode: {line}");
}

fn the_default_under_process_isolation_is_required() {
    if !landlock_here() {
        eprintln!("SKIP: the kernel does not support Landlock");
        return;
    }
    let (_h, log) = start(&[("RESTACT_ISOLATION", "process")]);
    let line = worker_line(&log).unwrap_or_else(|| panic!("the default confines and says so; log: {log}"));
    assert!(line.trim_end().ends_with("=required)"), "the default mode is `required`: {line}");
}

fn best_effort_boots_under_process_isolation() {
    let (_h, _log) = start(&[("RESTACT_ISOLATION", "process"), (VAR, "best-effort")]);
}

fn required_refuses_when_confinement_is_unavailable() {
    refuses(&[("RESTACT_ISOLATION", "process"), (VAR, "required"), FORCE_UNAVAILABLE], VAR);
}

fn the_default_refuses_when_confinement_is_unavailable() {
    refuses(&[("RESTACT_ISOLATION", "process"), FORCE_UNAVAILABLE], VAR);
}

fn best_effort_and_off_boot_when_confinement_is_unavailable() {
    let (_h, log) = start(&[("RESTACT_ISOLATION", "process"), (VAR, "best-effort"), FORCE_UNAVAILABLE]);
    assert!(
        log.contains(VAR) || log.to_lowercase().contains("unavailable"),
        "best-effort says it is running unconfined; log: {log}"
    );
    let (_h2, _) = start(&[("RESTACT_ISOLATION", "process"), (VAR, "off"), FORCE_UNAVAILABLE]);
}

fn the_unavailable_seam_does_not_leak_into_in_process_hosts() {
    // No worker, nothing to confine: the in-process executor boots with the seam set and no variable.
    let (_h, _) = start(&[FORCE_UNAVAILABLE]);
}

// ---- the compile cache root is withheld from the workers ----

/// A cache root inside the store grant would hand every worker the entries and the key, so boot refuses under
/// `required` and `best-effort` with the overlap text naming the variable; `off` builds no plan and boots.
fn a_compile_cache_dir_inside_the_store_grant_refuses_boot_unless_confinement_is_off() {
    if !landlock_here() {
        eprintln!("SKIP: the kernel does not support Landlock");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("data");
    let cache = data.join("store").join("cc");
    let (data, cache) = (data.to_str().unwrap().to_string(), cache.to_str().unwrap().to_string());
    let env = |mode: &'static str| {
        [
            ("RESTACT_ISOLATION", "process"),
            ("RESTACT_DATA_DIR", data.as_str()),
            ("RESTACT_COMPILE_CACHE_DIR", cache.as_str()),
            (VAR, mode),
        ]
        .map(|(k, v)| (k.to_string(), v.to_string()))
    };
    for mode in ["required", "best-effort"] {
        let e = env(mode);
        let e: Vec<(&str, &str)> = e.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
        refuses_all(&e, &["RESTACT_COMPILE_CACHE_DIR", "overlap (one lies beneath the other)"]);
    }
    let e = env("off");
    let e: Vec<(&str, &str)> = e.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
    let (_h, log) = start(&e);
    assert!(
        !log.contains("overlap (one lies beneath the other)"),
        "off builds no plan, so no overlap is reported; log: {log}"
    );
}

// ---- the boot probe applies the real plan ----
//
// `RESTACT_TEST_CONFINEMENT_UNAVAILABLE=probe-apply` leaves the kernel probe truthful (Landlock is present) but makes
// the plan's `apply` fail inside the boot probe's child, as a kernel that reports Landlock yet refuses the ruleset
// would. Debug builds only.
const PROBE_APPLY_FAILS: (&str, &str) = ("RESTACT_TEST_CONFINEMENT_UNAVAILABLE", "probe-apply");

fn required_refuses_when_the_boot_probe_cannot_apply_the_real_plan() {
    if !landlock_here() {
        eprintln!("SKIP: the kernel does not support Landlock");
        return;
    }
    refuses(&[("RESTACT_ISOLATION", "process"), (VAR, "required"), PROBE_APPLY_FAILS], VAR);
    refuses(&[("RESTACT_ISOLATION", "process"), PROBE_APPLY_FAILS], VAR);
}

fn best_effort_warns_and_boots_unconfined_when_the_boot_probe_cannot_apply() {
    if !landlock_here() {
        eprintln!("SKIP: the kernel does not support Landlock");
        return;
    }
    let (_h, log) = start(&[("RESTACT_ISOLATION", "process"), (VAR, "best-effort"), PROBE_APPLY_FAILS]);
    let l = log.to_lowercase();
    assert!(
        l.contains("warning") && l.contains("unconfined"),
        "best-effort says the workers run unconfined; log: {log}"
    );
    assert!(worker_line(&log).is_none(), "no worker boot line claims rights that did not apply; log: {log}");
}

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

fn required_refuses_when_the_socket_filter_cannot_install() {
    if !landlock_here() {
        eprintln!("SKIP: the kernel does not support Landlock");
        return;
    }
    refuses(&[("RESTACT_ISOLATION", "process"), (VAR, "required"), SECCOMP_UNAVAILABLE], "seccomp");
    refuses(&[("RESTACT_ISOLATION", "process"), SECCOMP_UNAVAILABLE], VAR);
}

fn best_effort_warns_about_the_missing_filter_and_boots_and_off_skips_it() {
    if !landlock_here() {
        eprintln!("SKIP: the kernel does not support Landlock");
        return;
    }
    let (_h, log) = start(&[("RESTACT_ISOLATION", "process"), (VAR, "best-effort"), SECCOMP_UNAVAILABLE]);
    let warned = log.lines().any(|l| l.to_lowercase().contains("warning") && l.to_lowercase().contains("seccomp"));
    assert!(warned, "best-effort names the missing socket filter in a warning; log: {log}");
    let line = worker_line(&log).unwrap_or_else(|| panic!("the fallback still prints its boot line; log: {log}"));
    assert!(
        line.contains("udp open") && !line.contains("seccomp"),
        "without the filter UDP really is open, and the line says so: {line}"
    );
    let (_h2, log2) = start(&[("RESTACT_ISOLATION", "process"), (VAR, "off"), SECCOMP_UNAVAILABLE]);
    assert!(!log2.to_lowercase().contains("seccomp"), "off never probes the filter; log: {log2}");
}

fn a_filter_that_installs_is_named_on_the_boot_line() {
    if !landlock_here() {
        eprintln!("SKIP: the kernel does not support Landlock");
        return;
    }
    let (_h, log) = start(&[("RESTACT_ISOLATION", "process"), (VAR, "required")]);
    let line = worker_line(&log).unwrap_or_else(|| panic!("no boot line; log: {log}"));
    assert!(
        line.to_lowercase().contains("seccomp"),
        "the boot line says the socket filter is on, so the network claim reads exactly: {line}"
    );
}

/// A worker whose recorded spawner is not its parent exits 1 with the refusal on stderr and nothing on stdout: the
/// check is what stops a request replayed by some other process from running a verb with the server gone. It
/// comes before the store, the runner and the verb, so the worker needs none of them.
fn a_worker_whose_recorded_parent_is_not_its_parent_refuses_and_prints_nothing() {
    let mut child = Command::new(env!("CARGO_BIN_EXE_restactd"))
        .env_clear()
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env("RESTACT_WORKER", "1")
        .env("RESTACT_QUOTA_OBJECTS", "off")
        .env("RESTACT_QUOTA_STORAGE_BYTES", "off")
        .env("RESTACT_ANCESTRY_GUARD", "off")
        .env("RESTACT_OBJECT_BINDING", "implicit")
        .env("RESTACT_WASI_MAX_RANDOM_BYTES", "65536")
        .env("RESTACT_WASI_MAX_HANDLES", "10000")
        .env("RESTACT_WASI_MAX_POLL_LIST", "10000")
        .env("RESTACT_WASI_MAX_STREAM_WRITE_BYTES", "65536")
        .env("RESTACT_WASI_MAX_BLOCKING_WRITE_BYTES", "4096")
        .env("RESTACT_WASM_MAX_TABLE_ELEMENTS", "100000")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn_owned()
        .expect("spawn restactd as a worker");
    let wire = serde_json::json!({
        "root": "w/1:touch",
        "input_b64": "",
        "principal": null,
        "required": null,
        "parent_pid": std::process::id() + 1,
        "confinement": "skip",
    });
    // One `request` frame: u32 big-endian length (type byte plus payload), type byte 0, the JSON.
    let payload = wire.to_string();
    let mut frame = (payload.len() as u32 + 1).to_be_bytes().to_vec();
    frame.push(0);
    frame.extend_from_slice(payload.as_bytes());
    child.stdin.take().expect("worker stdin").write_all(&frame).expect("write the request frame");
    let out = child.wait_with_output().expect("worker exits");
    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
    assert_eq!(out.status.code(), Some(1), "the worker must refuse with the boot-refusal status; stderr:\n{stderr}");
    assert!(
        stderr.contains("the server that spawned this worker has exited"),
        "the refusal must say why; stderr:\n{stderr}"
    );
    assert!(
        out.stdout.is_empty(),
        "a refusing worker writes nothing to stdout; got {:?}",
        String::from_utf8_lossy(&out.stdout)
    );
}

#[test]
fn worker_confinement_1512_batch_01() {
    batch!(
        a_junk_value_refuses_to_start_naming_the_variable,
        a_junk_value_refuses_to_start_in_process_too,
        required_under_process_isolation_boots_and_the_boot_line_lists_the_rights,
    );
}

#[test]
fn worker_confinement_1512_batch_02() {
    batch!(
        the_default_under_process_isolation_is_required,
        best_effort_boots_under_process_isolation,
        required_refuses_when_confinement_is_unavailable,
    );
}

#[test]
fn worker_confinement_1512_batch_03() {
    batch!(
        the_default_refuses_when_confinement_is_unavailable,
        best_effort_and_off_boot_when_confinement_is_unavailable,
        the_unavailable_seam_does_not_leak_into_in_process_hosts,
    );
}

#[test]
fn worker_confinement_1512_batch_04() {
    batch!(
        a_compile_cache_dir_inside_the_store_grant_refuses_boot_unless_confinement_is_off,
        required_refuses_when_the_boot_probe_cannot_apply_the_real_plan,
        best_effort_warns_and_boots_unconfined_when_the_boot_probe_cannot_apply,
    );
}

#[test]
fn worker_confinement_1512_batch_05() {
    batch!(
        off_skips_the_boot_probe_and_in_process_never_runs_it,
        required_refuses_when_the_socket_filter_cannot_install,
        best_effort_warns_about_the_missing_filter_and_boots_and_off_skips_it,
    );
}

#[test]
fn worker_confinement_1512_batch_06() {
    batch!(
        a_filter_that_installs_is_named_on_the_boot_line,
        a_worker_whose_recorded_parent_is_not_its_parent_refuses_and_prints_nothing,
    );
}
