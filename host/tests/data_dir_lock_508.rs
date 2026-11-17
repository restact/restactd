//! restact#508 / ADR-0125 D1: one server per data directory. Black-box: every test spawns the
//! real `restactd` binary (the `support/bound_port.rs` way, `RESTACT_BIND=127.0.0.1:0`, port read
//! off the boot line) and watches `<data-dir>/locks/data-dir.lock`.
//!
//! Cases are numbered 1 to 8. Case 4: a process-isolation worker outlives a SIGKILLed parent
//! and keeps the directory locked. Case 8 (the injected lock probe) is `src/datadir_lock/tests.rs`.
//!
//! Needs the JS runner for cases 3 and 4 (`RESTACT_REQUIRE_JS=1` turns a missing runner into a
//! failure). Run: `cargo test -p restactd --test data_dir_lock_508`.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

#[path = "common/private_tempdir.rs"]
mod private_tempdir;
#[path = "support/bound_port.rs"]
mod bound_port;

use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const PROCESS: &[(&str, &str)] = &[("RESTACT_ISOLATION", "process")];
const INPROC: &[(&str, &str)] = &[];

fn js_runner_path() -> Option<PathBuf> {
    if let Ok(p) = std::env::var("RESTACT_JS_RUNNER_WASM") {
        let pb = PathBuf::from(p);
        if pb.exists() {
            return Some(pb);
        }
    }
    let default = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm");
    default.exists().then_some(default)
}

macro_rules! require_js_runner {
    () => {
        match js_runner_path() {
            Some(p) => p,
            None => {
                let msg = "JS runner is missing; run scripts/build-js-runner.sh or set RESTACT_JS_RUNNER_WASM";
                if std::env::var("RESTACT_REQUIRE_JS").as_deref() == Ok("1") {
                    panic!("RESTACT_REQUIRE_JS=1 but {msg}");
                }
                eprintln!("SKIP: {msg}");
                return;
            }
        }
    };
}

fn reader(mut s: impl Read + Send + 'static) -> Arc<Mutex<Vec<u8>>> {
    let log = Arc::new(Mutex::new(Vec::new()));
    let l2 = log.clone();
    std::thread::spawn(move || {
        let mut buf = [0u8; 8192];
        loop {
            match s.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => l2.lock().unwrap().extend_from_slice(&buf[..n]),
            }
        }
    });
    log
}

fn text(log: &Arc<Mutex<Vec<u8>>>) -> String {
    String::from_utf8_lossy(&log.lock().unwrap()).into_owned()
}

struct Host {
    child: Child,
    base: String,
    stdout: Arc<Mutex<Vec<u8>>>,
    stderr: Arc<Mutex<Vec<u8>>>,
}

impl Host {
    fn pid(&self) -> u32 {
        self.child.id()
    }
    fn stderr(&self) -> String {
        text(&self.stderr)
    }
    fn stdout(&self) -> String {
        text(&self.stdout)
    }
    fn get(&self, path: &str) -> (u16, String) {
        status_body(
            http()
                .get(&format!("{}{path}", self.base))
                .config()
                .timeout_global(Some(Duration::from_secs(30)))
                .build()
                .call(),
        )
    }
    fn post(&self, path: &str, body: &str) -> (u16, String) {
        status_body(
            http()
                .post(&format!("{}{path}", self.base))
                .config()
                .timeout_global(Some(Duration::from_secs(60)))
                .build()
                .send(body),
        )
    }
    fn deploy_js(&self, verb: &str, wall_ms: u32, src: &str) -> u16 {
        let url = format!(
            "{}/v1/modules?verb={verb}&kind=action&lang=text/javascript&wall_ms={wall_ms}",
            self.base
        );
        status_body(
            http()
                .post(&url)
                .header("Content-Type", "text/javascript")
                .config()
                .timeout_global(Some(Duration::from_secs(60)))
                .build()
                .send(src),
        )
        .0
    }
    /// Like `deploy_js`, with an explicit fuel budget so the verb ends on its wall budget.
    fn deploy_js_with_fuel(&self, verb: &str, wall_ms: u32, fuel: u64, src: &str) -> u16 {
        let url = format!(
            "{}/v1/modules?verb={verb}&kind=action&lang=text/javascript&wall_ms={wall_ms}&fuel={fuel}",
            self.base
        );
        status_body(
            http()
                .post(&url)
                .header("Content-Type", "text/javascript")
                .config()
                .timeout_global(Some(Duration::from_secs(60)))
                .build()
                .send(src),
        )
        .0
    }
    /// SIGTERM without waiting.
    fn sigterm(&self) {
        let _ = Command::new("kill")
            .arg("-TERM")
            .arg(self.pid().to_string())
            .status();
    }
    /// Wait for the process to be gone, up to `secs`.
    fn wait_gone(&mut self, secs: u64) {
        let deadline = Instant::now() + Duration::from_secs(secs);
        while self.child.try_wait().unwrap().is_none() {
            assert!(Instant::now() < deadline, "host never exited; stderr:\n{}", self.stderr());
            std::thread::sleep(Duration::from_millis(50));
        }
    }
    /// SIGTERM, then wait for the process to be gone (the restart rule this PR adds to every
    /// helper: wait for the pid, not only for the port).
    fn stop_and_wait(&mut self) {
        let _ = Command::new("kill")
            .arg("-TERM")
            .arg(self.pid().to_string())
            .status();
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            if self.child.try_wait().unwrap().is_some() {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "host did not exit after SIGTERM; stderr:\n{}",
                self.stderr()
            );
            std::thread::sleep(Duration::from_millis(50));
        }
    }
    fn crash_and_wait(&mut self) {
        self.child.kill().unwrap();
        self.child.wait().unwrap();
    }
}

