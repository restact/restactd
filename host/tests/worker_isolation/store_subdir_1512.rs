//! restact#1512 unit B6: the filesystem store's files live under `<data-dir>/store/`, so an isolation
//! worker can be granted that one directory and nothing else of the data dir. Black-box: the real
//! `restactd` binary, as a server and as the one-shot checkpoint/restore commands.
//!
//! Everything but `locks/data-dir.lock`, the parent-only `webhook-replay.log` and the parent-only
//! `identity.key` belongs under `store/`; the format stamp is `restact-fsstore/2`; a root-level
//! `format.json` is the old layout and is refused, not migrated. Needs the word-count Wasm example (`RESTACT_REQUIRE_DEMO=1` turns a
//! missing one into a failure). Run: `cargo test -p restactd --test worker_isolation -- store_subdir_1512::`.

use crate::drained;
use crate::kill_on_drop::{KillOnDrop, SpawnOwned};
use crate::private_tempdir;
use crate::require_artifact;

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const SECRET: &str = "store-subdir-1512-secret-0123456789abcdef";
const PROCESS: &[(&str, &str)] = &[("RESTACT_ISOLATION", "process")];
const INPROC: &[(&str, &str)] = &[];
const NEW_FORMAT: &str = "restact-fsstore/2";

// ---- fixtures ---------------------------------------------------------------------------------

fn word_count() -> Option<Vec<u8>> {
    let manifest = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let rel = "examples/word-count/target/wasm32-wasip1/release/word_count.wasm";
    // A linked worktree builds nothing under examples/, so fall back to the main checkout's.
    [manifest.join("..").join(rel), manifest.join("../../../..").join(rel)]
        .into_iter()
        .find(|p| p.exists())
        .map(|p| std::fs::read(p).unwrap())
}

macro_rules! require_wasm {
    () => {
        match word_count() {
            Some(w) => w,
            None => {
                require_artifact::missing(require_artifact::Artifact::Demo, "word_count.wasm");
                return;
            }
        }
    };
}

// ---- running the commands ----------------------------------------------------------------------

struct Out {
    code: i32,
    stdout: String,
    stderr: String,
}

impl Out {
    fn dump(&self) -> String {
        format!("exit {}\nstdout: {:?}\nstderr: {:?}", self.code, self.stdout, self.stderr)
    }
}

fn run(args: &[&str], dir: Option<&Path>, env: &[(&str, &str)]) -> Out {
    let mut c = Command::new(env!("CARGO_BIN_EXE_restactd"));
    c.args(args)
        .env_remove("RESTACT_DATA_DIR")
        .env_remove("RESTACT_DATABASE_URL")
        .env_remove("RESTACT_ISOLATION")
        .env_remove("RESTACT_JWT_SECRET")
        .env_remove("RESTACT_ADMIN_CHECKPOINT")
        .env_remove("RESTACT_CHECKPOINT_DIR")
        .env_remove("RESTACT_BIND")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(d) = dir {
        c.env("RESTACT_DATA_DIR", d);
    }
    for (k, v) in env {
        c.env(k, v);
    }
    let o = c.output().expect("run restactd");
    Out {
        code: o.status.code().unwrap_or(-1),
        stdout: String::from_utf8_lossy(&o.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&o.stderr).into_owned(),
    }
}

fn mint(sub: &str) -> String {
    let o = run(&["token", "mint", "--sub", sub, "--ttl", "5m"], None, &[("RESTACT_JWT_SECRET", SECRET)]);
    assert_eq!(o.code, 0, "token mint: {}", o.dump());
    o.stdout.trim().to_string()
}

// ---- running a host ----------------------------------------------------------------------------

type Log = Arc<Mutex<Vec<u8>>>;

fn text(log: &Log) -> String {
    String::from_utf8_lossy(&log.lock().unwrap()).into_owned()
}

struct Host {
    child: KillOnDrop,
    base: String,
    stderr: Log,
    token: Option<String>,
}

