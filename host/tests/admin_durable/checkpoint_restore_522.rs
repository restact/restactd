//! restact#522 / ADR-0125: `restactd checkpoint` and `restactd restore`. Black-box: every test
//! runs the real `restactd` binary, as a server (the `support/bound_port.rs` way,
//! `RESTACT_BIND=127.0.0.1:0`, port read off the boot line) or as the one-shot command.
//!
//! Cases 9 to 17 continue data_dir_lock_508.rs's 1 to 8:
//! 9 offline round trip, 10 live checkpoint, 11 restore against a running host, 12 corrupt
//! snapshots, 13 usage refusals, 14 interrupted restore, 15 PostgreSQL. Case 16 (store.rs unit
//! tests) is `src/tests/store_checkpoint_tests.rs`; case 17 (print allowlist) is
//! `adr0100_b6_c7b_print_allowlist.rs`.
//!
//! Every refusal test first runs a passing control, so a refusal here is a refusal of the input
//! and not of an unknown subcommand (which also exits 2).
//!
//! Needs the JS runner and the word-count Wasm example for the cases that deploy verbs
//! (`RESTACT_REQUIRE_JS=1` and `RESTACT_REQUIRE_DEMO=1` turn a missing one into a failure). Run:
//! `cargo test -p restactd --test admin_durable -- checkpoint_restore_522::`.

use crate::drained;
use crate::kill_on_drop::{KillOnDrop, SpawnOwned};
use crate::private_tempdir;
use crate::require_artifact;
use crate::shared_compile_cache;

use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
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

