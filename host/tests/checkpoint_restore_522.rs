//! restact#522 / ADR-0125: `restactd checkpoint` and `restactd restore`. Black-box: every test
//! runs the real `restactd` binary, as a server (the `support/bound_port.rs` way,
//! `RESTACT_BIND=127.0.0.1:0`, port read off the boot line) or as the one-shot command.
//!
//! Cases are numbered as in the design's 4.12 (`.superpowers/sdd/oss-readiness/designs/cli.md`):
//! 9 offline round trip, 10 live checkpoint, 11 restore against a running host, 12 corrupt
//! snapshots, 13 usage refusals, 14 interrupted restore, 15 PostgreSQL. Case 16 (store.rs unit
//! tests) is `src/store_checkpoint_tests.rs`; case 17 (print allowlist) is
//! `adr0100_b6_c7b_print_allowlist.rs`.
//!
//! Every refusal test first runs a passing control, so a refusal here is a refusal of the input
//! and not of an unknown subcommand (which also exits 2).
//!
//! Needs the JS runner and the word-count Wasm example for the cases that deploy verbs
//! (`RESTACT_REQUIRE_JS=1` turns a missing fixture into a failure). Run:
//! `cargo test -p restactd --test checkpoint_restore_522`.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic, dead_code)]

#[path = "common/private_tempdir.rs"]
mod private_tempdir;

use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const SECRET: &str = "cli-ckpt-test-secret-0123456789abcdef-xyz";
const PROCESS: &[(&str, &str)] = &[("RESTACT_ISOLATION", "process")];
const INPROC: &[(&str, &str)] = &[];

// ---- fixtures ---------------------------------------------------------------------------------

fn manifest() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

/// An example artifact: `RESTACT_EXAMPLES_DIR`-free, so the checkout's `examples/` first, then
/// the main checkout's when this is a linked worktree (`<main>/.claude/worktrees/<name>/host`).
fn example(rel: &str) -> Option<PathBuf> {
    [manifest().join("..").join(rel), manifest().join("../../../..").join(rel)]
        .into_iter()
        .find(|p| p.exists())
}

fn js_runner_path() -> Option<PathBuf> {
    if let Ok(p) = std::env::var("RESTACT_JS_RUNNER_WASM") {
        let pb = PathBuf::from(p);
        if pb.exists() {
            return Some(pb);
        }
    }
    example("examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm")
}

fn word_count_path() -> Option<PathBuf> {
    example("examples/word-count/target/wasm32-wasip1/release/word_count.wasm")
}

struct Fixtures {
    runner: PathBuf,
    wasm: Vec<u8>,
}

fn fixtures() -> Option<Fixtures> {
    let (Some(runner), Some(wc)) = (js_runner_path(), word_count_path()) else {
        let msg = "JS runner or word-count example missing; run scripts/build-js-runner.sh and \
                   scripts/build-examples.sh, or set RESTACT_JS_RUNNER_WASM";
        if std::env::var("RESTACT_REQUIRE_JS").as_deref() == Ok("1") {
            panic!("RESTACT_REQUIRE_JS=1 but {msg}");
        }
        eprintln!("SKIP: {msg}");
        return None;
    };
    Some(Fixtures { runner, wasm: std::fs::read(wc).unwrap() })
}

macro_rules! require_fixtures {
    () => {
        match fixtures() {
            Some(f) => f,
            None => return,
        }
    };
}

// ---- running the command -----------------------------------------------------------------------

struct Out {
    code: i32,
    stdout: String,
    stderr: String,
}

impl Out {
    fn path(&self) -> PathBuf {
        PathBuf::from(self.stdout.trim_end_matches('\n'))
    }
    fn dump(&self) -> String {
        format!("exit {}\nstdout: {:?}\nstderr: {:?}", self.code, self.stdout, self.stderr)
    }
}

/// Run `restactd <args>` with the given data directory and extra environment. Every variable the
/// commands read is cleared first, so nothing leaks in from the test runner's environment.
fn run(args: &[&str], dir: Option<&Path>, env: &[(&str, &str)], stdin: Option<&str>) -> Out {
    let mut c = Command::new(env!("CARGO_BIN_EXE_restactd"));
    c.args(args)
        .env_remove("RESTACT_DATA_DIR")
        .env_remove("RESTACT_DATABASE_URL")
        .env_remove("RESTACT_ISOLATION")
        .env_remove("RESTACT_JWT_SECRET")
        .env_remove("RESTACT_ADMIN_CHECKPOINT")
        .env_remove("RESTACT_CHECKPOINT_DIR")
        .env_remove("RESTACT_CHECKPOINT_KEEP")
        .env_remove("RESTACT_BIND")
        .env_remove("RESTACT_PG_ALLOW_PLAINTEXT")
        .stdin(if stdin.is_some() { Stdio::piped() } else { Stdio::null() })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(d) = dir {
        c.env("RESTACT_DATA_DIR", d);
    }
    for (k, v) in env {
        c.env(k, v);
    }
    let mut child = c.spawn().expect("spawn restactd");
    if let Some(s) = stdin {
        child.stdin.take().unwrap().write_all(s.as_bytes()).unwrap();
    }
    // A command that hangs fails the test instead of hanging the run.
    let pid = child.id();
    let done = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let d2 = done.clone();
    std::thread::spawn(move || {
        let end = Instant::now() + Duration::from_secs(180);
        while Instant::now() < end {
            if d2.load(std::sync::atomic::Ordering::SeqCst) {
                return;
            }
            std::thread::sleep(Duration::from_millis(200));
        }
        let _ = Command::new("kill").arg("-KILL").arg(pid.to_string()).status();
    });
    let o = child.wait_with_output().expect("wait restactd");
    done.store(true, std::sync::atomic::Ordering::SeqCst);
    Out {
        code: o.status.code().unwrap_or(-1),
        stdout: String::from_utf8_lossy(&o.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&o.stderr).into_owned(),
    }
}

