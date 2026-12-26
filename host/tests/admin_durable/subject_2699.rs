//! restactd#2699 / ADR-0225: `restactd subject refuse | allow | list`, the operator's list of refused subjects.
//! Black-box: every case runs the real `restactd` binary, as the one-shot command or as a host.
//!
//! clap answers an unknown subcommand with exit 2, the code of every refusal here, so each case first
//! refuses a name successfully: a refusal is then one of the input and not of the command.
//!
//! What a refusal does on a running server is `scripts/refuse-subject-test.sh`'s.
//!
//! The count cases need the JS runner (`RESTACT_REQUIRE_JS=1` turns a missing one into a failure). The
//! PostgreSQL cases use `RESTACT_DATABASE_URL` and skip without it (`RESTACT_TEST_REQUIRE_PG=1` makes that a
//! failure); they create databases of their own. Run:
//! `cargo test -p restactd --test admin_durable -- subject_2699::` (PostgreSQL: add `--features postgres`).

use crate::drained;
use crate::kill_on_drop::{KillOnDrop, SpawnOwned};
use crate::private_tempdir;
use crate::require_artifact;
use crate::shared_compile_cache;

use std::collections::BTreeMap;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use drained::Log;

const PROCESS: &[(&str, &str)] = &[("RESTACT_ISOLATION", "process")];
const INPROC: &[(&str, &str)] = &[];
const BACKENDS: [(&str, &[(&str, &str)]); 2] = [("in-process", INPROC), ("process", PROCESS)];
const LIST: &str = "refused-subjects.json";
const LIST_LOCK: &str = "locks/refused-subjects.lock";
const JS_OK: &str = r#"function invoke(i){ return "ok"; }"#;

fn nanos() -> u128 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0)
}

/// The HS256 secret of this run's hosts.
fn secret() -> &'static str {
    static S: OnceLock<String> = OnceLock::new();
    S.get_or_init(|| format!("subject-2699-{:0>12}-{:0>24}", std::process::id(), nanos()))
}

// ---- running the command -----------------------------------------------------------------------

struct Out {
    code: i32,
    stdout: String,
    stderr: String,
}

impl Out {
    fn dump(&self) -> String {
        let cut = |s: &str| s.chars().take(2000).collect::<String>();
        format!("exit {}\nstdout: {:?}\nstderr: {:?}", self.code, cut(&self.stdout), cut(&self.stderr))
    }
}

/// Every variable the command or a host reads, cleared before a run's own environment is applied.
const CLEARED: &[&str] = &[
    "RESTACT_DATA_DIR",
    "RESTACT_DATABASE_URL",
    "RESTACT_ISOLATION",
    "RESTACT_JWT_SECRET",
    "RESTACT_ADMIN_RESET",
    "RESTACT_ADMIN_CHECKPOINT",
    "RESTACT_CHECKPOINT_DIR",
    "RESTACT_CHECKPOINT_KEEP",
    "RESTACT_OBJECT_BINDING",
    "RESTACT_POLICY_INHERITANCE",
    "RESTACT_SEED_DIRS",
    "RESTACT_BIND",
    "RESTACT_PG_ALLOW_PLAINTEXT",
    "RESTACT_SECRETS_URL",
    "RESTACT_SECRETS_MOUNT",
    "RESTACT_LOG",
    "RESTACT_LOG_FORMAT",
    "RESTACT_TRUSTED_IDENTITY_HEADER",
];

fn base_cmd(args: &[&str], dir: Option<&Path>, env: &[(&str, &str)]) -> Command {
    let mut c = Command::new(env!("CARGO_BIN_EXE_restactd"));
    c.args(args).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
    for k in CLEARED {
        c.env_remove(k);
    }
    if let Some(d) = dir {
        c.env("RESTACT_DATA_DIR", d);
    }
    for (k, v) in env {
        c.env(k, v);
    }
    c
}