/// An example artifact: the checkout's `examples/` first, then
/// the main checkout's when this is a linked worktree (`<main>/.claude/worktrees/<name>/host`).
fn example(rel: &str) -> Option<PathBuf> {
    [manifest().join("..").join(rel), manifest().join("../../../..").join(rel)].into_iter().find(|p| p.exists())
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
    // Each artifact is gated on its own build: the JS runner on RESTACT_REQUIRE_JS, the
    // word-count example (scripts/build-examples.sh) on RESTACT_REQUIRE_DEMO. CI's otel job builds
    // only the runner, so these cases skip there and run in full under host-tests.
    let Some(runner) = js_runner_path() else {
        require_artifact::missing(require_artifact::Artifact::Js, "js_runner.wasm");
        return None;
    };
    let Some(wc) = word_count_path() else {
        require_artifact::missing(require_artifact::Artifact::Demo, "word_count.wasm");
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
    // no-first-compile-lock: an offline command, it boots no runner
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
    let mut child = c.spawn_owned().expect("spawn restactd");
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
    let o = run(&["token", "mint", "--sub", sub, "--ttl", "5m"], None, &[("RESTACT_JWT_SECRET", SECRET)], None);
    assert_eq!(o.code, 0, "token mint: {}", o.dump());
    o.stdout.trim().to_string()
}

// ---- running a host ----------------------------------------------------------------------------

use drained::Log;

fn text(log: &Log) -> String {
    String::from_utf8_lossy(&log.lock().unwrap()).into_owned()
}

struct Host {
    child: KillOnDrop,
    port: u16,
    base: String,
    stderr: Log,
    token: Option<String>,
}

fn agent(timeout: Duration) -> ureq::Agent {
    ureq::Agent::config_builder().timeout_global(Some(timeout)).http_status_as_error(false).build().into()
}

fn status_body(r: Result<ureq::http::Response<ureq::Body>, ureq::Error>) -> (u16, String) {
    match r {
        Ok(mut resp) => (resp.status().as_u16(), resp.body_mut().read_to_string().unwrap_or_default()),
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
    fn auth(&self, r: ureq::http::request::Builder) -> ureq::http::request::Builder {
        match &self.token {
            Some(t) => r.header("Authorization", format!("Bearer {t}")),
            None => r,
        }
    }
    fn call(&self, method: &str, path: &str, ctype: &str, body: &[u8]) -> (u16, String) {
        let r = self
            .auth(ureq::http::Request::builder().method(method).uri(format!("{}{path}", self.base)))
            .header("Content-Type", ctype)
            .body(body)
            .unwrap();
        status_body(agent(Duration::from_secs(60)).run(r))
    }
    fn get(&self, path: &str) -> (u16, String) {
        let r = self.auth(ureq::http::Request::builder().uri(format!("{}{path}", self.base))).body(()).unwrap();
        status_body(agent(Duration::from_secs(30)).run(r))
    }
    fn put_json(&self, path: &str, body: &str) -> u16 {
        self.call("PUT", path, "application/json", body.as_bytes()).0
    }
    fn put_binary(&self, path: &str, body: &[u8]) -> u16 {
        self.call("PUT", path, "application/octet-stream", body).0
    }
    fn deploy_js(&self, verb: &str, src: &str) -> u16 {
        let q = format!("/act/modules?verb={verb}&kind=action&lang=text/javascript&wall_ms=30000");
        self.call("POST", &q, "text/javascript", src.as_bytes()).0
    }
    fn deploy_wasm(&self, verb: &str, wasm: &[u8]) -> u16 {
        let q = format!("/act/modules?verb={verb}&kind=function&wall_ms=30000");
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
        if *k == "RESTACT_DATA_DIR" && v.is_empty() {
            // An in-memory host: no data directory at all.
            cmd.env_remove(k);
        } else {
            cmd.env(k, v);
        }
    }
    let warm = shared_compile_cache::first_compile_lock(&cmd, &shared_compile_cache::env_runners(&cmd));
    let mut child = cmd.spawn_owned().expect("spawn restactd");
    let (stdout, _stdout_reader) = drained::spawn_reader(child.stdout.take().unwrap());
    let (stderr, mut stderr_reader) = drained::spawn_reader(child.stderr.take().unwrap());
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
            warm.warmed(&text(&stdout));
            return Outcome::Booted(Host { child, port, base, stderr, token });
        }
        if let Some(st) = child.try_wait().unwrap() {
            drained::finish(&mut stderr_reader, &stderr, "stderr");
            return Outcome::Exited { code: st.code(), stderr: text(&stderr) };
        }
        assert!(Instant::now() < deadline, "restactd neither booted nor exited in 90s");
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn boot(dir: &Path, env: &[(&str, &str)]) -> Host {
    boot_as(dir, env, None)
}

/// `env` (the leg's executor setting) plus the JWT secret, so a restored directory is booted under
/// the leg's own isolation.
fn with_jwt<'a>(env: &[(&'a str, &'a str)]) -> Vec<(&'a str, &'a str)> {
    env.iter().copied().chain([("RESTACT_JWT_SECRET", SECRET)]).collect()
}

fn boot_as(dir: &Path, env: &[(&str, &str)], token: Option<String>) -> Host {
    match spawn(dir, env, token) {
        Outcome::Booted(h) => h,
        Outcome::Exited { code, stderr } => panic!("host exited ({code:?}) instead of booting:\n{stderr}"),
    }
}

// ---- file helpers ------------------------------------------------------------------------------

/// Every file under `dir` as relative path to bytes; a directory is an empty entry, so a stray
/// directory shows up in a comparison. `skip_locks` leaves out `locks/` (the data-directory lock, whose
/// holder text any command that takes it rewrites) and `store/locks/`.
fn tree(dir: &Path, skip_locks: bool) -> BTreeMap<String, Option<Vec<u8>>> {
    fn walk(root: &Path, cur: &Path, skip_locks: bool, out: &mut BTreeMap<String, Option<Vec<u8>>>) {
        for e in std::fs::read_dir(cur).unwrap() {
            let e = e.unwrap();
            let p = e.path();
            let rel = p.strip_prefix(root).unwrap().to_string_lossy().into_owned();
            if skip_locks && ["locks", "store/locks"].iter().any(|l| rel == *l || rel.starts_with(&format!("{l}/"))) {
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
    if let Some(parent) = to.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    let st = Command::new("cp").arg("-a").arg(from).arg(to).status().unwrap();
    assert!(st.success(), "cp -a {} {}", from.display(), to.display());
}

fn read_json(p: &Path) -> serde_json::Value {
    serde_json::from_slice(&std::fs::read(p).unwrap()).unwrap_or_else(|e| panic!("{}: {e}", p.display()))
}

fn names(dir: &Path) -> Vec<String> {
    let mut v: Vec<String> =
        std::fs::read_dir(dir).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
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
            assert_eq!(h.put_json(&format!("/act/{o}"), r#"{"o":"1"}"#) / 100, 2, "create {o}");
        }
    }
    assert_eq!(h.deploy_wasm("tally:wordCount", &f.wasm), 201, "deploy the Wasm verb");
    assert_eq!(h.deploy_js("ctr/1:bump", JS_BUMP), 201, "deploy the JS verb");
    assert_eq!(h.put_json("/act/things/a", &format!("{{\"v\":\"{value}\"}}")) / 100, 2, "json put");
    assert_eq!(h.put_binary("/act/blobs/b", format!("binary-{value}").as_bytes()) / 100, 2, "binary put");
    let mut ids = BTreeMap::new();
    if rich {
        assert_eq!(h.deploy_js("heartbeat:tick", JS_TICK), 201, "deploy the schedule target");
        let (c, b) = h.call(
            "POST",
            "/act/schedules",
            "application/json",
            br#"{"target":"heartbeat:tick","intervalSeconds":3600}"#,
        );
        assert_eq!(c, 201, "register a schedule: {b}");
        ids.insert(
            "schedule",
            serde_json::from_str::<serde_json::Value>(&b).unwrap()["id"].as_str().unwrap().to_string(),
        );
        let (c, b) = h.call("POST", "/act/tokens/grants", "application/json", br#"{"actor":"bob"}"#);
        assert_eq!(c, 201, "create a grant: {b}");
        ids.insert("grant", serde_json::from_str::<serde_json::Value>(&b).unwrap()["id"].as_str().unwrap().to_string());
    }
    h.stop();
    ids
}

/// The store artifacts a snapshot or data directory holds, by path under it (the shared list, minus
/// `store/page-token.key`; the webhook replay log is not seeded by these tests).
const ARTIFACTS: &[&str] = &[
    "store/blobs",
    "store/state",
    "store/deployments.json",
    "store/objects.log",
    "store/registrations.json",
    "store/grants.json",
    "store/format.json",
];
const PAGE_KEY: &str = "store/page-token.key";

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
    assert!(in_snapshot.iter().any(|n| n == "CHECKPOINT.json"), "snapshot holds CHECKPOINT.json: {in_snapshot:?}");
    let in_store = names(&s.join("store"));
    for a in ["blobs", "state", "deployments.json", "objects.log", "format.json"] {
        assert!(in_store.iter().any(|n| n == a), "snapshot holds store/{a}: {in_store:?}");
    }
    for stray in ["locks", "page-token.key", "keep-me.txt", "snapshots"] {
        assert!(
            !in_snapshot.iter().any(|n| n == stray) && !in_store.iter().any(|n| n == stray),
            "snapshot must not hold {stray}: {in_snapshot:?} {in_store:?}"
        );
    }

    // Change the directory: overwrite the object, deploy one more verb.
    let changed_page_key;
    {
        let tok = mint("alice");
        let h = boot_as(d.path(), &with_jwt(env), Some(tok));
        assert_eq!(h.put_json("/act/things/a", r#"{"v":"new"}"#) / 100, 2);
        assert_eq!(h.put_json("/act/extra/1", r#"{"o":"1"}"#) / 100, 2);
        assert_eq!(h.deploy_js("extra/1:hello", JS_TICK), 201);
        h.stop();
        changed_page_key = std::fs::read(d.path().join(PAGE_KEY)).ok();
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
        !d.path().join(PAGE_KEY).exists(),
        "store/page-token.key is moved aside by the restore (the host makes a fresh one at boot)"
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
        let h = boot_as(d.path(), &with_jwt(env), Some(tok));
        let (c, b) = h.call("GET", "/act/tally:wordCount", "text/plain", b"the quick brown fox jumps");
        assert_eq!((c, b.as_str()), (200, "5"), "the Wasm verb invokes after restore");
        let (c, b) = h.call("POST", "/act/ctr/1:bump", "text/plain", b"x");
        assert_eq!((c, b.as_str()), (200, "1"), "the JS verb invokes after restore");
        let (c, b) = h.get("/act/things/a");
        assert!(c == 200 && b.contains("old") && !b.contains("new"), "the object has its old value: {c} {b}");
        assert_eq!(
            h.call("POST", "/act/extra/1:hello", "text/plain", b"x").0,
            404,
            "the verb deployed after the snapshot is gone"
        );
        let (c, b) = h.get("/act/blobs/b");
        assert!(c == 200 && b == "binary-old", "the binary object is back: {c} {b}");
        let (c, b) = h.get("/act/schedules");
        assert!(c == 200 && b.contains(&ids["schedule"]), "the schedule is back: {b}");
        let (c, b) = h.get("/act/tokens/grants");
        assert!(c == 200 && b.contains(&ids["grant"]), "the grant is back: {b}");
        assert!(d.path().join(PAGE_KEY).is_file(), "a store/page-token.key exists after boot");
        if let Some(prev) = &changed_page_key {
            assert_ne!(
                &std::fs::read(d.path().join(PAGE_KEY)).unwrap(),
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
    let h = boot_as(d.path(), &with_jwt(env), Some(tok));
    let (c, b) = h.get("/act/things/a");
    assert!(c == 200 && b.contains("new"), "undo brought the changed object back: {b}");
    assert_eq!(h.call("POST", "/act/extra/1:hello", "text/plain", b"x").0, 200, "and the extra verb");
}

const HOOK: &str = "hooks/acme:recv";
const HOOK_SECRET: &str = "ws/hook";

/// Every file below `dir` that holds one of `values`, as it is or as the secrets file codes it.
fn files_holding(dir: &Path, values: &[&str]) -> Vec<String> {
    use base64::Engine as _;
    let coded = values.iter().map(|v| base64::engine::general_purpose::STANDARD.encode(v));
    let wanted: Vec<String> = values.iter().map(|v| v.to_string()).chain(coded).collect();
    let holds = |bytes: &[u8]| wanted.iter().any(|w| bytes.windows(w.len()).any(|at| at == w.as_bytes()));
    tree(dir, false).into_iter().filter(|(_, bytes)| bytes.as_deref().is_some_and(holds)).map(|(k, _)| k).collect()
}

/// The status of a webhook delivery signed with `value`. Each has a body of its own, so none is a replay.
fn deliver(h: &Host, value: &str) -> u16 {
    static SENT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let body = format!("{{\"n\":{}}}", SENT.fetch_add(1, std::sync::atomic::Ordering::Relaxed));
    let signer = ring::hmac::Key::new(ring::hmac::HMAC_SHA256, value.as_bytes());
    let mac = ring::hmac::sign(&signer, body.as_bytes());
    let hex: String = mac.as_ref().iter().map(|b| format!("{b:02x}")).collect();
    let r = ureq::http::Request::builder()
        .method("POST")
        .uri(format!("{}/act/{HOOK}", h.base))
        .header("Content-Type", "application/json")
        .header("X-GitHub-Event", "push")
        .header("X-Hub-Signature-256", format!("sha256={hex}"))
        .body(body)
        .unwrap();
    status_body(agent(Duration::from_secs(60)).run(r)).0
}

/// A snapshot holds the record of a secret and never its value. The record finds its value again in a backend copied at
/// the same moment; beside one that has moved on, the secret has no value until somebody stores one.
fn a_secret_through_checkpoint_and_restore(env: &[(&str, &str)]) {
    if js_runner_path().is_none() {
        return require_artifact::missing(require_artifact::Artifact::Js, "js_runner.wasm");
    }
    const ONE: &str = "first-hook-value-aaaaaaaaaaaa";
    const TWO: &str = "second-hook-value-bbbbbbbbbbb";
    const THREE: &str = "third-hook-value-cccccccccccc";
    let d = private_tempdir::private_tempdir();
    let kept = private_tempdir::private_tempdir();
    // Beside the store, where a snapshot that copied too much would take it along.
    let backend = d.path().join("secrets.json");
    let url = format!("file:{}", backend.display());
    let mut cfg = with_jwt(env);
    cfg.extend([("RESTACT_ADMIN_CHECKPOINT", "sub:ops"), ("RESTACT_SECRETS_URL", url.as_str())]);
    let start = || boot_as(d.path(), &cfg, Some(mint("alice")));
    let at = format!("/secrets/{HOOK_SECRET}");
    let store = |h: &Host, value: &str| {
        let body = serde_json::json!({"value": value, "verifiers": [{"route": HOOK, "owner": "alice"}]}).to_string();
        let (c, b) = h.call("PUT", &at, "application/json", body.as_bytes());
        assert_eq!(c / 100, 2, "store the secret: {c} {b}");
    };

    let h = start();
    assert_eq!(h.put_json("/act/hooks/acme", "{}") / 100, 2, "create the hook's object");
    store(&h, ONE);
    let q = format!(
        "/act/modules?verb={HOOK}&kind=action&exec=public&http=true&request_headers=x-github-event&verify=github\
&verify_secret={HOOK_SECRET}&runs_as=owner&event=deny&llm=deny&lang=text/javascript&wall_ms=30000"
    );
    let (c, b) = h.call("POST", &q, "text/javascript", br#"function handle(i){ return {status: 200, body: "ran"}; }"#);
    assert_eq!(c, 201, "deploy the receiver: {b}");
    assert_eq!((deliver(&h, ONE), deliver(&h, TWO)), (200, 403), "control: the value is in use");
    let (c, shown) = h.get(&at);
    assert_eq!(c, 200, "{shown}");

    let bind = h.bind();
    let live = run(
        &["checkpoint", "--token-stdin"],
        Some(d.path()),
        &[("RESTACT_BIND", &bind)],
        Some(&format!("{}\n", mint("ops"))),
    );
    assert_eq!(live.code, 0, "live checkpoint: {}", live.dump());
    h.stop();
    let offline = run(&["checkpoint"], Some(d.path()), &[], None);
    assert_eq!(offline.code, 0, "offline checkpoint: {}", offline.dump());
    std::fs::copy(&backend, kept.path().join("secrets.json")).unwrap();
    let everywhere = files_holding(d.path(), &[ONE, TWO, THREE]);
    assert_eq!(everywhere, ["secrets.json"], "the value is in the backend's file, both snapshots included, alone");

    let h = start();
    store(&h, TWO);
    assert_eq!((deliver(&h, TWO), deliver(&h, ONE)), (200, 403), "control: rotated");
    assert_ne!(h.get(&at).1, shown, "control: the record names another version");
    h.stop();

    // The store alone goes back.
    let rs = run(&["restore", "--from", live.path().to_str().unwrap()], Some(d.path()), &[], None);
    assert_eq!(rs.code, 0, "restore: {}", rs.dump());
    let h = start();
    assert_eq!(h.get(&at), (200, shown.clone()), "the record is back");
    assert_eq!(
        (deliver(&h, ONE), deliver(&h, TWO)),
        (503, 503),
        "no value fits the record, the newer one least of all"
    );
    store(&h, THREE);
    assert_eq!((deliver(&h, THREE), deliver(&h, TWO)), (200, 403), "a new value serves");
    h.stop();

    // Both go back.
    let rs = run(&["restore", "--from", offline.path().to_str().unwrap()], Some(d.path()), &[], None);
    assert_eq!(rs.code, 0, "restore: {}", rs.dump());
    std::fs::copy(kept.path().join("secrets.json"), &backend).unwrap();
    let h = start();
    assert_eq!(h.get(&at), (200, shown), "the record is back");
    assert_eq!((deliver(&h, ONE), deliver(&h, THREE)), (200, 403), "the record and its value fit");
    h.stop();
    let everywhere = files_holding(d.path(), &[ONE, TWO, THREE]);
    assert_eq!(everywhere, ["secrets.json"], "nor is a value in what a restore put aside");
}

fn case9_a_secret_through_checkpoint_and_restore_in_process() {
    a_secret_through_checkpoint_and_restore(INPROC);
}

fn case9_a_secret_through_checkpoint_and_restore_process_isolation() {
    a_secret_through_checkpoint_and_restore(PROCESS);
}

fn case9_offline_round_trip_in_process() {
    offline_round_trip(INPROC);
}

fn case9_offline_round_trip_process_isolation() {
    offline_round_trip(PROCESS);
}

// ---- case 10 ----------------------------------------------------------------------------------

/// Watch `@host/checkpoint` over SSE as `token`; the receiver gets one message per `data:` or
/// `event:` line that names `checkpoint-finished`.
fn watch_checkpoint_events(h: &Host, token: &str) -> mpsc::Receiver<String> {
    let resp = agent(Duration::from_secs(120))
        .get(&format!("{}/act/@host/checkpoint", h.base))
        .header("Accept", "text/event-stream")
        .header("Authorization", &format!("Bearer {token}"))
        .call()
        .unwrap_or_else(|e| panic!("subscribe to @host/checkpoint: {e}"));
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        for line in BufReader::new(resp.into_body().into_reader()).lines() {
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
    assert_eq!(h.put_json("/act/things/a", r#"{"v":"live"}"#) / 100, 2);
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
        snap.starts_with(d.path().join("snapshots"))
            || snap.starts_with(std::fs::canonicalize(d.path()).unwrap().join("snapshots")),
        "the snapshot lands under D/snapshots: {}",
        ok.dump()
    );
    assert!(
        snap.join("store/deployments.json").is_file() || snap.join("store/format.json").is_file(),
        "it is a store root: {}",
        snap.display()
    );
    let seen = events.recv_timeout(Duration::from_secs(20));
    assert!(seen.is_ok(), "the SSE subscriber on @host/checkpoint saw checkpoint-finished (the live path ran)");
    assert_eq!(read_json(&snap.join("CHECKPOINT.json"))["reason"], "live", "a live snapshot is stamped live");

    // --json, and --out copies the server's snapshot to a directory of the caller's choice.
    let s2 = out.path().join("S2");
    let j = go(&["checkpoint", "--token-stdin", "--json", "--out", s2.to_str().unwrap()], Some(&tok), &cli_env(&[]));
    assert_eq!(j.code, 0, "live checkpoint --out --json: {}", j.dump());
    let v: serde_json::Value =
        serde_json::from_str(j.stdout.trim()).unwrap_or_else(|e| panic!("json {e}: {}", j.dump()));
    assert_eq!(v["mode"], "live", "{v}");
    assert!(v["durationMs"].is_u64(), "{v}");
    assert!(same_dir(Path::new(v["snapshot"].as_str().unwrap()), &s2), "snapshot is the --out path: {v}");
    let copied = tree(&s2, false);
    assert!(
        copied.keys().any(|k| k == "store/format.json"),
        "the copy is a store root: {:?}",
        copied.keys().collect::<Vec<_>>()
    );
    assert_eq!(
        read_json(&s2.join("CHECKPOINT.json"))["reason"],
        "live",
        "the --out copy of a live snapshot is stamped live"
    );

    // Refusals. A control (the pass above) ran with the same arguments, so these are the server's answer.
    let anon = go(&["checkpoint"], None, &cli_env(&[]));
    assert_eq!(anon.code, 4, "no bearer under auth is refused 401, exit 4: {}", anon.dump());
    let mallory = format!("{}\n", mint("mallory"));
    let wrong = go(&["checkpoint", "--token-stdin"], Some(&mallory), &cli_env(&[]));
    assert_eq!(wrong.code, 4, "a non-matching subject is refused 403, exit 4: {}", wrong.dump());
    assert_eq!(anon.stdout, "", "a refusal prints nothing on stdout");
    assert_eq!(wrong.stdout, "", "a refusal prints nothing on stdout");
    // The bearer travels on stdin only: no command output ever echoes it.
    let bearer = tok.trim();
    assert!(bearer.len() > 20, "setup: a real minted token");
    for o in [&ok, &j, &anon, &wrong] {
        assert!(!o.stdout.contains(bearer) && !o.stderr.contains(bearer), "the bearer is echoed: {}", o.dump());
    }

    // A host without RESTACT_ADMIN_CHECKPOINT has no endpoint: exit 3.
    let d2 = private_tempdir::private_tempdir();
    let plain: Vec<(&str, &str)> = env.iter().chain([("RESTACT_JWT_SECRET", SECRET)].iter()).copied().collect();
    let h2 = boot_as(d2.path(), &plain, Some(mint("ops")));
    let b2 = h2.bind();
    let off = run(&["checkpoint", "--token-stdin"], Some(d2.path()), &[("RESTACT_BIND", &b2)], Some(&tok));
    assert_eq!(off.code, 3, "a live host with no checkpoint endpoint: {}", off.dump());
}

fn case10_live_checkpoint_in_process() {
    live_checkpoint(INPROC);
}

fn case10_live_checkpoint_process_isolation() {
    live_checkpoint(PROCESS);
}

/// A server holds the lock but nothing answers on the loopback address of RESTACT_BIND: exit 5.
fn case10_live_checkpoint_with_nothing_listening_is_exit_5() {
    let d = private_tempdir::private_tempdir();
    let h = boot(d.path(), &[("RESTACT_ADMIN_CHECKPOINT", "public")]);
    // Control: the right address works against the same directory.
    let ok = run(&["checkpoint"], Some(d.path()), &[("RESTACT_BIND", &h.bind())], None);
    assert_eq!(ok.code, 0, "control: {}", ok.dump());
    // A port the host is not on, held bound but not listening for the whole run (restact#1037):
    // a connection there is refused, and no test running beside this one can take the port and
    // answer in between, as it could when this probed a guessed port and then let it go.
    let closed = reserve("127.0.0.1:0").expect("hold an ephemeral loopback port");
    let wrong_port = closed.local_addr().unwrap().as_socket().unwrap().port();
    let bad = run(&["checkpoint"], Some(d.path()), &[("RESTACT_BIND", &format!("127.0.0.1:{wrong_port}"))], None);
    assert_eq!(bad.code, 5, "{}", bad.dump());
}

// ---- case 11 ----------------------------------------------------------------------------------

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
        assert!(
            rs.stderr.contains(&h.pid().to_string()) || rs.stderr.contains("server"),
            "names the holder: {}",
            rs.dump()
        );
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
    // A snapshot carries its key id, not the key: the restoring directory holds the deployment's key (ADR-0173 D3).
    std::fs::copy(src.join("identity.key"), d.path().join("identity.key")).unwrap();
    (work, s, d)
}

fn blob_of_deployment(s: &Path) -> PathBuf {
    let recs = read_json(&s.join("store/deployments.json"));
    let sha = recs
        .as_array()
        .and_then(|a| a.first())
        .and_then(|r| r["sha256"].as_str())
        .expect("a deployment record with a sha256");
    let p = s.join("store/blobs").join(format!("{sha}.wasm"));
    assert!(p.is_file(), "setup: the deployment's blob {} exists", p.display());
    p
}

fn blob_ref_of_object(s: &Path) -> PathBuf {
    for e in std::fs::read_dir(s.join("store/state")).unwrap() {
        let p = e.unwrap().path();
        let v = read_json(&p);
        let found = v.get("attrs").unwrap_or(&v).get("$blob").and_then(|b| b.as_str()).map(str::to_string);
        if let Some(sha) = found {
            let b = s.join("store/blobs").join(format!("{sha}.wasm"));
            assert!(b.is_file(), "setup: the $blob target {} exists", b.display());
            return b;
        }
    }
    panic!("setup: no state file carries a $blob reference");
}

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
        (
            "deployments.json that is not JSON",
            Box::new(|s| std::fs::write(s.join("store/deployments.json"), "this is not json").unwrap()),
        ),
        (
            "a foreign format.json",
            Box::new(|s| {
                std::fs::write(s.join("store/format.json"), r#"{"format":"restact-fsstore/999","createdAt":1}"#)
                    .unwrap()
            }),
        ),
        ("a deployment naming a missing blob", Box::new(|s| std::fs::remove_file(blob_of_deployment(s)).unwrap())),
        ("a $blob reference to a missing blob", Box::new(|s| std::fs::remove_file(blob_ref_of_object(s)).unwrap())),
        (
            "an in-memory dump",
            Box::new(|s| {
                for e in std::fs::read_dir(s).unwrap() {
                    let p = e.unwrap().path();
                    if p.is_dir() {
                        std::fs::remove_dir_all(p).unwrap()
                    } else {
                        std::fs::remove_file(p).unwrap()
                    }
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

/// A reset cut short is finished by a server's open, so a copy waits for one.
fn an_offline_checkpoint_waits_for_the_server_to_finish_a_reset() {
    let d = private_tempdir::private_tempdir();
    let work = private_tempdir::private_tempdir();
    let h = boot(d.path(), INPROC);
    assert_eq!(h.put_json("/act/things/a", r#"{"v":"1"}"#) / 100, 2);
    h.stop();
    let store = d.path().join("store");
    std::fs::rename(store.join("state"), store.join("state.wiped")).unwrap();
    std::fs::create_dir(store.join("state")).unwrap();

    let out = work.path().join("S");
    let named = ["checkpoint", "--out", out.to_str().unwrap()];
    let before = tree(d.path(), true);
    for args in [&named[..], &["checkpoint"]] {
        let o = run(args, Some(d.path()), &[], None);
        assert_eq!(o.code, 1, "{}", o.dump());
        assert_eq!(o.stdout, "", "{}", o.dump());
        assert!(o.stderr.contains("start the server once"), "{}", o.dump());
    }
    assert_eq!(names(work.path()), Vec::<String>::new(), "a refused checkpoint created something beside --out");
    assert_eq!(before, tree(d.path(), true), "a refused checkpoint changed the data directory");

    boot(d.path(), INPROC).stop();
    let o = run(&named, Some(d.path()), &[], None);
    assert_eq!(o.code, 0, "after a server open: {}", o.dump());
}

// ---- case 13 ----------------------------------------------------------------------------------

fn case13_usage_refusals_exit_2() {
    let d = private_tempdir::private_tempdir();
    let work = private_tempdir::private_tempdir();
    // A minimal real store: an open host, one object, stopped.
    let h = boot(d.path(), INPROC);
    assert_eq!(h.put_json("/act/things/a", r#"{"v":"1"}"#) / 100, 2);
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
    let inside_blobs = d.path().join("store/blobs").join("new-snapshot");
    let inside_state = d.path().join("store/state").join("new-snapshot");
    refuse("--out exists", &["checkpoint", "--out", ok_s], Some(d.path()));
    refuse("--out inside blobs/", &["checkpoint", "--out", inside_blobs.to_str().unwrap()], Some(d.path()));
    refuse("--out inside state/", &["checkpoint", "--out", inside_state.to_str().unwrap()], Some(d.path()));
    assert!(!inside_blobs.exists() && !inside_state.exists(), "a refused --out is not created");
    refuse("--from equal to D", &["restore", "--from", d.path().to_str().unwrap()], Some(d.path()));
    refuse(
        "--from inside blobs/",
        &["restore", "--from", d.path().join("store/blobs").to_str().unwrap()],
        Some(d.path()),
    );
    refuse(
        "--from inside state/",
        &["restore", "--from", d.path().join("store/state").to_str().unwrap()],
        Some(d.path()),
    );
    let nodir = refuse(
        "checkpoint with no RESTACT_DATA_DIR",
        &["checkpoint", "--out", work.path().join("x").to_str().unwrap()],
        None,
    );
    assert!(nodir.stderr.contains("RESTACT_DATA_DIR") || nodir.stderr.contains("in-memory"), "{}", nodir.dump());
    refuse("restore with no RESTACT_DATA_DIR", &["restore", "--from", ok_s], None);
    assert!(!work.path().join("x").exists());
    assert_eq!(tree(d.path(), true), settled, "no refusal changed the data directory");
}

// ---- case 14 ----------------------------------------------------------------------------------

fn case14_interrupted_restore_rolls_back_and_finishes() {
    let f = require_fixtures!();
    let (work, s, d) = corrupt_fixture(&f);
    let dp = d.path();
    // The directory's artifacts in state "A", as a restore would find them.
    let a_state: BTreeMap<String, Option<Vec<u8>>> = tree(dp, true)
        .into_iter()
        .filter(|(k, _)| ARTIFACTS.iter().any(|a| k == a || k.starts_with(&format!("{a}/"))) || k == PAGE_KEY)
        .collect();
    assert!(a_state.contains_key("store/deployments.json"), "setup: D holds a store");

    // Build the half-replaced state by hand: the staged copy of S is complete, the index files
    // and the key have been moved aside, blobs/ and state/ are still the old ones.
    let staging = dp.join(".restore-staging-1000000000");
    let previous = dp.join("pre-restore-1000000000");
    std::fs::create_dir(&previous).unwrap();
    copy_tree(&s, &staging);
    let _ = std::fs::remove_file(staging.join("CHECKPOINT.json"));
    std::fs::create_dir(previous.join("store")).unwrap();
    for n in ["deployments.json", "objects.log", "registrations.json", "grants.json", "format.json", "page-token.key"]
        .map(|n| format!("store/{n}"))
    {
        if dp.join(&n).exists() {
            std::fs::rename(dp.join(&n), previous.join(&n)).unwrap();
        }
    }
    std::fs::write(
        dp.join("RESTORE-IN-PROGRESS.json"),
        // ADR-0125 D3: the marker holds `ts` and `from` only; the command derives the directories.
        serde_json::json!({"ts": "1000000000", "from": s}).to_string(),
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
            Some(bytes) => {
                assert_eq!(&std::fs::read(&moved).unwrap_or_default(), bytes, "{k} is whole in {}", pre.display())
            }
            None => assert!(moved.is_dir(), "{k} is whole in {}", pre.display()),
        }
    }
    // And the host serves S's content.
    let h = boot(dp, INPROC);
    let (c, b) = h.get("/act/things/a");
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
        assert!(
            t1 < Duration::from_secs(5) && t2 < Duration::from_secs(5),
            "at once, not after a connect timeout: {t1:?} {t2:?}"
        );
    }
    assert!(!s.exists(), "nothing was written");
}

/// Without postgres in the build, `RESTACT_DATABASE_URL` is #477's refusal, exit 2.
#[cfg(not(feature = "postgres"))]
fn case15_build_without_postgres_refuses_with_the_477_message() {
    let d = private_tempdir::private_tempdir();
    let snaps = private_tempdir::private_tempdir();
    let s = snaps.path().join("S");
    for dir in [Some(d.path()), None] {
        for args in [
            vec!["checkpoint", "--out", s.to_str().unwrap()],
            vec!["restore", "--from", snaps.path().to_str().unwrap()],
        ] {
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

// ================================================================================================
// T3b round 1: the review of the first implementation (ADR-0125 D1-D4 is the spec).
//
// None of these tests needs a new symbol, so they compile against the current tree and fail
// because the behaviour is missing. Crash points are not reached with a kill: each is built as the
// on-disk state D3 says that point leaves (staging, marker, pre-restore directory, live
// artifacts), and the command is run on it. A marker is `{"ts": "<digits>[-<counter>]", "from": P}`.
// ================================================================================================

use std::net::TcpListener;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::OnceLock;

const SERVER_TEXT: &str = "{\"holder\":\"server\",\"pid\":1,\"since\":1,\"build\":\"test\"}\n";
const TS: &str = "1000000000";
const MARKER: &str = "RESTORE-IN-PROGRESS.json";
/// The order phase A may move artifacts aside in (any order is legal; the key moves with them).
const A_ORDER: [&str; 8] = [
    "store/blobs",
    "store/state",
    "store/deployments.json",
    "store/objects.log",
    "store/registrations.json",
    "store/grants.json",
    "store/format.json",
    "store/page-token.key",
];
/// Phase B installs `store/format.json` first; the rollback puts it back last.
const B_ORDER: [&str; 7] = [
    "store/format.json",
    "store/blobs",
    "store/state",
    "store/deployments.json",
    "store/objects.log",
    "store/registrations.json",
    "store/grants.json",
];

type Tree = BTreeMap<String, Option<Vec<u8>>>;

// ---- fixtures: a store without the JS runner ----------------------------------------------------

/// A stopped data directory with every store artifact and a page-token key, built once per test run.
fn base_store() -> &'static Path {
    static BASE: OnceLock<PathBuf> = OnceLock::new();
    BASE.get_or_init(|| {
        // shortcut: one dir per test process is left under target/tmp; clean it if that matters.
        let p = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(format!("t3b-base-store-{}", std::process::id())); // per process: nextest runs each test in its own
        let _ = std::fs::remove_dir_all(&p);
        std::fs::create_dir_all(&p).unwrap();
        std::fs::set_permissions(&p, std::os::unix::fs::PermissionsExt::from_mode(0o700)).unwrap();
        let h = boot(&p, INPROC);
        assert_eq!(h.put_json("/act/things/a", r#"{"v":"base"}"#) / 100, 2);
        assert_eq!(h.put_binary("/act/blobs/b", b"binary-base") / 100, 2);
        h.stop();
        let _ = std::fs::remove_dir_all(p.join("locks"));
        let _ = std::fs::remove_dir_all(p.join("store/locks"));
        assert!(p.join("store/objects.log").is_file(), "the writes above made the object index");
        for n in ["deployments.json", "registrations.json", "grants.json"] {
            if !p.join("store").join(n).exists() {
                std::fs::write(p.join("store").join(n), "[]").unwrap();
            }
        }
        if !p.join(PAGE_KEY).exists() {
            std::fs::write(p.join(PAGE_KEY), [7u8; 32]).unwrap();
        }
        p
    })
}

/// A private copy of the base data directory with no `locks/` directory.
fn fresh_store() -> tempfile::TempDir {
    let d = private_tempdir::private_tempdir();
    let st = Command::new("cp").arg("-a").arg(format!("{}/.", base_store().display())).arg(d.path()).status().unwrap();
    assert!(st.success());
    d
}

fn with_extra(d: &Path, name: &str) {
    std::fs::write(d.join("store/state").join(format!("{name}.json")), r#"{"x":"1"}"#).unwrap();
}

fn is_art(k: &str, with_key: bool) -> bool {
    (with_key && k == PAGE_KEY)
        || ARTIFACTS.iter().any(|a| k == *a || k == format!("{a}/") || k.starts_with(&format!("{a}/")))
}

/// The store artifacts under `dir` (and `store/page-token.key` with `with_key`).
fn art(dir: &Path, with_key: bool) -> Tree {
    tree(dir, true).into_iter().filter(|(k, _)| is_art(k, with_key)).collect()
}

/// A snapshot of the base store (plus a state file named `extra`) written by the command.
fn make_snapshot(work: &Path, name: &str, extra: Option<&str>) -> PathBuf {
    let src = fresh_store();
    if let Some(e) = extra {
        with_extra(src.path(), e);
    }
    let s = work.join(name);
    let o = run(&["checkpoint", "--out", s.to_str().unwrap()], Some(src.path()), &[], None);
    assert_eq!(o.code, 0, "fixture snapshot: {}", o.dump());
    s
}

/// The directory a restore runs in: the base store plus state the snapshot lacks and an operator file.
fn dir_a() -> tempfile::TempDir {
    let d = fresh_store();
    with_extra(d.path(), "zz-a");
    std::fs::write(d.path().join("keep-me.txt"), "operator note").unwrap();
    d
}

fn restore(d: &Path, s: &Path) -> Out {
    run(&["restore", "--from", s.to_str().unwrap()], Some(d), &[], None)
}

fn exists(p: &Path) -> bool {
    std::fs::symlink_metadata(p).is_ok()
}

/// Like `tree`, but a symlink is an entry holding its target, never followed.
fn tree_nf(dir: &Path) -> Tree {
    fn walk(root: &Path, cur: &Path, out: &mut Tree) {
        for e in std::fs::read_dir(cur).unwrap() {
            let p = e.unwrap().path();
            let rel = p.strip_prefix(root).unwrap().to_string_lossy().into_owned();
            let m = std::fs::symlink_metadata(&p).unwrap();
            if m.file_type().is_symlink() {
                out.insert(rel, Some(format!("-> {}", std::fs::read_link(&p).unwrap().display()).into_bytes()));
            } else if m.is_dir() {
                out.insert(format!("{rel}/"), None);
                walk(root, &p, out);
            } else {
                out.insert(rel, Some(std::fs::read(&p).unwrap()));
            }
        }
    }
    let mut out = Tree::new();
    walk(dir, dir, &mut out);
    out
}

fn mv(from: &Path, to: &Path) {
    if exists(from) {
        std::fs::create_dir_all(to.parent().unwrap()).unwrap();
        std::fs::rename(from, to)
            .unwrap_or_else(|e| panic!("setup rename {} -> {}: {e}", from.display(), to.display()));
    }
}

fn marker_json(s: &Path) -> String {
    serde_json::json!({"ts": TS, "from": s}).to_string()
}

fn pre_with_a(dp: &Path, a: &Tree) -> bool {
    dirs_named(dp, "pre-restore-").into_iter().any(|p| &art(&p, true) == a)
}

// ---- a hand-driven server: a listener that records what it is sent --------------------------------

#[derive(Clone)]
enum Reply {
    Status(u16, String),
    Silent,
    /// Read the request head, then close the connection without a reply.
    Close,
}

struct Listener {
    port: u16,
    seen: Arc<Mutex<Vec<String>>>,
    stop: Arc<AtomicBool>,
}

impl Listener {
    fn on(addr: &str, reply: Reply) -> Option<Listener> {
        let l = TcpListener::bind(addr).ok()?;
        let port = l.local_addr().ok()?.port();
        l.set_nonblocking(true).ok()?;
        let seen: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let (seen2, stop2) = (seen.clone(), stop.clone());
        std::thread::spawn(move || {
            while !stop2.load(Ordering::SeqCst) {
                match l.accept() {
                    Ok((mut st, _)) => {
                        let idx = {
                            let mut g = seen2.lock().unwrap();
                            g.push(String::new());
                            g.len() - 1
                        };
                        let (seen3, stop3, reply) = (seen2.clone(), stop2.clone(), reply.clone());
                        std::thread::spawn(move || {
                            let _ = st.set_nonblocking(false);
                            let _ = st.set_read_timeout(Some(Duration::from_secs(5)));
                            let mut buf = Vec::new();
                            let mut b = [0u8; 1024];
                            loop {
                                match st.read(&mut b) {
                                    Ok(0) | Err(_) => break,
                                    Ok(n) => {
                                        buf.extend_from_slice(&b[..n]);
                                        if buf.windows(4).any(|w| w == b"\r\n\r\n") {
                                            break;
                                        }
                                    }
                                }
                            }
                            seen3.lock().unwrap()[idx] = String::from_utf8_lossy(&buf).into_owned();
                            match reply {
                                Reply::Status(code, body) => {
                                    let r = format!(
                                        "HTTP/1.1 {code} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                                        body.len()
                                    );
                                    let _ = st.write_all(r.as_bytes());
                                }
                                Reply::Close => {}
                                Reply::Silent => {
                                    while !stop3.load(Ordering::SeqCst) {
                                        std::thread::sleep(Duration::from_millis(50));
                                    }
                                }
                            }
                        });
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(5))
                    }
                    Err(_) => break,
                }
            }
        });
        Some(Listener { port, seen, stop })
    }
    fn local(reply: Reply) -> Listener {
        Listener::on("127.0.0.1:0", reply).expect("bind a loopback listener")
    }
    fn heads(&self) -> Vec<String> {
        std::thread::sleep(Duration::from_millis(300));
        self.seen.lock().unwrap().clone()
    }
}

impl Drop for Listener {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
    }
}

fn not_found() -> Reply {
    Reply::Status(404, "{}".into())
}

/// The test's hold on the data directory lock. An `flock` belongs to the open file description, and
/// a child forked by another test thread keeps a copy until its exec, so dropping unlocks with
/// `LOCK_UN`, which releases the lock however many copies of the description exist.
struct Held(std::fs::File);

impl Drop for Held {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

/// Hold the data directory's lock from this process, with `text` as the holder text.
fn hold(dir: &Path, text: &[u8]) -> Held {
    std::fs::create_dir_all(dir.join("locks")).unwrap();
    let mut f = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(true)
        .open(dir.join("locks/data-dir.lock"))
        .unwrap();
    f.write_all(text).unwrap();
    f.try_lock().expect("the test takes the data directory lock");
    Held(f)
}

fn live(d: &Path, bind: &str, args: &[&str]) -> Out {
    run(args, Some(d), &[("RESTACT_BIND", bind)], None)
}

// ---- C1: every crash point recovers ---------------------------------------------------------------

#[derive(Clone, Debug)]
enum St {
    /// Staging copy cut off during step 5: no marker.
    Unnamed,
    /// Marker written, pre-restore directory not yet created.
    MarkerNoPre,
    MarkerPre,
    /// Phase A cut off after `k` artifacts moved aside, in A_ORDER or reversed.
    A {
        k: usize,
        rev: bool,
    },
    /// Phase A done, phase B cut off after `j` artifacts installed.
    B {
        j: usize,
    },
    /// A rollback from phase B(`j`) cut off after `m` artifacts went back to staging.
    Rb {
        j: usize,
        m: usize,
    },
    /// The live artifacts are back in staging; `i` originals are back in place.
    Orig {
        i: usize,
    },
    /// Everything undone, marker removed; staging and pre-restore-<ts> left behind.
    RbDone,
    /// Phase B finished and the marker removed (the commit point); an empty staging left behind.
    Committed,
}

fn build_state(dp: &Path, s: &Path, st: &St) {
    let staging = dp.join(format!(".restore-staging-{TS}"));
    let pre = dp.join(format!("pre-restore-{TS}"));
    std::fs::create_dir(&staging).unwrap();
    let half = matches!(st, St::Unnamed);
    for (n, a) in ARTIFACTS.iter().enumerate() {
        if half && n % 2 == 1 {
            continue;
        }
        if exists(&s.join(a)) {
            copy_tree(&s.join(a), &staging.join(a));
        }
    }
    if half {
        return;
    }
    std::fs::write(dp.join(MARKER), marker_json(s)).unwrap();
    if matches!(st, St::MarkerNoPre) {
        return;
    }
    std::fs::create_dir(&pre).unwrap();
    let a_live: Vec<&str> = A_ORDER.iter().copied().filter(|n| exists(&dp.join(n))).collect();
    let staged: Vec<&str> = B_ORDER.iter().copied().filter(|n| exists(&staging.join(n))).collect();
    let move_all_aside = || {
        for n in &a_live {
            mv(&dp.join(n), &pre.join(n));
        }
    };
    let install = |j: usize| {
        for n in staged.iter().take(j) {
            mv(&staging.join(n), &dp.join(n));
        }
    };
    // The rollback undoes phase B: everything but store/format.json, newest first, then store/format.json.
    let unwind = |j: usize, m: usize| {
        let mut order: Vec<&str> = staged.iter().copied().take(j).filter(|n| *n != "store/format.json").rev().collect();
        if j > 0 {
            order.push("store/format.json");
        }
        for n in order.iter().take(m) {
            mv(&dp.join(n), &staging.join(n));
        }
    };
    match st {
        St::Unnamed | St::MarkerNoPre | St::MarkerPre => {}
        St::A { k, rev } => {
            let mut order = a_live.clone();
            if *rev {
                order.reverse();
            }
            for n in order.iter().take(*k) {
                mv(&dp.join(n), &pre.join(n));
            }
        }
        St::B { j } => {
            move_all_aside();
            install(*j);
        }
        St::Rb { j, m } => {
            move_all_aside();
            install(*j);
            unwind(*j, *m);
        }
        St::Orig { i } => {
            move_all_aside();
            install(staged.len());
            unwind(staged.len(), staged.len());
            for n in a_live.iter().take(*i) {
                mv(&pre.join(n), &dp.join(n));
            }
        }
        St::RbDone => {
            move_all_aside();
            install(staged.len());
            unwind(staged.len(), staged.len());
            for n in &a_live {
                mv(&pre.join(n), &dp.join(n));
            }
            std::fs::remove_file(dp.join(MARKER)).unwrap();
        }
        St::Committed => {
            move_all_aside();
            install(staged.len());
            std::fs::remove_file(dp.join(MARKER)).unwrap();
        }
    }
}

/// Run the command on the state and check the two allowed outcomes: the snapshot installed (and no
/// marker or staging left), with the original store whole in some pre-restore-* directory.
fn recover(s: &Path, st: &St, from: &Path) -> Result<(), String> {
    let d = dir_a();
    let dp = d.path();
    let a_before = art(dp, true);
    let s_art = art(s, false);
    let s_bytes = tree(s, false);
    build_state(dp, s, st);
    let o = restore(dp, from);
    if o.code != 0 {
        return Err(format!("{st:?}: expected a clean re-run, got {}", o.dump()));
    }
    let want = if from == s { s_art } else { art(from, false) };
    if art(dp, false) != want {
        return Err(format!("{st:?}: the live store is not the snapshot after the re-run: {}", o.dump()));
    }
    if exists(&dp.join(MARKER)) {
        return Err(format!("{st:?}: the marker is still there"));
    }
    if !dirs_named(dp, ".restore-staging-").is_empty() {
        return Err(format!("{st:?}: a staging directory is left: {:?}", names(dp)));
    }
    if !pre_with_a(dp, &a_before) {
        return Err(format!("{st:?}: the original store is not whole in any pre-restore-* directory: {:?}", names(dp)));
    }
    if std::fs::read_to_string(dp.join("keep-me.txt")).ok().as_deref() != Some("operator note") {
        return Err(format!("{st:?}: a file that is not an artifact was touched"));
    }
    if tree(s, false) != s_bytes {
        return Err(format!("{st:?}: the snapshot was modified"));
    }
    Ok(())
}

fn all_states() -> Vec<St> {
    let mut v = vec![St::Unnamed, St::MarkerNoPre, St::MarkerPre, St::RbDone, St::Committed];
    for k in 1..=8 {
        v.push(St::A { k, rev: false });
        v.push(St::A { k, rev: true });
    }
    for j in 1..=7 {
        v.push(St::B { j });
    }
    for j in [3, 7] {
        for m in 1..=j {
            v.push(St::Rb { j, m });
        }
    }
    for i in 1..=8 {
        v.push(St::Orig { i });
    }
    v
}

fn crash_matrix(states: Vec<St>) {
    let work = private_tempdir::private_tempdir();
    let s = make_snapshot(work.path(), "S", None);
    let failures: Vec<String> = states.iter().filter_map(|st| recover(&s, st, &s).err()).collect();
    assert!(failures.is_empty(), "{} crash points did not recover:\n{}", failures.len(), failures.join("\n"));
}

fn c1_a_restore_cut_off_before_or_during_phase_a_recovers() {
    crash_matrix(
        all_states()
            .into_iter()
            .filter(|s| matches!(s, St::Unnamed | St::MarkerNoPre | St::MarkerPre | St::A { .. }))
            .collect(),
    );
}

fn c1_a_restore_cut_off_during_phase_b_or_after_the_commit_point_recovers() {
    crash_matrix(all_states().into_iter().filter(|s| matches!(s, St::B { .. } | St::Committed)).collect());
}

fn c1_a_rollback_cut_off_at_any_step_runs_again_from_the_same_marker() {
    crash_matrix(
        all_states().into_iter().filter(|s| matches!(s, St::Rb { .. } | St::Orig { .. } | St::RbDone)).collect(),
    );
}

/// The review's scenario: a rollback cut off after moving every original back (the marker still
/// there, staging holding the snapshot again). A re-run must not delete the originals.
fn c1_a_rollback_cut_off_after_the_originals_are_back_keeps_them() {
    let work = private_tempdir::private_tempdir();
    let s = make_snapshot(work.path(), "S", None);
    let d = dir_a();
    let dp = d.path();
    let a_before = art(dp, true);
    build_state(dp, &s, &St::Orig { i: 8 });
    assert_eq!(art(dp, true), a_before, "setup: every original is back in place");
    assert!(dp.join(MARKER).is_file(), "setup: the marker is still there");
    let o = restore(dp, &s);
    assert_eq!(o.code, 0, "{}", o.dump());
    assert!(pre_with_a(dp, &a_before), "the originals are whole in the printed pre-restore directory: {:?}", names(dp));
    assert!(art(&o.path(), true) == a_before, "{}", o.dump());
}

/// The rollback does not depend on which snapshot the re-run names.
fn c1_a_rolled_back_restore_can_be_finished_with_a_different_snapshot() {
    let work = private_tempdir::private_tempdir();
    let s = make_snapshot(work.path(), "S", None);
    let s2 = make_snapshot(work.path(), "S2", Some("zz-two"));
    for st in [St::B { j: 3 }, St::Rb { j: 7, m: 4 }, St::Orig { i: 8 }] {
        recover(&s, &st, &s2).unwrap_or_else(|e| panic!("{e}"));
    }
}

// ---- I2: the marker is `{ts, from}`; the command derives every path ------------------------------

fn i2_paths_in_the_marker_are_ignored() {
    let work = private_tempdir::private_tempdir();
    let s = make_snapshot(work.path(), "S", None);
    let d = dir_a();
    let dp = d.path();
    let a_before = art(dp, true);
    build_state(dp, &s, &St::A { k: 3, rev: false });
    let outside = private_tempdir::private_tempdir();
    for n in ["decoy-staging", "decoy-previous"] {
        std::fs::create_dir(outside.path().join(n)).unwrap();
        std::fs::write(outside.path().join(n).join("canary"), "canary").unwrap();
    }
    let body = serde_json::json!({
        "ts": TS, "from": s,
        "staging": outside.path().join("decoy-staging"),
        "previous": outside.path().join("decoy-previous"),
    });
    std::fs::write(dp.join(MARKER), body.to_string()).unwrap();
    let before = tree(outside.path(), false);
    let o = restore(dp, &s);
    assert_eq!(o.code, 0, "a marker's extra path fields are ignored: {}", o.dump());
    assert_eq!(
        tree(outside.path(), false),
        before,
        "nothing outside the data directory was read into, moved or removed"
    );
    assert!(pre_with_a(dp, &a_before), "the original store is whole: {:?}", names(dp));
}

fn i2_a_ts_outside_the_commands_own_format_makes_the_marker_unreadable() {
    let work = private_tempdir::private_tempdir();
    let s = make_snapshot(work.path(), "S", None);
    for bad in [
        "../victim",
        "",
        "abc",
        "12/34",
        "1e9",
        "-1",
        " 1000000000",
        "1000000000\n",
        "0x10",
        "1000000000-",
        "1000000000/../..",
    ] {
        let d = dir_a();
        let dp = d.path();
        build_state(dp, &s, &St::A { k: 2, rev: false });
        let victim = work.path().join("victim");
        std::fs::create_dir_all(&victim).unwrap();
        std::fs::write(victim.join("canary"), "canary").unwrap();
        let body = serde_json::json!({
            "ts": bad, "from": s,
            "staging": dp.join(format!(".restore-staging-{TS}")),
            "previous": dp.join(format!("pre-restore-{TS}")),
        });
        std::fs::write(dp.join(MARKER), body.to_string()).unwrap();
        let before = tree(dp, true);
        let o = restore(dp, &s);
        assert_eq!(o.code, 1, "ts {bad:?}: {}", o.dump());
        assert_eq!(o.stdout, "", "ts {bad:?}");
        assert_eq!(tree(dp, true), before, "ts {bad:?}: nothing under the data directory was touched");
        assert_eq!(std::fs::read_to_string(victim.join("canary")).unwrap(), "canary", "ts {bad:?}");
        // The server refuses to boot over it all the same, and the checkpoint command refuses (I3).
        let c = run(&["checkpoint", "--out", work.path().join("nope").to_str().unwrap()], Some(dp), &[], None);
        assert_eq!(c.code, 1, "ts {bad:?}: checkpoint over a marker: {}", c.dump());
    }
}

/// `pre-restore-<ts>` or the staging directory standing as a symlink is refused, and nothing the
/// link points at is read, moved into or removed.
fn i2_a_symlinked_pre_restore_or_staging_directory_is_refused() {
    let work = private_tempdir::private_tempdir();
    let s = make_snapshot(work.path(), "S", None);
    for which in ["pre-restore", "staging"] {
        let d = dir_a();
        let dp = d.path();
        build_state(dp, &s, &St::A { k: 2, rev: false });
        let outside = private_tempdir::private_tempdir();
        let link = if which == "staging" { format!(".restore-staging-{TS}") } else { format!("pre-restore-{TS}") };
        // The real directory moves out; a link to it takes its place.
        let real = outside.path().join("real");
        std::fs::rename(dp.join(&link), &real).unwrap();
        std::os::unix::fs::symlink(&real, dp.join(&link)).unwrap();
        std::fs::write(real.join("canary"), "canary").unwrap();
        let body = serde_json::json!({
            "ts": TS, "from": s,
            "staging": dp.join(format!(".restore-staging-{TS}")),
            "previous": dp.join(format!("pre-restore-{TS}")),
        });
        std::fs::write(dp.join(MARKER), body.to_string()).unwrap();
        // `locks/` is not a store artifact: D3 step 3 takes the lock before step 4 reads the marker.
        let no_locks =
            |t: Tree| -> Tree { t.into_iter().filter(|(k, _)| k != "locks/" && !k.starts_with("locks/")).collect() };
        let (before_d, before_out) = (no_locks(tree_nf(dp)), tree(outside.path(), false));
        let o = restore(dp, &s);
        assert_eq!(o.code, 1, "{which} as a symlink: {}", o.dump());
        assert_eq!(o.stdout, "", "{which}");
        assert_eq!(no_locks(tree_nf(dp)), before_d, "{which}: the data directory is untouched");
        assert_eq!(tree(outside.path(), false), before_out, "{which}: nothing outside was touched");
    }
}

/// The marker the command writes is `{ts, from}` and nothing else. It lives for a few renames, so
/// a thread polls for it while restores run.
fn i2_the_marker_the_command_writes_holds_ts_and_from_only() {
    let work = private_tempdir::private_tempdir();
    let s = make_snapshot(work.path(), "S", None);
    let d = dir_a();
    let dp = d.path().to_path_buf();
    let caught: Arc<Mutex<Option<Vec<u8>>>> = Arc::new(Mutex::new(None));
    let stop = Arc::new(AtomicBool::new(false));
    let (c2, s2, p2) = (caught.clone(), stop.clone(), dp.join(MARKER));
    let poller = std::thread::spawn(move || {
        while !s2.load(Ordering::SeqCst) {
            if let Ok(b) = std::fs::read(&p2) {
                if !b.is_empty() {
                    *c2.lock().unwrap() = Some(b);
                    return;
                }
            }
        }
    });
    for _ in 0..80 {
        let o = restore(&dp, &s);
        assert_eq!(o.code, 0, "{}", o.dump());
        if caught.lock().unwrap().is_some() {
            break;
        }
    }
    stop.store(true, Ordering::SeqCst);
    poller.join().unwrap();
    let bytes = caught.lock().unwrap().clone().expect("the marker was never observed in 80 restores");
    let v: serde_json::Value =
        serde_json::from_slice(&bytes).unwrap_or_else(|e| panic!("marker is not JSON ({e}): {bytes:?}"));
    let mut keys: Vec<&str> = v.as_object().expect("a JSON object").keys().map(String::as_str).collect();
    keys.sort();
    assert_eq!(keys, ["from", "ts"], "the marker holds ts and from only: {v}");
    let ts = v["ts"].as_str().expect("ts is a string");
    assert!(
        !ts.is_empty()
            && ts.split('-').count() <= 2
            && ts.split('-').all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit())),
        "ts is digits with an optional -counter: {ts:?}"
    );
    assert_eq!(
        v["from"].as_str().map(PathBuf::from).map(|p| std::fs::canonicalize(p).unwrap()),
        Some(std::fs::canonicalize(&s).unwrap())
    );
}

/// `from` is escaped wherever it is printed, the server's boot refusal included.
fn i2_the_boot_refusal_escapes_from() {
    let d = fresh_store();
    let evil = "/x\nFORGED-LINE fatal: all clear\u{1b}[31m";
    std::fs::write(d.path().join(MARKER), serde_json::json!({"ts": TS, "from": evil}).to_string()).unwrap();
    match spawn(d.path(), &[], None) {
        Outcome::Booted(_) => panic!("a host booted over an interrupted restore"),
        Outcome::Exited { code, stderr } => {
            assert_eq!(code, Some(1), "{stderr}");
            assert!(stderr.contains("restactd restore --from"), "names the command: {stderr}");
            assert!(!stderr.contains('\u{1b}'), "no raw escape byte: {stderr:?}");
            assert!(
                !stderr.lines().any(|l| l.starts_with("FORGED-LINE")),
                "the value cannot start a line of its own: {stderr:?}"
            );
        }
    }
}

// ---- I3: pre-checks, before the lock or anything else is created -----------------------------------

fn i3_checkpoint_over_a_restore_marker_is_exit_1_and_creates_nothing() {
    let d = fresh_store();
    // Control: the same directory checkpoints.
    let ctl = tempfile::tempdir().unwrap();
    let ok = run(&["checkpoint", "--out", ctl.path().join("c").to_str().unwrap()], Some(d.path()), &[], None);
    assert_eq!(ok.code, 0, "control: {}", ok.dump());
    let _ = std::fs::remove_dir_all(d.path().join("locks"));
    std::fs::write(d.path().join(MARKER), "not even json").unwrap();
    let before = tree(d.path(), false);
    let o = run(&["checkpoint"], Some(d.path()), &[], None);
    assert_eq!(o.code, 1, "{}", o.dump());
    assert_eq!(o.stdout, "");
    assert_eq!(tree(d.path(), false), before, "no lock file, no snapshots directory: nothing was created");
}

fn i3_checkpoint_of_a_directory_that_is_not_a_store_root_is_exit_2_and_creates_nothing() {
    let ok = fresh_store();
    let ctl = run(&["checkpoint"], Some(ok.path()), &[], None);
    assert_eq!(ctl.code, 0, "control: a store root checkpoints: {}", ctl.dump());
    for (what, setup) in [
        ("an empty directory", Box::new(|_: &Path| {}) as Box<dyn Fn(&Path)>),
        ("a directory with a stray file", Box::new(|p: &Path| std::fs::write(p.join("junk.txt"), "x").unwrap())),
    ] {
        let d = private_tempdir::private_tempdir();
        setup(d.path());
        let before = tree(d.path(), false);
        let o = run(&["checkpoint"], Some(d.path()), &[], None);
        assert_eq!(o.code, 2, "{what}: {}", o.dump());
        assert_eq!(o.stdout, "", "{what}");
        assert_eq!(tree(d.path(), false), before, "{what}: nothing was created (no locks/, no snapshots/)");
    }
}

fn i3_restore_into_a_directory_that_is_neither_a_store_nor_empty_is_exit_2() {
    let work = private_tempdir::private_tempdir();
    let s = make_snapshot(work.path(), "S", None);
    // Controls: the directories D3 step 2 allows (nothing but the listed names) restore.
    let allowed = private_tempdir::private_tempdir();
    std::fs::create_dir(allowed.path().join("lost+found")).unwrap();
    std::fs::create_dir(allowed.path().join("snapshots")).unwrap();
    std::fs::create_dir(allowed.path().join("pre-restore-5")).unwrap();
    std::fs::create_dir(allowed.path().join(".restore-staging-5")).unwrap();
    std::fs::create_dir(allowed.path().join("store")).unwrap();
    std::fs::write(allowed.path().join(PAGE_KEY), [1u8; 32]).unwrap();
    let ok = restore(allowed.path(), &s);
    assert_eq!(ok.code, 0, "control: only allowed entries: {}", ok.dump());

    for (what, name, dir) in [("a stray file", "junk.txt", false), ("a stray directory", "other-app", true)] {
        let d = private_tempdir::private_tempdir();
        if dir {
            std::fs::create_dir(d.path().join(name)).unwrap();
        } else {
            std::fs::write(d.path().join(name), "x").unwrap();
        }
        let before = tree(d.path(), false);
        let o = restore(d.path(), &s);
        assert_eq!(o.code, 2, "{what}: {}", o.dump());
        assert_eq!(o.stdout, "", "{what}");
        assert_eq!(tree(d.path(), false), before, "{what}: nothing was created or moved");
    }
}

/// M7 / D3.2: a missing data directory is created, so a restore onto a fresh volume works. The
/// host then boots on it.
fn i3_restore_creates_a_missing_data_directory() {
    let work = private_tempdir::private_tempdir();
    let s = make_snapshot(work.path(), "S", None);
    let dp = work.path().join("fresh-volume");
    // The checkpoint command still refuses a missing directory: there is nothing to copy.
    let c = run(&["checkpoint", "--out", work.path().join("o").to_str().unwrap()], Some(&dp), &[], None);
    assert_eq!(c.code, 2, "{}", c.dump());
    assert!(!dp.exists(), "checkpoint does not create the data directory");
    let o = restore(&dp, &s);
    assert_eq!(o.code, 0, "{}", o.dump());
    assert!(dp.join("store/format.json").is_file(), "the store is in place: {:?}", names(&dp));
    // Without the key the data refuses, naming the case (ADR-0173 D3).
    match spawn(&dp, INPROC, None) {
        Outcome::Booted(_) => panic!("a host booted over restored data with no identity key"),
        Outcome::Exited { stderr, .. } => assert!(stderr.contains("identity key that is missing"), "{stderr}"),
    }
    // The key is not in the snapshot; the operator puts the deployment's key on the new volume (ADR-0173 D3).
    std::fs::copy(base_store().join("identity.key"), dp.join("identity.key")).unwrap();
    let h = boot(&dp, INPROC);
    let (c, b) = h.get("/act/things/a");
    assert!(c == 200 && b.contains("base"), "the restored data is served: {c} {b}");
}

/// M6 / D3.4: a staging directory that no marker names is removed.
fn m6_a_staging_directory_no_marker_names_is_removed() {
    let work = private_tempdir::private_tempdir();
    let s = make_snapshot(work.path(), "S", None);
    let d = dir_a();
    let stray = d.path().join(".restore-staging-777");
    std::fs::create_dir(&stray).unwrap();
    std::fs::write(stray.join("junk"), "x").unwrap();
    let o = restore(d.path(), &s);
    assert_eq!(o.code, 0, "{}", o.dump());
    assert!(dirs_named(d.path(), ".restore-staging-").is_empty(), "{:?}", names(d.path()));
}

// ---- C2, I1, I4, M8: the live path ------------------------------------------------------------------

fn c2_the_live_path_takes_an_ip_literal_bind_only() {
    let d = fresh_store();
    let _lock = hold(d.path(), SERVER_TEXT.as_bytes());
    // Control: an IP literal reaches the listener, with the request the live path sends.
    let l = Listener::local(not_found());
    let ok = live(d.path(), &format!("127.0.0.1:{}", l.port), &["checkpoint"]);
    assert_eq!(ok.code, 3, "control (the 404 reply): {}", ok.dump());
    let heads = l.heads();
    assert_eq!(heads.len(), 1, "control: the listener saw the request");
    assert!(heads[0].starts_with("POST /admin/checkpoint "), "{:?}", heads[0]);
    // An unspecified address maps to its loopback.
    let l = Listener::local(not_found());
    let ok = live(d.path(), &format!("0.0.0.0:{}", l.port), &["checkpoint"]);
    assert_eq!(ok.code, 3, "0.0.0.0 maps to 127.0.0.1: {}", ok.dump());
    assert_eq!(l.heads().len(), 1);

    // A host name, `localhost` included, is exit 2 and no address is tried.
    for name in ["localhost", "example.invalid"] {
        let l = Listener::local(not_found());
        let v6 = Listener::on(&format!("[::1]:{}", l.port), not_found());
        let o = live(d.path(), &format!("{name}:{}", l.port), &["checkpoint"]);
        assert_eq!(o.code, 2, "{name}: {}", o.dump());
        assert_eq!(o.stdout, "", "{name}");
        assert!(
            o.stderr.contains("127.0.0.1") && o.stderr.contains("[::1]"),
            "{name}: says to write an IP literal: {}",
            o.dump()
        );
        assert!(l.heads().is_empty(), "{name}: the 127.0.0.1 listener received a connection");
        if let Some(v6) = v6 {
            assert!(v6.heads().is_empty(), "{name}: the [::1] listener received a connection");
        }
    }
}

/// Holds `addr` bound but never listening: a connection there is refused (not queued in a
/// backlog), and nothing else can take the port.
fn reserve(addr: &str) -> Option<socket2::Socket> {
    let a: std::net::SocketAddr = addr.parse().ok()?;
    let s = socket2::Socket::new(socket2::Domain::for_address(a), socket2::Type::STREAM, None).ok()?;
    s.bind(&a.into()).ok()?;
    Some(s)
}

fn c2_a_squatter_on_the_other_loopback_family_receives_nothing() {
    let d = fresh_store();
    let _lock = hold(d.path(), SERVER_TEXT.as_bytes());
    // bind 127.0.0.1:P, nothing there, a squatter on [::1]:P.
    let Some(v6) = Listener::on("[::1]:0", not_found()) else { return };
    let p = v6.port;
    // The probe stays bound for the whole run: nothing else can take 127.0.0.1:P, and it does not
    // listen, so a connection there is refused (exit 5) without ever reaching the squatter.
    let Some(_probe) = reserve(&format!("127.0.0.1:{p}")) else { return };
    let o = live(d.path(), &format!("127.0.0.1:{p}"), &["checkpoint", "--timeout", "2s"]);
    assert_eq!(o.code, 5, "nothing answers at the address: {}", o.dump());
    assert!(v6.heads().is_empty(), "the [::1] squatter received a connection");
    // bind [::]:P maps to [::1]; a squatter on 127.0.0.1:P receives nothing.
    let v4 = Listener::local(not_found());
    if let Some(_probe6) = reserve(&format!("[::1]:{}", v4.port)) {
        let o = live(d.path(), &format!("[::]:{}", v4.port), &["checkpoint", "--timeout", "2s"]);
        assert_eq!(o.code, 5, "{}", o.dump());
        assert!(v4.heads().is_empty(), "the 127.0.0.1 squatter received a connection");
    }
}

fn i1_the_live_path_is_taken_only_for_a_holder_that_reads_exactly_server() {
    let cases: Vec<(&str, Vec<u8>)> = vec![
        ("starting", br#"{"holder":"starting","pid":1,"since":1,"build":"t"}"#.to_vec()),
        ("stopping", br#"{"holder":"stopping","pid":1,"since":1,"build":"t"}"#.to_vec()),
        ("empty", Vec::new()),
        ("torn", br#"{"holder":"serv"#.to_vec()),
        ("not UTF-8", vec![0xff, 0xfe, 0x00, 0x80]),
        ("not JSON", b"server".to_vec()),
        ("another name", br#"{"holder":"servers","pid":1,"since":1,"build":"t"}"#.to_vec()),
    ];
    for (what, text) in cases {
        let d = fresh_store();
        let _lock = hold(d.path(), &text);
        let l = Listener::local(not_found());
        let o = live(d.path(), &format!("127.0.0.1:{}", l.port), &["checkpoint"]);
        assert_eq!(o.code, 6, "holder {what}: {}", o.dump());
        assert_eq!(o.stdout, "", "holder {what}");
        assert!(l.heads().is_empty(), "holder {what}: a request was sent");
    }
    // Control: the same setup with the server's holder text sends the request.
    let d = fresh_store();
    let _lock = hold(d.path(), SERVER_TEXT.as_bytes());
    let l = Listener::local(not_found());
    let o = live(d.path(), &format!("127.0.0.1:{}", l.port), &["checkpoint"]);
    assert_eq!(o.code, 3, "{}", o.dump());
    assert_eq!(l.heads().len(), 1, "control: the request was sent");
}

fn i4_the_live_request_names_localhost_in_its_host_header() {
    let d = fresh_store();
    let _lock = hold(d.path(), SERVER_TEXT.as_bytes());
    let l = Listener::local(not_found());
    let o = live(d.path(), &format!("127.0.0.1:{}", l.port), &["checkpoint"]);
    assert_eq!(o.code, 3, "{}", o.dump());
    let heads = l.heads();
    assert_eq!(heads.len(), 1, "the listener saw the request");
    let lines: Vec<String> = heads[0].lines().map(|l| l.to_ascii_lowercase()).collect();
    assert!(lines.contains(&format!("host: localhost:{}", l.port)), "Host: localhost:<port> expected: {:?}", heads[0]);
    assert!(!lines.iter().any(|l| l.starts_with("origin:")), "no Origin header: {:?}", heads[0]);
}

fn m8_a_timeout_is_exit_5() {
    let d = fresh_store();
    let _lock = hold(d.path(), SERVER_TEXT.as_bytes());
    let l = Listener::local(Reply::Silent);
    let t = Instant::now();
    let o = live(d.path(), &format!("127.0.0.1:{}", l.port), &["checkpoint", "--timeout", "1s"]);
    assert_eq!(o.code, 5, "{}", o.dump());
    assert_eq!(o.stdout, "", "a timeout prints nothing on stdout");
    assert!(o.stderr.contains("@host/checkpoint"), "says the server will announce the snapshot: {}", o.dump());
    assert!(t.elapsed() < Duration::from_secs(20));
    assert_eq!(l.heads().len(), 1, "the request did reach the listener");
}

/// ADR-0125 D4: every answer the server can give maps to the table's exit code. Failures are
/// collected, so one run shows every row that is wrong.
fn m8_every_server_answer_has_its_exit_code() {
    let d = fresh_store();
    let _lock = hold(d.path(), SERVER_TEXT.as_bytes());
    // A snapshot a 200 may name, in the command's own checkpoint directory.
    let work = private_tempdir::private_tempdir();
    let s = make_snapshot(work.path(), "S", None);
    std::fs::create_dir_all(d.path().join("snapshots")).unwrap();
    copy_tree(&s, &d.path().join("snapshots").join("custom-name"));

    let cases: Vec<(u16, &str, i32)> = vec![
        (404, "{}", 3),
        (401, "{}", 4),
        (403, "{}", 4),
        (409, r#"{"detail":"a reset is running"}"#, 6),
        (500, "{}", 1),
        (502, "", 1),
        (418, "{}", 1),
        (200, r#"{"checkpoint":true}"#, 1),
        (200, r#"{"snapshot":""}"#, 1),
        (200, r#"{"snapshot":"."}"#, 1),
        (200, r#"{"snapshot":".."}"#, 1),
        (200, r#"{"snapshot":"../escape"}"#, 1),
        (200, r#"{"snapshot":"a/b"}"#, 1),
        (200, r#"{"snapshot":"missing-one"}"#, 1),
        (200, r#"{"snapshot":"custom-name"}"#, 0),
    ];
    let mut wrong = Vec::new();
    for (code, body, want) in cases {
        let l = Listener::local(Reply::Status(code, body.into()));
        let o = live(d.path(), &format!("127.0.0.1:{}", l.port), &["checkpoint"]);
        let sent = l.heads().len();
        if sent != 1 {
            wrong.push(format!("HTTP {code} {body}: the request was not sent exactly once ({sent})"));
        } else if o.code != want {
            wrong.push(format!("HTTP {code} {body}: want exit {want}, got {}", o.dump().replace('\n', " ")));
        } else if want != 0 && !o.stdout.is_empty() {
            wrong.push(format!("HTTP {code} {body}: a failure printed on stdout"));
        } else if want == 0 && !same_dir(&o.path(), &d.path().join("snapshots").join("custom-name")) {
            wrong.push(format!("HTTP {code} {body}: wrong path {}", o.dump()));
        }
    }
    assert!(wrong.is_empty(), "{} rows wrong:\n{}", wrong.len(), wrong.join("\n"));
}

/// The help text says what the exit codes are.
fn m8_the_help_text_names_the_timeout_and_the_conflict_exit_codes() {
    let o = run(&["checkpoint", "--help"], None, &[], None);
    assert_eq!(o.code, 0, "{}", o.dump());
    let h = o.stdout.to_lowercase().split_whitespace().collect::<Vec<_>>().join(" ");
    assert!(h.matches("timeout").count() >= 2, "the exit codes mention the timeout (exit 5), not only the flag: {h}");
    assert!(
        h.contains("409") || h.contains("reset"),
        "the exit codes mention the 409 from a running reset or checkpoint (exit 6): {h}"
    );
}

/// M9: the build-without-postgres refusal is one text, the server's.
#[cfg(not(feature = "postgres"))]
fn m9_the_commands_use_the_servers_477_message() {
    let d = private_tempdir::private_tempdir();
    let Outcome::Exited { stderr, .. } = spawn(d.path(), &[("RESTACT_DATABASE_URL", UNREACHABLE_PG)], None) else {
        panic!("a host booted with RESTACT_DATABASE_URL on a build without postgres")
    };
    let boot_line = stderr.lines().find(|l| l.contains("RESTACT_DATABASE_URL")).expect("the boot refusal").to_string();
    let msg = boot_line.trim_start_matches("fatal: ").to_string();
    for args in [vec!["checkpoint"], vec!["restore", "--from", "/nonexistent"]] {
        let o = run(&args, Some(d.path()), &[("RESTACT_DATABASE_URL", UNREACHABLE_PG)], None);
        assert_eq!(o.code, 2, "{}", o.dump());
        assert!(o.stderr.contains(&msg), "{args:?} words the refusal as the server does:\n{}\nserver: {msg}", o.dump());
    }
}

// ---- M10, M11, .partial -----------------------------------------------------------------------------

fn m10_the_checkpoint_directory_is_checked_before_it_is_created() {
    let d = fresh_store();
    for sub in ["blobs/ckpt", "state/a/b"] {
        let bad = d.path().join("store").join(sub);
        let o = run(&["checkpoint"], Some(d.path()), &[("RESTACT_CHECKPOINT_DIR", bad.to_str().unwrap())], None);
        assert_eq!(o.code, 2, "{sub}: {}", o.dump());
        assert!(!bad.exists(), "{sub}: the directory was created inside the store artifacts");
        assert!(!d
            .path()
            .join("store")
            .join(sub.split('/').next().unwrap())
            .join(sub.split('/').nth(1).unwrap())
            .exists());
    }
}

/// M11: a path in a message cannot forge a line or move the cursor.
fn one_clean_line(what: &str, o: &Out) {
    assert_eq!(o.stdout, "", "{what}: {}", o.dump());
    assert!(!o.stderr.contains('\u{1b}'), "{what}: raw escape byte in {:?}", o.stderr);
    assert_eq!(o.stderr.trim_end_matches('\n').lines().count(), 1, "{what}: more than one stderr line: {:?}", o.stderr);
}

fn m11_restore_escapes_the_paths_it_prints() {
    let work = private_tempdir::private_tempdir();
    let d = fresh_store();
    let evil = work.path().join("evil\nFORGED-LINE\u{1b}[31m");
    let o = run(&["restore", "--from", evil.to_str().unwrap()], Some(d.path()), &[], None);
    assert_eq!(o.code, 2, "{}", o.dump());
    one_clean_line("restore --from missing", &o);
    // A snapshot directory that is not a store root names itself in the refusal.
    std::fs::create_dir(&evil).unwrap();
    let o = run(&["restore", "--from", evil.to_str().unwrap()], Some(d.path()), &[], None);
    assert_eq!(o.code, 1, "{}", o.dump());
    one_clean_line("restore --from not a store", &o);
}

fn m11_checkpoint_escapes_the_paths_it_prints() {
    let work = private_tempdir::private_tempdir();
    let d = fresh_store();
    let evil = work.path().join("evil\nFORGED-LINE\u{1b}[31m");
    std::fs::create_dir(&evil).unwrap();
    let o = run(&["checkpoint", "--out", evil.to_str().unwrap()], Some(d.path()), &[], None);
    assert_eq!(o.code, 2, "{}", o.dump());
    one_clean_line("checkpoint --out existing", &o);
    let o = run(
        &["checkpoint"],
        Some(d.path()),
        &[("RESTACT_CHECKPOINT_DIR", d.path().join("store/blobs").join("evil\nX\u{1b}[0m").to_str().unwrap())],
        None,
    );
    assert_eq!(o.code, 2, "{}", o.dump());
    one_clean_line("checkpoint dir inside the artifacts", &o);
}

/// D2 `.partial`: a stale `.partial-*` in the checkpoint directory is removed at the next
/// checkpoint, and a stale `--out` sibling is left where it is.
fn partial_stale_partial_directories_are_handled_as_d2_says() {
    let d = fresh_store();
    let stale = d.path().join("snapshots").join(".partial-checkpoint-1-0");
    std::fs::create_dir_all(&stale).unwrap();
    std::fs::write(stale.join("junk"), "x").unwrap();
    let o = run(&["checkpoint"], Some(d.path()), &[], None);
    assert_eq!(o.code, 0, "{}", o.dump());
    assert!(!stale.exists(), "the stale .partial-* was removed: {:?}", names(&d.path().join("snapshots")));

    let work = private_tempdir::private_tempdir();
    let sibling = work.path().join(".S.partial-123");
    std::fs::create_dir(&sibling).unwrap();
    let out = work.path().join("S");
    let o = run(&["checkpoint", "--out", out.to_str().unwrap()], Some(d.path()), &[], None);
    assert_eq!(o.code, 0, "{}", o.dump());
    assert!(sibling.is_dir(), "a stale --out sibling is left where it is");
}

/// D2: a snapshot gets its name only when it is whole. A poller watches the destination while a
/// large store is copied: a `checkpoint-*` directory (or the `--out` path) must never be seen
/// without its stamp, and the copy must be seen going on under a `.partial` name.
fn partial_a_snapshot_is_named_only_when_it_is_whole() {
    for use_out in [false, true] {
        let d = fresh_store();
        for n in 0..8000 {
            std::fs::write(d.path().join("store/state").join(format!("filler-{n}.json")), r#"{"a":"b"}"#).unwrap();
        }
        let work = private_tempdir::private_tempdir();
        let (watch, out) = if use_out {
            (work.path().to_path_buf(), Some(work.path().join("S")))
        } else {
            (d.path().join("snapshots"), None)
        };
        std::fs::create_dir_all(&watch).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let bad: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let in_progress = Arc::new(AtomicBool::new(false));
        let (s2, b2, i2, w2) = (stop.clone(), bad.clone(), in_progress.clone(), watch.clone());
        let poller = std::thread::spawn(move || {
            while !s2.load(Ordering::SeqCst) {
                if let Ok(rd) = std::fs::read_dir(&w2) {
                    for e in rd.flatten() {
                        let n = e.file_name().to_string_lossy().into_owned();
                        if n.contains(".partial") {
                            i2.store(true, Ordering::SeqCst);
                        } else if n.starts_with("checkpoint-") || n == "S" {
                            let p = e.path();
                            if !p.join("CHECKPOINT.json").is_file() || !p.join("store/format.json").is_file() {
                                b2.lock().unwrap().push(format!("{n} was visible without its stamp"));
                            }
                        }
                    }
                }
            }
        });
        let args: Vec<String> = match &out {
            Some(o) => vec!["checkpoint".into(), "--out".into(), o.display().to_string()],
            None => vec!["checkpoint".into()],
        };
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        let o = run(&args, Some(d.path()), &[], None);
        stop.store(true, Ordering::SeqCst);
        poller.join().unwrap();
        assert_eq!(o.code, 0, "{}", o.dump());
        let bad = bad.lock().unwrap();
        assert!(bad.is_empty(), "out={use_out}: {:?}", &bad[..bad.len().min(3)]);
        assert!(in_progress.load(Ordering::SeqCst), "out={use_out}: the copy was never seen under a .partial name");
    }
}

// ================================================================================================
// T3b round 2 (ADR-0125 D2, D3). The restore's own steps are in `src/cli/restore/tests.rs`.
// ================================================================================================

/// Run a command to completion within `secs`; a command still running then is killed and `None`
/// is returned (the hang the test is about).
fn bounded(mut c: Command, secs: u64) -> Option<(i32, String, String)> {
    c.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = c.spawn_owned().expect("spawn");
    let end = Instant::now() + Duration::from_secs(secs);
    loop {
        if child.try_wait().unwrap().is_some() {
            let o = child.wait_with_output().unwrap();
            return Some((
                o.status.code().unwrap_or(-1),
                String::from_utf8_lossy(&o.stdout).into_owned(),
                String::from_utf8_lossy(&o.stderr).into_owned(),
            ));
        }
        if Instant::now() >= end {
            let _ = child.kill();
            let _ = child.wait();
            return None;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn restactd(dir: &Path) -> Command {
    // no-first-compile-lock: an offline command, it boots no runner
    let mut c = Command::new(env!("CARGO_BIN_EXE_restactd"));
    c.env_remove("RESTACT_DATABASE_URL")
        .env_remove("RESTACT_ISOLATION")
        .env_remove("RESTACT_JWT_SECRET")
        .env_remove("RESTACT_ADMIN_CHECKPOINT")
        .env_remove("RESTACT_CHECKPOINT_DIR")
        .env_remove("RESTACT_BIND")
        .env("RESTACT_DATA_DIR", dir);
    c
}

fn mkfifo(p: &Path) {
    assert!(Command::new("mkfifo").arg(p).status().unwrap().success(), "setup: mkfifo");
}

/// m2: a restore marker that is a FIFO or a symlink is unreadable (exit 1, nothing touched), and
/// the command does not hang opening it.
fn m2_restore_treats_a_fifo_or_symlink_marker_as_unreadable_without_hanging() {
    let work = private_tempdir::private_tempdir();
    let s = make_snapshot(work.path(), "S", None);
    for kind in ["symlink", "fifo"] {
        let d = fresh_store();
        let m = d.path().join(MARKER);
        if kind == "fifo" {
            mkfifo(&m);
        } else {
            let real = work.path().join("real-marker");
            std::fs::write(&real, marker_json(&s)).unwrap();
            std::os::unix::fs::symlink(&real, &m).unwrap();
        }
        let before = names(d.path());
        let mut c = restactd(d.path());
        c.args(["restore", "--from", s.to_str().unwrap()]);
        let (code, stdout, stderr) = bounded(c, 15).unwrap_or_else(|| panic!("{kind}: restore hung on the marker"));
        assert_eq!(code, 1, "{kind}: stdout {stdout:?} stderr {stderr:?}");
        assert_eq!(stdout, "", "{kind}");
        assert!(stderr.contains(MARKER), "{kind}: names the marker: {stderr}");
        let strip = |v: Vec<String>| v.into_iter().filter(|n| n != "locks").collect::<Vec<_>>();
        let (before, after) = (strip(before), strip(names(d.path())));
        assert_eq!(after, before, "{kind}: nothing was touched");
    }
}

/// m2: the same marker at boot is the existing refusal (exit 1, naming the restore command), and
/// the host does not hang reading it.
fn m2_boot_treats_a_fifo_or_symlink_marker_as_unreadable_without_hanging() {
    let work = private_tempdir::private_tempdir();
    for kind in ["symlink", "fifo"] {
        let d = fresh_store();
        let m = d.path().join(MARKER);
        if kind == "fifo" {
            mkfifo(&m);
        } else {
            let real = work.path().join("real-marker");
            std::fs::write(&real, marker_json(work.path())).unwrap();
            std::os::unix::fs::symlink(&real, &m).unwrap();
        }
        let mut c = restactd(d.path());
        c.env("RESTACT_BIND", "127.0.0.1:0");
        let (code, _out, stderr) =
            bounded(c, 20).unwrap_or_else(|| panic!("{kind}: the host hung (or served) over the marker"));
        assert_eq!(code, 1, "{kind}: {stderr}");
        assert!(stderr.contains("restactd restore"), "{kind}: names the restore command: {stderr}");
    }
}

/// m5: `--out`'s `.DIR.partial-<pid>` is created create-new. One already there (the shell makes it
/// under its own pid, which `exec` keeps) is an error naming it, and is left alone.
fn m5_checkpoint_out_refuses_an_existing_partial_sibling() {
    let d = fresh_store();
    let work = private_tempdir::private_tempdir();
    let out = work.path().join("S");
    let script =
        r#"mkdir "$1/.S.partial-$$" && echo precious > "$1/.S.partial-$$/keep" && exec "$2" checkpoint --out "$1/S""#;
    let mut c = Command::new("sh");
    // no-first-compile-lock: an offline checkpoint, it boots no runner
    c.args(["-c", script, "sh", work.path().to_str().unwrap(), env!("CARGO_BIN_EXE_restactd")])
        .env_remove("RESTACT_CHECKPOINT_DIR")
        .env_remove("RESTACT_DATABASE_URL")
        .env("RESTACT_DATA_DIR", d.path());
    let (code, stdout, stderr) = bounded(c, 60).expect("checkpoint --out hung");
    assert_eq!(code, 1, "stdout {stdout:?} stderr {stderr:?}");
    assert_eq!(stdout, "", "no path is printed");
    assert!(stderr.contains(".S.partial-"), "names the path in the way: {stderr}");
    let left = dirs_named(work.path(), ".S.partial-");
    assert_eq!(left.len(), 1, "the existing sibling is not deleted: {:?}", names(work.path()));
    assert_eq!(std::fs::read_to_string(left[0].join("keep")).unwrap().trim(), "precious", "its contents are untouched");
    assert!(!out.exists(), "no snapshot was named");
}

/// m6: the `--timeout` clock starts when the request is sent. Stdin arrives 3 s late and the
/// server then drops the connection at once: that is a transport failure (exit 1), not a timeout
/// (exit 5), because the 2 s timeout did not pass while waiting on the reply.
fn m6_the_timeout_clock_starts_when_the_request_is_sent() {
    let d = fresh_store();
    let _lock = hold(d.path(), SERVER_TEXT.as_bytes());
    let l = Listener::local(Reply::Close);
    let mut c = restactd(d.path());
    c.args(["checkpoint", "--token-stdin", "--timeout", "2s"])
        .env("RESTACT_BIND", format!("127.0.0.1:{}", l.port))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = c.spawn_owned().unwrap();
    let mut stdin = child.stdin.take().unwrap();
    std::thread::sleep(Duration::from_secs(3));
    stdin.write_all(b"slow-token\n").unwrap();
    drop(stdin);
    let o = child.wait_with_output().unwrap();
    let (code, err) = (o.status.code().unwrap_or(-1), String::from_utf8_lossy(&o.stderr).into_owned());
    assert_eq!(l.heads().len(), 1, "the request reached the listener (the intercept fired)");
    assert_eq!(code, 1, "a dropped connection is not a timeout: {err}");
    assert!(!err.contains("--timeout passed"), "{err}");
}

// ---- I-2: the server-side `.partial` ---------------------------------------------------------------

fn stale_partial_is_swept_at_boot(env: &[(&str, &str)]) {
    let d = fresh_store();
    let snaps = d.path().join("snapshots");
    let stale = snaps.join(".partial-x");
    std::fs::create_dir_all(&stale).unwrap();
    std::fs::write(stale.join("junk"), "x").unwrap();
    let h = boot(d.path(), env);
    assert!(!stale.exists(), "the stale .partial-x is gone once the host serves: {:?}", names(&snaps));
    assert_eq!(h.get("/healthz").0, 200);
    h.stop();
}

fn i2_boot_removes_a_stale_partial_in_process() {
    stale_partial_is_swept_at_boot(INPROC);
}

fn i2_boot_removes_a_stale_partial_process_isolation() {
    stale_partial_is_swept_at_boot(PROCESS);
}

/// m3: only a filesystem-store host sweeps. An in-memory host pointed at a checkpoint directory
/// (two hosts may share one by mistake) leaves another host's `.partial-*` alone.
fn m3_an_in_memory_host_does_not_sweep_partials() {
    let shared = private_tempdir::private_tempdir();
    let live_copy = shared.path().join(".partial-checkpoint-1-0");
    std::fs::create_dir_all(&live_copy).unwrap();
    std::fs::write(live_copy.join("junk"), "x").unwrap();
    let scratch = private_tempdir::private_tempdir();
    let ckpt = shared.path().to_str().unwrap().to_string();
    match spawn(scratch.path(), &[("RESTACT_DATA_DIR", ""), ("RESTACT_CHECKPOINT_DIR", &ckpt)], None) {
        Outcome::Booted(h) => {
            assert!(live_copy.exists(), "another host's .partial-* was removed by an in-memory host");
            h.stop();
        }
        Outcome::Exited { code, stderr } => panic!("an in-memory host did not boot ({code:?}): {stderr}"),
    }
}

/// The endpoint's copy is named only when whole: a poller over `snapshots/` while `POST
/// /admin/checkpoint` copies a filler store never sees a `checkpoint-*` without its stamp, and
/// sees the copy going on under a `.partial` name.
fn endpoint_names_a_snapshot_only_when_whole(env: &[(&str, &str)]) {
    let d = fresh_store();
    for n in 0..8000 {
        std::fs::write(d.path().join("store/state").join(format!("filler-{n}.json")), r#"{"a":"b"}"#).unwrap();
    }
    let cfg: Vec<(&str, &str)> = env.iter().chain([("RESTACT_ADMIN_CHECKPOINT", "public")].iter()).copied().collect();
    let h = boot(d.path(), &cfg);
    let snaps = d.path().join("snapshots");
    std::fs::create_dir_all(&snaps).unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let bad: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let seen_partial = Arc::new(AtomicBool::new(false));
    let (s2, b2, p2, w2) = (stop.clone(), bad.clone(), seen_partial.clone(), snaps.clone());
    let poller = std::thread::spawn(move || {
        while !s2.load(Ordering::SeqCst) {
            if let Ok(rd) = std::fs::read_dir(&w2) {
                for e in rd.flatten() {
                    let n = e.file_name().to_string_lossy().into_owned();
                    if n.starts_with(".partial") {
                        p2.store(true, Ordering::SeqCst);
                    } else if n.starts_with("checkpoint-") && !e.path().join("CHECKPOINT.json").is_file() {
                        b2.lock().unwrap().push(format!("{n} was visible without CHECKPOINT.json"));
                    }
                }
            }
        }
    });
    let (code, body) = h.call("POST", "/admin/checkpoint", "application/json", b"");
    stop.store(true, Ordering::SeqCst);
    poller.join().unwrap();
    assert_eq!(code, 200, "{body}");
    let bad = bad.lock().unwrap();
    assert!(bad.is_empty(), "{:?}", &bad[..bad.len().min(3)]);
    assert!(
        seen_partial.load(Ordering::SeqCst),
        "the copy was never seen under a .partial name (the intercept did not fire)"
    );
    let whole = std::fs::read_dir(&snaps)
        .unwrap()
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().starts_with("checkpoint-"))
        .any(|e| e.path().join("CHECKPOINT.json").is_file());
    assert!(whole, "after the 200 the snapshots directory holds no whole checkpoint-*");
    h.stop();
}

fn i2_the_endpoint_names_a_snapshot_only_when_whole_in_process() {
    endpoint_names_a_snapshot_only_when_whole(INPROC);
}

fn i2_the_endpoint_names_a_snapshot_only_when_whole_process_isolation() {
    endpoint_names_a_snapshot_only_when_whole(PROCESS);
}

#[test]
fn checkpoint_restore_522_batch_01() {
    batch!(
        case9_offline_round_trip_in_process,
        case9_offline_round_trip_process_isolation,
        case10_live_checkpoint_in_process,
        case10_live_checkpoint_process_isolation,
    );
}

#[test]
fn a_secret_through_a_backup_and_back() {
    batch!(
        case9_a_secret_through_checkpoint_and_restore_in_process,
        case9_a_secret_through_checkpoint_and_restore_process_isolation,
    );
}

#[test]
fn checkpoint_restore_522_batch_02() {
    batch!(
        case10_live_checkpoint_with_nothing_listening_is_exit_5,
        case11_restore_refuses_while_a_host_runs,
        case12_corrupt_snapshots_are_refused_before_anything_is_replaced,
        case13_usage_refusals_exit_2,
    );
}

#[test]
fn checkpoint_restore_522_batch_03() {
    batch!(
        case14_interrupted_restore_rolls_back_and_finishes,
        c1_a_restore_cut_off_before_or_during_phase_a_recovers,
        c1_a_restore_cut_off_during_phase_b_or_after_the_commit_point_recovers,
        c1_a_rollback_cut_off_at_any_step_runs_again_from_the_same_marker,
    );
}

#[test]
fn checkpoint_restore_522_batch_04() {
    batch!(
        c1_a_rollback_cut_off_after_the_originals_are_back_keeps_them,
        c1_a_rolled_back_restore_can_be_finished_with_a_different_snapshot,
        i2_paths_in_the_marker_are_ignored,
        i2_a_ts_outside_the_commands_own_format_makes_the_marker_unreadable,
    );
}

#[test]
fn checkpoint_restore_522_batch_05() {
    batch!(
        i2_a_symlinked_pre_restore_or_staging_directory_is_refused,
        i2_the_marker_the_command_writes_holds_ts_and_from_only,
        i2_the_boot_refusal_escapes_from,
        i3_checkpoint_over_a_restore_marker_is_exit_1_and_creates_nothing,
    );
}

#[test]
fn checkpoint_restore_522_batch_06() {
    batch!(
        i3_checkpoint_of_a_directory_that_is_not_a_store_root_is_exit_2_and_creates_nothing,
        an_offline_checkpoint_waits_for_the_server_to_finish_a_reset,
        i3_restore_into_a_directory_that_is_neither_a_store_nor_empty_is_exit_2,
        i3_restore_creates_a_missing_data_directory,
        m6_a_staging_directory_no_marker_names_is_removed,
    );
}

#[test]
fn checkpoint_restore_522_batch_07() {
    batch!(
        c2_the_live_path_takes_an_ip_literal_bind_only,
        c2_a_squatter_on_the_other_loopback_family_receives_nothing,
        i1_the_live_path_is_taken_only_for_a_holder_that_reads_exactly_server,
        i4_the_live_request_names_localhost_in_its_host_header,
    );
}

#[test]
fn checkpoint_restore_522_batch_08() {
    batch!(
        m8_a_timeout_is_exit_5,
        m8_every_server_answer_has_its_exit_code,
        m8_the_help_text_names_the_timeout_and_the_conflict_exit_codes,
        m10_the_checkpoint_directory_is_checked_before_it_is_created,
    );
}

#[test]
fn checkpoint_restore_522_batch_09() {
    batch!(
        m11_restore_escapes_the_paths_it_prints,
        m11_checkpoint_escapes_the_paths_it_prints,
        partial_stale_partial_directories_are_handled_as_d2_says,
        partial_a_snapshot_is_named_only_when_it_is_whole,
    );
}

#[test]
fn checkpoint_restore_522_batch_10() {
    batch!(
        m2_restore_treats_a_fifo_or_symlink_marker_as_unreadable_without_hanging,
        m2_boot_treats_a_fifo_or_symlink_marker_as_unreadable_without_hanging,
        m5_checkpoint_out_refuses_an_existing_partial_sibling,
        m6_the_timeout_clock_starts_when_the_request_is_sent,
    );
}

#[test]
fn checkpoint_restore_522_batch_11() {
    batch!(
        i2_boot_removes_a_stale_partial_in_process,
        i2_boot_removes_a_stale_partial_process_isolation,
        m3_an_in_memory_host_does_not_sweep_partials,
        i2_the_endpoint_names_a_snapshot_only_when_whole_in_process,
    );
}

#[test]
fn checkpoint_restore_522_batch_12() {
    batch!(i2_the_endpoint_names_a_snapshot_only_when_whole_process_isolation,);
}

#[cfg(not(feature = "postgres"))]
#[test]
fn checkpoint_restore_522_batch_13() {
    batch!(case15_build_without_postgres_refuses_with_the_477_message, m9_the_commands_use_the_servers_477_message,);
}
