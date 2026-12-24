//! Under `RESTACT_ISOLATION=process` the serving parent is non-dumpable, so a same-uid worker that
//! escapes its sandbox cannot read the parent's `/proc/<pid>/environ` (the HS256 key) or memory, and
//! every worker is non-dumpable too, so a sibling cannot open its `/proc/<pid>/fd/{0,1}`. The
//! in-process executor and the `RESTACT_PARENT_DUMPABLE=1` opt-out stay dumpable. Observed black-box
//! on a spawned host: the kernel's answer to an `environ` read is the dumpable flag's effect (ADR-0178).

use crate::kill_on_drop::{KillOnDrop, SpawnOwned};
use std::io::{Read, Write};
use std::net::TcpStream;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use crate::bound_port;

const SECRET: &str = "dumpable-1517-secret-padding-to-32-bytes!";

struct Host {
    child: KillOnDrop,
    port: u16,
    _dir: tempfile::TempDir,
}

impl Drop for Host {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn spawn(env: &[(&str, &str)]) -> (KillOnDrop, std::path::PathBuf, tempfile::TempDir) {
    spawn_with(env, true)
}

/// `secret` false leaves the host unauthenticated, so a test can deploy a verb without minting a token.
/// Binds `:0`; a host that gets as far as binding reports the port the OS chose on its boot line, so no
/// port is reserved here and handed over after a window in which a parallel test could take it.
fn spawn_with(env: &[(&str, &str)], secret: bool) -> (KillOnDrop, std::path::PathBuf, tempfile::TempDir) {
    let td = tempfile::tempdir().unwrap();
    let dir = td.path().to_path_buf();
    let log = dir.join("host.log");
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_restactd"));
    cmd.env_clear()
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env("RESTACT_BIND", "127.0.0.1:0")
        .env("RESTACT_DATA_DIR", dir.join("data"))
        .env("RESTACT_COMPILE_CACHE_DIR", dir.join("cc"))
        .stdout(Stdio::piped())
        .stderr(std::fs::File::create(&log).unwrap());
    if secret {
        cmd.env("RESTACT_JWT_SECRET", SECRET);
    }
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

/// Start a host and wait until it answers `/healthz`; panics (with the log) when it exits first.
fn start(env: &[(&str, &str)]) -> (Host, std::path::PathBuf) {
    start_with(env, true)
}

fn start_with(env: &[(&str, &str)], secret: bool) -> (Host, std::path::PathBuf) {
    let (child, log, dir) = spawn_with(env, secret);
    let mut h = Host { child, port: 0, _dir: dir };
    let (stdout, _reader) = bound_port::spawn_reader(h.child.stdout.take().unwrap());
    let port = bound_port::wait_for_bound_port_logged(&mut h.child, &stdout, &log, Duration::from_secs(60));
    h.port = port;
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

fn process_isolation_parent_environ_is_unreadable_and_it_still_serves() {
    let (h, _) = start(&[("RESTACT_ISOLATION", "process")]);
    assert_eq!(
        read_environ(h.child.id()),
        Err(std::io::ErrorKind::PermissionDenied),
        "a same-uid read of the isolating parent's /proc/<pid>/environ must be refused"
    );
    assert!(healthz(h.port), "a non-dumpable parent still serves");
}

fn process_isolation_explicit_zero_opt_out_value_keeps_it_non_dumpable() {
    let (h, _) = start(&[("RESTACT_ISOLATION", "process"), ("RESTACT_PARENT_DUMPABLE", "0")]);
    assert_eq!(read_environ(h.child.id()), Err(std::io::ErrorKind::PermissionDenied));
}

fn in_process_parent_stays_dumpable() {
    let (h, _) = start(&[]);
    assert_eq!(read_environ(h.child.id()), Ok(true), "the in-process executor keeps today's dumpable parent");
}

fn dumpable_opt_out_keeps_the_parent_dumpable_and_warns() {
    let (h, log) = start(&[("RESTACT_ISOLATION", "process"), ("RESTACT_PARENT_DUMPABLE", "1")]);
    assert_eq!(read_environ(h.child.id()), Ok(true), "RESTACT_PARENT_DUMPABLE=1 leaves the parent dumpable");
    let text = std::fs::read_to_string(log).unwrap();
    assert!(text.contains("RESTACT_PARENT_DUMPABLE"), "the boot log warns about the opt-out; log: {text}");
}

/// Wait for a host that must refuse to start; the guard kills it if it does not.
fn expect_refusal(env: &[(&str, &str)], what: &str) -> String {
    let (child, log, dir) = spawn(env);
    // It never binds, so there is no port.
    let mut h = Host { child, port: 0, _dir: dir };
    let end = Instant::now() + Duration::from_secs(10);
    let st = loop {
        if let Some(st) = h.child.try_wait().unwrap() {
            break st;
        }
        assert!(Instant::now() < end, "{what} must refuse to start, but the host is still running");
        std::thread::sleep(Duration::from_millis(100));
    };
    assert!(!st.success(), "{what} must exit non-zero");
    std::fs::read_to_string(log).unwrap()
}

fn a_junk_value_refuses_to_start_naming_the_variable() {
    for junk in ["banana", "2", ""] {
        let text = expect_refusal(
            &[("RESTACT_ISOLATION", "process"), ("RESTACT_PARENT_DUMPABLE", junk)],
            &format!("RESTACT_PARENT_DUMPABLE={junk:?}"),
        );
        assert!(text.contains("RESTACT_PARENT_DUMPABLE"), "the refusal names the variable for {junk:?}; log: {text}");
    }
}

fn a_junk_value_refuses_to_start_in_process_too() {
    let text = expect_refusal(
        &[("RESTACT_PARENT_DUMPABLE", "banana")],
        "an in-process host with a bad RESTACT_PARENT_DUMPABLE",
    );
    assert!(text.contains("RESTACT_PARENT_DUMPABLE"), "the refusal names the variable; log: {text}");
}

fn js_runner() -> Option<std::path::PathBuf> {
    let p = std::env::var("RESTACT_JS_RUNNER_WASM").map(std::path::PathBuf::from).unwrap_or_else(|_| {
        std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm")
    });
    p.exists().then_some(p)
}

fn http(port: u16, method: &str, path: &str, body: &str) -> u16 {
    let Ok(mut s) = TcpStream::connect(("127.0.0.1", port)) else { return 0 };
    s.set_read_timeout(Some(Duration::from_secs(60))).ok();
    let head = format!("{method} {path} HTTP/1.1\r\nHost: localhost:{port}\r\nContent-Type: text/javascript\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len());
    if s.write_all(head.as_bytes()).is_err() || s.write_all(body.as_bytes()).is_err() {
        return 0;
    }
    let mut out = String::new();
    s.read_to_string(&mut out).ok();
    out.split_whitespace().nth(1).and_then(|c| c.parse().ok()).unwrap_or(0)
}

/// The pids of `parent`'s direct children that have a running thread: the worker spinning on the verb.
fn spinning_children(parent: u32) -> Vec<u32> {
    let mut out = Vec::new();
    for e in std::fs::read_dir("/proc").unwrap().flatten() {
        let Some(pid) = e.file_name().to_str().and_then(|s| s.parse::<u32>().ok()) else { continue };
        let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) else { continue };
        let Some((_, rest)) = stat.rsplit_once(')') else { continue };
        if rest.split_whitespace().nth(1).and_then(|p| p.parse::<u32>().ok()) != Some(parent) {
            continue;
        }
        let running = std::fs::read_dir(format!("/proc/{pid}/task")).is_ok_and(|t| {
            t.flatten().any(|t| {
                std::fs::read_to_string(t.path().join("stat"))
                    .is_ok_and(|s| s.rsplit_once(')').and_then(|(_, r)| r.trim_start().chars().next()) == Some('R'))
            })
        });
        if running {
            out.push(pid);
        }
    }
    out
}

/// Kills the spinning workers a test leaves behind (they outlive a killed parent for their wall budget).
struct Reap(Vec<u32>);
impl Drop for Reap {
    fn drop(&mut self) {
        for pid in &self.0 {
            let _ = Command::new("kill").arg("-KILL").arg(pid.to_string()).status();
        }
    }
}

/// Start a host, run a verb that spins, and return the host and the spinning worker's pid once the
/// worker has been running for a couple of seconds, so the exec-to-prctl window is long past.
fn spinning_worker(env: &[(&str, &str)]) -> Option<(Host, u32, Reap)> {
    let runner = js_runner().or_else(|| {
        assert!(
            std::env::var("RESTACT_REQUIRE_JS").as_deref() != Ok("1"),
            "RESTACT_REQUIRE_JS=1 but the JS runner is missing"
        );
        eprintln!("SKIP: JS runner is missing; run scripts/build-js-runner.sh or set RESTACT_JS_RUNNER_WASM");
        None
    })?;
    let runner = runner.to_str().unwrap().to_string();
    let mut all = vec![("RESTACT_ISOLATION", "process"), ("RESTACT_JS_RUNNER_WASM", runner.as_str())];
    all.extend_from_slice(env);
    let (h, log) = start_with(&all, false);
    let code = http(
        h.port,
        "POST",
        "/act/modules?verb=spin/1:burn&kind=action&lang=text/javascript&wall_ms=20000&fuel=100000000000",
        "function invoke(i){ while(true){} }",
    );
    assert_eq!(code, 201, "deploying the spinning verb");
    let port = h.port;
    std::thread::spawn(move || {
        http(port, "POST", "/act/spin/1:burn", "x");
    });
    let end = Instant::now() + Duration::from_secs(60);
    let mut seen_since: Option<Instant> = None;
    loop {
        let kids = spinning_children(h.child.id());
        if let Some(&pid) = kids.first() {
            let since = *seen_since.get_or_insert_with(Instant::now);
            if since.elapsed() >= Duration::from_secs(2) {
                return Some((h, pid, Reap(kids)));
            }
        } else {
            seen_since = None;
        }
        assert!(
            Instant::now() < end,
            "no spinning worker appeared; log: {}",
            std::fs::read_to_string(&log).unwrap_or_default()
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn a_worker_is_non_dumpable_under_process_isolation() {
    let Some((_h, worker, _reap)) = spinning_worker(&[]) else { return };
    assert_eq!(
        read_environ(worker),
        Err(std::io::ErrorKind::PermissionDenied),
        "a same-uid read of a worker's /proc/<pid>/environ must be refused"
    );
    // A sibling that escaped its sandbox opens the worker's request and reply descriptors the same way.
    assert!(
        std::fs::File::open(format!("/proc/{worker}/fd/0")).is_err(),
        "a same-uid open of a worker's stdin must be refused"
    );
    assert!(
        std::fs::File::open(format!("/proc/{worker}/fd/1")).is_err(),
        "a same-uid open of a worker's stdout must be refused"
    );
}

fn the_dumpable_opt_out_keeps_a_worker_dumpable() {
    let Some((_h, worker, _reap)) = spinning_worker(&[("RESTACT_PARENT_DUMPABLE", "1")]) else { return };
    assert!(read_environ(worker).is_ok(), "with the opt-out a worker's environ is readable by the same uid");
}

// The hand-over comes only from the parent's own decision: an inherited value must not reach a worker.
fn an_inherited_worker_dumpable_value_does_not_reach_a_worker() {
    let Some((_h, worker, _reap)) = spinning_worker(&[("RESTACT_WORKER_DUMPABLE", "1")]) else { return };
    assert_eq!(
        read_environ(worker),
        Err(std::io::ErrorKind::PermissionDenied),
        "an inherited RESTACT_WORKER_DUMPABLE=1 must not make a worker dumpable"
    );
}

fn an_inherited_worker_dumpable_value_with_the_opt_out_set_false_does_not_reach_a_worker() {
    let Some((_h, worker, _reap)) =
        spinning_worker(&[("RESTACT_WORKER_DUMPABLE", "1"), ("RESTACT_PARENT_DUMPABLE", "0")])
    else {
        return;
    };
    assert_eq!(
        read_environ(worker),
        Err(std::io::ErrorKind::PermissionDenied),
        "RESTACT_PARENT_DUMPABLE=0 keeps workers non-dumpable whatever was inherited"
    );
}

#[test]
fn parent_dumpable_1517_batch_01() {
    batch!(
        process_isolation_parent_environ_is_unreadable_and_it_still_serves,
        process_isolation_explicit_zero_opt_out_value_keeps_it_non_dumpable,
        in_process_parent_stays_dumpable,
    );
}

#[test]
fn parent_dumpable_1517_batch_02() {
    batch!(
        dumpable_opt_out_keeps_the_parent_dumpable_and_warns,
        a_junk_value_refuses_to_start_naming_the_variable,
        a_junk_value_refuses_to_start_in_process_too,
    );
}

#[test]
fn parent_dumpable_1517_batch_03() {
    batch!(
        a_worker_is_non_dumpable_under_process_isolation,
        the_dumpable_opt_out_keeps_a_worker_dumpable,
        an_inherited_worker_dumpable_value_does_not_reach_a_worker,
    );
}

#[test]
fn parent_dumpable_1517_batch_04() {
    batch!(an_inherited_worker_dumpable_value_with_the_opt_out_set_false_does_not_reach_a_worker,);
}
