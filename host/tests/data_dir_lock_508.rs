//! restact#508 / ADR-0125 D1: one server per data directory. Black-box: every test spawns the
//! real `restactd` binary (the `support/bound_port.rs` way, `RESTACT_BIND=127.0.0.1:0`, port read
//! off the boot line) and watches `<data-dir>/locks/data-dir.lock`.
//!
//! Cases are numbered as in the design's 4.12 (`.superpowers/sdd/oss-readiness/designs/cli.md`).
//! Case 4 is written with what exists in this PR (no `restactd restore` yet): a process-isolation
//! worker outlives a SIGKILLed parent and keeps the directory locked. Case 8 (the injected lock
//! probe) lives in `data_dir_lock_508_probe.rs`, because it needs a seam the implementer adds.
//!
//! Needs the JS runner for cases 3 and 4 (`RESTACT_REQUIRE_JS=1` turns a missing runner into a
//! failure). Run: `cargo test -p restactd --test data_dir_lock_508`.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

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
            ureq::get(&format!("{}{path}", self.base))
                .timeout(Duration::from_secs(30))
                .call(),
        )
    }
    fn post(&self, path: &str, body: &str) -> (u16, String) {
        status_body(
            ureq::post(&format!("{}{path}", self.base))
                .timeout(Duration::from_secs(60))
                .send_string(body),
        )
    }
    fn deploy_js(&self, verb: &str, wall_ms: u32, src: &str) -> u16 {
        let url = format!(
            "{}/v1/modules?verb={verb}&kind=action&lang=text/javascript&wall_ms={wall_ms}",
            self.base
        );
        status_body(
            ureq::post(&url)
                .set("Content-Type", "text/javascript")
                .timeout(Duration::from_secs(60))
                .send_string(src),
        )
        .0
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

fn status_body(r: Result<ureq::Response, ureq::Error>) -> (u16, String) {
    match r {
        Ok(resp) => (resp.status(), resp.into_string().unwrap_or_default()),
        Err(ureq::Error::Status(c, resp)) => (c, resp.into_string().unwrap_or_default()),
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
            while ureq::get(&format!("{base}/healthz")).call().is_err() {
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
    match spawn(Some(dir), None, env) {
        Outcome::Booted(h) => panic!(
            "{what}: a second host BOOTED on {} (pid {}); expected exit 1 with a fatal line. stdout:\n{}",
            dir.display(),
            h.pid(),
            h.stdout()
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
    let d = tempfile::tempdir().unwrap();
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
    let d = tempfile::tempdir().unwrap();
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
    let d = tempfile::tempdir().unwrap();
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
    let d = tempfile::tempdir().unwrap();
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
    let d = tempfile::tempdir().unwrap();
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

fn is_alive(pid: u32) -> bool {
    matches!(ppid_and_state(pid), Some((_, st)) if st != 'Z')
}

fn find_worker_of(parent: u32) -> Option<u32> {
    for e in std::fs::read_dir("/proc").ok()?.flatten() {
        let Some(pid) = e.file_name().to_str().and_then(|s| s.parse::<u32>().ok()) else {
            continue;
        };
        if ppid_and_state(pid).is_some_and(|(pp, _)| pp == parent) {
            let env = std::fs::read(format!("/proc/{pid}/environ")).unwrap_or_default();
            if env.windows(15).any(|w| w == b"RESTACT_WORKER=") {
                return Some(pid);
            }
        }
    }
    None
}

/// A worker keeps the lock past its parent. A verb spins until its wall budget; the parent is
/// SIGKILLed mid-call; a second host is refused while the worker lives and boots once it has
/// exited. Timing comes from the worker's pid, not sleeps.
#[test]
fn case4_worker_keeps_the_lock_past_a_killed_parent() {
    let runner = require_js_runner!();
    let d = tempfile::tempdir().unwrap();
    let env = [
        ("RESTACT_ISOLATION", "process"),
        ("RESTACT_JS_RUNNER_WASM", runner.to_str().unwrap()),
    ];
    let mut a = boot(d.path(), &env);
    assert_eq!(
        a.deploy_js("spin/1:burn", 15000, "function invoke(i){ while(true){} }"),
        201
    );

    let url = format!("{}/v1/spin/1:burn", a.base);
    std::thread::spawn(move || {
        let _ = ureq::post(&url)
            .timeout(Duration::from_secs(60))
            .send_string("x");
    });

    let deadline = Instant::now() + Duration::from_secs(30);
    let worker = loop {
        if let Some(w) = find_worker_of(a.pid()) {
            break w;
        }
        assert!(
            Instant::now() < deadline,
            "no worker child of {} appeared; stderr:\n{}",
            a.pid(),
            a.stderr()
        );
        std::thread::sleep(Duration::from_millis(20));
    };
    a.crash_and_wait();
    assert!(
        is_alive(worker),
        "precondition: the worker {worker} must outlive the SIGKILLed parent"
    );

    expect_refused(
        d.path(),
        &env,
        "second host while a worker of the dead parent still runs",
    );

    let deadline = Instant::now() + Duration::from_secs(60);
    while is_alive(worker) {
        assert!(
            Instant::now() < deadline,
            "worker {worker} never exited (wall budget is 15 s)"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
    let b = boot(d.path(), &env);
    assert_server_holder(d.path(), b.pid());
}

// ---- case 5 ---------------------------------------------------------------------------------

#[test]
fn case5_in_memory_hosts_take_no_lock() {
    let cwd = tempfile::tempdir().unwrap();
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
    let d = tempfile::tempdir().unwrap();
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
    let d = tempfile::tempdir().unwrap();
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
    let d = tempfile::tempdir().unwrap();
    let a = boot(d.path(), &[("RESTACT_ADMIN_CHECKPOINT", "public")]);
    assert_server_holder(d.path(), a.pid());
    let put = status_body(
        ureq::put(&format!("{}/v1/lk/1", a.base))
            .set("Content-Type", "application/json")
            .send_string("{\"a\":\"1\"}"),
    );
    assert_eq!(put.0, 204);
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
        let d = tempfile::tempdir().unwrap();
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
    let d = tempfile::tempdir().unwrap();
    let h = boot(d.path(), INPROC);
    assert_eq!(h.get("/healthz").0, 200, "control: no marker, host boots");
}