fn status_body(r: Result<ureq::http::Response<ureq::Body>, ureq::Error>) -> (u16, String) {
    match r {
        Ok(mut resp) => (resp.status().as_u16(), resp.body_mut().read_to_string().unwrap_or_default()),
        Err(e) => panic!("request failed to get a status: {e}"),
    }
}

impl Host {
    fn call(&self, method: &str, path: &str, ctype: &str, body: &[u8]) -> (u16, String) {
        let mut r = ureq::http::Request::builder().method(method).uri(format!("{}{path}", self.base));
        if let Some(t) = &self.token {
            r = r.header("Authorization", format!("Bearer {t}"));
        }
        let r = r.header("Content-Type", ctype).body(body).unwrap();
        let agent: ureq::Agent = ureq::Agent::config_builder()
            .timeout_global(Some(Duration::from_secs(60)))
            .http_status_as_error(false)
            .build()
            .into();
        status_body(agent.run(r))
    }
    fn get(&self, path: &str) -> (u16, String) {
        self.call("GET", path, "text/plain", b"")
    }
    fn put_json(&self, path: &str, body: &str) -> u16 {
        self.call("PUT", path, "application/json", body.as_bytes()).0
    }
    fn deploy_wasm(&self, verb: &str, kind: &str, wasm: &[u8]) -> u16 {
        self.call("POST", &format!("/act/modules?verb={verb}&kind={kind}&wall_ms=30000"), "application/wasm", wasm).0
    }
    /// SIGTERM, then wait for the process itself: the data-dir lock is released at exit.
    fn stop(mut self) {
        let _ = Command::new("kill").arg("-TERM").arg(self.child.id().to_string()).status();
        let end = Instant::now() + Duration::from_secs(30);
        while self.child.try_wait().unwrap().is_none() {
            assert!(Instant::now() < end, "host did not exit after SIGTERM:\n{}", text(&self.stderr));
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
    for (k, v) in env {
        cmd.env(k, v);
    }
    let mut child = cmd.spawn_owned().expect("spawn restactd");
    let (stdout, mut out_reader) = drained::spawn_reader(child.stdout.take().unwrap());
    let (stderr, mut err_reader) = drained::spawn_reader(child.stderr.take().unwrap());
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
            return Outcome::Booted(Host { child, base, stderr, token });
        }
        if let Some(st) = child.try_wait().unwrap() {
            drained::finish(&mut out_reader, &stdout, "stdout");
            drained::finish(&mut err_reader, &stderr, "stderr");
            return Outcome::Exited { code: st.code(), stderr: text(&stderr) };
        }
        assert!(Instant::now() < deadline, "restactd neither booted nor exited in 90s");
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn boot(dir: &Path, env: &[(&str, &str)]) -> Host {
    let all: Vec<(&str, &str)> = env.iter().copied().chain([("RESTACT_JWT_SECRET", SECRET)]).collect();
    match spawn(dir, &all, Some(mint("alice"))) {
        Outcome::Booted(h) => h,
        Outcome::Exited { code, stderr } => panic!("host exited ({code:?}) instead of booting:\n{stderr}"),
    }
}

// ---- file helpers ------------------------------------------------------------------------------

/// Every path under `dir`, relative, a directory with a trailing `/`.
fn walk(dir: &Path) -> Vec<String> {
    fn go(root: &Path, cur: &Path, out: &mut Vec<String>) {
        for e in std::fs::read_dir(cur).unwrap() {
            let e = e.unwrap();
            let p = e.path();
            let rel = p.strip_prefix(root).unwrap().to_string_lossy().into_owned();
            if e.file_type().unwrap().is_dir() {
                out.push(format!("{rel}/"));
                go(root, &p, out);
            } else {
                out.push(rel);
            }
        }
    }
    let mut out = Vec::new();
    go(dir, dir, &mut out);
    out.sort();
    out
}

fn read_json(p: &Path) -> serde_json::Value {
    serde_json::from_slice(&std::fs::read(p).unwrap()).unwrap_or_else(|e| panic!("{}: {e}", p.display()))
}

fn now_secs() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs()
}

/// One accepted-identity record of the replay guard's log: id, owner tag, retain-until, accepted flag.
/// It outlives the boot's compaction, which keeps every unexpired accepted record.
fn replay_record(tag: u8) -> Vec<u8> {
    let mut r = vec![tag; 32];
    r.extend_from_slice(&[0u8; 16]);
    r.extend_from_slice(&(now_secs() + 3600).to_le_bytes());
    r.push(1);
    r
}

/// Seed a data directory the way a deployment would: a Wasm verb, an object, a binary object, a
/// schedule and a grant (so `deployments`, `objects`, blobs, `registrations` and `grants` all exist).
fn seed(wasm: &[u8], dir: &Path, value: &str, env: &[(&str, &str)]) {
    let h = boot(dir, env);
    assert_eq!(h.put_json("/act/tally", r#"{"o":"1"}"#) / 100, 2, "create the bound object");
    assert_eq!(h.deploy_wasm("tally:wordCount", "function", wasm), 201, "deploy the Wasm verb");
    assert_eq!(h.deploy_wasm("tally:count", "action", wasm), 201, "deploy the schedule target");
    assert_eq!(h.put_json("/act/things/a", &format!("{{\"v\":\"{value}\"}}")) / 100, 2, "json put");
    let (c, _) = h.call("PUT", "/act/blobs/b", "application/octet-stream", format!("binary-{value}").as_bytes());
    assert_eq!(c / 100, 2, "binary put");
    let (c, b) =
        h.call("POST", "/act/schedules", "application/json", br#"{"target":"tally:count","intervalSeconds":3600}"#);
    assert_eq!(c, 201, "register a schedule: {b}");
    let (c, b) = h.call("POST", "/act/tokens/grants", "application/json", br#"{"actor":"bob"}"#);
    assert_eq!(c, 201, "create a grant: {b}");
    // Under process isolation this runs the verb in a worker, which opens the store itself.
    let (c, b) = h.call("GET", "/act/tally:wordCount", "text/plain", b"the quick brown fox jumps");
    assert_eq!((c, b.as_str()), (200, "5"), "the verb runs");
    h.stop();
}

/// The layout every Fs data dir has: nothing outside `store/` but `locks/data-dir.lock` and the
/// parent-only replay log and identity key.
fn assert_layout(d: &Path, isolated: bool) {
    let all = walk(d);
    let stray: Vec<&String> = all
        .iter()
        .filter(|p| {
            // `pre-restore-<ts>/` is the replaced directory a restore keeps for the operator (ADR-0125 D3).
            !(p.starts_with("pre-restore-")
                || p.starts_with("store/")
                || p.as_str() == "store/"
                || p.as_str() == "locks/"
                || p.as_str() == "locks/data-dir.lock"
                || p.as_str() == "webhook-replay.log"
                || p.as_str() == "identity.key")
        })
        .collect();
    assert!(stray.is_empty(), "files outside store/ (only locks/data-dir.lock, webhook-replay.log and identity.key may be): {stray:?}\nall: {all:?}");
    let locks: Vec<&String> = all.iter().filter(|p| p.starts_with("locks/")).collect();
    assert!(
        locks.iter().all(|p| p.as_str() == "locks/" || p.as_str() == "locks/data-dir.lock"),
        "locks/ holds only the data-dir lock: {locks:?}"
    );
    let stamp = read_json(&d.join("store/format.json"));
    assert_eq!(stamp["format"], NEW_FORMAT, "store/format.json names the new layout: {stamp}");
    for f in [
        "store/deployments.json",
        "store/objects.json",
        "store/grants.json",
        "store/registrations.json",
        "store/page-token.key",
    ] {
        assert!(all.iter().any(|p| p == f), "{f} exists: {all:?}");
    }
    for dname in ["store/state/", "store/blobs/", "store/locks/"] {
        assert!(all.iter().any(|p| p == dname), "{dname} exists: {all:?}");
    }
    if isolated {
        assert!(all.iter().any(|p| p == "store/locks/stripe.key"), "the stripe seed lives under store/locks/: {all:?}");
    }
    assert!(
        !all.iter().any(|p| p == "store/webhook-replay.log"),
        "the replay log is parent-only, not in store/: {all:?}"
    );
    assert!(!all.iter().any(|p| p == "store/identity.key"), "the identity key is parent-only, not in store/: {all:?}");
}

// ---- 1, 2: layout, in-process and with a worker --------------------------------------------------

fn layout_in_process() {
    let wasm = require_wasm!();
    let d = private_tempdir::private_tempdir();
    seed(&wasm, d.path(), "v", INPROC);
    assert_layout(d.path(), false);
    assert!(d.path().join("identity.key").is_file(), "the server put the identity key at the data-directory root");
    assert!(d.path().join("store/identity.key-id").is_file(), "and its id in store/");
}

/// The invocation ran in a worker, which opens the store through `RESTACT_DATA_DIR`: a worker that
/// opened the data-dir root would leave `format.json`, `state/` or `locks/stripe.key` there.
fn layout_process_isolation_worker_creates_nothing_outside_store() {
    let wasm = require_wasm!();
    let d = private_tempdir::private_tempdir();
    seed(&wasm, d.path(), "v", PROCESS);
    assert_layout(d.path(), true);
}

// ---- 7: the replay log stays at the data-dir root ------------------------------------------------

fn the_webhook_replay_log_stays_at_the_data_dir_root() {
    let d = private_tempdir::private_tempdir();
    let rec = replay_record(0xAB);
    std::fs::write(d.path().join("webhook-replay.log"), &rec).unwrap();
    let h = boot(d.path(), INPROC);
    h.stop();
    assert_eq!(
        std::fs::read(d.path().join("webhook-replay.log")).unwrap(),
        rec,
        "the unexpired record is kept at the root"
    );
    assert!(d.path().join("store").join("format.json").is_file(), "the store lives in store/");
    assert!(!d.path().join("store").join("webhook-replay.log").exists(), "the log is not a store file");
    assert!(!d.path().join("format.json").exists(), "and nothing of the store is at the root");
}

// ---- 3, 4: the old layout and the old format are refused -----------------------------------------

fn refused_boot(d: &Path, what: &str) -> String {
    match spawn(d, &[], None) {
        Outcome::Exited { code, stderr } => {
            assert_eq!(code, Some(1), "{what}: exit 1\n{stderr}");
            stderr
        }
        Outcome::Booted(_) => panic!("{what}: the host booted instead of refusing"),
    }
}

fn an_old_layout_data_dir_is_refused_not_migrated() {
    let d = private_tempdir::private_tempdir();
    std::fs::write(d.path().join("format.json"), r#"{"format":"restact-fsstore/1","createdAt":1}"#).unwrap();
    std::fs::create_dir(d.path().join("blobs")).unwrap();
    std::fs::create_dir(d.path().join("state")).unwrap();
    std::fs::write(d.path().join("deployments.json"), "[]").unwrap();
    let before = walk(d.path());
    let err = refused_boot(d.path(), "old layout");
    let line = err
        .lines()
        .find(|l| l.to_lowercase().contains("layout"))
        .unwrap_or_else(|| panic!("a line names the old layout:\n{err}"));
    assert!(line.to_lowercase().contains("migrat"), "the line says nothing migrates it: {line}");
    assert!(!d.path().join("store").exists(), "nothing is created under store/");
    let after: Vec<String> = walk(d.path()).into_iter().filter(|p| !p.starts_with("locks")).collect();
    let before: Vec<String> = before.into_iter().filter(|p| !p.starts_with("locks")).collect();
    assert_eq!(after, before, "the old files are untouched");
    assert_eq!(read_json(&d.path().join("format.json"))["format"], "restact-fsstore/1");
}

fn a_store_stamped_with_the_old_format_is_refused() {
    let d = private_tempdir::private_tempdir();
    let store = d.path().join("store");
    std::fs::create_dir(&store).unwrap();
    std::fs::write(store.join("format.json"), r#"{"format":"restact-fsstore/1","createdAt":1}"#).unwrap();
    let err = refused_boot(d.path(), "a /1 stamp under store/");
    assert!(
        err.lines().any(|l| l.contains(NEW_FORMAT) && l.contains("restact-fsstore/1")),
        "a line names the stamp it found and the format it reads:\n{err}"
    );
    assert_eq!(read_json(&store.join("format.json"))["format"], "restact-fsstore/1", "the stamp is not rewritten");
}

// ---- 5: checkpoint and restore on the new layout --------------------------------------------------

fn files_named(root: &Path, name: &str) -> Vec<PathBuf> {
    walk(root)
        .into_iter()
        .filter(|p| !p.ends_with('/') && Path::new(p).file_name().is_some_and(|n| n == name))
        .map(|p| root.join(p))
        .collect()
}

fn round_trip(env: &[(&str, &str)]) {
    let wasm = require_wasm!();
    let d = private_tempdir::private_tempdir();
    let snaps = private_tempdir::private_tempdir();
    let s = snaps.path().join("S");
    let rec = replay_record(0x5A);
    std::fs::write(d.path().join("webhook-replay.log"), &rec).unwrap();
    seed(&wasm, d.path(), "old", env);
    assert_eq!(std::fs::read(d.path().join("webhook-replay.log")).unwrap(), rec, "setup: the log is at the root");
    let key = std::fs::read(d.path().join("store/page-token.key")).expect("the page-token key is store/page-token.key");

    let cp = run(&["checkpoint", "--out", s.to_str().unwrap()], Some(d.path()), &[]);
    assert_eq!(cp.code, 0, "offline checkpoint: {}", cp.dump());
    assert!(
        files_named(&s, "page-token.key").is_empty(),
        "a snapshot never carries the page-token key: {:?}",
        walk(&s)
    );
    let stamps = files_named(&s, "format.json");
    assert_eq!(stamps.len(), 1, "one store stamp in the snapshot: {:?}", walk(&s));
    assert_eq!(read_json(&stamps[0])["format"], NEW_FORMAT);
    let logs = files_named(&s, "webhook-replay.log");
    assert_eq!(logs.len(), 1, "the snapshot carries the replay log: {:?}", walk(&s));
    assert_eq!(std::fs::read(&logs[0]).unwrap(), rec);
    assert_eq!(std::fs::read(d.path().join("store/page-token.key")).unwrap(), key, "a checkpoint leaves the key alone");

    // Change the directory and the replay log: the restore must bring both back.
    {
        let h = boot(d.path(), env);
        assert_eq!(h.put_json("/act/things/a", r#"{"v":"new"}"#) / 100, 2);
        h.stop();
    }
    let replaced_log = replay_record(0x6B);
    std::fs::write(d.path().join("webhook-replay.log"), &replaced_log).unwrap();

    let rs = run(&["restore", "--from", s.to_str().unwrap()], Some(d.path()), &[]);
    assert_eq!(rs.code, 0, "restore: {}", rs.dump());
    assert_eq!(
        std::fs::read(d.path().join("webhook-replay.log")).unwrap(),
        rec,
        "the replay log is restored at the root"
    );
    assert!(!d.path().join("store/webhook-replay.log").exists(), "and not into store/");
    assert!(!d.path().join("format.json").exists(), "no store file at the data-dir root after a restore");
    assert_eq!(read_json(&d.path().join("store/format.json"))["format"], NEW_FORMAT);
    assert!(!d.path().join("store/page-token.key").exists(), "a restore moves the page-token key aside");
    // What the restore replaced is kept in pre-restore-<ts>/, shaped like the data directory.
    let pre: Vec<PathBuf> = std::fs::read_dir(d.path())
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.file_name().is_some_and(|n| n.to_string_lossy().starts_with("pre-restore-")))
        .collect();
    assert_eq!(pre.len(), 1, "one pre-restore directory: {:?}", walk(d.path()));
    let kept = &pre[0];
    assert_eq!(
        read_json(&kept.join("store/format.json"))["format"],
        NEW_FORMAT,
        "the old stamp is kept under store/: {:?}",
        walk(kept)
    );
    assert!(kept.join("store/state").is_dir(), "the old state/ is kept under store/: {:?}", walk(kept));
    assert_eq!(
        std::fs::read(kept.join("store/page-token.key")).unwrap(),
        key,
        "the old page-token key is kept under store/"
    );
    assert!(
        !kept.join("format.json").exists() && !kept.join("state").exists(),
        "nothing of the store sits at the top of pre-restore: {:?}",
        walk(kept)
    );
    assert_eq!(
        std::fs::read(kept.join("webhook-replay.log")).unwrap(),
        replaced_log,
        "the replaced replay log is kept at the top of pre-restore, beside store/"
    );
    assert!(!kept.join("store/webhook-replay.log").exists(), "and not inside its store/");

    let h = boot(d.path(), env);
    let (c, b) = h.get("/act/things/a");
    assert!(c == 200 && b.contains("old") && !b.contains("new"), "the object is back: {c} {b}");
    let (c, b) = h.call("GET", "/act/tally:wordCount", "text/plain", b"a b c");
    assert_eq!((c, b.as_str()), (200, "3"), "the verb is back");
    let (c, b) = h.get("/act/blobs/b");
    assert!(c == 200 && b == "binary-old", "the binary object is back: {c} {b}");
    h.stop();
    assert_layout(d.path(), env == PROCESS);
}

fn checkpoint_and_restore_round_trip_in_process() {
    round_trip(INPROC);
}

fn checkpoint_and_restore_round_trip_process_isolation() {
    round_trip(PROCESS);
}

fn restoring_an_old_format_snapshot_is_refused_and_changes_nothing() {
    let wasm = require_wasm!();
    let d = private_tempdir::private_tempdir();
    let snaps = private_tempdir::private_tempdir();
    let s = snaps.path().join("S");
    seed(&wasm, d.path(), "old", INPROC);
    let cp = run(&["checkpoint", "--out", s.to_str().unwrap()], Some(d.path()), &[]);
    assert_eq!(cp.code, 0, "checkpoint: {}", cp.dump());
    let stamps = files_named(&s, "format.json");
    assert_eq!(stamps.len(), 1, "setup: one stamp: {:?}", walk(&s));
    assert_eq!(read_json(&stamps[0])["format"], NEW_FORMAT, "control: the snapshot names the current format");
    std::fs::write(&stamps[0], r#"{"format":"restact-fsstore/1","createdAt":1}"#).unwrap();

    let before: Vec<String> = walk(d.path()).into_iter().filter(|p| !p.starts_with("locks")).collect();
    let rs = run(&["restore", "--from", s.to_str().unwrap()], Some(d.path()), &[]);
    assert_eq!(rs.code, 1, "a /1 snapshot is refused: {}", rs.dump());
    assert!(rs.stderr.contains("restact-fsstore/1"), "stderr names the format: {}", rs.dump());
    let after: Vec<String> = walk(d.path()).into_iter().filter(|p| !p.starts_with("locks")).collect();
    assert_eq!(after, before, "nothing staged, nothing moved aside");
}

// ---- snapshot shape, checkpoint and restore paths against store/, old-layout detection ----------

/// A data directory holding an empty, stamped store, made by booting and stopping a host.
fn empty_store_data_dir(env: &[(&str, &str)]) -> tempfile::TempDir {
    let d = private_tempdir::private_tempdir();
    boot(d.path(), env).stop();
    assert!(d.path().join("store/format.json").is_file(), "setup: a store exists: {:?}", walk(d.path()));
    d
}

fn restoring_a_snapshot_whose_store_is_a_symlink_is_refused_and_changes_nothing() {
    let d = empty_store_data_dir(INPROC);
    let snaps = private_tempdir::private_tempdir();
    let s = snaps.path().join("S");
    let cp = run(&["checkpoint", "--out", s.to_str().unwrap()], Some(d.path()), &[]);
    assert_eq!(cp.code, 0, "setup checkpoint: {}", cp.dump());
    // The same files, reached through a link: a snapshot's store/ must be a real directory.
    let real = snaps.path().join("real-store");
    std::fs::rename(s.join("store"), &real).unwrap();
    std::os::unix::fs::symlink(&real, s.join("store")).unwrap();
    let target = private_tempdir::private_tempdir();
    let rs = run(&["restore", "--from", s.to_str().unwrap()], Some(target.path()), &[]);
    assert_eq!(rs.code, 1, "a linked store/ is refused: {}", rs.dump());
    assert!(rs.stderr.contains("symbolic link"), "the message says store/ is a link: {}", rs.dump());
    assert!(!target.path().join("store").exists(), "nothing was installed: {:?}", walk(target.path()));
    assert!(
        walk(target.path()).iter().all(|p| p.starts_with("locks")),
        "nothing but the lock was created: {:?}",
        walk(target.path())
    );
}

fn checkpoint_refuses_a_destination_under_the_store_directory() {
    let d = empty_store_data_dir(INPROC);
    let under = d.path().join("store/snaps");
    let o = run(&["checkpoint", "--out", under.to_str().unwrap()], Some(d.path()), &[]);
    assert_eq!(o.code, 2, "--out under store/: {}", o.dump());
    assert!(o.stderr.contains("store directory"), "names the store directory: {}", o.dump());
    assert!(!under.exists(), "nothing was created there");

    let ckpt = d.path().join("store/snapshots");
    let o = run(&["checkpoint"], Some(d.path()), &[("RESTACT_CHECKPOINT_DIR", ckpt.to_str().unwrap())]);
    assert_eq!(o.code, 2, "RESTACT_CHECKPOINT_DIR under store/: {}", o.dump());
    assert!(!ckpt.exists(), "the directory was not created");

    // Beside store/, not under it, is fine.
    let ok = d.path().join("snapshots");
    let o = run(&["checkpoint"], Some(d.path()), &[("RESTACT_CHECKPOINT_DIR", ok.to_str().unwrap())]);
    assert_eq!(o.code, 0, "a checkpoint directory beside store/ works: {}", o.dump());
}

fn copy_tree(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for e in std::fs::read_dir(from).unwrap() {
        let e = e.unwrap();
        let dest = to.join(e.file_name());
        if e.file_type().unwrap().is_dir() {
            copy_tree(&e.path(), &dest);
        } else {
            std::fs::copy(e.path(), dest).unwrap();
        }
    }
}

fn server_refuses_checkpoint_dir_under_store(env: &[(&str, &str)]) {
    let d = empty_store_data_dir(env);
    let ckpt = d.path().join("store/snapshots");
    let mut env = env.to_vec();
    env.push(("RESTACT_CHECKPOINT_DIR", ckpt.to_str().unwrap()));
    match spawn(d.path(), &env, None) {
        Outcome::Exited { code, stderr } => {
            assert_eq!(code, Some(1), "boot refuses: {stderr}");
            assert!(
                stderr.contains("RESTACT_CHECKPOINT_DIR") && stderr.contains("store directory"),
                "names the variable and the store directory: {stderr}"
            );
        }
        Outcome::Booted(_) => panic!("the host booted with its checkpoint directory under store/"),
    }
    assert!(!ckpt.exists(), "nothing was created there");
}

fn the_server_refuses_a_checkpoint_directory_under_the_store_directory() {
    server_refuses_checkpoint_dir_under_store(INPROC);
}

fn the_server_refuses_a_checkpoint_directory_under_the_store_directory_under_process_isolation() {
    server_refuses_checkpoint_dir_under_store(PROCESS);
}

fn restore_refuses_a_snapshot_path_under_the_store_directory() {
    let d = empty_store_data_dir(INPROC);
    let snaps = private_tempdir::private_tempdir();
    let s = snaps.path().join("S");
    let cp = run(&["checkpoint", "--out", s.to_str().unwrap()], Some(d.path()), &[]);
    assert_eq!(cp.code, 0, "setup checkpoint: {}", cp.dump());
    let under = d.path().join("store/snap");
    copy_tree(&s, &under);
    let before = walk(d.path());
    let rs = run(&["restore", "--from", under.to_str().unwrap()], Some(d.path()), &[]);
    assert_eq!(rs.code, 2, "--from under store/: {}", rs.dump());
    assert!(rs.stderr.contains("store directory"), "names the store directory: {}", rs.dump());
    assert_eq!(
        walk(d.path()).into_iter().filter(|p| !p.starts_with("locks")).collect::<Vec<_>>(),
        before.into_iter().filter(|p| !p.starts_with("locks")).collect::<Vec<_>>(),
        "the data directory is unchanged"
    );
}

fn any_top_level_store_entry_is_the_old_layout_at_boot() {
    for name in ["deployments.json", "objects.json", "state", "blobs"] {
        let d = private_tempdir::private_tempdir();
        let p = d.path().join(name);
        if name.ends_with(".json") {
            std::fs::write(&p, "[]").unwrap();
        } else {
            std::os::unix::fs::symlink("/nonexistent-target", &p).unwrap();
        }
        let err = refused_boot(d.path(), name);
        assert!(err.to_lowercase().contains("migrat"), "{name}: the refusal says nothing migrates it:\n{err}");
        assert!(!d.path().join("store").exists(), "{name}: nothing is created under store/");
    }
}

fn a_data_dir_set_to_the_store_directory_is_told_so() {
    let d = empty_store_data_dir(INPROC);
    let err = refused_boot(&d.path().join("store"), "the store directory as the data dir");
    assert!(
        err.contains("store directory") && err.contains("parent"),
        "says it is the store directory and the data dir is its parent:\n{err}"
    );
    assert!(!err.to_lowercase().contains("migrat"), "it is not described as the old layout:\n{err}");
}

#[test]
fn store_subdir_1512_batch_01() {
    batch!(
        layout_in_process,
        layout_process_isolation_worker_creates_nothing_outside_store,
        the_webhook_replay_log_stays_at_the_data_dir_root,
    );
}

#[test]
fn store_subdir_1512_batch_02() {
    batch!(
        an_old_layout_data_dir_is_refused_not_migrated,
        a_store_stamped_with_the_old_format_is_refused,
        checkpoint_and_restore_round_trip_in_process,
    );
}

#[test]
fn store_subdir_1512_batch_03() {
    batch!(
        checkpoint_and_restore_round_trip_process_isolation,
        restoring_an_old_format_snapshot_is_refused_and_changes_nothing,
        restoring_a_snapshot_whose_store_is_a_symlink_is_refused_and_changes_nothing,
    );
}

#[test]
fn store_subdir_1512_batch_04() {
    batch!(
        checkpoint_refuses_a_destination_under_the_store_directory,
        the_server_refuses_a_checkpoint_directory_under_the_store_directory,
        the_server_refuses_a_checkpoint_directory_under_the_store_directory_under_process_isolation,
    );
}

#[test]
fn store_subdir_1512_batch_05() {
    batch!(
        restore_refuses_a_snapshot_path_under_the_store_directory,
        any_top_level_store_entry_is_the_old_layout_at_boot,
        a_data_dir_set_to_the_store_directory_is_told_so,
    );
}