/// A command that hangs is killed after a minute, so it fails its case (exit -1) and not the run.
fn wait_out(child: KillOnDrop) -> Out {
    let pid = child.id();
    let done = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let d2 = done.clone();
    std::thread::spawn(move || {
        let end = Instant::now() + Duration::from_secs(60);
        while Instant::now() < end {
            if d2.load(std::sync::atomic::Ordering::SeqCst) {
                return;
            }
            std::thread::sleep(Duration::from_millis(100));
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

fn run(args: &[&str], dir: Option<&Path>, env: &[(&str, &str)]) -> Out {
    wait_out(base_cmd(args, dir, env).spawn_owned().expect("spawn restactd"))
}

fn mint(sub: &str) -> String {
    let o = run(&["token", "mint", "--sub", sub, "--ttl", "30m"], None, &[("RESTACT_JWT_SECRET", secret())]);
    assert_eq!(o.code, 0, "token mint failed");
    o.stdout.trim().to_string()
}

/// The store a command works on: a data directory, or a database named in the environment.
#[derive(Clone, Copy)]
struct At<'a> {
    dir: Option<&'a Path>,
    env: &'a [(&'a str, &'a str)],
}

type Listed = BTreeMap<String, (String, String)>;

impl<'a> At<'a> {
    fn dir(d: &'a Path) -> At<'a> {
        At { dir: Some(d), env: &[] }
    }

    fn start(&self, args: &[&str]) -> KillOnDrop {
        let mut a = vec!["subject"];
        a.extend_from_slice(args);
        base_cmd(&a, self.dir, self.env).spawn_owned().expect("spawn restactd")
    }

    fn subject(&self, args: &[&str]) -> Out {
        wait_out(self.start(args))
    }

    fn ok(&self, args: &[&str]) -> Out {
        let o = self.subject(args);
        let shown: String = args.join(" ").chars().take(80).collect();
        assert_eq!(o.code, 0, "restactd subject {shown}: {}", o.dump());
        o
    }

    /// `subject list` as name to (time, note). An entry with no note may leave the last column out.
    fn list(&self) -> Listed {
        let o = self.ok(&["list"]);
        let mut m = Listed::new();
        for l in o.stdout.lines() {
            let f: Vec<&str> = l.split('\t').collect();
            assert!(f.len() == 2 || f.len() == 3, "name, time and note, separated by tabs: {l:?}");
            assert!(f[1].chars().any(|c| c.is_ascii_digit()), "the second column is a time: {l:?}");
            let old = m.insert(f[0].to_string(), (f[1].to_string(), f.get(2).unwrap_or(&"").to_string()));
            assert!(old.is_none(), "one line for each name: {}", o.dump());
        }
        m
    }

    fn names(&self) -> Vec<String> {
        self.list().into_keys().collect()
    }
}

/// Exit 2 for the input, and not because clap does not know the subcommand.
fn usage(o: &Out, what: &str) {
    assert_eq!(o.code, 2, "{what}: {}", o.dump());
    assert_eq!(o.stdout, "", "{what}: nothing on stdout: {}", o.dump());
    assert!(!o.stderr.trim().is_empty(), "{what}: stderr says why: {}", o.dump());
    assert!(!o.stderr.contains("unrecognized subcommand"), "{what}: {}", o.dump());
}

// ---- running a host ----------------------------------------------------------------------------

fn manifest() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

fn js_runner_path() -> Option<PathBuf> {
    let rel = "examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm";
    [
        std::env::var("RESTACT_JS_RUNNER_WASM").ok().map(PathBuf::from),
        Some(manifest().join("..").join(rel)),
        Some(manifest().join("../../../..").join(rel)),
    ]
    .into_iter()
    .flatten()
    .find(|p| p.exists())
}

macro_rules! require_js {
    () => {
        if js_runner_path().is_none() {
            require_artifact::missing(require_artifact::Artifact::Js, "js_runner.wasm");
            return;
        }
    };
}

fn text(log: &Log) -> String {
    String::from_utf8_lossy(&log.lock().unwrap()).into_owned()
}

struct Host {
    child: KillOnDrop,
    base: String,
    stderr: Log,
}

impl Host {
    fn call(&self, tok: Option<&str>, method: &str, path: &str, ctype: &str, body: &[u8]) -> (u16, String) {
        let agent: ureq::Agent = ureq::Agent::config_builder()
            .timeout_global(Some(Duration::from_secs(60)))
            .http_status_as_error(false)
            .proxy(None)
            .build()
            .into();
        let mut r = ureq::http::Request::builder().method(method).uri(format!("{}{path}", self.base));
        if let Some(t) = tok {
            r = r.header("Authorization", format!("Bearer {t}"));
        }
        let mut resp = agent.run(r.header("Content-Type", ctype).body(body).unwrap()).expect("request");
        (resp.status().as_u16(), resp.body_mut().read_to_string().unwrap_or_default())
    }

    fn json(&self, tok: Option<&str>, method: &str, path: &str, body: &str) -> (u16, String) {
        self.call(tok, method, path, "application/json", body.as_bytes())
    }

    fn made(&self, tok: Option<&str>, method: &str, path: &str, body: &str) {
        let (c, b) = self.json(tok, method, path, body);
        assert_eq!(c / 100, 2, "setup: {method} {path}: {c} {b}");
    }

    fn deploy(&self, tok: &str, verb: &str, extra: &str) {
        let q = format!("/act/modules?verb={verb}&kind=action&object=allow&lang=text/javascript&wall_ms=30000{extra}");
        let (c, b) = self.call(Some(tok), "POST", &q, "text/javascript", JS_OK.as_bytes());
        assert_eq!(c, 201, "setup: deploy {verb}: {b}");
    }

    /// SIGTERM, then wait for the process to be gone (the data-directory lock is released at exit).
    fn stop(mut self) {
        let _ = Command::new("kill").arg("-TERM").arg(self.child.id().to_string()).status();
        let end = Instant::now() + Duration::from_secs(30);
        while self.child.try_wait().unwrap().is_none() {
            assert!(Instant::now() < end, "host did not exit after SIGTERM:\n{}", text(&self.stderr));
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

enum Outcome {
    Booted(Host),
    Exited { code: Option<i32>, stderr: String },
}

fn spawn(at: At, env: &[(&str, &str)]) -> Outcome {
    let mut cmd = base_cmd(&[], at.dir, at.env);
    cmd.env("RESTACT_BIND", "127.0.0.1:0").envs(env.iter().copied());
    if let Some(r) = js_runner_path() {
        cmd.env("RESTACT_JS_RUNNER_WASM", r);
    }
    let warm = shared_compile_cache::first_compile_lock(&cmd, &shared_compile_cache::env_runners(&cmd));
    let mut child = cmd.spawn_owned().expect("spawn restactd");
    let (stdout, _out_reader) = drained::spawn_reader(child.stdout.take().unwrap());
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
            warm.warmed(&text(&stdout));
            return Outcome::Booted(Host { child, base, stderr });
        }
        if let Some(st) = child.try_wait().unwrap() {
            drained::finish(&mut err_reader, &stderr, "stderr");
            return Outcome::Exited { code: st.code(), stderr: text(&stderr) };
        }
        assert!(Instant::now() < deadline, "restactd neither booted nor exited in 90s");
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn boot(at: At, env: &[(&str, &str)]) -> Host {
    match spawn(at, env) {
        Outcome::Booted(h) => h,
        Outcome::Exited { code, stderr } => panic!("host exited ({code:?}) instead of booting:\n{stderr}"),
    }
}

/// HS256 auth on top of a backend's variables; implicit binding leaves the ancestor guard out of the setup.
fn auth_env<'a>(backend: &[(&'a str, &'a str)], extra: &[(&'a str, &'a str)]) -> Vec<(&'a str, &'a str)> {
    let mut v: Vec<(&str, &str)> = vec![("RESTACT_JWT_SECRET", secret()), ("RESTACT_OBJECT_BINDING", "implicit")];
    v.extend_from_slice(backend);
    v.extend_from_slice(extra);
    v
}

// ---- files -------------------------------------------------------------------------------------

type Tree = BTreeMap<String, Option<Vec<u8>>>;

/// Every file under `dir` as relative path to bytes (a directory is an empty entry). `skip_locks` leaves
/// out `locks/`, whose holder text any command that takes a lock may rewrite.
fn tree(dir: &Path, skip_locks: bool) -> Tree {
    fn walk(root: &Path, cur: &Path, skip_locks: bool, out: &mut Tree) {
        for e in std::fs::read_dir(cur).unwrap() {
            let p = e.unwrap().path();
            let rel = p.strip_prefix(root).unwrap().to_string_lossy().into_owned();
            if skip_locks && rel == "locks" {
                continue;
            }
            if p.is_dir() {
                out.insert(format!("{rel}/"), None);
                walk(root, &p, skip_locks, out);
            } else {
                out.insert(rel, Some(std::fs::read(&p).unwrap()));
            }
        }
    }
    let mut out = Tree::new();
    walk(dir, dir, skip_locks, &mut out);
    out
}

fn top(dir: &Path) -> Vec<String> {
    let mut v: Vec<String> =
        std::fs::read_dir(dir).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
    v.sort();
    v
}

fn copy_into(from: &Path, to: &Path) {
    let st = Command::new("cp").arg("-a").arg(format!("{}/.", from.display())).arg(to).status().unwrap();
    assert!(st.success(), "cp -a {} {}", from.display(), to.display());
}

/// A private copy of one stopped host's data directory: a store root with one object and no list.
fn store() -> tempfile::TempDir {
    static BASE: OnceLock<tempfile::TempDir> = OnceLock::new();
    let base = BASE.get_or_init(|| {
        let d = private_tempdir::private_tempdir();
        let h = boot(At::dir(d.path()), &auth_env(INPROC, &[]));
        h.made(Some(&mint("kim")), "PUT", "/act/things/a", r#"{"v":"kept"}"#);
        h.stop();
        assert!(!d.path().join(LIST).exists(), "a server creates no list");
        d
    });
    let d = private_tempdir::private_tempdir();
    copy_into(base.path(), d.path());
    d
}

fn list_bytes(dir: &Path) -> Vec<u8> {
    std::fs::read(dir.join(LIST)).unwrap_or_else(|e| panic!("{LIST} beside store/: {e}; {:?}", top(dir)))
}

// ---- the command (D1, D2) ----------------------------------------------------------------------

fn round_trip(at: At) {
    assert!(at.list().is_empty(), "an empty list prints no line");
    at.ok(&["refuse", "sam", "--note", "left the company"]);
    let said = at.ok(&["refuse", "agent-7"]);
    assert!(
        format!("{}{}", said.stdout, said.stderr).to_lowercase().contains("server"),
        "says that servers apply it when they next read the list: {}",
        said.dump()
    );
    let first = at.list();
    assert_eq!(first.keys().collect::<Vec<_>>(), ["agent-7", "sam"]);
    assert_eq!(first["sam"].1, "left the company");
    assert_eq!(first["agent-7"].1, "", "no note was given");

    // Longer than a second, so a time that moved shows whatever precision the list prints.
    std::thread::sleep(Duration::from_millis(1500));
    at.ok(&["refuse", "sam", "--note", "laptop stolen"]);
    let second = at.list();
    assert_eq!(second.len(), 2, "a second refusal adds no entry: {second:?}");
    assert_eq!(second["sam"], (first["sam"].0.clone(), "laptop stolen".to_string()), "first time, new note");
    at.ok(&["refuse", "sam"]);
    assert_eq!(at.list(), second, "a refusal without a note keeps the one there is");

    let absent = at.ok(&["allow", "nobody"]);
    assert!(!absent.stderr.trim().is_empty(), "says on stderr that the name is not listed: {}", absent.dump());
    assert_eq!(at.list(), second, "allowing an absent name changes nothing");
    at.ok(&["allow", "sam"]);
    assert_eq!(at.names(), ["agent-7"]);
    at.ok(&["allow", "agent-7"]);
    assert!(at.list().is_empty());
}

fn fs_refuse_list_allow_round_trip() {
    let d = store();
    round_trip(At::dir(d.path()));
}

/// Printable text no compressor shortens: PostgreSQL compresses an index entry before it measures it.
fn long_name(len: usize) -> String {
    const ABC: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789";
    let mut x = 0x9e37_79b9_7f4a_7c15u64;
    (0..len)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            ABC[(x >> 32) as usize % ABC.len()] as char
        })
        .collect()
}

fn accepted_names(at: At) {
    for n in ["sam", "Sam", "sub:sam", "sam smith", "client:ci", "zoë"] {
        at.ok(&["refuse", n]);
    }
    at.ok(&["refuse", "--", "-x"]);
    let mut want = vec!["sam", "Sam", "sub:sam", "sam smith", "client:ci", "zoë", "-x"];
    want.sort_unstable();
    assert_eq!(at.names(), want, "names are compared byte by byte");
    at.ok(&["allow", "sam"]);
    at.ok(&["allow", "--", "-x"]);
    want.retain(|n| *n != "sam" && *n != "-x");
    assert_eq!(at.names(), want, "allow takes the exact name off and no other");
    for n in want {
        at.ok(&["allow", n]);
    }

    // Two names that differ in the last byte only, so a key cut short would merge them.
    let stem = long_name(6000);
    let (a, b) = (format!("{stem}a"), format!("{stem}b"));
    at.ok(&["refuse", &a]);
    at.ok(&["refuse", &b]);
    assert!(at.names() == [a.clone(), b.clone()], "both long names are listed whole");
    at.ok(&["allow", &a]);
    assert!(at.names() == [b.clone()], "one long name is allowed again");
    at.ok(&["allow", &b]);
}

fn fs_names_that_are_accepted() {
    let d = store();
    accepted_names(At::dir(d.path()));
}

fn refused_input(at: At) {
    at.ok(&["refuse", "sam", "--note", "first"]);
    let before = at.list();
    for n in [
        "",
        " ",
        "\t",
        "\u{a0}",
        " sam",
        "sam ",
        "sam\n",
        "\u{2003}sam",
        "sam\u{a0}",
        "sa\tm",
        "sa\nm",
        "sa\u{1b}m",
        "sa\u{7f}m",
        "sa\u{85}m",
        "anonymous",
    ] {
        usage(&at.subject(&["refuse", n]), &format!("the name {n:?}"));
        assert_eq!(at.list(), before, "the name {n:?} left the list as it was");
    }
    usage(&at.subject(&["refuse", "-x"]), "a name that begins with - and does not follow --");
    usage(&at.subject(&["refuse"]), "no name");

    // Characters, not bytes: 500 two-byte ones fit.
    let (fits, over) = ("é".repeat(500), "é".repeat(501));
    at.ok(&["refuse", "kim", "--note", &fits]);
    assert_eq!(at.list()["kim"].1, fits);
    let before = at.list();
    for (what, note) in [("501 characters", over.as_str()), ("LF", "one\ntwo"), ("CRLF", "one\r\ntwo")] {
        usage(&at.subject(&["refuse", "sam", "--note", note]), &format!("a note with {what}"));
        usage(&at.subject(&["refuse", "new", "--note", note]), &format!("a new name whose note has {what}"));
        assert_eq!(at.list(), before, "a note with {what} left the list as it was");
    }
}

fn fs_names_and_notes_that_are_refused() {
    let d = store();
    refused_input(At::dir(d.path()));
}

/// The list file with its one entry (for `marker`) repeated for every name in `names`, whichever JSON
/// container the entries are in: an array of entries, or an object keyed by name.
fn grown(raw: &[u8], marker: &str, names: &[String]) -> String {
    use serde_json::Value;
    fn grow(v: &mut Value, marker: &str, names: &[String]) -> bool {
        let has = |v: &Value| v.to_string().contains(marker);
        let renamed = |v: &Value, n: &str| serde_json::from_str(&v.to_string().replace(marker, n)).unwrap();
        match v {
            Value::Array(a) => {
                let Some(one) = a.iter().find(|e| has(e)).cloned() else { return false };
                *a = names.iter().map(|n| renamed(&one, n)).collect();
                true
            }
            Value::Object(m) => {
                if let Some(one) = m.remove(marker) {
                    m.extend(names.iter().map(|n| (n.clone(), renamed(&one, n))));
                    return true;
                }
                m.values_mut().any(|v| has(v) && grow(v, marker, names))
            }
            _ => false,
        }
    }
    let mut v: Value = serde_json::from_slice(raw).expect("the list is one JSON document");
    assert!(grow(&mut v, marker, names), "no container of entries in the list: {v}");
    v.to_string()
}

fn the_list_holds_a_thousand_names() {
    let d = store();
    let at = At::dir(d.path());
    let name = |i: usize| format!("person-{i:04}");
    at.ok(&["refuse", &name(0)]);
    let all: Vec<String> = (0..999).map(name).collect();
    std::fs::write(d.path().join(LIST), grown(&list_bytes(d.path()), &name(0), &all)).unwrap();
    assert_eq!(at.names(), all, "setup: the command reads the list this test extended to 999 names");

    at.ok(&["refuse", &name(999)]);
    assert_eq!(at.list().len(), 1000, "a thousand names fit");
    let full = list_bytes(d.path());
    usage(&at.subject(&["refuse", "one-too-many"]), "the 1,001st name");
    assert_eq!(list_bytes(d.path()), full, "a refused name leaves the file as it was");
    at.ok(&["refuse", &name(500), "--note", "again"]);
    let l = at.list();
    assert_eq!((l.len(), l[&name(500)].1.as_str()), (1000, "again"), "a listed name on a full list");
    at.ok(&["allow", &name(0)]);
    at.ok(&["refuse", "one-too-many"]);
    assert_eq!(at.list().len(), 1000, "an allowed name makes room");
}

/// How many of `noun` the output reports: the one number in the first clause that has the noun and a number.
fn count(o: &Out, noun: &str) -> u64 {
    let low = o.stdout.to_lowercase().replace(" and ", ",");
    for clause in low.split(['\n', ',', ';', '.']) {
        if !clause.contains(noun) {
            continue;
        }
        let n: Vec<u64> = clause.split(|c: char| !c.is_alphanumeric()).filter_map(|w| w.parse().ok()).collect();
        match n[..] {
            [] => {}
            [one] => return one,
            _ => panic!("several numbers beside {noun:?} in {clause:?}: {}", o.dump()),
        }
    }
    panic!("no number of {noun:?} is reported: {}", o.dump());
}

fn counts(o: &Out) -> [u64; 4] {
    ["schedule", "subscription", "hook", "verb"].map(|noun| count(o, noun))
}

/// `who` gets one object, one ordinary verb and `n` of each kind of work that needs no token.
fn give_work(h: &Host, who: &str, n: [usize; 4]) {
    let tok = mint(who);
    let t = Some(tok.as_str());
    h.made(t, "PUT", &format!("/act/{who}/desk"), r#"{"k":"v"}"#);
    h.deploy(&tok, &format!("{who}/desk:tick"), "");
    for _ in 0..n[0] {
        let b = format!(r#"{{"target":"{who}/desk:tick","intervalSeconds":3600}}"#);
        h.made(t, "POST", "/act/schedules", &b);
    }
    for _ in 0..n[1] {
        let b = format!(r#"{{"topic":"{who}/desk","target":"{who}/desk:tick"}}"#);
        h.made(t, "POST", "/act/subscriptions", &b);
    }
    for i in 0..n[2] {
        h.deploy(&tok, &format!("{who}/item{i}:onCreate"), "");
    }
    for i in 0..n[3] {
        h.deploy(&tok, &format!("{who}/desk:elev{i}"), "&runs_as=owner&invoker=1&exec=public");
    }
}

/// Counted beside the live server and again after it stopped.
fn owned_work_is_counted(at: At) {
    let h = boot(at, &auth_env(INPROC, &[]));
    give_work(&h, "sam", [1, 1, 1, 1]);
    give_work(&h, "kim", [2, 3, 4, 5]);
    let see = |when: &str| {
        assert_eq!(counts(&at.ok(&["refuse", "sam"])), [1, 1, 1, 1], "sam, {when}");
        assert_eq!(counts(&at.ok(&["refuse", "kim"])), [2, 3, 4, 5], "kim, {when}");
        assert_eq!(counts(&at.ok(&["refuse", "smaug"])), [0; 4], "a name that owns nothing, {when}");
    };
    see("beside the server");
    assert_eq!(at.names(), ["kim", "sam", "smaug"], "a name with four zeros is stored all the same");
    h.stop();
    see("with the server stopped");
}

fn fs_refuse_counts_the_work_that_stops() {
    require_js!();
    let d = store();
    owned_work_is_counted(At::dir(d.path()));
}

/// Every form of the command, for a refusal that does not depend on which one it is.
const FORMS: [&[&str]; 3] = [&["refuse", "sam"], &["allow", "sam"], &["list"]];

fn without_a_store_root_is_exit_2() {
    let ok = store();
    At::dir(ok.path()).ok(&["refuse", "sam"]);

    for form in FORMS {
        let o = At { dir: None, env: &[] }.subject(form);
        usage(&o, &format!("{form:?} on an in-memory host"));
    }

    let parent = private_tempdir::private_tempdir();
    let p = parent.path();
    for sub in ["empty", "no-format/store", "foreign/store", "list-only"] {
        std::fs::create_dir_all(p.join(sub)).unwrap();
    }
    std::fs::write(p.join("foreign/store/format.json"), r#"{"format":"restact-fsstore/999","createdAt":1}"#).unwrap();
    std::fs::copy(ok.path().join(LIST), p.join("list-only").join(LIST)).unwrap();
    std::fs::write(p.join("a-file"), "x").unwrap();
    let before = tree(p, false);
    for name in ["missing", "empty", "no-format", "foreign", "list-only", "a-file"] {
        let dir = p.join(name);
        for form in FORMS {
            let o = At::dir(&dir).subject(form);
            usage(&o, &format!("{form:?} on {name}"));
            assert!(o.stderr.contains(dir.to_str().unwrap()), "names the directory: {}", o.dump());
            assert_eq!(tree(p, false), before, "{form:?} on {name} created or changed something");
        }
    }
}

fn a_held_list_is_exit_6() {
    let d = store();
    let at = At::dir(d.path());
    at.ok(&["refuse", "sam"]);
    let before = list_bytes(d.path());

    std::fs::create_dir_all(d.path().join("locks")).unwrap();
    let lock =
        std::fs::OpenOptions::new().write(true).create(true).truncate(false).open(d.path().join(LIST_LOCK)).unwrap();
    lock.try_lock().expect("the test holds the list's lock");
    let t0 = Instant::now();
    assert_eq!(at.names(), ["sam"], "reading changes nothing and needs no lock");
    let children = [at.start(&["refuse", "kim"]), at.start(&["allow", "sam"])];
    for (child, what) in children.into_iter().zip(["refuse", "allow"]) {
        let o = wait_out(child);
        let waited = t0.elapsed();
        assert_eq!(o.code, 6, "{what} under a held lock: {}", o.dump());
        assert!((5..40).contains(&waited.as_secs()), "{what} waits about 10 s, not {waited:?}");
    }
    assert_eq!(list_bytes(d.path()), before, "a busy command changes nothing");

    lock.unlock().unwrap();
    at.ok(&["refuse", "kim"]);
    assert_eq!(at.names(), ["kim", "sam"], "control: the lock was what they waited for");
}

fn at_once(at: At) {
    at.ok(&["refuse", "old"]);
    let new: Vec<String> = (0..7).map(|i| format!("person-{i}")).collect();
    let mut running = vec![at.start(&["allow", "old"])];
    running.extend(new.iter().map(|n| at.start(&["refuse", n])));
    for child in running {
        let o = wait_out(child);
        assert_eq!(o.code, 0, "one of eight commands at once: {}", o.dump());
    }
    assert_eq!(at.names(), new, "every change landed");
}

fn fs_commands_at_once_all_land() {
    let d = store();
    at_once(At::dir(d.path()));
}

fn it_works_while_a_server_holds_the_directory() {
    for (bname, be) in BACKENDS {
        let d = store();
        let at = At::dir(d.path());
        let h = boot(at, &auth_env(be, &[]));
        let held = std::fs::File::open(d.path().join("locks/data-dir.lock")).unwrap();
        assert!(held.try_lock().is_err(), "[{bname}] setup: the server holds the data directory");
        at.ok(&["refuse", "sam", "--note", "beside a server"]);
        assert_eq!(at.names(), ["sam"], "[{bname}]");
        at.ok(&["allow", "sam"]);
        assert!(at.list().is_empty(), "[{bname}]");
        let (c, b) = h.json(None, "GET", "/healthz", "");
        assert_eq!(c, 200, "[{bname}] the server still answers: {b}");
        h.stop();
    }
}

// ---- the file (D2) -----------------------------------------------------------------------------

fn the_file_is_replaced_in_one_step_and_never_removed() {
    let d = store();
    let at = At::dir(d.path());
    let before = top(d.path());
    at.ok(&["refuse", "sam"]);
    let mut want = before;
    want.push(LIST.to_string());
    want.sort();
    assert_eq!(top(d.path()), want, "the list is the one new file beside store/");

    // A reader that opened the file before a change still reads the whole earlier list.
    for args in [&["refuse", "kim"][..], &["allow", "kim"], &["allow", "sam"]] {
        let old = list_bytes(d.path());
        let mut open = std::fs::File::open(d.path().join(LIST)).unwrap();
        at.ok(args);
        assert_ne!(list_bytes(d.path()), old, "{args:?} changed the file");
        let mut seen = Vec::new();
        open.read_to_end(&mut seen).unwrap();
        assert_eq!(seen, old, "{args:?} wrote into the file instead of replacing it");
        assert_eq!(top(d.path()), want, "{args:?} left nothing else behind");
    }
    assert!(!String::from_utf8_lossy(&list_bytes(d.path())).contains("sam"), "the last allow leaves an empty list");
    assert!(at.list().is_empty());
    boot(at, &auth_env(INPROC, &[])).stop();
}

/// Neither the command nor a server takes a damaged list for a shorter one.
fn a_damaged_list_stops_the_command_and_the_start() {
    let d = store();
    let at = At::dir(d.path());
    let path = d.path().join(LIST);
    at.ok(&["refuse", "sam", "--note", "left"]);
    at.ok(&["refuse", "kim"]);
    let whole = list_bytes(d.path());
    boot(at, &auth_env(INPROC, &[])).stop();

    let names_the_file = |code: Option<i32>, stderr: &str, what: &str| {
        assert_eq!(code, Some(1), "{what}: {stderr}");
        assert!(stderr.contains(LIST), "{what} names the file: {stderr}");
    };
    let refuses = |what: &str, (bname, be): (&str, &[(&str, &str)])| {
        for form in FORMS {
            let o = at.subject(form);
            names_the_file(Some(o.code), &o.stderr, &format!("{form:?}, {what}"));
            assert_eq!(o.stdout, "", "{form:?}, {what}: {}", o.dump());
        }
        match spawn(at, &auth_env(be, &[])) {
            Outcome::Booted(_) => panic!("[{bname}] a server started with {what}"),
            Outcome::Exited { code, stderr } => names_the_file(code, &stderr, &format!("[{bname}] a start, {what}")),
        }
    };

    // A line end after the document is no part of it, so the last cut takes the last byte that counts.
    let len = whole.trim_ascii_end().len();
    for (i, cut) in [0, 1, len / 4, len / 2, len * 3 / 4, len - 1].into_iter().enumerate() {
        std::fs::write(&path, &whole[..cut]).unwrap();
        refuses(&format!("the list cut after {cut} of {len} bytes"), BACKENDS[i % 2]);
        assert_eq!(list_bytes(d.path()), whole[..cut], "a damaged list is left for the operator");
    }
    std::fs::write(&path, &whole[1..]).unwrap();
    refuses("the list without its first byte", BACKENDS[0]);

    std::fs::remove_file(&path).unwrap();
    std::fs::create_dir(&path).unwrap();
    refuses("a directory in the list's place", BACKENDS[0]);
    std::fs::remove_dir(&path).unwrap();

    for (_, be) in BACKENDS {
        boot(at, &auth_env(be, &[])).stop();
    }
    assert!(at.list().is_empty(), "a missing list refuses nobody");
}

// ---- reset, checkpoint and restore (D7) --------------------------------------------------------

fn a_reset_keeps_the_list() {
    for (bname, be) in BACKENDS {
        let d = store();
        let at = At::dir(d.path());
        at.ok(&["refuse", "sam", "--note", "left"]);
        let (before, bytes) = (at.list(), list_bytes(d.path()));
        let h = boot(at, &auth_env(be, &[("RESTACT_ADMIN_RESET", "sub:op")]));
        let kim = mint("kim");
        assert_eq!(h.json(Some(&kim), "GET", "/act/things/a", "").0, 200, "[{bname}] setup: there is data to wipe");
        let (c, b) = h.json(Some(&mint("op")), "POST", "/admin/reset", "");
        assert_eq!(c, 200, "[{bname}] reset: {b}");
        assert_eq!(h.json(Some(&kim), "GET", "/act/things/a", "").0, 404, "[{bname}] the reset wiped the store");
        assert_eq!(list_bytes(d.path()), bytes, "[{bname}] the reset left the list");
        assert_eq!(at.list(), before, "[{bname}]");
        h.stop();
    }
}

fn checkpoint(dir: &Path, out: &Path) {
    let o = run(&["checkpoint", "--out", out.to_str().unwrap()], Some(dir), &[]);
    assert_eq!(o.code, 0, "checkpoint: {}", o.dump());
}

fn restore(dir: &Path, from: &Path) -> Out {
    run(&["restore", "--from", from.to_str().unwrap()], Some(dir), &[])
}

fn restored(dir: &Path, from: &Path) {
    let o = restore(dir, from);
    assert_eq!(o.code, 0, "restore: {}", o.dump());
    assert!(dir.join("store/format.json").is_file(), "the store is in place: {:?}", top(dir));
}

fn a_checkpoint_copies_the_list() {
    let d = store();
    let at = At::dir(d.path());
    at.ok(&["refuse", "sam", "--note", "left"]);
    let bytes = list_bytes(d.path());
    let work = private_tempdir::private_tempdir();
    let s = work.path().join("S");
    checkpoint(d.path(), &s);
    assert_eq!(list_bytes(&s), bytes, "an offline snapshot has the list beside store/");

    let h = boot(at, &auth_env(INPROC, &[("RESTACT_ADMIN_CHECKPOINT", "sub:op")]));
    let (c, b) = h.json(Some(&mint("op")), "POST", "/admin/checkpoint", "");
    assert_eq!(c / 100, 2, "live checkpoint: {c} {b}");
    let snaps = d.path().join("snapshots");
    let made = top(&snaps);
    assert_eq!(made.len(), 1, "one live snapshot: {made:?}");
    assert_eq!(list_bytes(&snaps.join(&made[0])), bytes, "a live snapshot has it too");
    h.stop();
}

/// Snapshots of one store: with `sam` on the list, and with no list.
fn snapshots(work: &Path) -> (PathBuf, PathBuf) {
    let d = store();
    let (with, without) = (work.join("with"), work.join("without"));
    checkpoint(d.path(), &without);
    At::dir(d.path()).ok(&["refuse", "sam", "--note", "from the snapshot"]);
    checkpoint(d.path(), &with);
    assert!(with.join(LIST).is_file() && !without.join(LIST).exists(), "a snapshot has a list when the store has");
    (with, without)
}

fn a_restore_never_replaces_a_list() {
    let work = private_tempdir::private_tempdir();
    let (with, without) = snapshots(work.path());

    let live = store();
    let at = At::dir(live.path());
    at.ok(&["refuse", "kim", "--note", "live"]);
    let bytes = list_bytes(live.path());
    for (what, s) in [("another list", &with), ("no list", &without)] {
        restored(live.path(), s);
        assert_eq!(list_bytes(live.path()), bytes, "the live list stays when the snapshot has {what}");
    }
    assert_eq!(at.names(), ["kim"]);

    // An empty list is a list: every name on it was allowed again.
    at.ok(&["allow", "kim"]);
    restored(live.path(), &with);
    assert!(at.list().is_empty(), "an empty live list stays empty");

    let bare = private_tempdir::private_tempdir();
    std::fs::write(bare.path().join(LIST), &bytes).unwrap();
    restored(bare.path(), &with);
    assert_eq!(list_bytes(bare.path()), bytes, "a directory that holds only a list takes a restore and keeps it");
    assert_eq!(At::dir(bare.path()).names(), ["kim"]);
}

fn a_restore_brings_the_list_where_there_is_none() {
    let work = private_tempdir::private_tempdir();
    let (with, without) = snapshots(work.path());

    let d = store();
    restored(d.path(), &without);
    assert!(!d.path().join(LIST).exists(), "control: a snapshot without a list brings none");
    restored(d.path(), &with);
    let at = At::dir(d.path());
    assert_eq!(at.list()["sam"].1, "from the snapshot");
    boot(at, &auth_env(INPROC, &[])).stop();

    let fresh = private_tempdir::private_tempdir();
    restored(fresh.path(), &with);
    assert_eq!(At::dir(fresh.path()).names(), ["sam"], "an empty directory gets it as well");

    // Verified with the rest of the snapshot, before anything is replaced.
    let bad = work.path().join("bad");
    std::fs::create_dir(&bad).unwrap();
    copy_into(&with, &bad);
    let list = list_bytes(&with);
    std::fs::write(bad.join(LIST), &list[..list.len() / 2]).unwrap();
    let d = store();
    let before = tree(d.path(), true);
    let o = restore(d.path(), &bad);
    assert_eq!(o.code, 1, "a snapshot with a damaged list: {}", o.dump());
    assert_eq!(tree(d.path(), true), before, "and the directory is as it was");
}

// ---- PostgreSQL --------------------------------------------------------------------------------

#[cfg(feature = "postgres")]
mod pg {
    use super::*;

    pub fn url() -> Option<String> {
        match std::env::var("RESTACT_DATABASE_URL").ok().filter(|s| !s.is_empty()) {
            Some(u) => Some(u),
            None => {
                assert!(
                    std::env::var("RESTACT_TEST_REQUIRE_PG").is_err(),
                    "RESTACT_TEST_REQUIRE_PG is set but RESTACT_DATABASE_URL is not"
                );
                eprintln!("SKIP: RESTACT_DATABASE_URL unset");
                None
            }
        }
    }

    fn with_db(base: &str, db: &str) -> String {
        let auth = base.find("://").map(|i| i + 3).unwrap();
        let slash = base[auth..].find('/').map(|i| auth + i).unwrap();
        let q = base[slash..].find('?').map(|i| slash + i).unwrap_or(base.len());
        format!("{}/{db}{}", &base[..slash], &base[q..])
    }

    pub fn psql(url: &str, sql: &str) -> String {
        let o = Command::new("psql")
            .args(["-X", "-A", "-t", "-v", "ON_ERROR_STOP=1", "-c", sql, url])
            .output()
            .expect("psql on PATH");
        assert!(o.status.success(), "psql {sql}: {}", String::from_utf8_lossy(&o.stderr));
        String::from_utf8_lossy(&o.stdout).trim().to_string()
    }

    /// A database of its own, dropped at the end.
    pub struct Db {
        admin: String,
        name: String,
        pub url: String,
    }

    impl Db {
        pub fn create(base: &str) -> Db {
            static N: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
            let n = N.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let name = format!("subject2699_{}_{}_{n}", std::process::id(), nanos() % 10u128.pow(19));
            psql(base, &format!("CREATE DATABASE {name}"));
            Db { admin: base.to_string(), url: with_db(base, &name), name }
        }

        pub fn env(&self) -> Vec<(&str, &str)> {
            vec![("RESTACT_DATABASE_URL", self.url.as_str()), ("RESTACT_PG_ALLOW_PLAINTEXT", "1")]
        }

        pub fn tables(&self) -> String {
            psql(&self.url, "SELECT count(*) FROM information_schema.tables WHERE table_schema = 'public'")
        }
    }

    impl Drop for Db {
        fn drop(&mut self) {
            let _ = Command::new("psql")
                .args(["-X", "-c", &format!("DROP DATABASE IF EXISTS {} WITH (FORCE)", self.name), &self.admin])
                .output();
        }
    }
}

/// `case` on a new database, beside the server that migrated it.
#[cfg(feature = "postgres")]
fn beside_a_node(case: fn(At)) {
    let Some(base) = pg::url() else { return };
    let db = pg::Db::create(&base);
    let env = db.env();
    let at = At { dir: None, env: &env };
    let node = boot(at, &auth_env(INPROC, &[]));
    case(at);
    node.stop();
}

#[cfg(feature = "postgres")]
fn pg_refuse_list_allow_round_trip() {
    beside_a_node(round_trip);
}

#[cfg(feature = "postgres")]
fn pg_names_that_are_accepted() {
    beside_a_node(accepted_names);
}

#[cfg(feature = "postgres")]
fn pg_names_and_notes_that_are_refused() {
    beside_a_node(refused_input);
}

#[cfg(feature = "postgres")]
fn pg_commands_at_once_all_land() {
    beside_a_node(at_once);
}

#[cfg(feature = "postgres")]
fn pg_refuse_counts_the_work_that_stops() {
    require_js!();
    let Some(base) = pg::url() else { return };
    let db = pg::Db::create(&base);
    owned_work_is_counted(At { dir: None, env: &db.env() });
}

#[cfg(feature = "postgres")]
fn pg_a_database_without_the_table_is_exit_2_and_is_not_migrated() {
    let Some(base) = pg::url() else { return };
    let db = pg::Db::create(&base);
    let env = db.env();
    let at = At { dir: None, env: &env };
    let refused = |what: &str| {
        let before = db.tables();
        for form in FORMS {
            let o = at.subject(form);
            usage(&o, &format!("{form:?} on {what}"));
            assert!(o.stderr.to_lowercase().contains("server"), "says to start the server first: {}", o.dump());
            assert_eq!(db.tables(), before, "{form:?} on {what} created a table");
        }
    };
    boot(at, &auth_env(INPROC, &[])).stop();
    at.ok(&["refuse", "sam"]);
    pg::psql(&db.url, "DROP TABLE refused_subjects");
    refused("a database without the table");
    pg::psql(&db.url, "DROP SCHEMA public CASCADE; CREATE SCHEMA public");
    refused("an empty database");
}

#[cfg(feature = "postgres")]
fn pg_an_unreachable_database_is_exit_1() {
    let password = format!("pw{}", nanos());
    let url = format!("postgres://op:{password}@127.0.0.1:1/db?sslmode=disable");
    let env = [("RESTACT_DATABASE_URL", url.as_str()), ("RESTACT_PG_ALLOW_PLAINTEXT", "1")];
    for form in FORMS {
        let o = At { dir: None, env: &env }.subject(form);
        assert!(!o.stderr.contains(&password) && !o.stdout.contains(&password), "{form:?} prints the password");
        assert_eq!(o.code, 1, "{form:?}: {}", o.dump());
        assert_eq!(o.stdout, "", "{form:?}: {}", o.dump());
    }
}

// ---- batches -----------------------------------------------------------------------------------

#[test]
fn subject_2699_batch_01() {
    batch!(
        fs_refuse_list_allow_round_trip,
        fs_names_that_are_accepted,
        fs_names_and_notes_that_are_refused,
        the_list_holds_a_thousand_names,
        fs_refuse_counts_the_work_that_stops,
    );
}

#[test]
fn subject_2699_batch_02() {
    batch!(
        without_a_store_root_is_exit_2,
        a_held_list_is_exit_6,
        fs_commands_at_once_all_land,
        it_works_while_a_server_holds_the_directory,
    );
}

#[test]
fn subject_2699_batch_03() {
    batch!(the_file_is_replaced_in_one_step_and_never_removed, a_damaged_list_stops_the_command_and_the_start);
}

#[test]
fn subject_2699_batch_04() {
    batch!(
        a_reset_keeps_the_list,
        a_checkpoint_copies_the_list,
        a_restore_never_replaces_a_list,
        a_restore_brings_the_list_where_there_is_none,
    );
}

#[cfg(feature = "postgres")]
#[test]
fn subject_2699_batch_05() {
    batch!(
        pg_refuse_list_allow_round_trip,
        pg_names_that_are_accepted,
        pg_names_and_notes_that_are_refused,
        pg_commands_at_once_all_land,
    );
}

#[cfg(feature = "postgres")]
#[test]
fn subject_2699_batch_06() {
    batch!(
        pg_refuse_counts_the_work_that_stops,
        pg_a_database_without_the_table_is_exit_2_and_is_not_migrated,
        pg_an_unreachable_database_is_exit_1,
    );
}