impl Drop for Host {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// The test client: 4xx/5xx come back as ordinary responses (ureq 3 would otherwise turn them
/// into errors), and no proxy variable is read.
fn http() -> ureq::Agent {
    ureq::Agent::config_builder().http_status_as_error(false).proxy(None).build().into()
}

fn status_body(r: Result<ureq::http::Response<ureq::Body>, ureq::Error>) -> (u16, String) {
    match r {
        Ok(resp) => {
            let status = resp.status().as_u16();
            (status, resp.into_body().read_to_string().unwrap_or_default())
        }
        Err(e) => panic!("request failed to get a status: {e}"),
    }
}

enum Outcome {
    Booted(Host),
    Exited { status: ExitStatus, stderr: String },
}

/// Spawn `restactd` over `dir` (None: no data dir, run in `cwd`) and report whether it booted
/// (boot line seen, `/healthz` answered) or exited first. Panics if neither happens in 60 s.
fn spawn(dir: Option<&Path>, cwd: Option<&Path>, env: &[(&str, &str)]) -> Outcome {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_restactd"));
    cmd.env("RESTACT_BIND", "127.0.0.1:0")
        .env_remove("RESTACT_DATA_DIR")
        .env_remove("RESTACT_DATABASE_URL")
        .env_remove("RESTACT_ISOLATION")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(d) = dir {
        cmd.env("RESTACT_DATA_DIR", d);
    }
    if let Some(c) = cwd {
        cmd.current_dir(c);
    }
    for (k, v) in env {
        cmd.env(k, v);
    }
    let mut child = cmd.spawn().expect("spawn restactd");
    let stdout = reader(child.stdout.take().unwrap());
    let stderr = reader(child.stderr.take().unwrap());
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        if let Some(line) = text(&stdout)
            .lines()
            .find(|l| l.starts_with("REST:ACT host on http://"))
        {
            let port: u16 = line.rsplit(':').next().unwrap().parse().unwrap();
            let base = format!("http://127.0.0.1:{port}");
            let h = Instant::now() + Duration::from_secs(30);
            while !http().get(&format!("{base}/healthz")).call().is_ok_and(|r| r.status().is_success()) {
                assert!(Instant::now() < h, "booted host never became healthy");
                std::thread::sleep(Duration::from_millis(30));
            }
            return Outcome::Booted(Host {
                child,
                base,
                stdout,
                stderr,
            });
        }
        if let Some(status) = child.try_wait().unwrap() {
            std::thread::sleep(Duration::from_millis(100)); // let the reader drain
            return Outcome::Exited {
                status,
                stderr: text(&stderr),
            };
        }
        assert!(
            Instant::now() < deadline,
            "restactd neither booted nor exited in 60s"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn boot(dir: &Path, env: &[(&str, &str)]) -> Host {
    match spawn(Some(dir), None, env) {
        Outcome::Booted(h) => h,
        Outcome::Exited { status, stderr } => {
            panic!("host exited ({status}) instead of booting:\n{stderr}")
        }
    }
}

/// Assert a host on `dir` is REFUSED (exit 1), and return its stderr. A host that boots is the
/// failure these tests exist to catch: there is no lock yet.
fn expect_refused(dir: &Path, env: &[(&str, &str)], what: &str) -> String {
    expect_refused_with(dir, env, what, String::new)
}

/// [`expect_refused`], with `context` appended to the failure when the second host boots, so the
/// caller can say what it knows about the holders it expected.
fn expect_refused_with(
    dir: &Path,
    env: &[(&str, &str)],
    what: &str,
    context: impl FnOnce() -> String,
) -> String {
    match spawn(Some(dir), None, env) {
        Outcome::Booted(h) => panic!(
            "{what}: a second host BOOTED on {} (pid {}); expected exit 1 with a fatal line. stdout:\n{}{}",
            dir.display(),
            h.pid(),
            h.stdout(),
            Some(context()).filter(|c| !c.is_empty()).map(|c| format!("\n{c}")).unwrap_or_default()
        ),
        Outcome::Exited { status, stderr } => {
            assert_eq!(status.code(), Some(1), "{what}: expected exit 1, got {status}; stderr:\n{stderr}");
            stderr
        }
    }
}

fn lock_path(dir: &Path) -> PathBuf {
    dir.join("locks").join("data-dir.lock")
}

fn holder_text(dir: &Path) -> String {
    std::fs::read_to_string(lock_path(dir)).unwrap_or_else(|e| {
        panic!(
            "{} should exist while a host serves: {e}",
            lock_path(dir).display()
        )
    })
}

fn holder_json(dir: &Path) -> serde_json::Value {
    let t = holder_text(dir);
    serde_json::from_str(t.trim())
        .unwrap_or_else(|e| panic!("holder text is not one JSON line ({e}): {t:?}"))
}

fn assert_server_holder(dir: &Path, pid: u32) {
    let j = holder_json(dir);
    assert_eq!(
        j["holder"], "server",
        "a fully booted host's holder text must read `server`: {j}"
    );
    assert_eq!(
        j["pid"].as_u64(),
        Some(u64::from(pid)),
        "holder pid is the serving process: {j}"
    );
    assert!(
        j["since"].as_u64().is_some_and(|s| s > 1_700_000_000),
        "since is a unix time: {j}"
    );
    assert!(
        j["build"].as_str().is_some_and(|b| !b.is_empty()),
        "build is the version line: {j}"
    );
}

// ---- case 1 ---------------------------------------------------------------------------------

fn second_host_is_refused(env: &[(&str, &str)]) {
    let d = private_tempdir::private_tempdir();
    let a = boot(d.path(), env);

    let err = expect_refused(d.path(), env, "second host on a held directory");
    assert_server_holder(d.path(), a.pid());
    let before = holder_text(d.path());
    let dir_s = d.path().display().to_string();
    assert!(
        err.contains("fatal"),
        "stderr should carry a fatal line: {err}"
    );
    assert!(
        err.contains(&dir_s),
        "fatal line must name the directory {dir_s}: {err}"
    );
    assert!(
        err.contains("server"),
        "fatal line must name the holder (`server`): {err}"
    );
    assert!(
        err.contains(&a.pid().to_string()),
        "fatal line must name the holder pid {}: {err}",
        a.pid()
    );

    // The refused host did not disturb the holder: still serving, text untouched (a refused
    // process must not truncate the file before it knows it holds the lock).
    assert_eq!(a.get("/healthz").0, 200, "first host keeps serving");
    assert_eq!(
        holder_text(d.path()),
        before,
        "a refused host must not rewrite the holder text"
    );
}

#[test]
fn case1_second_host_refused_in_process() {
    second_host_is_refused(INPROC);
}

#[test]
fn case1_second_host_refused_process_isolation() {
    second_host_is_refused(PROCESS);
}

/// The flock alone decides: empty, torn or non-JSON holder text is still "another holder".
#[test]
fn case1_empty_or_garbage_holder_text_still_refuses() {
    let d = private_tempdir::private_tempdir();
    let a = boot(d.path(), INPROC);
    std::fs::create_dir_all(d.path().join("locks")).unwrap();
    for (label, content) in [
        ("empty", ""),
        ("torn", "{\"holder\":\"serv"),
        ("garbage", "not json at all\n"),
    ] {
        std::fs::write(lock_path(d.path()), content).unwrap(); // truncates in place; the flock stays with `a`
        let err = expect_refused(d.path(), INPROC, &format!("{label} holder text"));
        assert!(
            err.contains(&d.path().display().to_string()),
            "{label}: fatal line names the directory: {err}"
        );
    }
    assert_eq!(a.get("/healthz").0, 200);
}

// ---- case 2 ---------------------------------------------------------------------------------

fn lock_released_at_exit(env: &[(&str, &str)]) {
    let d = private_tempdir::private_tempdir();
    let mut a = boot(d.path(), env);
    assert_server_holder(d.path(), a.pid());
    a.stop_and_wait();
    let b = boot(d.path(), env);
    assert_server_holder(d.path(), b.pid());
    assert_ne!(a.pid(), b.pid());
}

#[test]
fn case2_lock_released_after_graceful_exit_in_process() {
    lock_released_at_exit(INPROC);
}

#[test]
fn case2_lock_released_after_graceful_exit_process_isolation() {
    lock_released_at_exit(PROCESS);
}

/// A crashed holder leaves stale text behind; the next host boots (the flock died with the
/// process) and rewrites the text to itself.
#[test]
fn case2_stale_text_after_a_crash_does_not_block_and_is_rewritten() {
    let d = private_tempdir::private_tempdir();
    let mut a = boot(d.path(), INPROC);
    assert_server_holder(d.path(), a.pid());
    a.crash_and_wait();
    assert!(
        lock_path(d.path()).exists(),
        "the lock file stays after a crash"
    );
    let b = boot(d.path(), INPROC);
    assert_server_holder(d.path(), b.pid());
}

// ---- case 3 ---------------------------------------------------------------------------------

/// No self-deadlock: under process isolation the worker inherits the lock, never contends for
/// it, and a verb that writes an object succeeds. The workers do not rewrite the holder text.
#[test]
fn case3_process_isolation_verb_writes_object_and_workers_leave_holder_alone() {
    let runner = require_js_runner!();
    let d = private_tempdir::private_tempdir();
    let a = boot(
        d.path(),
        &[
            ("RESTACT_ISOLATION", "process"),
            ("RESTACT_JS_RUNNER_WASM", runner.to_str().unwrap()),
        ],
    );
    assert_server_holder(d.path(), a.pid());
    let src = r#"function invoke(i){ var n = parseInt(obj.get("n")||"0",10)+1; obj.set("n", String(n)); return String(n); }"#;
    assert_eq!(a.deploy_js("ctr/1:bump", 30000, src), 201);
    assert_eq!(
        a.post("/v1/ctr/1:bump", "x"),
        (200, "1".into()),
        "the verb ran in a worker and wrote"
    );
    assert_eq!(a.post("/v1/ctr/1:bump", "x"), (200, "2".into()));
    let (code, body) = a.get("/v1/ctr/1");
    assert_eq!(code, 200);
    assert!(body.contains("\"n\""), "object data persisted: {body}");
    assert_server_holder(d.path(), a.pid());
}

// ---- case 4 ---------------------------------------------------------------------------------

fn ppid_and_state(pid: u32) -> Option<(u32, char)> {
    let s = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let rest = s.rsplit_once(')')?.1.trim_start();
    let mut it = rest.split_whitespace();
    let state = it.next()?.chars().next()?;
    let ppid = it.next()?.parse().ok()?;
    Some((ppid, state))
}

/// Every process with an open descriptor on `path`, as `pid (cmdline)`. Diagnostic only: the flock
/// itself is the release proof, since a descriptor can linger after the kernel dropped the lock.
fn fd_holders(path: &Path) -> Vec<String> {
    let path = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let mut out = Vec::new();
    let Ok(dir) = std::fs::read_dir("/proc") else {
        return out;
    };
    for e in dir.flatten() {
        let Some(pid) = e.file_name().to_str().and_then(|s| s.parse::<u32>().ok()) else {
            continue;
        };
        let Ok(fds) = std::fs::read_dir(format!("/proc/{pid}/fd")) else {
            continue;
        };
        if fds.flatten().any(|fd| std::fs::read_link(fd.path()).is_ok_and(|t| t == *path)) {
            let cmd = std::fs::read(format!("/proc/{pid}/cmdline")).unwrap_or_default();
            let cmd = String::from_utf8_lossy(&cmd).replace('\0', " ");
            out.push(format!("{pid} ({}) ppid/state {:?}", cmd.trim(), ppid_and_state(pid)));
        }
    }
    out
}

/// Whether a thread of `pid` other than its main one is running or runnable (state R).
fn has_running_extra_thread(pid: u32) -> bool {
    let Ok(tasks) = std::fs::read_dir(format!("/proc/{pid}/task")) else {
        return false;
    };
    tasks.flatten().filter(|t| t.file_name().to_str().and_then(|n| n.parse::<u32>().ok()) != Some(pid)).any(|t| {
        std::fs::read_to_string(t.path().join("stat")).is_ok_and(|s| {
            s.rsplit_once(')')
                .and_then(|(_, rest)| rest.trim_start().chars().next())
                == Some('R')
        })
    })
}

fn is_alive(pid: u32) -> bool {
    matches!(ppid_and_state(pid), Some((_, st)) if st != 'Z')
}

/// Every worker child of `parent`. A host can have more than one (the spinning call's worker,
/// and any other that has not exited yet), and each inherits the data-directory lock.
fn workers_of(parent: u32) -> Vec<u32> {
    let mut out = Vec::new();
    let Ok(dir) = std::fs::read_dir("/proc") else {
        return out;
    };
    for e in dir.flatten() {
        let Some(pid) = e.file_name().to_str().and_then(|s| s.parse::<u32>().ok()) else {
            continue;
        };
        if ppid_and_state(pid).is_some_and(|(pp, _)| pp == parent) {
            let env = std::fs::read(format!("/proc/{pid}/environ")).unwrap_or_default();
            if env.windows(15).any(|w| w == b"RESTACT_WORKER=") {
                out.push(pid);
            }
        }
    }
    out
}

/// How long the spinning worker must keep running before the parent is killed.
const SPIN_SETTLE: Duration = Duration::from_millis(400);

/// A worker keeps the lock past its parent. A verb spins until its budget ends; the parent is
/// SIGKILLed mid-call; a second host is refused while the worker lives and boots once it has
/// exited. Timing comes from the worker's pid, not sleeps.
#[test]
fn case4_worker_keeps_the_lock_past_a_killed_parent() {
    let runner = require_js_runner!();
    let d = private_tempdir::private_tempdir();
    let env = [
        ("RESTACT_ISOLATION", "process"),
        // Dumpable, so workers_of can read each worker's environ to tell it from the parent's other children.
        ("RESTACT_PARENT_DUMPABLE", "1"),
        ("RESTACT_JS_RUNNER_WASM", runner.to_str().unwrap()),
    ];
    let mut a = boot(d.path(), &env);
    assert_eq!(
        a.deploy_js_with_fuel(
            "spin/1:burn",
            15000,
            100_000_000_000,
            "function invoke(i){ while(true){} }"
        ),
        201
    );

    let url = format!("{}/v1/spin/1:burn", a.base);
    std::thread::spawn(move || {
        let _ = http()
            .post(&url)
            .config()
            .timeout_global(Some(Duration::from_secs(60)))
            .build()
            .send("x");
    });

    let deadline = Instant::now() + Duration::from_secs(30);
    // A worker that has not yet received its request exits when its parent dies (it reads EOF), and
    // its main thread is the only one it has; the guest runs on a second thread, started after the
    // request is parsed. So the spinner is a worker with a running non-main thread, for SPIN_SETTLE.
    let mut candidate: Option<(u32, Instant)> = None;
    let (spinner, workers) = loop {
        let w = workers_of(a.pid());
        candidate = match candidate {
            Some((p, since)) if w.contains(&p) && has_running_extra_thread(p) => Some((p, since)),
            _ => w.iter().copied().find(|&p| has_running_extra_thread(p)).map(|p| (p, Instant::now())),
        };
        if let Some((p, since)) = candidate {
            if since.elapsed() >= SPIN_SETTLE {
                break (p, w);
            }
        }
        assert!(
            Instant::now() < deadline,
            "no worker of {} kept running for {SPIN_SETTLE:?}; stderr:\n{}",
            a.pid(),
            a.stderr()
        );
        std::thread::sleep(Duration::from_millis(20));
    };
    a.crash_and_wait();
    let killed_at = Instant::now();
    assert!(
        is_alive(spinner),
        "precondition: the spinning worker {spinner} must outlive the SIGKILLed parent"
    );

    expect_refused_with(
        d.path(),
        &env,
        "second host while a worker of the dead parent still runs",
        || {
            // The workers inherit the first host's stderr, so what a worker wrote as it died is there.
            let procs: Vec<String> = std::iter::once(spinner)
                .chain(workers.iter().copied().filter(|&w| w != spinner))
                .map(|p| match ppid_and_state(p) {
                    Some((pp, st)) => format!("{p}: state {st}, ppid {pp}"),
                    None => format!("{p}: gone from /proc"),
                })
                .collect();
            format!(
                "{:?} after the kill; spinner and workers: [{}]\nlock descriptor holders: {:?}\nfirst host stderr:\n{}",
                killed_at.elapsed(),
                procs.join("; "),
                fd_holders(&lock_path(d.path())),
                a.stderr()
            )
        },
    );

    let deadline = Instant::now() + Duration::from_secs(60);
    while workers.iter().any(|&w| is_alive(w)) {
        assert!(
            Instant::now() < deadline,
            "a worker of {workers:?} never exited (its budget should have ended it)"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
    // The workers are gone; wait for the flock itself to come free (an fd scan can see a holder the
    // kernel has already released), and name the descriptor holders if it never does.
    let lock = lock_path(d.path());
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let f = std::fs::File::open(&lock).expect("open the lock file");
        match f.try_lock() {
            Ok(()) => {
                drop(f);
                break;
            }
            Err(std::fs::TryLockError::WouldBlock) => {}
            Err(e) => panic!("probing the data-dir flock: {e}"),
        }
        drop(f);
        assert!(
            Instant::now() < deadline,
            "the flock is still held 30 s after the workers {workers:?} exited: {:?}",
            fd_holders(&lock)
        );
        std::thread::sleep(Duration::from_millis(50));
    }
    let b = boot(d.path(), &env);
    assert_server_holder(d.path(), b.pid());
}

// ---- case 5 ---------------------------------------------------------------------------------

#[test]
fn case5_in_memory_hosts_take_no_lock() {
    let cwd = private_tempdir::private_tempdir();
    let a = match spawn(None, Some(cwd.path()), INPROC) {
        Outcome::Booted(h) => h,
        Outcome::Exited { stderr, .. } => panic!("in-memory host failed to boot:\n{stderr}"),
    };
    let b = match spawn(None, Some(cwd.path()), INPROC) {
        Outcome::Booted(h) => h,
        Outcome::Exited { stderr, .. } => {
            panic!("a second in-memory host must boot (no directory, no lock):\n{stderr}")
        }
    };
    assert_eq!(a.get("/healthz").0, 200);
    assert_eq!(b.get("/healthz").0, 200);
    assert!(
        std::fs::read_dir(cwd.path()).unwrap().next().is_none(),
        "an in-memory host must not create a locks/ directory in its cwd"
    );
}

/// PostgreSQL host: takes no data-directory lock even if `RESTACT_DATA_DIR` is also set. Needs a
/// reachable server (`RESTACT_DATABASE_URL`) and a `--features postgres` binary; skipped otherwise.
#[test]
fn case5_postgres_host_takes_no_lock() {
    let Ok(url) = std::env::var("RESTACT_DATABASE_URL") else {
        eprintln!("SKIP: RESTACT_DATABASE_URL unset (no PostgreSQL)");
        return;
    };
    let d = private_tempdir::private_tempdir();
    match spawn(
        Some(d.path()),
        None,
        &[("RESTACT_DATABASE_URL", url.as_str())],
    ) {
        Outcome::Booted(_h) => assert!(
            !lock_path(d.path()).exists(),
            "a PostgreSQL host takes no data-directory lock"
        ),
        Outcome::Exited { stderr, .. } if stderr.contains("without the `postgres` feature") => {
            eprintln!("SKIP: binary built without the postgres feature");
        }
        Outcome::Exited { stderr, .. } => panic!("postgres host failed to boot:\n{stderr}"),
    }
}

// ---- case 6 ---------------------------------------------------------------------------------

/// `locks/` is not a store artifact: `POST /admin/reset` leaves it (and the held lock) alone.
fn reset_keeps_the_lock(env: &[(&str, &str)]) {
    let d = private_tempdir::private_tempdir();
    let mut env = env.to_vec();
    env.push(("RESTACT_ADMIN_RESET", "public"));
    let a = boot(d.path(), &env);
    assert_server_holder(d.path(), a.pid());
    assert_eq!(
        a.post("/admin/reset", "").0,
        200,
        "reset is enabled for this host"
    );
    assert!(
        lock_path(d.path()).exists(),
        "reset must not remove locks/data-dir.lock"
    );
    assert_server_holder(d.path(), a.pid());
    expect_refused(d.path(), &env, "second host after a reset");
}

#[test]
fn case6_reset_keeps_the_lock_in_process() {
    reset_keeps_the_lock(INPROC);
}

#[test]
fn case6_reset_keeps_the_lock_process_isolation() {
    reset_keeps_the_lock(PROCESS);
}

/// The snapshot half. `POST /admin/checkpoint` exists on main, so this half is written here:
/// the lock file is live in the data directory, and no snapshot contains `locks/` or the file.
#[test]
fn case6_checkpoint_snapshot_does_not_contain_locks() {
    let d = private_tempdir::private_tempdir();
    let a = boot(d.path(), &[("RESTACT_ADMIN_CHECKPOINT", "public")]);
    assert_server_holder(d.path(), a.pid());
    let put = status_body(
        http()
            .put(&format!("{}/v1/lk/1", a.base))
            .header("Content-Type", "application/json")
            .send("{\"a\":\"1\"}"),
    );
    assert_eq!(put.0, 201);
    let (code, body) = a.post("/admin/checkpoint", "");
    assert_eq!(code, 200, "{body}");
    let snap = serde_json::from_str::<serde_json::Value>(&body).unwrap()["snapshot"]
        .as_str()
        .unwrap()
        .to_string();
    let root = d.path().join("snapshots").join(&snap);
    assert!(
        root.is_dir(),
        "snapshot directory {} exists",
        root.display()
    );
    fn walk(p: &Path, out: &mut Vec<String>) {
        for e in std::fs::read_dir(p).unwrap().flatten() {
            out.push(e.file_name().to_string_lossy().into_owned());
            if e.file_type().unwrap().is_dir() {
                walk(&e.path(), out);
            }
        }
    }
    let mut names = Vec::new();
    walk(&root, &mut names);
    assert!(
        !names.iter().any(|n| n == "locks" || n == "data-dir.lock"),
        "a snapshot must not contain the lock: {names:?}"
    );
    assert!(
        lock_path(d.path()).exists(),
        "the live directory still has its lock file"
    );
}

// ---- case 7 ---------------------------------------------------------------------------------

/// An interrupted restore's marker, readable or not, stops the boot and names the command that
/// finishes it. Control: the same directory without the marker boots.
#[test]
fn case7_restore_in_progress_marker_refuses_boot() {
    let marker = |d: &Path| d.join("RESTORE-IN-PROGRESS.json");
    for (label, make) in [
        (
            "valid json",
            Box::new(|p: &Path| std::fs::write(p, "{\"staging\":\"x\"}").unwrap())
                as Box<dyn Fn(&Path)>,
        ),
        (
            "garbage",
            Box::new(|p: &Path| std::fs::write(p, "\0\0 not json").unwrap()),
        ),
        (
            "unreadable (a directory)",
            Box::new(|p: &Path| std::fs::create_dir(p).unwrap()),
        ),
    ] {
        let d = private_tempdir::private_tempdir();
        make(&marker(d.path()));
        let err = expect_refused(d.path(), INPROC, &format!("marker: {label}"));
        assert!(
            err.contains("restactd restore"),
            "{label}: stderr must name `restactd restore`: {err}"
        );
        assert!(
            err.contains(&d.path().display().to_string()) || err.contains("RESTORE-IN-PROGRESS"),
            "{label}: stderr should say what it found: {err}"
        );
    }
    let d = private_tempdir::private_tempdir();
    let h = boot(d.path(), INPROC);
    assert_eq!(h.get("/healthz").0, 200, "control: no marker, host boots");
}

// ---- review fixes (T3a r1) --------------------------------------------------------------------

fn is_root() -> bool {
    Command::new("id")
        .arg("-u")
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim() == "0")
        .unwrap_or(false)
}

/// The start of the host's warning for a filesystem that cannot lock. A copy of
/// `datadir_lock::CANNOT_LOCK_PREFIX`, which an integration test cannot see; a unit test in
/// `datadir_lock/tests.rs` pins the host's text to this literal.
const CANNOT_LOCK_PREFIX: &str = "cannot lock data directory";

/// Deploy a JS verb, retrying a 408 or 504 (a loaded machine can trip the short request timeout the
/// test sets for the later invoke, as the body cut or the outer deadline). Any other status is returned at once.
fn deploy_js_retry(h: &Host, verb: &str, wall_ms: u32, fuel: u64, src: &str) -> u16 {
    let mut code = 0;
    for _ in 0..6 {
        code = h.deploy_js_with_fuel(verb, wall_ms, fuel, src);
        if code != 408 && code != 504 {
            break;
        }
        std::thread::sleep(Duration::from_millis(500));
    }
    code
}

fn fatal_open_prefix(dir: &Path) -> String {
    format!("fatal: cannot open RESTACT_DATA_DIR={}: ", dir.display())
}

/// C1: the lock outlives the last write. A verb whose request timed out keeps running on a
/// blocking thread after `serve` returns; the directory must stay locked until the process is
/// really gone.
#[test]
fn c1_lock_is_held_until_the_process_exits_while_a_timed_out_verb_still_runs() {
    let runner = require_js_runner!();
    let d = private_tempdir::private_tempdir();
    let env = [
        ("RESTACT_REQUEST_TIMEOUT_MS", "1500"),
        ("RESTACT_JS_RUNNER_WASM", runner.to_str().unwrap()),
    ];
    let mut a = boot(d.path(), &env);
    // Ends on its 8 s wall budget, not on fuel.
    assert_eq!(
        deploy_js_retry(&a, "spin/1:burn", 8000, 100_000_000_000, "function invoke(i){ while(true){} }"),
        201
    );
    let (code, _) = a.post("/v1/spin/1:burn", "x");
    assert_eq!(code, 504, "precondition: the request must time out while the verb keeps running");

    a.sigterm();
    let deadline = Instant::now() + Duration::from_secs(10);
    while !a.stdout().contains("shutdown complete") {
        assert!(
            Instant::now() < deadline,
            "host never reached `shutdown complete`; stdout:\n{}",
            a.stdout()
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(
        is_alive(a.pid()),
        "precondition: the process must still be alive (the verb is still running)"
    );
    let err = expect_refused(d.path(), &env, "second host while the first process is still alive");
    assert!(err.contains("in use"), "busy line expected: {err}");
    assert!(err.contains(&a.pid().to_string()), "busy line names pid {}: {err}", a.pid());
    a.wait_gone(30);
}

/// C1 on the panic path: the stdout reader is gone (`restactd | tee log`, then Ctrl-C), so the
/// `println!("shutdown complete")` in `serve` panics with EPIPE. Unwinding must drop the runtime,
/// which waits for the still-running verb, before it drops the lock.
#[test]
fn c1_lock_is_held_through_a_panic_unwind_while_a_timed_out_verb_still_runs() {
    use std::io::BufRead;
    let runner = require_js_runner!();
    let d = private_tempdir::private_tempdir();
    let mut child = Command::new(env!("CARGO_BIN_EXE_restactd"))
        .env("RESTACT_BIND", "127.0.0.1:0")
        .env("RESTACT_DATA_DIR", d.path())
        .env("RESTACT_REQUEST_TIMEOUT_MS", "1500")
        .env("RESTACT_JS_RUNNER_WASM", &runner)
        .env_remove("RESTACT_DATABASE_URL")
        .env_remove("RESTACT_ISOLATION")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn restactd");
    let stderr = reader(child.stderr.take().unwrap());
    let mut out = std::io::BufReader::new(child.stdout.take().unwrap());
    let mut base = String::new();
    let mut line = String::new();
    while base.is_empty() {
        line.clear();
        assert!(out.read_line(&mut line).unwrap() > 0, "host exited before booting:\n{}", text(&stderr));
        if line.starts_with("REST:ACT host on http://") {
            base = format!("http://127.0.0.1:{}", line.trim().rsplit(':').next().unwrap());
        }
    }
    let mut a = Host { child, base, stdout: Arc::new(Mutex::new(Vec::new())), stderr };
    let h = Instant::now() + Duration::from_secs(30);
    while !http().get(&format!("{}/healthz", a.base)).call().is_ok_and(|r| r.status().is_success()) {
        assert!(Instant::now() < h, "booted host never became healthy");
        std::thread::sleep(Duration::from_millis(30));
    }
    assert_eq!(
        deploy_js_retry(&a, "spin/1:burn", 8000, 100_000_000_000, "function invoke(i){ while(true){} }"),
        201
    );
    let (code, _) = a.post("/v1/spin/1:burn", "x");
    assert_eq!(code, 504, "precondition: the request must time out while the verb keeps running");

    drop(out); // the reader is gone: the host's next println! panics
    a.sigterm();
    let deadline = Instant::now() + Duration::from_secs(10);
    while !a.stderr().contains("panicked") {
        assert!(
            Instant::now() < deadline,
            "host never panicked on the closed stdout; stderr:\n{}",
            a.stderr()
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(
        is_alive(a.pid()),
        "precondition: the process must still be alive (the verb is still running)"
    );
    let err = expect_refused(d.path(), INPROC, "second host while the first is unwinding");
    assert!(err.contains("in use"), "busy line expected: {err}");
    assert!(err.contains(&a.pid().to_string()), "busy line names pid {}: {err}", a.pid());
    a.wait_gone(30);
}

/// I1: a lock file that cannot be opened is a fatal `cannot open RESTACT_DATA_DIR` pair, never a
/// warning and an unlocked serve.
#[test]
fn i1_unopenable_lock_file_is_fatal_not_warn_and_serve() {
    use std::os::unix::fs::PermissionsExt;
    // A directory in the lock file's place (works as root too).
    let d = private_tempdir::private_tempdir();
    std::fs::create_dir_all(lock_path(d.path())).unwrap();
    let err = expect_refused(d.path(), INPROC, "lock path is a directory");
    assert!(err.contains(&fatal_open_prefix(d.path())), "fatal line expected: {err}");
    assert!(err.contains("RESTACT_DATA_DIR asks for a durable store"), "static second line: {err}");
    assert!(!err.contains(CANNOT_LOCK_PREFIX), "no warn-and-serve: {err}");

    if is_root() {
        eprintln!("SKIP: running as root, mode 0444 and mode 000 do not stop root");
        return;
    }
    let d = private_tempdir::private_tempdir();
    std::fs::create_dir_all(d.path().join("locks")).unwrap();
    std::fs::write(lock_path(d.path()), "").unwrap();
    std::fs::set_permissions(lock_path(d.path()), std::fs::Permissions::from_mode(0o444)).unwrap();
    let err = expect_refused(d.path(), INPROC, "lock file mode 0444");
    assert!(err.contains(&fatal_open_prefix(d.path())), "fatal line expected: {err}");
    assert!(!err.contains(CANNOT_LOCK_PREFIX), "no warn-and-serve: {err}");
}

/// I1: on a wholly unwritable data directory the only complaint is the fatal pair; no
/// contradictory "cannot lock" warning comes first.
#[test]
fn i1_unwritable_data_dir_prints_no_cannot_lock_warning() {
    use std::os::unix::fs::PermissionsExt;
    if is_root() {
        eprintln!("SKIP: running as root, mode 000 does not stop root");
        return;
    }
    struct Restore(PathBuf);
    impl Drop for Restore {
        fn drop(&mut self) {
            let _ = std::fs::set_permissions(&self.0, std::fs::Permissions::from_mode(0o755));
        }
    }
    let d = private_tempdir::private_tempdir();
    std::fs::set_permissions(d.path(), std::fs::Permissions::from_mode(0o000)).unwrap();
    let _r = Restore(d.path().to_path_buf());
    let err = expect_refused(d.path(), INPROC, "mode 000 data dir");
    assert!(err.contains(&fatal_open_prefix(d.path())), "fatal line expected: {err}");
    assert!(
        !err.contains(CANNOT_LOCK_PREFIX),
        "no contradictory warning before the fatal pair: {err}"
    );
}

/// m-A: a regular file where `locks` should be, without isolation. FsStore never touches `locks`,
/// so only the lock code can refuse this.
#[test]
fn locks_path_that_is_a_file_is_the_cannot_open_pair_without_isolation() {
    let d = private_tempdir::private_tempdir();
    std::fs::write(d.path().join("locks"), "x").unwrap();
    let err = expect_refused(d.path(), INPROC, "locks is a regular file");
    assert!(err.contains(&fatal_open_prefix(d.path())), "fatal line expected: {err}");
    assert!(!err.contains(CANNOT_LOCK_PREFIX), "no warn-and-serve: {err}");
}

/// m-E: a data directory that cannot be written, under process isolation, gets the cannot-open
/// pair and its permissions advice, not the coordinator's lock-directory fatal.
#[test]
fn unwritable_data_dir_under_process_isolation_is_the_cannot_open_pair() {
    use std::os::unix::fs::PermissionsExt;
    if is_root() {
        eprintln!("SKIP: running as root, mode 000 does not stop root");
        return;
    }
    struct Restore(PathBuf);
    impl Drop for Restore {
        fn drop(&mut self) {
            let _ = std::fs::set_permissions(&self.0, std::fs::Permissions::from_mode(0o755));
        }
    }
    let d = private_tempdir::private_tempdir();
    std::fs::set_permissions(d.path(), std::fs::Permissions::from_mode(0o000)).unwrap();
    let _r = Restore(d.path().to_path_buf());
    let err = expect_refused(d.path(), &[("RESTACT_ISOLATION", "process")], "mode 000 data dir, isolation");
    assert!(err.contains(&fatal_open_prefix(d.path())), "cannot-open pair expected: {err}");
    assert!(err.contains("fix the directory's permissions"), "permissions advice: {err}");
    assert!(!err.contains("cross-process"), "not the coordinator's fatal: {err}");
}

/// M1: a symlinked lock file is refused and its target is left alone.
#[test]
fn m1_symlinked_lock_file_is_refused_and_target_untouched() {
    let d = private_tempdir::private_tempdir();
    let out = private_tempdir::private_tempdir();
    let victim = out.path().join("victim.txt");
    let bytes = b"precious line 1\nprecious line 2\n";
    std::fs::write(&victim, bytes).unwrap();
    std::fs::create_dir_all(d.path().join("locks")).unwrap();
    std::os::unix::fs::symlink(&victim, lock_path(d.path())).unwrap();
    let err = expect_refused(d.path(), INPROC, "symlinked lock file");
    assert!(err.contains("fatal"), "{err}");
    assert_eq!(std::fs::read(&victim).unwrap(), bytes, "the symlink target must be unchanged");
}

/// M2: while another process holds the lock, the refusal is the busy line naming the holder,
/// even when a restore marker exists (a live restore creates the marker under the lock).
#[test]
fn m2_busy_check_comes_before_the_restore_marker_check() {
    let d = private_tempdir::private_tempdir();
    let a = boot(d.path(), INPROC);
    std::fs::write(d.path().join("RESTORE-IN-PROGRESS.json"), "{\"from\":\"/snap\"}").unwrap();
    let err = expect_refused(d.path(), INPROC, "live holder plus marker");
    assert!(err.contains("is in use"), "busy line expected: {err}");
    assert!(err.contains(&a.pid().to_string()), "names the holder pid {}: {err}", a.pid());
    assert!(
        !err.contains("RESTORE-IN-PROGRESS"),
        "must not report an interrupted restore while a live process holds the lock: {err}"
    );
}

/// M4 (black box): a holder file whose text carries newlines and control characters still
/// yields one clean busy line.
#[test]
fn m4_busy_line_is_one_line_without_control_characters() {
    let d = private_tempdir::private_tempdir();
    std::fs::create_dir_all(d.path().join("locks")).unwrap();
    let text = serde_json::json!({
        "holder": "evil\nfatal: forged line\u{1b}[2J\u{7}\r",
        "pid": 4242, "since": 1792512000, "build": "b"
    });
    std::fs::write(lock_path(d.path()), format!("{text}\n")).unwrap();
    // Hold the flock in this process: no helper process to orphan.
    let holder = std::fs::OpenOptions::new().read(true).write(true).open(lock_path(d.path())).unwrap();
    holder.try_lock().expect("take the lock in the test process");
    let err = expect_refused(d.path(), INPROC, "hostile holder text");
    drop(holder);
    assert!(err.contains("is in use"), "busy line expected: {err:?}");
    let bad: Vec<char> = err.chars().filter(|c| c.is_control() && *c != '\n').collect();
    assert!(bad.is_empty(), "raw control characters in stderr: {err:?}");
    // Every boot also prints the ADR-0100 `telemetry:` banner; the refusal is every other line.
    assert_eq!(
        err.lines().filter(|l| !l.trim().is_empty() && !l.starts_with("telemetry:")).count(),
        1,
        "the refusal must be exactly one line: {err:?}"
    );
}