fn mint(sub: &str) -> String {
    let o = run(
        &["token", "mint", "--sub", sub, "--ttl", "5m"],
        None,
        &[("RESTACT_JWT_SECRET", SECRET)],
        None,
    );
    assert_eq!(o.code, 0, "token mint: {}", o.dump());
    o.stdout.trim().to_string()
}

// ---- running a host ----------------------------------------------------------------------------

type Log = Arc<Mutex<Vec<u8>>>;

fn reader(mut s: impl Read + Send + 'static) -> Log {
    let log: Log = Arc::new(Mutex::new(Vec::new()));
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

fn text(log: &Log) -> String {
    String::from_utf8_lossy(&log.lock().unwrap()).into_owned()
}

struct Host {
    child: Child,
    port: u16,
    base: String,
    stderr: Log,
    token: Option<String>,
}

fn status_body(r: Result<ureq::Response, ureq::Error>) -> (u16, String) {
    match r {
        Ok(resp) => (resp.status(), resp.into_string().unwrap_or_default()),
        Err(ureq::Error::Status(c, resp)) => (c, resp.into_string().unwrap_or_default()),
        Err(e) => panic!("request failed to get a status: {e}"),
    }
}

impl Host {
    fn pid(&self) -> u32 {
        self.child.id()
    }
    fn stderr(&self) -> String {
        text(&self.stderr)
    }
    fn bind(&self) -> String {
        format!("127.0.0.1:{}", self.port)
    }
    fn auth(&self, r: ureq::Request) -> ureq::Request {
        match &self.token {
            Some(t) => r.set("Authorization", &format!("Bearer {t}")),
            None => r,
        }
    }
    fn call(&self, method: &str, path: &str, ctype: &str, body: &[u8]) -> (u16, String) {
        let r = self
            .auth(ureq::request(method, &format!("{}{path}", self.base)))
            .set("Content-Type", ctype)
            .timeout(Duration::from_secs(60));
        status_body(r.send_bytes(body))
    }
    fn get(&self, path: &str) -> (u16, String) {
        status_body(
            self.auth(ureq::get(&format!("{}{path}", self.base)))
                .timeout(Duration::from_secs(30))
                .call(),
        )
    }
    fn put_json(&self, path: &str, body: &str) -> u16 {
        self.call("PUT", path, "application/json", body.as_bytes()).0
    }
    fn put_binary(&self, path: &str, body: &[u8]) -> u16 {
        self.call("PUT", path, "application/octet-stream", body).0
    }
    fn deploy_js(&self, verb: &str, src: &str) -> u16 {
        let q = format!("/v1/modules?verb={verb}&kind=action&lang=text/javascript&wall_ms=30000");
        self.call("POST", &q, "text/javascript", src.as_bytes()).0
    }
    fn deploy_wasm(&self, verb: &str, wasm: &[u8]) -> u16 {
        let q = format!("/v1/modules?verb={verb}&kind=function&wall_ms=30000");
        self.call("POST", &q, "application/wasm", wasm).0
    }
    /// SIGTERM, then wait for the PROCESS to be gone (the lock is released at exit, not when the
    /// port closes).
    fn stop(mut self) {
        let _ = Command::new("kill").arg("-TERM").arg(self.pid().to_string()).status();
        let end = Instant::now() + Duration::from_secs(30);
        while self.child.try_wait().unwrap().is_none() {
            assert!(Instant::now() < end, "host did not exit after SIGTERM:\n{}", self.stderr());
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

impl Drop for Host {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

enum Outcome {
    Booted(Host),
    Exited { code: Option<i32>, stderr: String },
}

fn spawn(dir: &Path, env: &[(&str, &str)], token: Option<String>) -> Outcome {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_restactd"));
    cmd.env("RESTACT_BIND", "127.0.0.1:0")
        .env_remove("RESTACT_DATABASE_URL")
        .env_remove("RESTACT_ISOLATION")
        .env_remove("RESTACT_JWT_SECRET")
        .env_remove("RESTACT_ADMIN_CHECKPOINT")
        .env_remove("RESTACT_CHECKPOINT_DIR")
        .env("RESTACT_DATA_DIR", dir)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(r) = js_runner_path() {
        cmd.env("RESTACT_JS_RUNNER_WASM", r);
    }
    for (k, v) in env {
        cmd.env(k, v);
    }
    let mut child = cmd.spawn().expect("spawn restactd");
    let stdout = reader(child.stdout.take().unwrap());
    let stderr = reader(child.stderr.take().unwrap());
    let deadline = Instant::now() + Duration::from_secs(90);
    loop {
        if let Some(line) = text(&stdout).lines().find(|l| l.starts_with("REST:ACT host on http://")) {
            let port: u16 = line.rsplit(':').next().unwrap().parse().unwrap();
            let base = format!("http://127.0.0.1:{port}");
            let h = Instant::now() + Duration::from_secs(30);
            while ureq::get(&format!("{base}/healthz")).call().is_err() {
                assert!(Instant::now() < h, "booted host never became healthy");
                std::thread::sleep(Duration::from_millis(30));
            }
            return Outcome::Booted(Host { child, port, base, stderr, token });
        }
        if let Some(st) = child.try_wait().unwrap() {
            std::thread::sleep(Duration::from_millis(100));
            return Outcome::Exited { code: st.code(), stderr: text(&stderr) };
        }
        assert!(Instant::now() < deadline, "restactd neither booted nor exited in 90s");
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn boot(dir: &Path, env: &[(&str, &str)]) -> Host {
    boot_as(dir, env, None)
}

fn boot_as(dir: &Path, env: &[(&str, &str)], token: Option<String>) -> Host {
    match spawn(dir, env, token) {
        Outcome::Booted(h) => h,
        Outcome::Exited { code, stderr } => panic!("host exited ({code:?}) instead of booting:\n{stderr}"),
    }
}

// ---- file helpers ------------------------------------------------------------------------------

/// Every file under `dir` as relative path to bytes; a directory is an empty entry, so a stray
/// directory shows up in a comparison. `skip_locks` leaves out `locks/`, whose holder text is
/// rewritten by any command that takes the lock.
fn tree(dir: &Path, skip_locks: bool) -> BTreeMap<String, Option<Vec<u8>>> {
    fn walk(root: &Path, cur: &Path, skip_locks: bool, out: &mut BTreeMap<String, Option<Vec<u8>>>) {
        for e in std::fs::read_dir(cur).unwrap() {
            let e = e.unwrap();
            let p = e.path();
            let rel = p.strip_prefix(root).unwrap().to_string_lossy().into_owned();
            if skip_locks && (rel == "locks" || rel.starts_with("locks/")) {
                continue;
            }
            if e.file_type().unwrap().is_dir() {
                out.insert(format!("{rel}/"), None);
                walk(root, &p, skip_locks, out);
            } else {
                out.insert(rel, Some(std::fs::read(&p).unwrap()));
            }
        }
    }
    let mut out = BTreeMap::new();
    walk(dir, dir, skip_locks, &mut out);
    out
}

fn copy_tree(from: &Path, to: &Path) {
    let st = Command::new("cp").arg("-a").arg(from).arg(to).status().unwrap();
    assert!(st.success(), "cp -a {} {}", from.display(), to.display());
}

fn read_json(p: &Path) -> serde_json::Value {
    serde_json::from_slice(&std::fs::read(p).unwrap()).unwrap_or_else(|e| panic!("{}: {e}", p.display()))
}

fn names(dir: &Path) -> Vec<String> {
    let mut v: Vec<String> = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    v.sort();
    v
}

/// The directories a restore leaves in a data directory, by prefix.
fn dirs_named(dir: &Path, prefix: &str) -> Vec<PathBuf> {
    names(dir).into_iter().filter(|n| n.starts_with(prefix)).map(|n| dir.join(n)).collect()
}

fn same_dir(a: &Path, b: &Path) -> bool {
    std::fs::canonicalize(a).unwrap() == std::fs::canonicalize(b).unwrap()
}

const JS_BUMP: &str =
    r#"function invoke(i){ var n = parseInt(obj.get("n")||"0",10)+1; obj.set("n", String(n)); return String(n); }"#;
const JS_TICK: &str = r#"function invoke(i){ return "tick"; }"#;

/// Seed a data directory with a Wasm verb, a JS verb, a JSON object holding `value`, a binary
/// object, and (with `rich`) a schedule and a grant. The host is stopped before returning.
fn seed(f: &Fixtures, dir: &Path, value: &str, rich: bool, env: &[(&str, &str)]) -> BTreeMap<&'static str, String> {
    let token = rich.then(|| mint("alice"));
    let jwt: &[(&str, &str)] = &[("RESTACT_JWT_SECRET", SECRET)];
    let all: Vec<(&str, &str)> = if rich { env.iter().chain(jwt.iter()).copied().collect() } else { env.to_vec() };
    let h = boot_as(dir, &all, token);
    if rich {
        // Strict object binding under auth: the object a verb binds to must exist first.
        for o in ["tally", "ctr/1", "heartbeat"] {
            assert_eq!(h.put_json(&format!("/v1/{o}"), r#"{"o":"1"}"#) / 100, 2, "create {o}");
        }
    }
    assert_eq!(h.deploy_wasm("tally:wordCount", &f.wasm), 201, "deploy the Wasm verb");
    assert_eq!(h.deploy_js("ctr/1:bump", JS_BUMP), 201, "deploy the JS verb");
    assert_eq!(h.put_json("/v1/things/a", &format!("{{\"v\":\"{value}\"}}")) / 100, 2, "json put");
    assert_eq!(h.put_binary("/v1/blobs/b", format!("binary-{value}").as_bytes()) / 100, 2, "binary put");
    let mut ids = BTreeMap::new();
    if rich {
        assert_eq!(h.deploy_js("heartbeat:tick", JS_TICK), 201, "deploy the schedule target");
        let (c, b) = h.call(
            "POST",
            "/v1/schedules",
            "application/json",
            br#"{"target":"heartbeat:tick","intervalSeconds":3600}"#,
        );
        assert_eq!(c, 201, "register a schedule: {b}");
        ids.insert("schedule", serde_json::from_str::<serde_json::Value>(&b).unwrap()["id"].as_str().unwrap().to_string());
        let (c, b) = h.call("POST", "/v1/tokens/grants", "application/json", br#"{"actor":"bob"}"#);
        assert_eq!(c, 201, "create a grant: {b}");
        ids.insert("grant", serde_json::from_str::<serde_json::Value>(&b).unwrap()["id"].as_str().unwrap().to_string());
    }
    h.stop();
    ids
}

/// The artifact names a snapshot or store root holds (the shared list, minus `page-token.key`).
const ARTIFACTS: &[&str] =
    &["blobs", "state", "deployments.json", "objects.json", "registrations.json", "grants.json", "format.json"];

// ---- case 9 -----------------------------------------------------------------------------------

/// Offline round trip under HS256 auth: seed, stop, checkpoint, change, restore, boot and check,
/// then restore the printed `pre-restore-<ts>` and see the changed state return.
fn offline_round_trip(env: &[(&str, &str)]) {
    let f = require_fixtures!();
    let d = private_tempdir::private_tempdir();
    let snaps = private_tempdir::private_tempdir();
    let s = snaps.path().join("S");
    let ids = seed(&f, d.path(), "old", true, env);
    // A file that is not a store artifact: no command may copy it, move it or remove it.
    std::fs::write(d.path().join("keep-me.txt"), "operator note").unwrap();

    let cp = run(&["checkpoint", "--out", s.to_str().unwrap()], Some(d.path()), &[], None);
    assert_eq!(cp.code, 0, "offline checkpoint: {}", cp.dump());
    assert!(same_dir(&cp.path(), &s), "stdout is the snapshot path alone: {}", cp.dump());
    assert_eq!(cp.stderr, "", "stderr silent on success: {}", cp.dump());
    let stamp = read_json(&s.join("CHECKPOINT.json"));
    assert_eq!(stamp["reason"], "offline", "CHECKPOINT.json says offline: {stamp}");
    let in_snapshot = names(&s);
    for a in ["blobs", "state", "deployments.json", "objects.json", "format.json", "CHECKPOINT.json"] {
        assert!(in_snapshot.iter().any(|n| n == a), "snapshot holds {a}: {in_snapshot:?}");
    }
    for stray in ["locks", "page-token.key", "keep-me.txt", "snapshots"] {
        assert!(!in_snapshot.iter().any(|n| n == stray), "snapshot must not hold {stray}: {in_snapshot:?}");
    }

    // Change the directory: overwrite the object, deploy one more verb.
    let changed_page_key;
    {
        let tok = mint("alice");
        let h = boot_as(d.path(), &[("RESTACT_JWT_SECRET", SECRET)], Some(tok));
        assert_eq!(h.put_json("/v1/things/a", r#"{"v":"new"}"#) / 100, 2);
        assert_eq!(h.put_json("/v1/extra/1", r#"{"o":"1"}"#) / 100, 2);
        assert_eq!(h.deploy_js("extra/1:hello", JS_TICK), 201);
        h.stop();
        changed_page_key = std::fs::read(d.path().join("page-token.key")).ok();
    }
    let before_restore = tree(d.path(), true);

    let rs = run(&["restore", "--from", s.to_str().unwrap()], Some(d.path()), &[], None);
    assert_eq!(rs.code, 0, "restore: {}", rs.dump());
    let pre = rs.path();
    assert_eq!(pre.parent().map(|p| std::fs::canonicalize(p).unwrap()), Some(std::fs::canonicalize(d.path()).unwrap()));
    assert!(
        pre.file_name().unwrap().to_string_lossy().starts_with("pre-restore-"),
        "stdout is D/pre-restore-<ts>: {}",
        rs.dump()
    );
    assert!(pre.is_dir(), "the previous state is kept: {}", pre.display());
    assert_eq!(
        std::fs::read_to_string(d.path().join("keep-me.txt")).unwrap(),
        "operator note",
        "a file that is not a store artifact stays put"
    );
    assert!(!pre.join("keep-me.txt").exists(), "and is not moved aside");
    assert!(
        !d.path().join("page-token.key").exists(),
        "page-token.key is moved aside by the restore (the host makes a fresh one at boot)"
    );
    for leftover in [".restore-staging-", "RESTORE-IN-PROGRESS"] {
        assert!(
            names(d.path()).iter().all(|n| !n.starts_with(leftover)),
            "no {leftover} left behind: {:?}",
            names(d.path())
        );
    }

    // Boot the restored directory under this executor.
    {
        let tok = mint("alice");
        let h = boot_as(d.path(), &[("RESTACT_JWT_SECRET", SECRET)], Some(tok));
        let (c, b) = h.call("GET", "/v1/tally:wordCount", "text/plain", b"the quick brown fox jumps");
        assert_eq!((c, b.as_str()), (200, "5"), "the Wasm verb invokes after restore");
        let (c, b) = h.call("POST", "/v1/ctr/1:bump", "text/plain", b"x");
        assert_eq!((c, b.as_str()), (200, "1"), "the JS verb invokes after restore");
        let (c, b) = h.get("/v1/things/a");
        assert!(c == 200 && b.contains("old") && !b.contains("new"), "the object has its old value: {c} {b}");
        assert_eq!(h.call("POST", "/v1/extra/1:hello", "text/plain", b"x").0, 404, "the verb deployed after the snapshot is gone");
        let (c, b) = h.get("/v1/blobs/b");
        assert!(c == 200 && b == "binary-old", "the binary object is back: {c} {b}");
        let (c, b) = h.get("/v1/schedules");
        assert!(c == 200 && b.contains(&ids["schedule"]), "the schedule is back: {b}");
        let (c, b) = h.get("/v1/tokens/grants");
        assert!(c == 200 && b.contains(&ids["grant"]), "the grant is back: {b}");
        assert!(d.path().join("page-token.key").is_file(), "a page-token.key exists after boot");
        if let Some(prev) = &changed_page_key {
            assert_ne!(
                &std::fs::read(d.path().join("page-token.key")).unwrap(),
                prev,
                "the restored host made a fresh page-token key"
            );
        }
        h.stop();
    }

    // Undo: restoring the printed pre-restore directory brings the changed state back.
    let undo = run(&["restore", "--from", pre.to_str().unwrap()], Some(d.path()), &[], None);
    assert_eq!(undo.code, 0, "restore of the pre-restore directory: {}", undo.dump());
    let after_undo = tree(d.path(), true);
    for a in ARTIFACTS {
        let key = |m: &BTreeMap<String, Option<Vec<u8>>>| -> BTreeMap<String, Option<Vec<u8>>> {
            m.iter()
                .filter(|(k, _)| k.as_str() == *a || k.starts_with(&format!("{a}/")))
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect()
        };
        assert_eq!(key(&before_restore), key(&after_undo), "artifact {a} is back to the pre-restore state");
    }
    let tok = mint("alice");
    let h = boot_as(d.path(), &[("RESTACT_JWT_SECRET", SECRET)], Some(tok));
    let (c, b) = h.get("/v1/things/a");
    assert!(c == 200 && b.contains("new"), "undo brought the changed object back: {b}");
    assert_eq!(h.call("POST", "/v1/extra/1:hello", "text/plain", b"x").0, 200, "and the extra verb");
}

#[test]
fn case9_offline_round_trip_in_process() {
    offline_round_trip(INPROC);
}

#[test]
fn case9_offline_round_trip_process_isolation() {
    offline_round_trip(PROCESS);
}

// ---- case 10 ----------------------------------------------------------------------------------

/// Watch `@host/checkpoint` over SSE as `token`; the receiver gets one message per `data:` or
/// `event:` line that names `checkpoint-finished`.
fn watch_checkpoint_events(h: &Host, token: &str) -> mpsc::Receiver<String> {
    let resp = ureq::get(&format!("{}/v1/@host/checkpoint", h.base))
        .set("Accept", "text/event-stream")
        .set("Authorization", &format!("Bearer {token}"))
        .timeout(Duration::from_secs(120))
        .call()
        .unwrap_or_else(|e| panic!("subscribe to @host/checkpoint: {e}"));
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        for line in BufReader::new(resp.into_reader()).lines() {
            let Ok(line) = line else { break };
            if line.contains("checkpoint-finished") {
                let _ = tx.send(line);
            }
        }
    });
    rx
}

fn live_checkpoint(env: &[(&str, &str)]) {
    let d = private_tempdir::private_tempdir();
    let out = private_tempdir::private_tempdir();
    let cfg: Vec<(&str, &str)> = env
        .iter()
        .chain([("RESTACT_JWT_SECRET", SECRET), ("RESTACT_ADMIN_CHECKPOINT", "sub:ops")].iter())
        .copied()
        .collect();
    let h = boot_as(d.path(), &cfg, Some(mint("alice")));
    assert_eq!(h.put_json("/v1/things/a", r#"{"v":"live"}"#) / 100, 2);
    let bind = h.bind();
    let cli_env = |extra: &[(&'static str, &'static str)]| -> Vec<(&'static str, String)> {
        let mut v = vec![("RESTACT_BIND", bind.clone())];
        v.extend(extra.iter().map(|(k, v)| (*k, v.to_string())));
        v
    };
    let go = |args: &[&str], stdin: Option<&str>, e: &[(&'static str, String)]| -> Out {
        let borrowed: Vec<(&str, &str)> = e.iter().map(|(k, v)| (*k, v.as_str())).collect();
        run(args, Some(d.path()), &borrowed, stdin)
    };

    let events = watch_checkpoint_events(&h, &mint("ops"));

    // The documented form: a minted ops bearer on stdin.
    let tok = format!("{}\n", mint("ops"));
    let ok = go(&["checkpoint", "--token-stdin"], Some(&tok), &cli_env(&[]));
    assert_eq!(ok.code, 0, "live checkpoint: {}", ok.dump());
    let snap = ok.path();
    assert!(
        snap.starts_with(d.path().join("snapshots")) || snap.starts_with(std::fs::canonicalize(d.path()).unwrap().join("snapshots")),
        "the snapshot lands under D/snapshots: {}",
        ok.dump()
    );
    assert!(snap.join("deployments.json").is_file() || snap.join("format.json").is_file(), "it is a store root: {}", snap.display());
    let seen = events.recv_timeout(Duration::from_secs(20));
    assert!(seen.is_ok(), "the SSE subscriber on @host/checkpoint saw checkpoint-finished (the live path ran)");

    // --json, and --out copies the server's snapshot to a directory of the caller's choice.
    let s2 = out.path().join("S2");
    let j = go(&["checkpoint", "--token-stdin", "--json", "--out", s2.to_str().unwrap()], Some(&tok), &cli_env(&[]));
    assert_eq!(j.code, 0, "live checkpoint --out --json: {}", j.dump());
    let v: serde_json::Value = serde_json::from_str(j.stdout.trim()).unwrap_or_else(|e| panic!("json {e}: {}", j.dump()));
    assert_eq!(v["mode"], "live", "{v}");
    assert!(v["durationMs"].is_u64(), "{v}");
    assert!(same_dir(Path::new(v["snapshot"].as_str().unwrap()), &s2), "snapshot is the --out path: {v}");
    let copied = tree(&s2, false);
    assert!(copied.keys().any(|k| k == "format.json"), "the copy is a store root: {:?}", copied.keys().collect::<Vec<_>>());

    // Refusals. A control (the pass above) ran with the same arguments, so these are the server's answer.
    let anon = go(&["checkpoint"], None, &cli_env(&[]));
    assert_eq!(anon.code, 4, "no bearer under auth is refused 401, exit 4: {}", anon.dump());
    let mallory = format!("{}\n", mint("mallory"));
    let wrong = go(&["checkpoint", "--token-stdin"], Some(&mallory), &cli_env(&[]));
    assert_eq!(wrong.code, 4, "a non-matching subject is refused 403, exit 4: {}", wrong.dump());
    assert_eq!(anon.stdout, "", "a refusal prints nothing on stdout");
    assert_eq!(wrong.stdout, "", "a refusal prints nothing on stdout");
    assert!(!tok.is_empty());

    // A host without RESTACT_ADMIN_CHECKPOINT has no endpoint: exit 3.
    let d2 = private_tempdir::private_tempdir();
    let plain: Vec<(&str, &str)> = env.iter().chain([("RESTACT_JWT_SECRET", SECRET)].iter()).copied().collect();
    let h2 = boot_as(d2.path(), &plain, Some(mint("ops")));
    let b2 = h2.bind();
    let off = run(&["checkpoint", "--token-stdin"], Some(d2.path()), &[("RESTACT_BIND", &b2)], Some(&tok));
    assert_eq!(off.code, 3, "a live host with no checkpoint endpoint: {}", off.dump());
}

#[test]
fn case10_live_checkpoint_in_process() {
    live_checkpoint(INPROC);
}

#[test]
fn case10_live_checkpoint_process_isolation() {
    live_checkpoint(PROCESS);
}

/// A server holds the lock but nothing answers on the loopback address of RESTACT_BIND: exit 5.
#[test]
fn case10_live_checkpoint_with_nothing_listening_is_exit_5() {
    let d = private_tempdir::private_tempdir();
    let h = boot(d.path(), &[("RESTACT_ADMIN_CHECKPOINT", "public")]);
    // Control: the right address works against the same directory.
    let ok = run(&["checkpoint"], Some(d.path()), &[("RESTACT_BIND", &h.bind())], None);
    assert_eq!(ok.code, 0, "control: {}", ok.dump());
    // A port the host is not on (the next one up is almost certainly closed; the check below
    // proves it).
    let wrong_port = if h.port == u16::MAX { h.port - 1 } else { h.port + 1 };
    assert!(
        std::net::TcpStream::connect_timeout(&format!("127.0.0.1:{wrong_port}").parse().unwrap(), Duration::from_millis(300)).is_err(),
        "test setup: {wrong_port} must be closed"
    );
    let bad = run(&["checkpoint"], Some(d.path()), &[("RESTACT_BIND", &format!("127.0.0.1:{wrong_port}"))], None);
    assert_eq!(bad.code, 5, "{}", bad.dump());
}

// ---- case 11 ----------------------------------------------------------------------------------

#[test]
fn case11_restore_refuses_while_a_host_runs() {
    for env in [INPROC, PROCESS] {
        let f = require_fixtures!();
        let d = private_tempdir::private_tempdir();
        let snaps = private_tempdir::private_tempdir();
        let s = snaps.path().join("S");
        seed(&f, d.path(), "one", false, env);
        let cp = run(&["checkpoint", "--out", s.to_str().unwrap()], Some(d.path()), &[], None);
        assert_eq!(cp.code, 0, "control: offline checkpoint works: {}", cp.dump());

        let h = boot(d.path(), env);
        let before = tree(d.path(), false);
        let rs = run(&["restore", "--from", s.to_str().unwrap()], Some(d.path()), &[], None);
        assert_eq!(rs.code, 6, "restore against a running host: {}", rs.dump());
        assert_eq!(rs.stdout, "", "{}", rs.dump());
        assert!(rs.stderr.contains(&h.pid().to_string()) || rs.stderr.contains("server"), "names the holder: {}", rs.dump());
        assert_eq!(tree(d.path(), false), before, "every file under D is unchanged, the lock holder text included");
        assert_eq!(h.get("/healthz").0, 200, "the host keeps serving");
    }
}

// ---- case 12 ----------------------------------------------------------------------------------

/// A snapshot S (state "B": Wasm verb, JS verb, JSON object, binary object) and a directory D in a
/// different state ("A").
fn corrupt_fixture(f: &Fixtures) -> (tempfile::TempDir, PathBuf, tempfile::TempDir) {
    let work = private_tempdir::private_tempdir();
    let src = work.path().join("src");
    std::fs::create_dir(&src).unwrap();
    seed(f, &src, "B", false, INPROC);
    let s = work.path().join("S");
    let cp = run(&["checkpoint", "--out", s.to_str().unwrap()], Some(&src), &[], None);
    assert_eq!(cp.code, 0, "fixture snapshot: {}", cp.dump());
    let d = private_tempdir::private_tempdir();
    seed(f, d.path(), "A", false, INPROC);
    (work, s, d)
}

fn blob_of_deployment(s: &Path) -> PathBuf {
    let recs = read_json(&s.join("deployments.json"));
    let sha = recs.as_array().and_then(|a| a.first()).and_then(|r| r["sha256"].as_str()).expect("a deployment record with a sha256");
    let p = s.join("blobs").join(format!("{sha}.wasm"));
    assert!(p.is_file(), "setup: the deployment's blob {} exists", p.display());
    p
}

fn blob_ref_of_object(s: &Path) -> PathBuf {
    for e in std::fs::read_dir(s.join("state")).unwrap() {
        let p = e.unwrap().path();
        let v = read_json(&p);
        let found = v.get("attrs").unwrap_or(&v).get("$blob").and_then(|b| b.as_str()).map(str::to_string);
        if let Some(sha) = found {
            let b = s.join("blobs").join(format!("{sha}.wasm"));
            assert!(b.is_file(), "setup: the $blob target {} exists", b.display());
            return b;
        }
    }
    panic!("setup: no state file carries a $blob reference");
}

#[test]
fn case12_corrupt_snapshots_are_refused_before_anything_is_replaced() {
    let f = require_fixtures!();
    let (work, s, d) = corrupt_fixture(&f);

    // Control: the intact snapshot restores (into a copy, so D stays as the cases need it).
    let ctl_dir = work.path().join("ctl");
    copy_tree(d.path(), &ctl_dir);
    let ctl = run(&["restore", "--from", s.to_str().unwrap()], Some(&ctl_dir), &[], None);
    assert_eq!(ctl.code, 0, "control: an intact snapshot restores: {}", ctl.dump());

    type Corrupt = Box<dyn Fn(&Path)>;
    let cases: Vec<(&str, Corrupt)> = vec![
        (
            "a blob whose bytes do not match its name",
            Box::new(|s| {
                let b = blob_of_deployment(s);
                let mut bytes = std::fs::read(&b).unwrap();
                bytes.push(0x42);
                std::fs::write(b, bytes).unwrap();
            }),
        ),
        ("deployments.json that is not JSON", Box::new(|s| std::fs::write(s.join("deployments.json"), "this is not json").unwrap())),
        (
            "a foreign format.json",
            Box::new(|s| std::fs::write(s.join("format.json"), r#"{"format":"restact-fsstore/999","createdAt":1}"#).unwrap()),
        ),
        ("a deployment naming a missing blob", Box::new(|s| std::fs::remove_file(blob_of_deployment(s)).unwrap())),
        ("a $blob reference to a missing blob", Box::new(|s| std::fs::remove_file(blob_ref_of_object(s)).unwrap())),
        (
            "an in-memory dump",
            Box::new(|s| {
                for e in std::fs::read_dir(s).unwrap() {
                    let p = e.unwrap().path();
                    if p.is_dir() { std::fs::remove_dir_all(p).unwrap() } else { std::fs::remove_file(p).unwrap() }
                }
                std::fs::write(
                    s.join("memstore.json"),
                    r#"{"format":"restact-memstore-dump/1","state":{},"deployments":[],"registrations":[],"grants":[],"blobsHex":{}}"#,
                )
                .unwrap();
            }),
        ),
    ];
    for (n, (what, corrupt)) in cases.into_iter().enumerate() {
        let bad = work.path().join(format!("bad-{n}"));
        copy_tree(&s, &bad);
        corrupt(&bad);
        let before = tree(d.path(), true);
        let rs = run(&["restore", "--from", bad.to_str().unwrap()], Some(d.path()), &[], None);
        assert_eq!(rs.code, 1, "{what}: expected exit 1: {}", rs.dump());
        assert_eq!(rs.stdout, "", "{what}: nothing on stdout: {}", rs.dump());
        assert!(!rs.stderr.trim().is_empty(), "{what}: stderr says why: {}", rs.dump());
        assert_eq!(tree(d.path(), true), before, "{what}: D is unchanged byte for byte (no staging, no pre-restore)");
    }
}

// ---- case 13 ----------------------------------------------------------------------------------

#[test]
fn case13_usage_refusals_exit_2() {
    let d = private_tempdir::private_tempdir();
    let work = private_tempdir::private_tempdir();
    // A minimal real store: an open host, one object, stopped.
    let h = boot(d.path(), INPROC);
    assert_eq!(h.put_json("/v1/things/a", r#"{"v":"1"}"#) / 100, 2);
    h.stop();

    // Controls: both commands succeed with valid arguments.
    let ok_out = work.path().join("ok");
    let c1 = run(&["checkpoint", "--out", ok_out.to_str().unwrap()], Some(d.path()), &[], None);
    assert_eq!(c1.code, 0, "control checkpoint: {}", c1.dump());
    let c2 = run(&["restore", "--from", ok_out.to_str().unwrap()], Some(d.path()), &[], None);
    assert_eq!(c2.code, 0, "control restore: {}", c2.dump());
    let settled = tree(d.path(), true);

    let refuse = |what: &str, args: &[&str], dir: Option<&Path>| {
        let o = run(args, dir, &[], None);
        assert_eq!(o.code, 2, "{what}: expected exit 2: {}", o.dump());
        assert_eq!(o.stdout, "", "{what}: nothing on stdout: {}", o.dump());
        assert!(
            !o.stderr.contains("unrecognized subcommand"),
            "{what}: refused for the input, not as an unknown subcommand: {}",
            o.dump()
        );
        o
    };
    let ok_s = ok_out.to_str().unwrap();
    let inside_blobs = d.path().join("blobs").join("new-snapshot");
    let inside_state = d.path().join("state").join("new-snapshot");
    refuse("--out exists", &["checkpoint", "--out", ok_s], Some(d.path()));
    refuse("--out inside blobs/", &["checkpoint", "--out", inside_blobs.to_str().unwrap()], Some(d.path()));
    refuse("--out inside state/", &["checkpoint", "--out", inside_state.to_str().unwrap()], Some(d.path()));
    assert!(!inside_blobs.exists() && !inside_state.exists(), "a refused --out is not created");
    refuse("--from equal to D", &["restore", "--from", d.path().to_str().unwrap()], Some(d.path()));
    refuse("--from inside blobs/", &["restore", "--from", d.path().join("blobs").to_str().unwrap()], Some(d.path()));
    refuse("--from inside state/", &["restore", "--from", d.path().join("state").to_str().unwrap()], Some(d.path()));
    let nodir = refuse("checkpoint with no RESTACT_DATA_DIR", &["checkpoint", "--out", work.path().join("x").to_str().unwrap()], None);
    assert!(nodir.stderr.contains("RESTACT_DATA_DIR") || nodir.stderr.contains("in-memory"), "{}", nodir.dump());
    refuse("restore with no RESTACT_DATA_DIR", &["restore", "--from", ok_s], None);
    assert!(!work.path().join("x").exists());
    assert_eq!(tree(d.path(), true), settled, "no refusal changed the data directory");
}

// ---- case 14 ----------------------------------------------------------------------------------

#[test]
fn case14_interrupted_restore_rolls_back_and_finishes() {
    let f = require_fixtures!();
    let (work, s, d) = corrupt_fixture(&f);
    let dp = d.path();
    // The directory's artifacts in state "A", as a restore would find them.
    let a_state: BTreeMap<String, Option<Vec<u8>>> = tree(dp, true)
        .into_iter()
        .filter(|(k, _)| ARTIFACTS.iter().any(|a| k == a || k.starts_with(&format!("{a}/"))) || k == "page-token.key")
        .collect();
    assert!(a_state.contains_key("deployments.json"), "setup: D holds a store");

    // Build the half-replaced state by hand: the staged copy of S is complete, the index files
    // and the key have been moved aside, blobs/ and state/ are still the old ones.
    let staging = dp.join(".restore-staging-1000000000");
    let previous = dp.join("pre-restore-1000000000");
    std::fs::create_dir(&previous).unwrap();
    copy_tree(&s, &staging);
    let _ = std::fs::remove_file(staging.join("CHECKPOINT.json"));
    for n in ["deployments.json", "objects.json", "registrations.json", "grants.json", "format.json", "page-token.key"] {
        if dp.join(n).exists() {
            std::fs::rename(dp.join(n), previous.join(n)).unwrap();
        }
    }
    std::fs::write(
        dp.join("RESTORE-IN-PROGRESS.json"),
        serde_json::json!({"from": s, "staging": staging, "previous": previous}).to_string(),
    )
    .unwrap();

    // The host refuses to start and names the command that finishes the job.
    match spawn(dp, &[], None) {
        Outcome::Booted(_) => panic!("a host booted over an interrupted restore"),
        Outcome::Exited { code, stderr } => {
            assert_eq!(code, Some(1), "{stderr}");
            assert!(stderr.contains("restactd restore --from"), "names the command: {stderr}");
            assert!(stderr.contains(s.to_str().unwrap()), "and the snapshot it was restoring: {stderr}");
        }
    }

    // Finishing it: roll back, restore, exit 0.
    let rs = run(&["restore", "--from", s.to_str().unwrap()], Some(dp), &[], None);
    assert_eq!(rs.code, 0, "restore over an interrupted restore: {}", rs.dump());
    let pre = rs.path();
    assert!(pre.is_dir() && pre.file_name().unwrap().to_string_lossy().starts_with("pre-restore-"), "{}", rs.dump());
    assert!(!dp.join("RESTORE-IN-PROGRESS.json").exists(), "the marker is gone");
    assert!(dirs_named(dp, ".restore-staging-").is_empty(), "no staging left: {:?}", names(dp));
    // The previous state is whole in the new pre-restore directory, byte for byte.
    for (k, v) in &a_state {
        let moved = pre.join(k.trim_end_matches('/'));
        match v {
            Some(bytes) => assert_eq!(&std::fs::read(&moved).unwrap_or_default(), bytes, "{k} is whole in {}", pre.display()),
            None => assert!(moved.is_dir(), "{k} is whole in {}", pre.display()),
        }
    }
    // And the host serves S's content.
    let h = boot(dp, INPROC);
    let (c, b) = h.get("/v1/things/a");
    assert!(c == 200 && b.contains('B') && !b.contains('A'), "S's object: {c} {b}");
    drop(work);
}

// ---- case 15 ----------------------------------------------------------------------------------

const UNREACHABLE_PG: &str = "postgres://restact:pw@127.0.0.1:1/restact?sslmode=require";

fn pg_env_run(cmd: &[&str], dir: Option<&Path>) -> (Out, Duration) {
    let t = Instant::now();
    let o = run(cmd, dir, &[("RESTACT_DATABASE_URL", UNREACHABLE_PG)], None);
    (o, t.elapsed())
}

/// On a postgres build both commands exit 3 at once, naming the database's own tools. Nothing
/// connects, so an unreachable address changes nothing. Runs in the postgres leg without a database.
#[cfg(feature = "postgres")]
#[test]
fn case15_postgres_build_points_at_pg_dump_and_pg_restore() {
    let d = private_tempdir::private_tempdir();
    let snaps = private_tempdir::private_tempdir();
    let s = snaps.path().join("S");
    for dir in [Some(d.path()), None] {
        let (cp, t1) = pg_env_run(&["checkpoint", "--out", s.to_str().unwrap()], dir);
        assert_eq!(cp.code, 3, "checkpoint: {}", cp.dump());
        assert!(cp.stderr.contains("pg_dump") && cp.stderr.contains("pg_restore"), "{}", cp.dump());
        assert_eq!(cp.stdout, "");
        let (rs, t2) = pg_env_run(&["restore", "--from", snaps.path().to_str().unwrap()], dir);
        assert_eq!(rs.code, 3, "restore: {}", rs.dump());
        assert!(rs.stderr.contains("pg_dump") && rs.stderr.contains("pg_restore"), "{}", rs.dump());
        assert!(t1 < Duration::from_secs(5) && t2 < Duration::from_secs(5), "at once, not after a connect timeout: {t1:?} {t2:?}");
    }
    assert!(!s.exists(), "nothing was written");
}

/// Without postgres in the build, `RESTACT_DATABASE_URL` is #477's refusal, exit 2.
#[cfg(not(feature = "postgres"))]
#[test]
fn case15_build_without_postgres_refuses_with_the_477_message() {
    let d = private_tempdir::private_tempdir();
    let snaps = private_tempdir::private_tempdir();
    let s = snaps.path().join("S");
    for dir in [Some(d.path()), None] {
        for args in [vec!["checkpoint", "--out", s.to_str().unwrap()], vec!["restore", "--from", snaps.path().to_str().unwrap()]] {
            let (o, t) = pg_env_run(&args, dir);
            assert_eq!(o.code, 2, "{args:?}: {}", o.dump());
            assert!(
                o.stderr.contains("RESTACT_DATABASE_URL")
                    && o.stderr.contains("postgres")
                    && (o.stderr.contains("docker-build-pg") || o.stderr.contains("--features postgres")),
                "{args:?}: #477's message: {}",
                o.dump()
            );
            assert_eq!(o.stdout, "");
            assert!(t < Duration::from_secs(5), "at once: {t:?}");
        }
    }
    assert!(!s.exists(), "nothing was written");
}
