//! restact#392 / ADR-0131: `restactd reown`, the offline door to ADR-0111's ownership move.
//! Black-box: every case runs the real `restactd` binary, as the one-shot command or (to seed a
//! store, to prove the HTTP route's answer, or to stand beside the command) as a host.
//!
//! Written before the subcommand exists. Every case first runs a passing control, so a red run
//! names the missing behaviour of `reown` and not a broken harness: with no `reown` subcommand
//! clap answers a usage error (exit 2), which is why a refusal test asserts the refusal's own
//! reason text and an untouched store, never the exit code alone.
//!
//! Seeding. A host with HS256 auth and `RESTACT_OBJECT_BINDING=implicit` (ancestor guard off)
//! lets bob, carol and an open host's anonymous caller write the tree below. `base_store`
//! builds it once per executor backend and each test copies it (`cp -a`).
//!
//! ```text
//! anon/a, anon/b           ownerless (written on an open host)        verb anon/v:run  (anonymous)
//! ws/acme                  bob     ws/acme/x, ws/acme/deep/y, ws/acme/secrets/k   bob
//! ws/acme/carols           carol   ws/acme0 (sibling prefix)           bob
//! ws/acme:v ws/acme:elev(runs_as=owner, invoker) ws/acme/{id}:onCreate ws/acme/x:onCreate
//! ws/acme/{id}/leaf:act    bob     ws/acme0:v bob          ws/acme:cv carol
//! ws/acme/deep/{id}:onCreate and :onChange   carol (hooks that record a hit if they fire)
//! ```
//!
//! Needs the JS runner (`RESTACT_REQUIRE_JS=1` turns a missing one into a failure). Ports: the
//! hosts bind `127.0.0.1:0`; the PostgreSQL cells use `RESTACT_DATABASE_URL` and are skipped
//! without it (`RESTACT_TEST_REQUIRE_PG=1` makes that a failure). Run:
//! `cargo test -p restactd --test admin_durable -- reown_offline_392:: --test-threads=1`
//! (PostgreSQL cells: add `--features postgres`).

use crate::bloat_log::bloat_log;
use crate::drained;
use crate::kill_on_drop::{KillOnDrop, SpawnOwned};
use crate::private_tempdir;
use crate::require_artifact;
use crate::shared_compile_cache;

use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

const SECRET: &str = "reown-392-test-secret-0123456789abcdef-xyz";
const PROCESS: &[(&str, &str)] = &[("RESTACT_ISOLATION", "process")];
const INPROC: &[(&str, &str)] = &[];
const BACKENDS: [(&str, &[(&str, &str)]); 2] = [("in-process", INPROC), ("process", PROCESS)];
/// Every real run needs these: `--yes` (off a terminal) and `--no-secrets` (D5).
const GO: &[&str] = &["--yes", "--no-secrets"];
const JS_OK: &str = r#"function invoke(i){ return "ok"; }"#;
const JS_WHO: &str = r#"function invoke(i){ return JSON.stringify({subj: caller.subject()||null}); }"#;
/// A hook that records a hit on carol's own object when it fires.
const JS_HIT: &str = r#"function invoke(i){
  var e = {}; try { e = JSON.parse(i); } catch (x) {}
  var o = String(e.object || e.target || "direct").replace(/[^A-Za-z0-9]/g, "_");
  try { obj.setAt("carol/hits", "fired_" + o, "1"); } catch (x) {}
  return "ok";
}"#;
const MARKER: &str = "RESTORE-IN-PROGRESS.json";

// ---- fixtures ---------------------------------------------------------------------------------

fn manifest() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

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

macro_rules! require_js {
    () => {
        if js_runner_path().is_none() {
            require_artifact::missing(require_artifact::Artifact::Js, "js_runner.wasm");
            return;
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
    fn dump(&self) -> String {
        format!("exit {}\nstdout: {:?}\nstderr: {:?}", self.code, self.stdout, self.stderr)
    }
    fn lines(&self) -> Vec<&str> {
        self.stdout.lines().collect()
    }
    fn done(&self) -> Option<&str> {
        self.stdout.lines().rev().find(|l| l.starts_with("done "))
    }
    fn items(&self, kind: &str) -> Vec<&str> {
        let p = format!("{kind} ");
        self.stdout.lines().filter(|l| l.starts_with(&p)).collect()
    }
}

/// Every variable the command or a host reads, cleared before a run's own environment is applied.
const CLEARED: &[&str] = &[
    "RESTACT_DATA_DIR",
    "RESTACT_DATABASE_URL",
    "RESTACT_ISOLATION",
    "RESTACT_JWT_SECRET",
    "RESTACT_ADMIN_REOWN",
    "RESTACT_ADMIN_CHECKPOINT",
    "RESTACT_OBJECT_BINDING",
    "RESTACT_POLICY_INHERITANCE",
    "RESTACT_BIND",
    "RESTACT_PG_ALLOW_PLAINTEXT",
    "RESTACT_SECRETS_URL",
    "RESTACT_SECRETS_MOUNT",
    "RESTACT_LOG",
    "RESTACT_LOG_FORMAT",
    "RESTACT_TRUSTED_IDENTITY_HEADER",
    "OTEL_EXPORTER_OTLP_ENDPOINT",
    "OTEL_EXPORTER_OTLP_TRACES_ENDPOINT",
    "OTEL_EXPORTER_OTLP_LOGS_ENDPOINT",
    "OTEL_SDK_DISABLED",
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

fn wait_out(child: KillOnDrop, limit: u64) -> Out {
    let pid = child.id();
    let done = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let d2 = done.clone();
    std::thread::spawn(move || {
        let end = Instant::now() + Duration::from_secs(limit);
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

fn run(args: &[&str], dir: Option<&Path>, env: &[(&str, &str)]) -> Out {
    wait_out(base_cmd(args, dir, env).spawn_owned().expect("spawn restactd"), 180)
}

/// `restactd reown --from F --to T --path P <extra...>` on `dir`.
fn go(dir: &Path, from: &str, to: &str, path: &str, extra: &[&str], env: &[(&str, &str)]) -> Out {
    let mut a = vec!["reown", "--from", from, "--to", to, "--path", path];
    a.extend_from_slice(extra);
    run(&a, Some(dir), env)
}

fn gogo(dir: &Path, from: &str, to: &str, path: &str, extra: &[&str]) -> Out {
    let mut e = GO.to_vec();
    e.extend_from_slice(extra);
    go(dir, from, to, path, &e, &[])
}

fn shell_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', r"'\''"))
}

fn pty_cmdline(args: &[&str]) -> String {
    // no-first-compile-lock: an offline command, it boots no runner
    let mut s = shell_quote(env!("CARGO_BIN_EXE_restactd"));
    for a in args {
        s.push(' ');
        s.push_str(&shell_quote(a));
    }
    s
}

/// Run on a pseudo-terminal (util-linux `script`), so stdin and stderr are a terminal. The
/// terminal merges stdout and stderr: everything lands in `Out::stdout`, CR removed.
fn spawn_pty(args: &[&str], dir: &Path, env: &[(&str, &str)]) -> KillOnDrop {
    let mut c = Command::new("script");
    c.args(["-qefc", &pty_cmdline(args), "/dev/null"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for k in CLEARED {
        c.env_remove(k);
    }
    c.env("RESTACT_DATA_DIR", dir);
    for (k, v) in env {
        c.env(k, v);
    }
    c.spawn_owned().expect("spawn script (util-linux)")
}

fn run_pty(args: &[&str], dir: &Path, env: &[(&str, &str)], input: &str) -> Out {
    let mut child = spawn_pty(args, dir, env);
    {
        let mut sin = child.stdin.take().unwrap();
        let _ = sin.write_all(input.as_bytes());
    }
    let mut o = wait_out(child, 120);
    o.stdout = o.stdout.replace('\r', "");
    o
}

fn mint(sub: &str) -> String {
    let o = run(&["token", "mint", "--sub", sub, "--ttl", "30m"], None, &[("RESTACT_JWT_SECRET", SECRET)]);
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
}

fn agent() -> ureq::Agent {
    ureq::Agent::config_builder()
        .timeout_global(Some(Duration::from_secs(60)))
        .http_status_as_error(false)
        .proxy(None)
        .build()
        .into()
}

impl Host {
    fn stderr(&self) -> String {
        text(&self.stderr)
    }
    fn call(&self, tok: Option<&str>, method: &str, path: &str, ctype: &str, body: &[u8]) -> (u16, String) {
        let mut r = ureq::http::Request::builder().method(method).uri(format!("{}{path}", self.base));
        if let Some(t) = tok {
            r = r.header("Authorization", format!("Bearer {t}"));
        }
        let r = r.header("Content-Type", ctype).body(body).unwrap();
        let mut resp = agent().run(r).expect("request");
        (resp.status().as_u16(), resp.body_mut().read_to_string().unwrap_or_default())
    }
    fn get(&self, tok: Option<&str>, path: &str) -> (u16, String) {
        let mut r = ureq::http::Request::builder().uri(format!("{}{path}", self.base));
        if let Some(t) = tok {
            r = r.header("Authorization", format!("Bearer {t}"));
        }
        let mut resp = agent().run(r.body(()).unwrap()).expect("request");
        (resp.status().as_u16(), resp.body_mut().read_to_string().unwrap_or_default())
    }
    fn put(&self, tok: Option<&str>, path: &str) -> u16 {
        self.call(tok, "PUT", &format!("/act/{path}"), "application/json", br#"{"k":"v"}"#).0
    }
    /// Deploy a JS verb; `{`/`}` in the route are percent-encoded here.
    fn deploy(&self, tok: Option<&str>, verb: &str, src: &str, extra: &str) -> u16 {
        let v = verb.replace('{', "%7B").replace('}', "%7D");
        let q = format!("/act/modules?verb={v}&kind=action&object=allow&lang=text/javascript&wall_ms=30000{extra}");
        self.call(tok, "POST", &q, "text/javascript", src.as_bytes()).0
    }
    fn json(&self, tok: &str, path: &str) -> serde_json::Value {
        let (c, b) = self.get(Some(tok), path);
        assert_eq!(c, 200, "GET {path}: {b}");
        serde_json::from_str(&b).unwrap_or_else(|e| panic!("GET {path}: {e}: {b}"))
    }
    fn reown(&self, tok: &str, body: &serde_json::Value) -> (u16, String) {
        self.call(Some(tok), "POST", "/admin/reown", "application/json", body.to_string().as_bytes())
    }
    /// SIGTERM, then wait for the PROCESS to be gone (the lock is released at exit).
    fn stop(mut self) {
        let _ = Command::new("kill").arg("-TERM").arg(self.child.id().to_string()).status();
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

fn spawn(dir: Option<&Path>, env: &[(&str, &str)]) -> Outcome {
    let mut cmd = base_cmd(&[], dir, env);
    cmd.env("RESTACT_BIND", "127.0.0.1:0");
    if let Some(r) = js_runner_path() {
        cmd.env("RESTACT_JS_RUNNER_WASM", r);
    }
    for (k, v) in env {
        cmd.env(k, v);
    }
    let warm = shared_compile_cache::first_compile_lock(&cmd, &shared_compile_cache::env_runners(&cmd));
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
            warm.warmed(&text(&stdout));
            return Outcome::Booted(Host { child, base, stderr });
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
    match spawn(Some(dir), env) {
        Outcome::Booted(h) => h,
        Outcome::Exited { code, stderr } => panic!("host exited ({code:?}) instead of booting:\n{stderr}"),
    }
}

/// HS256 auth, implicit binding (ancestor guard off), on top of a backend's variables.
fn auth_env<'a>(backend: &[(&'a str, &'a str)], extra: &[(&'a str, &'a str)]) -> Vec<(&'a str, &'a str)> {
    let mut v: Vec<(&str, &str)> = vec![("RESTACT_JWT_SECRET", SECRET), ("RESTACT_OBJECT_BINDING", "implicit")];
    v.extend_from_slice(backend);
    v.extend_from_slice(extra);
    v
}

// ---- file helpers ------------------------------------------------------------------------------

type Tree = BTreeMap<String, Option<Vec<u8>>>;

/// Every file under `dir` as relative path to bytes (a directory is an empty entry). `skip_locks`
/// leaves out `locks/`, whose holder text any command that takes the lock rewrites.
fn tree(dir: &Path, skip_locks: bool) -> Tree {
    fn walk(root: &Path, cur: &Path, skip_locks: bool, out: &mut Tree) {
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
    let mut out = Tree::new();
    walk(dir, dir, skip_locks, &mut out);
    out
}

fn copy_tree(from: &Path, to: &Path) {
    let st = Command::new("cp").arg("-a").arg(from).arg(to).status().unwrap();
    assert!(st.success(), "cp -a {} {}", from.display(), to.display());
}

/// A private copy of a store root.
fn fresh(base: &Path) -> tempfile::TempDir {
    let d = private_tempdir::private_tempdir();
    let st = Command::new("cp").arg("-a").arg(format!("{}/.", base.display())).arg(d.path()).status().unwrap();
    assert!(st.success(), "cp -a base");
    d
}

/// Blank the `updated` stamp's body (`at` and `subject`), the two members a reown legitimately
/// writes differently on its two doors (ADR-0131 D2: the HTTP operator, or `restactd:reown`).
/// Works on the raw text of a state file, where the stamp is an escaped JSON string.
fn scrub_updated(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = String::with_capacity(s.len());
    let mut i = 0;
    while i < b.len() {
        if s[i..].starts_with("updated") {
            let mut j = i + "updated".len();
            while j < b.len() && (b[j] == b'\\' || b[j] == b'"') {
                j += 1;
            }
            if j + 1 < b.len() && b[j] == b':' && b[j + 1] == b'{' {
                if let Some(end) = s[j..].find('}') {
                    out.push_str("updated<stamp>");
                    i = j + end + 1;
                    continue;
                }
            }
        }
        let ch = s[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn scrubbed(t: &Tree) -> BTreeMap<String, Option<String>> {
    t.iter().map(|(k, v)| (k.clone(), v.as_ref().map(|b| scrub_updated(&String::from_utf8_lossy(b))))).collect()
}

/// Blank the replay-floor mark's value. The two doors take it from different sources by design (ADR-0158
/// D2 bus epoch, D3 no mark without a durable log), so only its presence is compared, separately.
fn scrub_floor(s: &str) -> String {
    const K: &str = "\"$replay-floor\":\"";
    let Some(i) = s.find(K) else { return s.to_string() };
    let v = i + K.len();
    let Some(q) = s[v..].find('"') else { return s.to_string() };
    let mut end = v + q + 1;
    let mut start = i;
    if s[end..].starts_with(',') {
        end += 1;
    } else if s[..start].ends_with(',') {
        start -= 1;
    }
    format!("{}{}", &s[..start], &s[end..])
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

const SERVER_TEXT: &[u8] = b"{\"holder\":\"server\",\"pid\":1,\"since\":1,\"build\":\"test\"}\n";
const OTHER_TEXT: &[u8] = b"{\"holder\":\"restore\",\"pid\":1,\"since\":1,\"build\":\"test\"}\n";

fn enc(route: &str) -> String {
    route.replace('{', "%7B").replace('}', "%7D")
}

// ---- seeding -----------------------------------------------------------------------------------

/// Seed a store (a data directory, or the database in `env`) with the module-doc tree. `dir` is
/// `None` for PostgreSQL. The hosts are stopped before returning.
fn seed(dir: Option<&Path>, env: &[(&str, &str)]) {
    // Ownerless items: an open host (no auth) writes them.
    {
        let mut open: Vec<(&str, &str)> = vec![("RESTACT_OBJECT_BINDING", "implicit")];
        open.extend_from_slice(env);
        let h = match spawn(dir, &open) {
            Outcome::Booted(h) => h,
            Outcome::Exited { code, stderr } => panic!("seed host exited ({code:?}):\n{stderr}"),
        };
        assert_eq!(h.put(None, "anon/a") / 100, 2, "anon/a");
        assert_eq!(h.put(None, "anon/b") / 100, 2, "anon/b");
        assert_eq!(h.deploy(None, "anon/v:run", JS_OK, ""), 201, "anon verb");
        h.stop();
    }
    let all = auth_env(env, &[]);
    let h = match spawn(dir, &all) {
        Outcome::Booted(h) => h,
        Outcome::Exited { code, stderr } => panic!("seed host exited ({code:?}):\n{stderr}"),
    };
    let (bob, carol) = (mint("bob"), mint("carol"));
    for p in ["ws/acme", "ws/acme/x", "ws/acme/deep/y", "ws/acme0", "ws/acme/secrets/k"] {
        assert_eq!(h.put(Some(&bob), p) / 100, 2, "bob creates {p}");
    }
    for p in ["ws/acme/carols", "carol/hits"] {
        assert_eq!(h.put(Some(&carol), p) / 100, 2, "carol creates {p}");
    }
    for (verb, extra) in [
        ("ws/acme:v", ""),
        ("ws/acme:elev", "&runs_as=owner&invoker=1&exec=public"),
        ("ws/acme/{id}:onCreate", ""),
        ("ws/acme/x:onCreate", ""),
        ("ws/acme/{id}/leaf:act", ""),
        ("ws/acme0:v", ""),
    ] {
        let src = if verb.ends_with(":elev") { JS_WHO } else { JS_OK };
        assert_eq!(h.deploy(Some(&bob), verb, src, extra), 201, "bob deploys {verb}");
    }
    assert_eq!(h.deploy(Some(&carol), "ws/acme:cv", JS_OK, ""), 201, "carol deploys ws/acme:cv");
    for hook in ["ws/acme/deep/{id}:onCreate", "ws/acme/deep/{id}:onChange"] {
        assert_eq!(h.deploy(Some(&carol), hook, JS_HIT, ""), 201, "carol deploys {hook}");
    }
    h.stop();
}

/// The seeded store for each backend, built once per test binary run.
fn base_store(backend: usize) -> PathBuf {
    static BASES: [OnceLock<PathBuf>; 2] = [OnceLock::new(), OnceLock::new()];
    BASES[backend]
        .get_or_init(|| {
            let d = private_tempdir::private_tempdir();
            let p = d.path().to_path_buf();
            Box::leak(Box::new(d));
            seed(Some(&p), BACKENDS[backend].1);
            p
        })
        .clone()
}

fn plain_base() -> PathBuf {
    base_store(0)
}

/// The numbers the seeded tree gives `bob -> alice` at `ws/acme` with `--subtree`.
const SUBTREE_OBJECTS: u64 = 4; // ws/acme, ws/acme/x, ws/acme/deep/y, ws/acme/secrets/k

fn counts(done: &str) -> (u64, u64, u64) {
    let f = |k: &str| -> u64 {
        done.split(' ').find_map(|t| t.strip_prefix(k)).unwrap_or_else(|| panic!("no {k} in {done:?}")).parse().unwrap()
    };
    (f("verbs="), f("objects="), f("secret-slots-skipped="))
}

/// A real run's refusal contract: exit `code`, nothing on stdout, `needle` on stderr, and the
/// store (locks included) exactly as it was.
fn refused(o: &Out, code: i32, needle: &str, dir: &Path, before: &Tree, what: &str) {
    assert_eq!(o.code, code, "[{what}] {}", o.dump());
    assert_eq!(o.stdout, "", "[{what}] nothing on stdout: {}", o.dump());
    assert!(o.stderr.contains(needle), "[{what}] stderr names {needle:?}: {}", o.dump());
    assert_eq!(&tree(dir, false), before, "[{what}] the store changed");
}

// =================================================================================================
// D1: the command, its grammar and its values
// =================================================================================================

/// ADR-0131 D1 "ADR-0124's grammar holds ... a usage error exits 2 with clap's message on stderr"
/// and "`--path` is required".
fn d1_usage_errors_exit_2_with_clap_on_stderr() {
    require_js!();
    let d = fresh(&plain_base());
    let ok = go(d.path(), "bob", "alice", "ws/acme", &["--dry-run", "--no-secrets"], &[]);
    assert_eq!(ok.code, 0, "control: the command exists and a dry run works: {}", ok.dump());
    assert!(ok.done().is_some(), "control: {}", ok.dump());
    let before = tree(d.path(), false);
    let cases: &[(&str, &[&str])] = &[
        ("no --from", &["reown", "--to", "alice", "--path", "ws/acme", "--yes", "--no-secrets"]),
        ("no --to", &["reown", "--from", "bob", "--path", "ws/acme", "--yes", "--no-secrets"]),
        ("no --path", &["reown", "--from", "bob", "--to", "alice", "--yes", "--no-secrets"]),
        (
            "unknown flag",
            &["reown", "--from", "bob", "--to", "alice", "--path", "ws/acme", "--bogus", "--yes", "--no-secrets"],
        ),
        (
            "a value that begins with -",
            &["reown", "--from", "-x", "--to", "alice", "--path", "ws/acme", "--yes", "--no-secrets"],
        ),
        (
            "a positional",
            &["reown", "--from", "bob", "--to", "alice", "--path", "ws/acme", "extra", "--yes", "--no-secrets"],
        ),
    ];
    for (what, args) in cases {
        let o = run(args, Some(d.path()), &[]);
        assert_eq!(o.code, 2, "[{what}] {}", o.dump());
        assert_eq!(o.stdout, "", "[{what}] {}", o.dump());
        assert!(
            o.stderr.contains("--") || o.stderr.to_lowercase().contains("usage"),
            "[{what}] clap's message: {}",
            o.dump()
        );
        assert_eq!(tree(d.path(), false), before, "[{what}] a usage error touches nothing");
    }
    // A value that begins with `-` is accepted in the `--from=-x` form only.
    let eq = run(
        &["reown", "--from=-x", "--to", "alice", "--path", "ws/acme", "--dry-run", "--no-secrets"],
        Some(d.path()),
        &[],
    );
    assert_eq!(eq.code, 0, "{}", eq.dump());
    assert!(eq.done().is_some_and(|l| l.contains("from=-x")), "{}", eq.dump());
}

/// ADR-0131 D1 "every ADR-0111 D3 refusal exits 2 with the route's reason text, before the store
/// is opened"; D8 "a value ADR-0111 D3 refuses" is exit 2. The reason strings are the handler's.
fn d1_value_refusals_exit_2_with_the_routes_reason_and_before_the_store_is_opened() {
    require_js!();
    let d = fresh(&plain_base());
    let ok = gogo(d.path(), "bob", "alice", "ws/acme", &["--dry-run"]);
    assert_eq!(ok.code, 0, "control: {}", ok.dump());
    let before = tree(d.path(), false);
    const PATH_MSG: &str = "'path' is not a data-plane object path";
    let cases: Vec<(&str, &str, &str, &str, &str)> = vec![
        ("same", "bob", "bob", "ws/acme", "'from' and 'to' must differ"),
        ("to anonymous", "bob", "anonymous", "ws/acme", "'to' must not be 'anonymous'"),
        ("to client:", "bob", "client:svc", "ws/acme", "'to' must not begin 'client:' (reserved for client actors)"),
        ("leading slash", "bob", "alice", "/ws/acme", PATH_MSG),
        ("act prefix", "bob", "alice", "act/ws", PATH_MSG),
        ("verb segment", "bob", "alice", "ws/acme:v", PATH_MSG),
        ("reserved topic", "bob", "alice", "ws/@topic", PATH_MSG),
        ("dot-dot", "bob", "alice", "ws/../x", PATH_MSG),
        ("empty segment", "bob", "alice", "ws//x", PATH_MSG),
        ("empty path", "bob", "alice", "", PATH_MSG),
        ("delegation path", "bob", "alice", "tokens/grants", PATH_MSG),
        ("empty from", "", "alice", "ws/acme", "'from' must be non-empty and free of control characters"),
        ("padded from", " bob", "alice", "ws/acme", "'from' must not have leading or trailing whitespace"),
        ("control char in to", "bob", "al\u{1}ice", "ws/acme", "'to' must be non-empty and free of control characters"),
    ];
    for (what, from, to, path, reason) in &cases {
        let o = gogo(d.path(), from, to, path, &[]);
        refused(&o, 2, reason, d.path(), &before, what);
        let dry = gogo(d.path(), from, to, path, &["--dry-run"]);
        refused(&dry, 2, reason, d.path(), &before, &format!("{what}, dry run"));
    }
    // Before the store is opened: against a directory that is no store, the value refusal still
    // wins and the directory is not created.
    let parent = private_tempdir::private_tempdir();
    let missing = parent.path().join("no-such-dir");
    let o = gogo(&missing, "bob", "bob", "ws/acme", &[]);
    assert_eq!(o.code, 2, "{}", o.dump());
    assert!(o.stderr.contains("'from' and 'to' must differ"), "the value is refused before the store: {}", o.dump());
    assert!(!missing.exists(), "the directory was created");
}

/// ADR-0131 D1 "`from: anonymous` is allowed".
fn d1_from_anonymous_is_allowed() {
    require_js!();
    let d = fresh(&plain_base());
    let o = gogo(d.path(), "anonymous", "alice", "anon", &["--subtree", "--dry-run"]);
    assert_eq!(o.code, 0, "{}", o.dump());
    let (v, ob, _) = counts(o.done().expect("done line"));
    assert_eq!((v, ob), (1, 2), "the ownerless verb and two ownerless objects: {}", o.dump());
}

/// ADR-0131 D1 "It reads no authentication setting and not `RESTACT_ADMIN_REOWN`, needs no token,
/// and runs whether or not the server's configuration has authentication": settings a server
/// would refuse to start with change nothing here.
fn d1_reads_no_authentication_setting_and_not_admin_reown() {
    require_js!();
    let d = fresh(&plain_base());
    let o = go(
        d.path(),
        "bob",
        "alice",
        "ws/acme0",
        &["--subtree", "--yes", "--no-secrets"],
        &[
            ("RESTACT_JWT_SECRET", "short"),
            ("RESTACT_ADMIN_REOWN", "public"),
            ("RESTACT_TRUSTED_IDENTITY_HEADER", "X-User"),
            ("RESTACT_OIDC_ISSUER", "https://nowhere.invalid"),
        ],
    );
    assert_eq!(o.code, 0, "{}", o.dump());
    assert_eq!(
        counts(o.done().unwrap()).0 + counts(o.done().unwrap()).1,
        2,
        "ws/acme0 and ws/acme0:v moved: {}",
        o.dump()
    );
    assert!(
        !o.stderr.contains("RESTACT_ADMIN_REOWN"),
        "the route's setting is never read or warned about: {}",
        o.dump()
    );
}

/// ADR-0131 D1 "off a terminal without `--yes`, exit 2 before opening the store, with the message
/// the client uses"; `--dry-run` never needs it.
fn d1_a_real_move_off_a_terminal_without_yes_exits_2_before_the_store_is_opened() {
    require_js!();
    let d = fresh(&plain_base());
    let dry = go(d.path(), "bob", "alice", "ws/acme", &["--dry-run", "--no-secrets"], &[]);
    assert_eq!(dry.code, 0, "control: a dry run needs no --yes: {}", dry.dump());
    let before = tree(d.path(), false);
    let o = go(d.path(), "bob", "alice", "ws/acme", &["--no-secrets"], &[]);
    refused(
        &o,
        2,
        "refusing to move ownership from bob to alice without confirmation",
        d.path(),
        &before,
        "stdin null",
    );
    assert!(o.stderr.contains("--yes"), "the message says how to proceed: {}", o.dump());
    // Piped input is still not a terminal: an answer on stdin is not read.
    let mut c = base_cmd(
        &["reown", "--from", "bob", "--to", "alice", "--path", "ws/acme", "--no-secrets"],
        Some(d.path()),
        &[],
    );
    c.stdin(Stdio::piped());
    let mut child = c.spawn_owned().unwrap();
    // reown never reads it, so it may exit before the write lands; a broken pipe is that, not a failure.
    if let Err(e) = child.stdin.take().unwrap().write_all(b"y\n") {
        assert_eq!(e.kind(), std::io::ErrorKind::BrokenPipe, "write to reown's stdin: {e}");
    }
    let piped = wait_out(child, 120);
    refused(&piped, 2, "--yes", d.path(), &before, "stdin piped");
    let yes = gogo(d.path(), "bob", "alice", "ws/acme", &[]);
    assert_eq!(yes.code, 0, "control: with --yes it moves: {}", yes.dump());
}

/// ADR-0131 D1 prompt: on a terminal it selects first, asks
/// `Move <v> verbs and <o> objects that <from> owns under <path> to <to>? [y/N]`, anything but
/// `y`/`yes` exits 2 with `not confirmed; nothing was moved`.
fn d1_the_terminal_prompt_confirms_or_declines() {
    require_js!();
    let args = ["reown", "--from", "bob", "--to", "alice", "--path", "ws/acme", "--subtree", "--no-secrets"];
    let probe = fresh(&plain_base());
    let dry = gogo(probe.path(), "bob", "alice", "ws/acme", &["--subtree", "--dry-run"]);
    assert_eq!(dry.code, 0, "{}", dry.dump());
    let (v, o, _) = counts(dry.done().unwrap());
    assert!(v > 0 && o > 0, "setup: something to move: {}", dry.dump());
    let prompt = format!("Move {v} verbs and {o} objects that bob owns under ws/acme to alice? [y/N]");
    for answer in ["y\n", "yes\n"] {
        let d = fresh(&plain_base());
        let r = run_pty(&args, d.path(), &[], answer);
        assert_eq!(r.code, 0, "[{answer:?}] {}", r.dump());
        assert!(r.stdout.contains(&prompt), "[{answer:?}] the prompt: {}", r.dump());
        assert!(r.stdout.contains("done from=bob to=alice"), "[{answer:?}] it moved: {}", r.dump());
        let again = gogo(d.path(), "bob", "alice", "ws/acme", &["--subtree", "--dry-run"]);
        assert_eq!(
            counts(again.done().unwrap()).0 + counts(again.done().unwrap()).1,
            0,
            "[{answer:?}] nothing left to move"
        );
    }
    for answer in ["n\n", "no\n", "\n", "maybe\n", ""] {
        let d = fresh(&plain_base());
        let before = tree(d.path(), true);
        let r = run_pty(&args, d.path(), &[], answer);
        assert_eq!(r.code, 2, "[{answer:?}] {}", r.dump());
        assert!(r.stdout.contains(&prompt), "[{answer:?}] it asked: {}", r.dump());
        assert!(r.stdout.contains("not confirmed; nothing was moved"), "[{answer:?}] {}", r.dump());
        assert!(!r.stdout.contains("done from="), "[{answer:?}] {}", r.dump());
        assert_eq!(tree(d.path(), true), before, "[{answer:?}] a declined prompt moves nothing");
    }
}

/// ADR-0131 D1 "An empty selection asks nothing, and `--dry-run` never asks."
fn d1_an_empty_selection_and_a_dry_run_never_ask() {
    require_js!();
    let d = fresh(&plain_base());
    let empty = run_pty(
        &["reown", "--from", "bob", "--to", "alice", "--path", "nothing/here", "--no-secrets"],
        d.path(),
        &[],
        "n\n",
    );
    assert_eq!(empty.code, 0, "{}", empty.dump());
    assert!(!empty.stdout.contains("[y/N]"), "an empty selection asks nothing: {}", empty.dump());
    assert!(empty.stdout.contains("done from=bob"), "{}", empty.dump());
    let dry = run_pty(
        &["reown", "--from", "bob", "--to", "alice", "--path", "ws/acme", "--dry-run", "--no-secrets"],
        d.path(),
        &[],
        "",
    );
    assert_eq!(dry.code, 0, "{}", dry.dump());
    assert!(!dry.stdout.contains("[y/N]"), "a dry run never asks: {}", dry.dump());
    // Control: the same terminal and arguments without --dry-run does ask.
    let real = run_pty(
        &["reown", "--from", "bob", "--to", "alice", "--path", "ws/acme", "--no-secrets"],
        d.path(),
        &[],
        "n\n",
    );
    assert_eq!(real.code, 2, "{}", real.dump());
    assert!(real.stdout.contains("[y/N]"), "control: it asks: {}", real.dump());
}

/// ADR-0131 D1 "The command builds no executor ... compiles and runs no verb, fires no hook and
/// publishes no event." The runner path points nowhere, carol's `onChange` and `onCreate` hooks
/// sit on the moved objects, and none of them may fire; a create afterwards proves they can.
fn d1_no_executor_no_verb_runs_and_no_hook_fires() {
    require_js!();
    let d = fresh(&plain_base());
    // A valid runner is on offer, so an executor the command wrongly built would load it and run
    // the hooks; the control below shows the hook does fire once a server serves the store.
    let runner = js_runner_path().expect("require_js! guarantees a runner").to_string_lossy().into_owned();
    let o = go(
        d.path(),
        "bob",
        "alice",
        "ws/acme",
        &["--subtree", "--yes", "--no-secrets"],
        &[("RESTACT_JS_RUNNER_WASM", runner.as_str()), ("RESTACT_ISOLATION", "process")],
    );
    assert_eq!(o.code, 0, "{}", o.dump());
    assert!(
        o.items("object").iter().any(|l| l.ends_with("ws/acme/deep/y")),
        "setup: the object under carol's hooks moved: {}",
        o.dump()
    );
    let h = boot(d.path(), &auth_env(INPROC, &[]));
    let carol = mint("carol");
    std::thread::sleep(Duration::from_millis(500));
    let hits = h.json(&carol, "/act/carol/hits");
    assert!(!hits.to_string().contains("fired_"), "a hook fired during the move: {hits}");
    // Control: a create under the same pattern does fire the hook (a bounded wait).
    assert_eq!(h.put(Some(&carol), "ws/acme/deep/zz") / 100, 2, "carol creates under the hook");
    let end = Instant::now() + Duration::from_secs(30);
    loop {
        let hits = h.json(&carol, "/act/carol/hits");
        if hits.to_string().contains("fired_ws_acme_deep_zz") {
            break;
        }
        assert!(Instant::now() < end, "control: the hook never fired, so the check above proves nothing: {hits}");
        std::thread::sleep(Duration::from_millis(100));
    }
}

// =================================================================================================
// The move itself (D3 filesystem, D5 what carries over, D6 actor, D7 lines)
// =================================================================================================

/// What a finished `bob -> alice` move at `ws/acme` (subtree) leaves, read over HTTP on a host
/// started on the store. `subject` is who the provenance stamp must name. `history` is the
/// `(deployedBy, history)` of two verbs captured before the move.
fn assert_moved_state(h: &Host, subject: &str, history: &BTreeMap<String, serde_json::Value>) {
    let (alice, bob, carol) = (mint("alice"), mint("bob"), mint("carol"));
    let owner = |tok: &str, p: &str| -> String {
        let v = h.json(tok, &format!("/act/{p}?meta=policy"));
        v["owner"].as_str().unwrap_or("anonymous").to_string()
    };
    let verb_owner = |tok: &str, route: &str| -> String {
        let v = h.json(tok, &format!("/act/{}/policy", enc(route)));
        v["owner"].as_str().unwrap_or("<none>").to_string()
    };
    for p in ["ws/acme", "ws/acme/x", "ws/acme/deep/y", "ws/acme/secrets/k"] {
        assert_eq!(owner(&alice, p), "alice", "object {p} moved");
    }
    assert_eq!(owner(&bob, "ws/acme0"), "bob", "a sibling that shares the prefix stays");
    assert_eq!(owner(&carol, "ws/acme/carols"), "carol", "another owner's object under the path stays");
    for route in ["ws/acme:v", "ws/acme:elev", "ws/acme/{id}:onCreate", "ws/acme/x:onCreate", "ws/acme/{id}/leaf:act"] {
        assert_eq!(verb_owner(&alice, route), "alice", "verb {route} moved");
    }
    assert_eq!(verb_owner(&bob, "ws/acme0:v"), "bob", "a sibling's verb stays");
    assert_eq!(verb_owner(&carol, "ws/acme:cv"), "carol", "another owner's verb stays");
    // Elevation is cleared (ADR-0111 D4): no runsAs, no invoker grant.
    let m = h.json(&alice, &format!("/act/{}/meta", enc("ws/acme:elev")));
    assert!(m["verb"].get("runsAs").is_none(), "runs_as is cleared: {m}");
    assert!(m["verb"].get("invoker").is_none(), "the invoker grant is cleared: {m}");
    // A lifecycle hook is paused; a plain verb is not.
    for hook in ["ws/acme/{id}:onCreate", "ws/acme/x:onCreate"] {
        let m = h.json(&alice, &format!("/act/{}/meta", enc(hook)));
        assert_eq!(m["paused"], serde_json::json!(true), "{hook} is paused: {m}");
        assert!(m["verb"].get("paused").is_none(), "{hook}: paused is not in verb: {m}");
    }
    let m = h.json(&alice, &format!("/act/{}/meta", enc("ws/acme:v")));
    assert!(m.get("paused").is_none(), "a plain verb is not paused: {m}");
    // Deployer and history are kept.
    for (route, before) in history {
        let after = h.json(&alice, &format!("/act/{}/history", enc(route)));
        assert_eq!(after["deployedBy"], before["deployedBy"], "{route}: deployedBy is kept");
        assert_eq!(after["history"], before["history"], "{route}: history is kept");
    }
    // Provenance: a moved object's `updated.subject` names the actor and carries no `actor`.
    let p = h.json(&alice, "/act/ws/acme/x?meta=provenance");
    assert_eq!(p["updated"]["subject"], serde_json::json!(subject), "updated.subject: {p}");
    assert!(p["updated"].get("actor").is_none(), "no actor on a reown stamp: {p}");
    assert_eq!(p["created"]["subject"], serde_json::json!("bob"), "created is untouched: {p}");
    // A create under the paused hook logs that it did not fire.
    assert_eq!(h.put(Some(&carol), "ws/acme/paused-probe") / 100, 2, "carol creates under the paused hook");
    let end = Instant::now() + Duration::from_secs(30);
    while !h.stderr().contains("not fired: paused by an operator reown") {
        assert!(Instant::now() < end, "no 'not fired: paused by an operator reown' line:\n{}", h.stderr());
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn capture_history(h: &Host) -> BTreeMap<String, serde_json::Value> {
    let bob = mint("bob");
    ["ws/acme:v", "ws/acme:elev"]
        .iter()
        .map(|r| (r.to_string(), h.json(&bob, &format!("/act/{}/history", enc(r)))))
        .collect()
}

/// Harness control (green today): carol's seeded hooks record a hit when an object is created
/// under them, so "no hit" after a move means the hook did not fire.
fn seeded_hooks_record_a_hit_when_they_fire() {
    require_js!();
    let d = fresh(&plain_base());
    let h = boot(d.path(), &auth_env(INPROC, &[]));
    let carol = mint("carol");
    assert_eq!(h.put(Some(&carol), "ws/acme/deep/zz") / 100, 2);
    let end = Instant::now() + Duration::from_secs(30);
    loop {
        let hits = h.json(&carol, "/act/carol/hits");
        if hits.to_string().contains("fired_ws_acme_deep_zz") {
            break;
        }
        assert!(Instant::now() < end, "the seeded hook never recorded a hit: {hits}");
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// The reference: the HTTP door satisfies the very assertions the command is held to, apart from
/// the stamp's subject. (This one passes today; it keeps `assert_moved_state` honest.)
fn http_door_reference_satisfies_the_post_state_assertions() {
    require_js!();
    for (i, (name, be)) in BACKENDS.iter().enumerate() {
        let d = fresh(&base_store(i));
        let env = auth_env(be, &[("RESTACT_ADMIN_REOWN", "sub:op")]);
        let h = boot(d.path(), &env);
        let hist = capture_history(&h);
        let body = serde_json::json!({"from":"bob","to":"alice","path":"ws/acme","subtree":true});
        let (c, b) = h.reown(&mint("op"), &body);
        assert_eq!(c, 200, "[{name}] {b}");
        assert_moved_state(&h, "op", &hist);
    }
}

/// ADR-0131 D3 (a real move holds the lock and moves), D5 (what carries over), D6 (actor and
/// audit line), D7 (the lines), on both executor backends for the host that reads the result.
fn filesystem_move_carries_over_what_the_adr_says_and_names_restactd_reown() {
    require_js!();
    for (i, (name, be)) in BACKENDS.iter().enumerate() {
        let d = fresh(&base_store(i));
        let hist = {
            let h = boot(d.path(), &auth_env(be, &[]));
            let hist = capture_history(&h);
            h.stop();
            hist
        };
        let dry = gogo(d.path(), "bob", "alice", "ws/acme", &["--subtree", "--dry-run"]);
        assert_eq!(dry.code, 0, "[{name}] control: the command exists: {}", dry.dump());
        let (v, o, _) = counts(dry.done().unwrap());
        assert_eq!((v, o), (5, SUBTREE_OBJECTS), "[{name}] the selection: {}", dry.dump());

        let out = gogo(d.path(), "bob", "alice", "ws/acme", &["--subtree"]);
        assert_eq!(out.code, 0, "[{name}] {}", out.dump());
        // D7: verbs then objects (each sorted), then the done line, one line per item.
        let lines = out.lines();
        assert_eq!(lines.len() as u64, v + o + 1, "[{name}] one line per item and the done line: {}", out.dump());
        assert!(lines[..v as usize].iter().all(|l| l.starts_with("verb ")), "[{name}] verbs first: {}", out.dump());
        assert!(
            lines[v as usize..(v + o) as usize].iter().all(|l| l.starts_with("object ")),
            "[{name}] then objects: {}",
            out.dump()
        );
        let verb_routes: Vec<&str> = out.items("verb").iter().map(|l| l.split(' ').nth(1).unwrap()).collect();
        let mut sorted = verb_routes.clone();
        sorted.sort();
        assert_eq!(verb_routes, sorted, "[{name}] verbs are sorted: {}", out.dump());
        assert_eq!(
            out.items("object"),
            ["object ws/acme", "object ws/acme/deep/y", "object ws/acme/secrets/k", "object ws/acme/x"],
            "[{name}] objects are sorted: {}",
            out.dump()
        );
        assert!(
            out.items("verb").contains(&"verb ws/acme:elev runs-as-cleared=true invoker-cleared=true paused=false"),
            "[{name}] {}",
            out.dump()
        );
        assert!(
            out.items("verb").contains(&"verb ws/acme:v runs-as-cleared=false invoker-cleared=false paused=false"),
            "[{name}] {}",
            out.dump()
        );
        assert!(
            out.items("verb").iter().filter(|l| l.contains(":onCreate")).all(|l| l.ends_with("paused=true")),
            "[{name}] a moved hook reports paused=true: {}",
            out.dump()
        );
        assert_eq!(
            out.done().unwrap(),
            format!("done from=bob to=alice path=ws/acme subtree=true dry-run=false verbs={v} objects={o} secret-slots-skipped=0"),
            "[{name}] {}",
            out.dump()
        );
        // D6: the audit line on stderr names the actor.
        let audit = format!(
            "warning: admin reown by 'restactd:reown': 'bob' -> 'alice' at 'ws/acme' (subtree=true): {v} verbs, {o} objects, 0 secret slots skipped"
        );
        assert!(out.stderr.lines().any(|l| l == audit), "[{name}] the audit line {audit:?}: {}", out.dump());
        // D5: --no-secrets alone runs and says so.
        assert!(
            out.stderr
                .lines()
                .any(|l| l.starts_with("restactd reown: ") && l.contains("--no-secrets") && l.contains("mount")),
            "[{name}] a stderr line says --no-secrets declared no mount: {}",
            out.dump()
        );
        // The result, read on a host over the store (this is where the change goes live).
        let h = boot(d.path(), &auth_env(be, &[]));
        assert_moved_state(&h, "restactd:reown", &hist);
        h.stop();
    }
}

/// ADR-0131 D6 "the audit line ... Every real move"; a dry run writes none and moves nothing.
fn d6_a_dry_run_writes_no_audit_line() {
    require_js!();
    let d = fresh(&plain_base());
    let real = gogo(d.path(), "bob", "alice", "ws/acme0", &["--subtree"]);
    assert_eq!(real.code, 0, "{}", real.dump());
    assert!(real.stderr.contains("admin reown by 'restactd:reown'"), "control: a real move audits: {}", real.dump());
    let dry = gogo(d.path(), "carol", "alice", "ws/acme", &["--subtree", "--dry-run"]);
    assert_eq!(dry.code, 0, "{}", dry.dump());
    assert!(!dry.stderr.contains("admin reown by"), "a dry run writes no audit line: {}", dry.dump());
}

/// ADR-0131 D3 dry run: "takes no lock ... reads", leaves the store byte-identical (locks too),
/// prints what the real run prints apart from `dry-run=`, and runs beside a live server.
fn d3_a_dry_run_changes_nothing_takes_no_lock_and_prints_what_the_real_run_prints() {
    require_js!();
    let a = fresh(&plain_base());
    bloat_log(a.path());
    let before = tree(a.path(), false);
    let dry = go(a.path(), "bob", "alice", "ws/acme", &["--subtree", "--dry-run", "--no-secrets"], &[]);
    assert_eq!(dry.code, 0, "{}", dry.dump());
    assert_eq!(tree(a.path(), false), before, "a dry run leaves the store, the lock file included, byte-identical");
    let b = fresh(&plain_base());
    let real = gogo(b.path(), "bob", "alice", "ws/acme", &["--subtree"]);
    assert_eq!(real.code, 0, "{}", real.dump());
    assert!(dry.stdout.contains("dry-run=true") && !dry.stdout.contains("dry-run=false"), "{}", dry.dump());
    assert_eq!(dry.stdout.replace("dry-run=true", "dry-run=false"), real.stdout, "same lines apart from dry-run=");
    // Beside a live server: the dry run reads, exits 0 and the server keeps its lock and store.
    let c = fresh(&plain_base());
    let h = boot(c.path(), &auth_env(INPROC, &[]));
    bloat_log(c.path());
    let live_before = tree(c.path(), false);
    let live = go(c.path(), "bob", "alice", "ws/acme", &["--subtree", "--dry-run", "--no-secrets"], &[]);
    assert_eq!(live.code, 0, "a dry run runs beside a live server: {}", live.dump());
    assert_eq!(counts(live.done().unwrap()).0, 5, "{}", live.dump());
    assert_eq!(h.get(None, "/healthz").0, 200, "the server keeps serving");
    assert_eq!(tree(c.path(), false), live_before, "the server's holder text and store are untouched");
}

/// Only a server folds the object index log, so a booted one must.
fn a_server_folds_the_object_index_log() {
    require_js!();
    for (name, backend) in BACKENDS {
        let d = fresh(&plain_base());
        let bloated = bloat_log(d.path());
        let h = boot(d.path(), &auth_env(backend, &[]));
        // The sweep at boot lists too: a listing that meets its fold answers without waiting for it.
        let end = Instant::now() + Duration::from_secs(30);
        loop {
            assert_eq!(h.get(Some(&mint("bob")), "/act").0, 200, "[{name}]");
            let len = std::fs::metadata(d.path().join("store/objects.log")).unwrap().len();
            if len < bloated / 4 {
                break;
            }
            assert!(Instant::now() < end, "[{name}] the log was not folded: {bloated} -> {len} bytes");
            std::thread::sleep(Duration::from_millis(50));
        }
        h.stop();
    }
}

/// A worker never folds, so the server must after one has run, with no listing to prompt it.
fn a_create_by_an_isolated_action_folds_the_object_index_log() {
    require_js!();
    let d = fresh(&plain_base());
    let h = boot(d.path(), &auth_env(PROCESS, &[]));
    let tok = mint("bob");
    let make = r#"function invoke(i){ obj.setAt("made/by-action", "v", "1"); return "ok"; }"#;
    assert_eq!(h.deploy(Some(&tok), "maker:make", make, ""), 201, "deploy");

    // Appended behind the idle server, as earlier workers' creates would be: past its base plus 1 MiB.
    let log = d.path().join("store/objects.log");
    let mut added = String::new();
    for i in 0..45_000 {
        let json = format!(r#"{{"add":["grown/{i:06}"]}}"#);
        added.push_str(&format!("{:08x} {json}\n", crc32fast::hash(json.as_bytes())));
    }
    std::fs::OpenOptions::new().append(true).open(&log).unwrap().write_all(added.as_bytes()).unwrap();
    let header = |b: &[u8]| b.split(|c| *c == b'\n').next().unwrap().to_vec();
    let grown = std::fs::read(&log).unwrap();

    // Nothing from here to the check may make the server read the index: no listing, no data-plane write.
    let (code, body) = h.call(Some(&tok), "POST", "/act/maker:make", "application/json", b"{}");
    assert_eq!(code, 200, "invoke: {body}");
    let after = std::fs::read(&log).unwrap();
    assert!(header(&after) != header(&grown), "the log was not folded: {} -> {} bytes", grown.len(), after.len());
    assert!(after.len() < grown.len() * 2 / 3, "{} -> {} bytes", grown.len(), after.len());
    assert!(String::from_utf8_lossy(&after).contains("\"made/by-action\""), "the action's create is listed");
    h.stop();
}

/// ADR-0131 D3 step 4: busy is exit 6 and names the holder; when the holder reads `server` the
/// message adds the `restact admin reown` route. A server keeps serving and its store is unchanged.
fn d3_busy_is_exit_6_and_a_server_holder_gets_the_admin_reown_hint() {
    require_js!();
    let d = fresh(&plain_base());
    let h = boot(d.path(), &auth_env(INPROC, &[]));
    let before = tree(d.path(), false);
    let o = gogo(d.path(), "bob", "alice", "ws/acme", &["--subtree"]);
    refused(&o, 6, "restact admin reown", d.path(), &before, "a running server");
    assert!(
        o.stderr.contains("server") || o.stderr.contains(&h.child.id().to_string()),
        "names the holder: {}",
        o.dump()
    );
    assert_eq!(h.get(None, "/healthz").0, 200, "the server keeps answering /healthz");
    let (c, _) = h.get(Some(&mint("bob")), "/act/ws/acme?meta=policy");
    assert_eq!(c, 200);
    h.stop();

    // Another command's lock: busy, naming that holder, and no hint to the HTTP route.
    let e = fresh(&plain_base());
    {
        let _lock = hold(e.path(), OTHER_TEXT);
        let before = tree(e.path(), false);
        let o = gogo(e.path(), "bob", "alice", "ws/acme", &["--subtree"]);
        refused(&o, 6, "restore", e.path(), &before, "another command's lock");
        assert!(!o.stderr.contains("restact admin reown"), "the hint is for a server holder only: {}", o.dump());
        // Holder text that is not the server's does not earn the hint either.
        for (what, t) in [
            ("torn", &b"{\"holder\":\"serv"[..]),
            ("not json", b"not json"),
            ("another name", br#"{"holder":"servers","pid":1,"since":1,"build":"t"}"#),
        ] {
            std::fs::write(e.path().join("locks/data-dir.lock"), t).unwrap();
            let o = gogo(e.path(), "bob", "alice", "ws/acme", &["--subtree"]);
            assert_eq!(o.code, 6, "[{what}] {}", o.dump());
            assert!(!o.stderr.contains("restact admin reown"), "[{what}] {}", o.dump());
        }
    }
    // Control: with the lock released the same command moves.
    let o = gogo(e.path(), "bob", "alice", "ws/acme", &["--subtree"]);
    assert_eq!(o.code, 0, "control: {}", o.dump());
    // And the server-holder text alone is enough for the hint.
    let f = fresh(&plain_base());
    let _lock = hold(f.path(), SERVER_TEXT);
    let o = gogo(f.path(), "bob", "alice", "ws/acme", &["--subtree"]);
    assert_eq!(o.code, 6, "{}", o.dump());
    assert!(o.stderr.contains("restact admin reown"), "{}", o.dump());
}

/// restactd#2049: a child that still holds a copy of the guard's open file description (one forked by
/// another test thread before its exec) must not keep the directory locked once the guard drops. This
/// child keeps its copy for the whole test, so the window is always open.
fn a_dropped_hold_releases_the_lock_while_a_forked_child_still_holds_a_copy_of_it() {
    let d = tempfile::tempdir().unwrap();
    let guard = hold(d.path(), OTHER_TEXT);
    let lock_path = d.path().join("locks/data-dir.lock");
    // True when another open file description of the lock file cannot take the lock.
    let busy = || {
        let f = std::fs::OpenOptions::new().read(true).write(true).open(&lock_path).unwrap();
        match f.try_lock() {
            Ok(()) => false,
            Err(std::fs::TryLockError::WouldBlock) => true,
            Err(std::fs::TryLockError::Error(e)) => panic!("probing the lock failed: {e}"),
        }
    };
    assert!(busy(), "control: a held guard locks the directory");
    // A stdio descriptor is not close-on-exec, so this child keeps its copy across the exec.
    let mut child = Command::new("sleep")
        .arg("60")
        .stdin(Stdio::from(guard.0.try_clone().unwrap()))
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn_owned()
        .expect("spawn sleep");
    assert!(child.try_wait().unwrap().is_none(), "the child that holds the copy is running");
    drop(guard);
    assert!(!busy(), "the dropped guard left the directory locked: a child holds a copy of its descriptor");
}

/// ADR-0131 D3: the lock is "held for the whole run, a terminal prompt included, with the holder
/// text `reown`. A server started meanwhile exits 1 naming `restactd reown`."
fn d3_the_lock_is_held_through_the_prompt_with_the_holder_reown() {
    require_js!();
    let d = fresh(&plain_base());
    let mut child = spawn_pty(
        &["reown", "--from", "bob", "--to", "alice", "--path", "ws/acme", "--subtree", "--no-secrets"],
        d.path(),
        &[],
    );
    let (out, _out_reader) = drained::spawn_reader(child.stdout.take().unwrap());
    let mut stdin = child.stdin.take().unwrap();
    let end = Instant::now() + Duration::from_secs(60);
    while !text(&out).contains("[y/N]") {
        assert!(Instant::now() < end, "the prompt never appeared:\n{}", text(&out));
        std::thread::sleep(Duration::from_millis(50));
    }
    // Another real move is busy, and the holder text reads reown.
    let second = gogo(d.path(), "bob", "alice", "ws/acme", &["--subtree"]);
    assert_eq!(second.code, 6, "a second command while the prompt waits: {}", second.dump());
    assert!(second.stderr.contains("reown"), "names the holder: {}", second.dump());
    let holder = std::fs::read_to_string(d.path().join("locks/data-dir.lock")).unwrap();
    assert!(holder.contains("\"holder\":\"reown\""), "holder text: {holder}");
    // A server started meanwhile exits 1 naming `restactd reown`.
    match spawn(Some(d.path()), &auth_env(INPROC, &[])) {
        Outcome::Exited { code, stderr } => {
            assert_eq!(code, Some(1), "{stderr}");
            assert!(stderr.contains("restactd reown"), "names the command that holds the directory: {stderr}");
        }
        Outcome::Booted(_) => panic!("a server booted on a directory a reown holds"),
    }
    let _ = stdin.write_all(b"n\n");
    drop(stdin);
    let o = wait_out(child, 60);
    assert_eq!(o.code, 2, "declined: {}", o.dump());
}

/// ADR-0131 D3 step 4 "When the filesystem cannot lock, it exits 3" (a regular file where the
/// `locks` directory should be). A dry run takes no lock, so it still runs.
fn d3_a_filesystem_that_cannot_lock_is_exit_3() {
    require_js!();
    let d = fresh(&plain_base());
    std::fs::remove_dir_all(d.path().join("locks")).unwrap();
    std::fs::write(d.path().join("locks"), "x").unwrap();
    let dry = gogo(d.path(), "bob", "alice", "ws/acme", &["--subtree", "--dry-run"]);
    assert_eq!(dry.code, 0, "control: a dry run takes no lock: {}", dry.dump());
    let before = tree(d.path(), false);
    let o = gogo(d.path(), "bob", "alice", "ws/acme", &["--subtree"]);
    refused(&o, 3, "cannot lock", d.path(), &before, "locks is a file");
}

/// ADR-0131 D3 step 2: a restore marker, readable or not, exits 1 naming `restactd restore`,
/// before the lock and before the store-root check; nothing is created. A dry run is refused too.
fn d3_a_restore_marker_is_exit_1_and_nothing_is_created() {
    require_js!();
    let ok = fresh(&plain_base());
    assert_eq!(gogo(ok.path(), "bob", "alice", "ws/acme", &["--dry-run"]).code, 0, "control");
    for (what, content) in
        [("valid", r#"{"ts":"1000000000","from":"/x"}"#), ("garbage", "\u{0}\u{1}not json"), ("empty", "")]
    {
        for extra in [&[][..], &["--dry-run"][..]] {
            let d = fresh(&plain_base());
            std::fs::write(d.path().join(MARKER), content).unwrap();
            let before = tree(d.path(), false);
            let o = gogo(d.path(), "bob", "alice", "ws/acme", extra);
            refused(&o, 1, "restactd restore", d.path(), &before, &format!("{what} {extra:?}"));
        }
    }
    // Checked before the store-root check: a bare directory with only the marker is still exit 1.
    let bare = private_tempdir::private_tempdir();
    std::fs::write(bare.path().join(MARKER), "{}").unwrap();
    let o = gogo(bare.path(), "bob", "alice", "ws/acme", &[]);
    assert_eq!(o.code, 1, "{}", o.dump());
    assert!(!bare.path().join("locks").exists(), "no lock was created");
}

/// ADR-0131 D3 step 3: a directory that is not a store root exits 2 and is left as it was.
fn d3_a_directory_that_is_not_a_store_root_is_exit_2_and_left_as_it_was() {
    require_js!();
    let ok = fresh(&plain_base());
    assert_eq!(gogo(ok.path(), "bob", "alice", "ws/acme", &["--dry-run"]).code, 0, "control");
    let parent = private_tempdir::private_tempdir();
    let missing = parent.path().join("no-such-dir");
    let empty = parent.path().join("empty");
    std::fs::create_dir(&empty).unwrap();
    let nofmt = parent.path().join("no-format");
    std::fs::create_dir_all(nofmt.join("store")).unwrap();
    // A valid, empty object index, so the missing stamp is all that is wrong.
    std::fs::write(
        nofmt.join("store").join("objects.log"),
        r#"9ae4c9b0 {"format":"restact-objects/1","epoch":"00000000000000000000000000000000","base":0}"#.to_owned()
            + "\n",
    )
    .unwrap();
    let foreign = parent.path().join("foreign-format");
    std::fs::create_dir_all(foreign.join("store")).unwrap();
    std::fs::write(foreign.join("store").join("format.json"), r#"{"format":"restact-fsstore/999","createdAt":1}"#)
        .unwrap();
    // A format.json at the data dir's top level, not under store/, is refused.
    let old_layout = parent.path().join("old-layout");
    std::fs::create_dir(&old_layout).unwrap();
    std::fs::write(old_layout.join("format.json"), r#"{"format":"restact-fsstore/1","createdAt":1}"#).unwrap();
    let afile = parent.path().join("a-file");
    std::fs::write(&afile, "x").unwrap();
    // A stamped root without `blobs/` and `state/`: opening the store would create them, and a
    // dry run only reads (D3), so both doors refuse and create nothing.
    let stamped = parent.path().join("stamped-incomplete");
    std::fs::create_dir_all(stamped.join("store")).unwrap();
    std::fs::copy(ok.path().join("store").join("format.json"), stamped.join("store").join("format.json")).unwrap();
    for (what, dir) in [
        ("missing", &missing),
        ("empty", &empty),
        ("no format.json", &nofmt),
        ("unknown format", &foreign),
        ("old layout", &old_layout),
        ("a file", &afile),
        ("no blobs/state", &stamped),
    ] {
        for extra in [&[][..], &["--dry-run"][..]] {
            let before = if dir.is_dir() { Some(tree(dir, false)) } else { None };
            let o = gogo(dir, "bob", "alice", "ws/acme", extra);
            assert_eq!(o.code, 2, "[{what} {extra:?}] {}", o.dump());
            assert_eq!(o.stdout, "", "[{what}] {}", o.dump());
            assert!(o.stderr.contains(dir.to_str().unwrap()), "[{what}] names the directory: {}", o.dump());
            match before {
                Some(b) => {
                    assert_eq!(b, tree(dir, false), "[{what}] the directory changed");
                    assert!(!dir.join("locks").exists(), "[{what}] a lock was taken");
                }
                None if !dir.exists() => {}
                None => assert!(dir.is_file(), "[{what}]"),
            }
        }
    }
    assert!(!missing.exists(), "the missing directory was created");
    assert!(
        !empty.join("store").exists() && !empty.join("format.json").exists(),
        "a store was stamped into the empty directory"
    );
    assert!(
        !stamped.join("store").join("blobs").exists() && !stamped.join("store").join("state").exists(),
        "the store was completed"
    );
}

/// ADR-0131 D3 step 1 / D8: no `RESTACT_DATA_DIR` and no database URL is exit 2.
fn d3_no_store_configured_is_exit_2() {
    let o = run(&["reown", "--from", "bob", "--to", "alice", "--path", "ws/acme", "--yes", "--no-secrets"], None, &[]);
    assert_eq!(o.code, 2, "{}", o.dump());
    assert_eq!(o.stdout, "", "{}", o.dump());
    assert!(o.stderr.contains("RESTACT_DATA_DIR"), "names the variable: {}", o.dump());
    let ctl = run(&["reown", "--from", "bob", "--to", "bob", "--path", "ws/acme", "--yes", "--no-secrets"], None, &[]);
    assert!(
        ctl.stderr.contains("must differ"),
        "control: a value refusal is the route's reason, not this one: {}",
        ctl.dump()
    );
}

/// ADR-0131 D3 step 1 / D4: a database URL on a build without PostgreSQL is exit 2, and the
/// password is never printed. (The PostgreSQL build has its own cells below.)
#[cfg(not(feature = "postgres"))]
#[test]
fn d3_a_database_url_on_a_build_without_postgres_is_exit_2() {
    let url = "postgres://reown:s3cr3tpw@127.0.0.1:1/db?sslmode=require";
    let o = run(
        &["reown", "--from", "bob", "--to", "alice", "--path", "ws/acme", "--yes", "--no-secrets"],
        None,
        &[("RESTACT_DATABASE_URL", url)],
    );
    assert_eq!(o.code, 2, "{}", o.dump());
    assert_eq!(o.stdout, "", "{}", o.dump());
    assert!(o.stderr.to_lowercase().contains("postgres"), "says why: {}", o.dump());
    assert!(!o.stderr.contains("s3cr3tpw") && !o.stdout.contains("s3cr3tpw"), "the password is printed: {}", o.dump());
}

/// ADR-0131 D1 "Retry and typo": a second run, and a misspelled `from`, exit 0 with zero counts
/// and the nothing-matched note on stderr.
fn a_second_run_and_a_misspelled_from_exit_0_with_zero_counts_and_the_note() {
    require_js!();
    let d = fresh(&plain_base());
    let first = gogo(d.path(), "bob", "alice", "ws/acme", &["--subtree"]);
    assert_eq!(first.code, 0, "control: the first run moved things: {}", first.dump());
    assert!(counts(first.done().unwrap()).1 > 0, "{}", first.dump());
    let again = gogo(d.path(), "bob", "alice", "ws/acme", &["--subtree"]);
    assert_eq!(again.code, 0, "{}", again.dump());
    assert_eq!(
        again.done().unwrap(),
        "done from=bob to=alice path=ws/acme subtree=true dry-run=false verbs=0 objects=0 secret-slots-skipped=0",
        "{}",
        again.dump()
    );
    assert!(
        again
            .stderr
            .lines()
            .any(|l| l == "restactd reown: nothing matched: no verb or object under ws/acme is owned by bob"),
        "{}",
        again.dump()
    );
    let e = fresh(&plain_base());
    let before = tree(e.path(), true);
    let typo = gogo(e.path(), "bobb", "alice", "ws/acme", &["--subtree"]);
    assert_eq!(typo.code, 0, "{}", typo.dump());
    assert_eq!(counts(typo.done().unwrap()), (0, 0, 0), "{}", typo.dump());
    assert!(
        typo.stderr.contains("restactd reown: nothing matched: no verb or object under ws/acme is owned by bobb"),
        "{}",
        typo.dump()
    );
    assert_eq!(tree(e.path(), true), before, "a misspelled from changes nothing");
}

/// ADR-0131 D8 exit 1 / D7: a store error during the move stops the run: stdout lists what
/// committed and has no `done` line, stderr has the reason and the audit line ending
/// `(stopped part-way)`, `--json` prints nothing, and a retry finishes the move.
fn d7_a_store_failure_part_way_is_exit_1_with_committed_items_and_no_done_line() {
    require_js!();
    use std::os::unix::fs::PermissionsExt;
    let uid = Command::new("id").arg("-u").output().unwrap();
    if String::from_utf8_lossy(&uid.stdout).trim() == "0" {
        eprintln!("SKIP: running as root, a read-only directory does not stop a write");
        return;
    }
    let ro = |d: &Path, on: bool| {
        std::fs::set_permissions(
            d.join("store").join("state"),
            std::fs::Permissions::from_mode(if on { 0o555 } else { 0o755 }),
        )
        .unwrap();
    };
    for json in [false, true] {
        let d = fresh(&plain_base());
        let ctl = gogo(d.path(), "bob", "alice", "ws/acme", &["--subtree", "--dry-run"]);
        assert_eq!(ctl.code, 0, "control: {}", ctl.dump());
        let (v, o, _) = counts(ctl.done().unwrap());
        ro(d.path(), true);
        let out =
            gogo(d.path(), "bob", "alice", "ws/acme", if json { &["--subtree", "--json"] } else { &["--subtree"] });
        ro(d.path(), false);
        assert_eq!(out.code, 1, "[json={json}] {}", out.dump());
        assert!(out.done().is_none(), "[json={json}] no done line after a failure: {}", out.dump());
        assert!(
            out.stderr.lines().any(
                |l| l.starts_with("warning: admin reown by 'restactd:reown':") && l.ends_with("(stopped part-way)")
            ),
            "[json={json}] the audit line ends (stopped part-way): {}",
            out.dump()
        );
        if json {
            assert_eq!(out.stdout, "", "--json prints nothing on stdout after a failure: {}", out.dump());
        } else {
            assert_eq!(out.items("verb").len() as u64, v, "stdout lists the verbs that committed: {}", out.dump());
            assert!(out.items("object").is_empty(), "no object committed: {}", out.dump());
        }
        let retry = gogo(d.path(), "bob", "alice", "ws/acme", &["--subtree"]);
        assert_eq!(retry.code, 0, "[json={json}] a re-run finishes the move: {}", retry.dump());
        assert_eq!(
            counts(retry.done().unwrap()),
            (0, o, 0),
            "[json={json}] the verbs were already moved: {}",
            retry.dump()
        );
    }
}

/// ADR-0131 D7 / D8: stdout that cannot be written stops the run with exit 1, never a panic. The
/// first item has committed by then (it is written after the commit), the audit line says the
/// move stopped part-way, and a normal re-run finishes. (`>&-` would not do: Rust reopens a closed
/// fd 1 onto /dev/null.) A dry run fails the same way and changes nothing.
fn d7_a_stdout_that_cannot_be_written_is_exit_1_stopped_part_way() {
    require_js!();
    let full = || std::fs::File::options().write(true).open("/dev/full").expect("open /dev/full");
    let d = fresh(&plain_base());
    let ctl = gogo(d.path(), "bob", "alice", "ws/acme", &["--subtree", "--dry-run"]);
    assert_eq!(ctl.code, 0, "control: {}", ctl.dump());
    let (v, o, _) = counts(ctl.done().unwrap());
    assert!(v + o >= 2, "setup: at least two items: {}", ctl.dump());
    let before = tree(d.path(), true);

    // A dry run: nothing to roll back, nothing audited.
    let mut a = vec!["reown", "--from", "bob", "--to", "alice", "--path", "ws/acme", "--subtree", "--dry-run"];
    a.extend_from_slice(GO);
    let dry = wait_out(base_cmd(&a, Some(d.path()), &[]).stdout(full()).spawn_owned().expect("spawn restactd"), 180);
    assert_eq!(dry.code, 1, "{}", dry.dump());
    assert!(dry.stderr.contains("cannot write to stdout"), "{}", dry.dump());
    assert!(!dry.stderr.contains("panicked"), "{}", dry.dump());
    assert!(!dry.stderr.contains("admin reown by"), "a dry run writes no audit line: {}", dry.dump());
    assert_eq!(before, tree(d.path(), true), "a dry run changed the store");

    // A real move: the first item commits, then the write fails.
    let mut a = vec!["reown", "--from", "bob", "--to", "alice", "--path", "ws/acme", "--subtree"];
    a.extend_from_slice(GO);
    let real = wait_out(base_cmd(&a, Some(d.path()), &[]).stdout(full()).spawn_owned().expect("spawn restactd"), 180);
    assert_eq!(real.code, 1, "{}", real.dump());
    assert!(real.stderr.contains("cannot write to stdout"), "{}", real.dump());
    assert!(!real.stderr.contains("panicked"), "{}", real.dump());
    assert!(
        real.stderr
            .lines()
            .any(|l| l.starts_with("warning: admin reown by 'restactd:reown':") && l.ends_with("(stopped part-way)")),
        "the audit line ends (stopped part-way): {}",
        real.dump()
    );
    let rest = gogo(d.path(), "bob", "alice", "ws/acme", &["--subtree", "--dry-run"]);
    assert_eq!(rest.code, 0, "{}", rest.dump());
    let (rv, ro, _) = counts(rest.done().unwrap());
    assert_eq!((rv, ro), (v - 1, o), "exactly the first item (a verb) moved: {}", rest.dump());
    let retry = gogo(d.path(), "bob", "alice", "ws/acme", &["--subtree"]);
    assert_eq!(retry.code, 0, "a re-run finishes the move: {}", retry.dump());
    assert_eq!(counts(retry.done().unwrap()), (v - 1, o, 0), "{}", retry.dump());
}

// =================================================================================================
// D7: output
// =================================================================================================

/// ADR-0131 D7 / D9: a path with a percent-decoded newline (the `adr0111_reown_log_lines.rs`
/// technique) prints as one escaped token on every line and cannot forge a `done` line or any
/// record of its own.
fn d7_a_newline_in_a_path_cannot_forge_a_line() {
    require_js!();
    let d = fresh(&plain_base());
    {
        let h = boot(d.path(), &auth_env(INPROC, &[]));
        assert_eq!(
            h.put(Some(&mint("bob")), "things/x%0Adone%20c7sforged%20verbs=9") / 100,
            2,
            "the object with a newline in its path"
        );
        h.stop();
    }
    let forged = "things/x\ndone c7sforged verbs=9";
    let esc = "things/x\\x0adone\\x20c7sforged\\x20verbs=9";
    let ctl = go(d.path(), "bob", "alice", forged, &["--dry-run", "--no-secrets"], &[]);
    assert_eq!(ctl.code, 0, "control: the path is accepted: {}", ctl.dump());
    let o = gogo(d.path(), "bob", "alice", forged, &[]);
    assert_eq!(o.code, 0, "{}", o.dump());
    assert_eq!(o.items("object"), [format!("object {esc}").as_str()], "one escaped object line: {}", o.dump());
    assert_eq!(
        o.stdout.lines().filter(|l| l.starts_with("done ")).count(),
        1,
        "the path forged no done line: {}",
        o.dump()
    );
    assert!(o.stdout.lines().all(|l| !l.starts_with("done c7sforged")), "{}", o.dump());
    assert!(
        o.done().unwrap().contains(&format!("path={esc} ")),
        "the done line carries the path escaped: {}",
        o.dump()
    );
    assert_eq!(
        o.stdout.lines().filter(|l| l.contains("c7sforged")).count(),
        2,
        "only the object line and the done line carry it: {}",
        o.dump()
    );
    assert_eq!(
        o.stderr.lines().filter(|l| l.contains("c7sforged")).count(),
        1,
        "exactly one stderr line (the audit line) carries it: {}",
        o.dump()
    );
    assert!(o.stderr.lines().all(|l| !l.starts_with("done ")), "{}", o.dump());
}

/// ADR-0131 D7 `--json`: one line on success, the HTTP `200` body for the same request.
fn d7_json_prints_one_line_the_http_body() {
    require_js!();
    let d = fresh(&plain_base());
    let o = gogo(d.path(), "bob", "alice", "ws/acme", &["--subtree", "--dry-run", "--json"]);
    assert_eq!(o.code, 0, "{}", o.dump());
    assert_eq!(o.stdout.matches('\n').count(), 1, "exactly one line: {}", o.dump());
    let v: serde_json::Value = serde_json::from_str(o.stdout.trim_end()).expect("one JSON document");
    assert_eq!(v["from"], "bob");
    assert_eq!(v["dryRun"], true);
    assert_eq!(v["subtree"], true);
    assert_eq!(v["objects"], SUBTREE_OBJECTS);
    assert_eq!(v["verbs"].as_array().unwrap().len(), 5, "{v}");
    assert_eq!(v["skipped"]["secretSlots"], 0);
}

// =================================================================================================
// D2: parity with POST /admin/reown, byte for byte
// =================================================================================================

type Case = (&'static str, &'static str, &'static str, &'static str, bool, bool);
const MATRIX: &[Case] = &[
    // (name, from, to, path, subtree, dry run)
    ("exact path (and the anchored pattern routes)", "bob", "alice", "ws/acme", false, false),
    ("subtree (other owners' items under the path stay)", "bob", "alice", "ws/acme", true, false),
    ("ws/acme0 beside ws/acme", "bob", "alice", "ws/acme0", true, false),
    ("instance shadow record", "bob", "alice", "ws/acme/x", false, false),
    ("anonymous with ownerless objects", "anonymous", "alice", "anon", true, false),
    ("another owner, paused hooks", "carol", "alice", "ws", true, false),
    ("dry run", "bob", "alice", "ws/acme", true, true),
];

/// ADR-0131 D2 and Testing "Parity, byte for byte": one seeded store is copied twice; the HTTP
/// route runs on a host over one copy, `restactd reown --json` on the other. The bodies match
/// byte for byte; the stores match apart from the provenance stamp's `at` and `subject`.
fn d2_the_command_and_the_http_route_answer_and_write_identically() {
    require_js!();
    for (i, (bname, be)) in BACKENDS.iter().enumerate() {
        let base = base_store(i);
        for (name, from, to, path, subtree, dry) in MATRIX {
            let tag = format!("[{bname}] {name}");
            let (a, b) = (fresh(&base), fresh(&base));
            // Door 1: the HTTP route.
            let env = auth_env(be, &[("RESTACT_ADMIN_REOWN", "sub:op")]);
            let h = boot(a.path(), &env);
            let body = serde_json::json!({"from": from, "to": to, "path": path, "subtree": subtree, "dryRun": dry});
            let (code, http_body) = h.reown(&mint("op"), &body);
            assert_eq!(code, 200, "{tag}: {http_body}");
            h.stop();
            // Door 2: the command, on a copy that had the same boot and stop.
            boot(b.path(), &auth_env(be, &[])).stop();
            let booted = scrubbed(&tree(b.path(), true));
            let mut extra = vec!["--json"];
            if *subtree {
                extra.push("--subtree");
            }
            if *dry {
                extra.push("--dry-run");
            }
            let o = gogo(b.path(), from, to, path, &extra);
            assert_eq!(o.code, 0, "{tag}: {}", o.dump());
            assert_eq!(o.stdout, format!("{http_body}\n"), "{tag}: the bodies differ");
            // Non-vacuous: something was selected, and a real run changed the store.
            let sel: serde_json::Value = serde_json::from_str(&http_body).unwrap();
            assert!(
                sel["objects"].as_u64().unwrap() + sel["verbs"].as_array().unwrap().len() as u64 > 0,
                "{tag}: the request selected nothing, so the parity is vacuous: {http_body}"
            );
            let floor = |t: &Tree| t.values().flatten().any(|b| String::from_utf8_lossy(b).contains("$replay-floor"));
            let (ta, tb) = (tree(a.path(), true), tree(b.path(), true));
            let unfloor = |m: BTreeMap<String, Option<String>>| -> BTreeMap<String, Option<String>> {
                m.into_iter().map(|(k, v)| (k, v.map(|x| scrub_floor(&x)))).collect()
            };
            let (sa, sb) = (unfloor(scrubbed(&ta)), unfloor(scrubbed(&tb)));
            if *dry {
                assert_eq!(sa, booted, "{tag}: the HTTP dry run changed the store");
                assert_eq!(sb, booted, "{tag}: the command's dry run changed the store");
            } else {
                assert_ne!(sa, booted, "{tag}: the HTTP door changed nothing");
                assert_ne!(sb, booted, "{tag}: the command changed nothing");
            }
            assert_eq!(sa.keys().collect::<Vec<_>>(), sb.keys().collect::<Vec<_>>(), "{tag}: different files");
            for (k, v) in &sa {
                // Page-token keys and blobs are copies; every file must match once the stamp is blanked.
                assert_eq!(v, &sb[k], "{tag}: {k} differs between the two doors");
            }
            // Both cases here are filesystem stores without durable events, so the doors differ by design.
            if !*dry && sel["objects"].as_u64().unwrap() > 0 {
                assert!(floor(&ta), "{tag}: the HTTP door recorded no replay floor (ADR-0158 D2: marks are recorded whether or not events are enabled)");
                assert!(!floor(&tb), "{tag}: the command recorded a replay floor on a filesystem store without a durable log (ADR-0158 D3)");
            }
            // The stamp's subject is the one legitimate difference.
            if !*dry && sel["objects"].as_u64().unwrap() > 0 {
                let has =
                    |t: &Tree, needle: &str| t.values().flatten().any(|b| String::from_utf8_lossy(b).contains(needle));
                assert!(has(&tree(b.path(), true), "restactd:reown"), "{tag}: no stamp names restactd:reown");
                assert!(
                    !has(&tree(a.path(), true), "restactd:reown"),
                    "{tag}: the HTTP door stamped the offline actor"
                );
            }
        }
    }
}

// =================================================================================================
// restact#391: the per-owner object count follows the owner (ADR-0129, ADR-0131 D2)
// =================================================================================================

/// The command moves the counts with the owner: right after it (before any boot, which would
/// recount from the rows) `object-counts.json` reads alice 4, bob 1. The command's store has no
/// cap, so the cap-exempt write itself is pinned by `reown_tests`; here the cap is exercised on the
/// next boot only: with
/// `RESTACT_QUOTA_OBJECTS=3` alice is refused a creation and bob is not, though bob held 5.
fn fs_the_count_follows_the_owner_and_the_move_ignores_the_cap() {
    require_js!();
    const CAP: &[(&str, &str)] = &[("RESTACT_QUOTA_OBJECTS", "3")];
    for (i, (bname, be)) in BACKENDS.iter().enumerate() {
        let tag = format!("[{bname}]");
        let base = base_store(i);
        // Control: before the move bob (5) is over the cap and alice (0) is not.
        let before = fresh(&base);
        let h = boot(before.path(), &auth_env(be, CAP));
        assert_eq!(h.put(Some(&mint("bob")), "ws/new-bob"), 429, "{tag} control: bob is over the cap");
        assert_eq!(h.put(Some(&mint("alice")), "ws/new-alice") / 100, 2, "{tag} control: alice is under it");
        h.stop();
        // The move runs with the cap set in its own environment and is not refused.
        let moved = fresh(&base);
        let o = go(moved.path(), "bob", "alice", "ws/acme", &["--subtree", "--yes", "--no-secrets", "--json"], CAP);
        assert_eq!(o.code, 0, "{tag} {}", o.dump());
        assert!(o.stdout.contains(&format!("\"objects\":{SUBTREE_OBJECTS}")), "{tag} {}", o.dump());
        let tallies: BTreeMap<String, serde_json::Value> =
            serde_json::from_slice(&std::fs::read(moved.path().join("store").join("object-counts.json")).unwrap())
                .unwrap();
        let counts: BTreeMap<&str, u64> =
            tallies.iter().filter_map(|(o, t)| Some((o.as_str(), t["n"].as_u64()?))).collect();
        assert_eq!(
            (counts.get("alice"), counts.get("bob")),
            (Some(&4), Some(&1)),
            "{tag} counts after the move: {counts:?}"
        );
        let h = boot(moved.path(), &auth_env(be, CAP));
        assert_eq!(h.put(Some(&mint("alice")), "ws/new-alice"), 429, "{tag} alice is over the cap after the move");
        assert_eq!(h.put(Some(&mint("bob")), "ws/new-bob") / 100, 2, "{tag} bob's count dropped with the move");
        h.stop();
        // A dry run moves nothing, so the counts stay as they were.
        let dry = fresh(&base);
        let o = go(dry.path(), "bob", "alice", "ws/acme", &["--subtree", "--dry-run", "--no-secrets"], CAP);
        assert_eq!(o.code, 0, "{tag} {}", o.dump());
        let h = boot(dry.path(), &auth_env(be, CAP));
        assert_eq!(h.put(Some(&mint("bob")), "ws/new-bob"), 429, "{tag} a dry run left bob over the cap");
        h.stop();
    }
}

// =================================================================================================
// D5: secrets
// =================================================================================================

const MOUNT: &str = "ws/{ws}/secrets/{name}";

/// ADR-0131 D5 "A pair with one half missing, an unknown scheme ... exits 2, since the server
/// would refuse to start with it", before the store is opened (a dry run included).
fn d5_a_half_pair_or_an_unknown_scheme_exits_2() {
    require_js!();
    let d = fresh(&plain_base());
    let ok = go(
        d.path(),
        "bob",
        "alice",
        "ws/acme",
        &["--subtree", "--dry-run"],
        &[("RESTACT_SECRETS_URL", "file:/nonexistent/s.json"), ("RESTACT_SECRETS_MOUNT", MOUNT)],
    );
    assert_eq!(ok.code, 0, "control: a full pair runs: {}", ok.dump());
    let before = tree(d.path(), false);
    type SecretCase<'a> = (&'a str, Vec<(&'a str, &'a str)>, &'a str);
    let cases: Vec<SecretCase> = vec![
        ("url only", vec![("RESTACT_SECRETS_URL", "file:/nonexistent/s.json")], "RESTACT_SECRETS_MOUNT"),
        ("mount only", vec![("RESTACT_SECRETS_MOUNT", MOUNT)], "RESTACT_SECRETS_URL"),
        (
            "unknown scheme",
            vec![("RESTACT_SECRETS_URL", "s3://bucket/key"), ("RESTACT_SECRETS_MOUNT", MOUNT)],
            "RESTACT_SECRETS_URL",
        ),
    ];
    for (what, env, needle) in cases {
        for extra in [&["--yes"][..], &["--dry-run"][..]] {
            let mut a = vec!["--subtree"];
            a.extend_from_slice(extra);
            let o = go(d.path(), "bob", "alice", "ws/acme", &a, &env);
            refused(&o, 2, needle, d.path(), &before, &format!("{what} {extra:?}"));
        }
    }
}

/// ADR-0131 D5 "A usable pair gives its pattern": the slot is skipped and counted, never moved,
/// and no backend is opened (the file named by the URL is not created).
fn d5_a_full_pair_skips_and_counts_the_slot() {
    require_js!();
    let secrets = private_tempdir::private_tempdir();
    let file = secrets.path().join("never-created.json");
    let url = format!("file:{}", file.display());
    let env = [("RESTACT_SECRETS_URL", url.as_str()), ("RESTACT_SECRETS_MOUNT", MOUNT)];
    for dry in [true, false] {
        let d = fresh(&plain_base());
        let mut a = vec!["--subtree", "--yes"];
        if dry {
            a.push("--dry-run");
        }
        let o = go(d.path(), "bob", "alice", "ws/acme", &a, &env);
        assert_eq!(o.code, 0, "[dry={dry}] {}", o.dump());
        assert_eq!(
            counts(o.done().unwrap()),
            (5, SUBTREE_OBJECTS - 1, 1),
            "[dry={dry}] the slot is counted, not moved: {}",
            o.dump()
        );
        assert!(!o.stdout.contains("secrets/k"), "[dry={dry}] the slot is not listed: {}", o.dump());
        assert!(!file.exists(), "[dry={dry}] the command opened the secrets backend");
        assert!(
            o.stderr.lines().any(|l| l.starts_with("restactd reown: ") && l.contains(MOUNT)),
            "[dry={dry}] one stderr line names the mount in effect: {}",
            o.dump()
        );
        if !dry {
            assert!(o.stderr.contains("1 secret slots skipped"), "{}", o.dump());
            let h = boot(d.path(), &auth_env(INPROC, &[]));
            let v = h.json(&mint("bob"), "/act/ws/acme/secrets/k?meta=policy");
            assert_eq!(v["owner"], "bob", "the slot stays with from: {v}");
            let v = h.json(&mint("alice"), "/act/ws/acme/x?meta=policy");
            assert_eq!(v["owner"], "alice", "control: the other objects moved: {v}");
        }
    }
}

/// ADR-0131 D5 "The mount is never assumed absent": with neither variable and no `--no-secrets`
/// the command exits 2 before opening the store, a dry run included, byte-identical store, and
/// the message names both variables.
fn d5_neither_variable_and_no_flag_is_exit_2_before_the_store_is_opened() {
    require_js!();
    let d = fresh(&plain_base());
    let ctl = go(d.path(), "bob", "alice", "ws/acme", &["--subtree", "--dry-run", "--no-secrets"], &[]);
    assert_eq!(ctl.code, 0, "control: --no-secrets runs: {}", ctl.dump());
    let before = tree(d.path(), false);
    for extra in [&["--yes"][..], &["--dry-run"][..], &["--yes", "--json"][..]] {
        let mut a = vec!["--subtree"];
        a.extend_from_slice(extra);
        let o = go(d.path(), "bob", "alice", "ws/acme", &a, &[]);
        refused(&o, 2, "no secrets mount is configured", d.path(), &before, &format!("{extra:?}"));
        for needle in ["RESTACT_SECRETS_URL", "RESTACT_SECRETS_MOUNT", "--no-secrets"] {
            assert!(o.stderr.contains(needle), "{extra:?}: the message names {needle}: {}", o.dump());
        }
    }
    // Before the store is opened: a directory that is no store still gets this message.
    let parent = private_tempdir::private_tempdir();
    let missing = parent.path().join("no-such-dir");
    let o = go(&missing, "bob", "alice", "ws/acme", &["--dry-run"], &[]);
    assert_eq!(o.code, 2, "{}", o.dump());
    assert!(o.stderr.contains("no secrets mount is configured"), "{}", o.dump());
    assert!(!missing.exists());
}

/// ADR-0131 D5: `--no-secrets` beside a set variable exits 2, naming the variable that is set.
fn d5_no_secrets_beside_a_set_variable_is_exit_2_naming_it() {
    require_js!();
    let d = fresh(&plain_base());
    let before = tree(d.path(), false);
    for (var, val) in [("RESTACT_SECRETS_URL", "file:/nonexistent/s.json"), ("RESTACT_SECRETS_MOUNT", MOUNT)] {
        for dry in [false, true] {
            let mut a = vec!["--subtree", "--yes", "--no-secrets"];
            if dry {
                a.push("--dry-run");
            }
            let o = go(d.path(), "bob", "alice", "ws/acme", &a, &[(var, val)]);
            refused(&o, 2, var, d.path(), &before, &format!("{var} dry={dry}"));
        }
    }
    let both = go(
        d.path(),
        "bob",
        "alice",
        "ws/acme",
        &["--subtree", "--yes", "--no-secrets"],
        &[("RESTACT_SECRETS_URL", "file:/nonexistent/s.json"), ("RESTACT_SECRETS_MOUNT", MOUNT)],
    );
    assert_eq!(both.code, 2, "{}", both.dump());
}

// =================================================================================================
// D4: PostgreSQL. Gated like the existing pg cells: a build with the postgres feature and
// RESTACT_DATABASE_URL (RESTACT_TEST_REQUIRE_PG=1 turns a missing one into a failure).
// =================================================================================================

/// Two dumps of the same rows compare equal in any row order, and still differ when a row differs.
#[cfg(feature = "postgres")]
fn the_dump_comparison_ignores_row_order_but_not_rows() {
    let a = "\\restrict k1\nCOPY public.t (a, b) FROM stdin;\nx\t1\ny\t2\n\\.\n\\unrestrict k1\n";
    let b = "\\restrict k2\nCOPY public.t (a, b) FROM stdin;\ny\t2\nx\t1\n\\.\n\\unrestrict k2\n";
    let c = "COPY public.t (a, b) FROM stdin;\ny\t2\nx\t3\n\\.\n";
    assert_ne!(a, b, "control: the raw dumps differ");
    assert_eq!(pg::normalize_dump(a), pg::normalize_dump(b));
    assert_ne!(pg::normalize_dump(a), pg::normalize_dump(c));
    assert!(pg::normalize_dump(a).contains("x\t1\ny\t2\n\\.\n"), "{}", pg::normalize_dump(a));
    // Each block sorts on its own, an empty block passes through, an escaped `\\.` row is data, and a row
    // that looks like a `\restrict` line inside a block is kept.
    let multi = "COPY public.e (a) FROM stdin;\n\\.\nCOPY public.u (a) FROM stdin;\nz\n\\\\.\n\\restrict r\n\\.\nSET x;\nCOPY public.v (a) FROM stdin;\nb\na\n\\.\n";
    assert_eq!(
        pg::normalize_dump(multi),
        "COPY public.e (a) FROM stdin;\n\\.\nCOPY public.u (a) FROM stdin;\n\\\\.\n\\restrict r\nz\n\\.\nSET x;\nCOPY public.v (a) FROM stdin;\na\nb\n\\.\n"
    );
}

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

    /// `base` with its database name replaced.
    pub fn with_db(base: &str, db: &str) -> String {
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

    pub struct Db {
        admin: String,
        pub name: String,
        pub url: String,
    }

    impl Db {
        pub fn create(base: &str, template: Option<&Db>) -> Db {
            static N: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
            // The pid and counter are unique in this process; the clock keeps a leftover from an earlier run apart.
            let nanos =
                std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
            let name = format!(
                "reown392_{}_{}_{}",
                std::process::id(),
                nanos % 10u128.pow(19),
                N.fetch_add(1, std::sync::atomic::Ordering::SeqCst)
            );
            let sql = match template {
                Some(t) => format!("CREATE DATABASE {name} TEMPLATE {}", t.name),
                None => format!("CREATE DATABASE {name}"),
            };
            let end = Instant::now() + Duration::from_secs(20);
            loop {
                let o = Command::new("psql").args(["-X", "-A", "-t", "-c", &sql, base]).output().expect("psql on PATH");
                if o.status.success() {
                    break;
                }
                // A template with a lingering connection: wait for the stopped host's pool to go.
                assert!(Instant::now() < end, "{sql}: {}", String::from_utf8_lossy(&o.stderr));
                std::thread::sleep(Duration::from_millis(250));
            }
            Db { admin: base.to_string(), url: with_db(base, &name), name }
        }
        pub fn env(&self) -> Vec<(&str, &str)> {
            vec![("RESTACT_DATABASE_URL", self.url.as_str()), ("RESTACT_PG_ALLOW_PLAINTEXT", "1")]
        }
        /// The data of the tables that hold the store (not queues, logs or quota counters).
        pub fn store_dump(&self) -> String {
            let o = Command::new("pg_dump")
                .args([
                    "--data-only",
                    "--no-owner",
                    "-t",
                    "deployments",
                    "-t",
                    "object_attrs",
                    "-t",
                    "blobs",
                    "-t",
                    "grants",
                    "-t",
                    "registrations",
                    &self.url,
                ])
                .output()
                .expect("pg_dump on PATH");
            assert!(o.status.success(), "pg_dump: {}", String::from_utf8_lossy(&o.stderr));
            normalize_dump(&String::from_utf8_lossy(&o.stdout))
        }
        pub fn dump(&self) -> String {
            let o = Command::new("pg_dump")
                .args(["--data-only", "--no-owner", &self.url])
                .output()
                .expect("pg_dump on PATH");
            assert!(o.status.success(), "pg_dump: {}", String::from_utf8_lossy(&o.stderr));
            normalize_dump(&String::from_utf8_lossy(&o.stdout))
        }
    }

    /// A data-only dump in a form two databases holding the same rows share. pg_dump writes each table's rows in
    /// heap order, which differs between databases that wrote the same rows in a different order, so the rows of
    /// each `COPY` block are sorted. pg_dump 17.6+/18 wraps every dump in `\restrict <key>` ... `\unrestrict <key>`
    /// with a fresh random key, so those lines are dropped.
    pub fn normalize_dump(raw: &str) -> String {
        let mut out = String::with_capacity(raw.len());
        let mut rows: Option<Vec<&str>> = None;
        for l in raw.lines() {
            match rows.as_mut() {
                Some(r) if l != "\\." => r.push(l),
                Some(r) => {
                    r.sort_unstable();
                    for row in r.drain(..) {
                        out.push_str(row);
                        out.push('\n');
                    }
                    out.push_str("\\.\n");
                    rows = None;
                }
                None if l.starts_with("\\restrict ") || l.starts_with("\\unrestrict ") => {}
                None => {
                    out.push_str(l);
                    out.push('\n');
                    if l.starts_with("COPY ") && l.ends_with(" FROM stdin;") {
                        rows = Some(vec![]);
                    }
                }
            }
        }
        assert!(rows.is_none(), "a COPY block in the dump has no \\. terminator");
        out
    }

    impl Drop for Db {
        fn drop(&mut self) {
            let _ = Command::new("psql")
                .args(["-X", "-c", &format!("DROP DATABASE IF EXISTS {} WITH (FORCE)", self.name), &self.admin])
                .output();
        }
    }

    /// The (env slice, owned) pair a call needs: backend variables plus the database's.
    pub fn envs<'a>(db: &'a Db, extra: &'a [(&'a str, &'a str)]) -> Vec<(&'a str, &'a str)> {
        let mut v: Vec<(&str, &str)> =
            vec![("RESTACT_DATABASE_URL", db.url.as_str()), ("RESTACT_PG_ALLOW_PLAINTEXT", "1")];
        v.extend_from_slice(extra);
        v
    }

    /// A pg run of the command: no data directory.
    pub fn go_pg(db: &Db, from: &str, to: &str, path: &str, extra: &[&str]) -> Out {
        let mut a = vec!["reown", "--from", from, "--to", to, "--path", path, "--no-secrets"];
        a.extend_from_slice(extra);
        run(&a, None, &envs(db, &[]))
    }

    /// What a database looks like through the command alone: read-only sweeps from every owner.
    pub fn sweep(db: &Db) -> Vec<String> {
        let mut v = vec![];
        for from in ["bob", "alice", "carol", "anonymous"] {
            for path in ["ws", "anon"] {
                let o = go_pg(db, from, "zz", path, &["--subtree", "--dry-run", "--json"]);
                assert_eq!(o.code, 0, "sweep {from} {path}: {}", o.dump());
                v.push(o.stdout);
            }
        }
        v
    }
}

/// ADR-0131 D4 and Testing "PostgreSQL: the move and the parity cell": the command runs beside
/// the database (no data directory, no lock), answers byte-identically to the HTTP route, leaves
/// an equal store, and stamps `restactd:reown`.
#[cfg(feature = "postgres")]
fn pg_the_move_and_parity_with_the_http_route() {
    require_js!();
    let Some(base) = pg::url() else { return };
    for (bname, be) in BACKENDS.iter() {
        let seed_db = pg::Db::create(&base, None);
        {
            let mut e: Vec<(&str, &str)> = be.to_vec();
            e.extend(seed_db.env());
            seed(None, &e);
        }
        let (a, b) = (pg::Db::create(&base, Some(&seed_db)), pg::Db::create(&base, Some(&seed_db)));
        let tag = format!("[{bname}]");
        // HTTP door on A.
        let mut e = auth_env(be, &[("RESTACT_ADMIN_REOWN", "sub:op")]);
        e.extend(a.env());
        let h = match spawn(None, &e) {
            Outcome::Booted(h) => h,
            Outcome::Exited { code, stderr } => panic!("{tag} host exited ({code:?}):\n{stderr}"),
        };
        let body = serde_json::json!({"from":"bob","to":"alice","path":"ws/acme","subtree":true});
        let (code, http_body) = h.reown(&mint("op"), &body);
        assert_eq!(code, 200, "{tag} {http_body}");
        h.stop();
        // The command on B: no data directory.
        let o = pg::go_pg(&b, "bob", "alice", "ws/acme", &["--subtree", "--yes", "--json"]);
        assert_eq!(o.code, 0, "{tag} {}", o.dump());
        assert_eq!(o.stdout, format!("{http_body}\n"), "{tag} the bodies differ");
        assert!(
            serde_json::from_str::<serde_json::Value>(&http_body).unwrap()["objects"].as_u64().unwrap() > 0,
            "{tag} vacuous"
        );
        // Equal stores, seen by the read-only sweeps from each owner.
        let (sa, sb) = (pg::sweep(&a), pg::sweep(&b));
        assert_eq!(sa, sb, "{tag} the two databases differ");
        assert!(sb.iter().any(|s| s.contains("\"objects\":4")), "{tag} the sweep saw the moved objects: {sb:?}");
        // The stored rows match too, apart from the stamp's time and subject.
        let (da, db_) = (scrub_updated(&a.store_dump()), scrub_updated(&b.store_dump()));
        assert!(da.contains("object_attrs"), "{tag} the dump saw the store tables");
        assert_eq!(da, db_, "{tag} the stored rows differ");
        // The stamp names the offline actor.
        let mut e = auth_env(be, &[]);
        e.extend(b.env());
        let h = match spawn(None, &e) {
            Outcome::Booted(h) => h,
            Outcome::Exited { code, stderr } => panic!("{tag} host exited ({code:?}):\n{stderr}"),
        };
        let p = h.json(&mint("alice"), "/act/ws/acme/x?meta=provenance");
        assert_eq!(p["updated"]["subject"], "restactd:reown", "{tag} {p}");
        assert!(p["updated"].get("actor").is_none(), "{tag} {p}");
        h.stop();
    }
}

/// restact#391 with ADR-0131 D4: both doors move N objects' counts from `from` to `to` in the
/// `object_counts` table, a dry run moves none, and the cap never refuses the move.
#[cfg(feature = "postgres")]
fn pg_the_count_follows_the_owner_on_both_doors_and_ignores_the_cap() {
    require_js!();
    let Some(base) = pg::url() else { return };
    let table = |db: &pg::Db| {
        pg::psql(
            &db.url,
            "SELECT owner || '=' || n FROM object_counts WHERE owner IN ('alice','bob','carol') ORDER BY owner",
        )
    };
    for (bname, be) in BACKENDS.iter() {
        let tag = format!("[{bname}]");
        let seed_db = pg::Db::create(&base, None);
        {
            let mut e: Vec<(&str, &str)> = be.to_vec();
            e.extend(seed_db.env());
            seed(None, &e);
        }
        assert_eq!(table(&seed_db), "bob=5\ncarol=2", "{tag} the seeded counts");
        let (a, b, c) = (
            pg::Db::create(&base, Some(&seed_db)),
            pg::Db::create(&base, Some(&seed_db)),
            pg::Db::create(&base, Some(&seed_db)),
        );
        // A dry run changes no count.
        let o = pg::go_pg(&c, "bob", "alice", "ws/acme", &["--subtree", "--dry-run"]);
        assert_eq!(o.code, 0, "{tag} {}", o.dump());
        assert_eq!(table(&c), "bob=5\ncarol=2", "{tag} a dry run moved a count");
        // HTTP door on A, with a cap alice's new total exceeds.
        let mut e = auth_env(be, &[("RESTACT_ADMIN_REOWN", "sub:op"), ("RESTACT_QUOTA_OBJECTS", "3")]);
        e.extend(a.env());
        let h = match spawn(None, &e) {
            Outcome::Booted(h) => h,
            Outcome::Exited { code, stderr } => panic!("{tag} host exited ({code:?}):\n{stderr}"),
        };
        let body = serde_json::json!({"from":"bob","to":"alice","path":"ws/acme","subtree":true});
        let (code, rb) = h.reown(&mint("op"), &body);
        assert_eq!(code, 200, "{tag} {rb}");
        h.stop();
        // The command on B, with the same cap in its environment.
        let ev = pg::envs(&b, &[("RESTACT_QUOTA_OBJECTS", "3")]);
        let o = run(
            &["reown", "--from", "bob", "--to", "alice", "--path", "ws/acme", "--subtree", "--yes", "--no-secrets"],
            None,
            &ev,
        );
        assert_eq!(o.code, 0, "{tag} {}", o.dump());
        let want = format!("alice={SUBTREE_OBJECTS}\nbob={}\ncarol=2", 5 - SUBTREE_OBJECTS);
        assert_eq!(table(&a), want, "{tag} the HTTP door's counts");
        assert_eq!(table(&b), want, "{tag} the command's counts");
    }
}

/// ADR-0131 D4 "A live node converges": a node keeps serving while the command moves a hook; its
/// registry reloads the route (a bounded wait for `paused` in the verb's `meta`), then a create
/// under it logs that the hook did not fire.
#[cfg(feature = "postgres")]
fn pg_a_live_node_converges() {
    require_js!();
    let Some(base) = pg::url() else { return };
    let db = pg::Db::create(&base, None);
    {
        let mut e: Vec<(&str, &str)> = vec![];
        e.extend(db.env());
        seed(None, &e);
    }
    // The periodic reconcile is pinned far out, so the wait below proves the NOTIFY.
    let mut e = auth_env(INPROC, &[("RESTACT_PG_RESYNC_INTERVAL_SECS", "3600")]);
    e.extend(db.env());
    let node = match spawn(None, &e) {
        Outcome::Booted(h) => h,
        Outcome::Exited { code, stderr } => panic!("node exited ({code:?}):\n{stderr}"),
    };
    let (alice, bob, carol) = (mint("alice"), mint("bob"), mint("carol"));
    let hook = format!("/act/{}/meta", enc("ws/acme/{id}:onCreate"));
    let m = node.json(&bob, &hook);
    assert!(m.get("paused").is_none(), "control: the hook is live before the move: {m}");
    let o = pg::go_pg(&db, "bob", "alice", "ws/acme", &["--subtree", "--yes"]);
    assert_eq!(o.code, 0, "{}", o.dump());
    let end = Instant::now() + Duration::from_secs(30);
    loop {
        let (c, b) = node.get(Some(&alice), &hook);
        if c == 200 && b.contains("\"paused\":true") {
            break;
        }
        assert!(Instant::now() < end, "the node never saw the hook paused: {c} {b}");
        std::thread::sleep(Duration::from_millis(100));
    }
    assert_eq!(node.put(Some(&carol), "ws/acme/converged-probe") / 100, 2);
    let end = Instant::now() + Duration::from_secs(30);
    while !node.stderr().contains("not fired: paused by an operator reown") {
        assert!(Instant::now() < end, "no paused line on the live node:\n{}", node.stderr());
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// ADR-0131 D4 schema check: a fake future row in `_sqlx_migrations` exits 2 with nothing changed
/// and the command never migrates.
#[cfg(feature = "postgres")]
fn pg_a_future_migration_row_is_exit_2_with_nothing_changed() {
    require_js!();
    let Some(base) = pg::url() else { return };
    let db = pg::Db::create(&base, None);
    {
        let mut e: Vec<(&str, &str)> = vec![];
        e.extend(db.env());
        seed(None, &e);
    }
    let ctl = pg::go_pg(&db, "bob", "alice", "ws/acme", &["--subtree", "--dry-run"]);
    assert_eq!(ctl.code, 0, "control: the schema matches the build: {}", ctl.dump());
    pg::psql(
        &db.url,
        "INSERT INTO _sqlx_migrations (version, description, success, checksum, execution_time) \
         VALUES (99999999999999, 'future', true, '\\x00', 0)",
    );
    let before = db.dump();
    let o = pg::go_pg(&db, "bob", "alice", "ws/acme", &["--subtree", "--yes"]);
    assert_eq!(o.code, 2, "{}", o.dump());
    assert_eq!(o.stdout, "", "{}", o.dump());
    assert!(o.stderr.contains("does not match the database schema"), "{}", o.dump());
    assert!(o.stderr.contains("run reown from the build the servers run"), "{}", o.dump());
    assert_eq!(db.dump(), before, "nothing changed (and nothing migrated)");
    let dry = pg::go_pg(&db, "bob", "alice", "ws/acme", &["--subtree", "--dry-run"]);
    assert_eq!(dry.code, 2, "a dry run reads the same schema: {}", dry.dump());
}

/// ADR-0131 D4 "A URL the server's TLS rule refuses exits 2 with the server's message", and the
/// password is never printed (D7). Needs no database.
#[cfg(feature = "postgres")]
fn pg_sslmode_disable_without_the_opt_out_is_exit_2_and_never_prints_the_password() {
    let url = "postgres://reown:s3cr3tpw@127.0.0.1:1/db?sslmode=disable";
    let args = ["reown", "--from", "bob", "--to", "alice", "--path", "ws/acme", "--yes", "--no-secrets"];
    // Control: with the loopback opt-out the same URL gets past the TLS rule and fails to connect (exit 1).
    let ctl = run(&args, None, &[("RESTACT_DATABASE_URL", url), ("RESTACT_PG_ALLOW_PLAINTEXT", "1")]);
    assert_eq!(ctl.code, 1, "control: unreachable, not refused: {}", ctl.dump());
    let o = run(&args, None, &[("RESTACT_DATABASE_URL", url)]);
    assert_eq!(o.code, 2, "{}", o.dump());
    assert_eq!(o.stdout, "", "{}", o.dump());
    assert!(o.stderr.contains("RESTACT_PG_ALLOW_PLAINTEXT"), "the server's message: {}", o.dump());
    for x in [&o, &ctl] {
        assert!(
            !x.stderr.contains("s3cr3tpw") && !x.stdout.contains("s3cr3tpw"),
            "the password is printed: {}",
            x.dump()
        );
    }
}

/// ADR-0131 D4/D8: an unreachable database is exit 1, nothing on stdout, password redacted.
#[cfg(feature = "postgres")]
fn pg_an_unreachable_database_is_exit_1() {
    let url = "postgres://reown:s3cr3tpw@127.0.0.1:1/db?sslmode=disable";
    for extra in [&["--yes"][..], &["--dry-run"][..]] {
        let mut a = vec!["reown", "--from", "bob", "--to", "alice", "--path", "ws/acme", "--no-secrets"];
        a.extend_from_slice(extra);
        let o = run(&a, None, &[("RESTACT_DATABASE_URL", url), ("RESTACT_PG_ALLOW_PLAINTEXT", "1")]);
        assert_eq!(o.code, 1, "{extra:?} {}", o.dump());
        assert_eq!(o.stdout, "", "{}", o.dump());
        assert!(!o.stderr.contains("s3cr3tpw"), "the password is printed: {}", o.dump());
    }
}

#[test]
fn reown_offline_392_batch_01() {
    batch!(
        d1_usage_errors_exit_2_with_clap_on_stderr,
        d1_value_refusals_exit_2_with_the_routes_reason_and_before_the_store_is_opened,
        d1_from_anonymous_is_allowed,
        d1_reads_no_authentication_setting_and_not_admin_reown,
    );
}

#[test]
fn reown_offline_392_batch_02() {
    batch!(
        d1_a_real_move_off_a_terminal_without_yes_exits_2_before_the_store_is_opened,
        d1_the_terminal_prompt_confirms_or_declines,
        d1_an_empty_selection_and_a_dry_run_never_ask,
        d1_no_executor_no_verb_runs_and_no_hook_fires,
    );
}

#[test]
fn reown_offline_392_batch_03() {
    batch!(
        seeded_hooks_record_a_hit_when_they_fire,
        http_door_reference_satisfies_the_post_state_assertions,
        filesystem_move_carries_over_what_the_adr_says_and_names_restactd_reown,
        d6_a_dry_run_writes_no_audit_line,
    );
}

#[test]
fn reown_offline_392_batch_04() {
    batch!(
        d3_a_dry_run_changes_nothing_takes_no_lock_and_prints_what_the_real_run_prints,
        a_server_folds_the_object_index_log,
        a_create_by_an_isolated_action_folds_the_object_index_log,
        d3_busy_is_exit_6_and_a_server_holder_gets_the_admin_reown_hint,
        a_dropped_hold_releases_the_lock_while_a_forked_child_still_holds_a_copy_of_it,
        d3_the_lock_is_held_through_the_prompt_with_the_holder_reown,
    );
}

#[test]
fn reown_offline_392_batch_05() {
    batch!(
        d3_a_filesystem_that_cannot_lock_is_exit_3,
        d3_a_restore_marker_is_exit_1_and_nothing_is_created,
        d3_a_directory_that_is_not_a_store_root_is_exit_2_and_left_as_it_was,
        d3_no_store_configured_is_exit_2,
    );
}

#[test]
fn reown_offline_392_batch_06() {
    batch!(
        a_second_run_and_a_misspelled_from_exit_0_with_zero_counts_and_the_note,
        d7_a_store_failure_part_way_is_exit_1_with_committed_items_and_no_done_line,
        d7_a_stdout_that_cannot_be_written_is_exit_1_stopped_part_way,
        d7_a_newline_in_a_path_cannot_forge_a_line,
    );
}

#[test]
fn reown_offline_392_batch_07() {
    batch!(
        d7_json_prints_one_line_the_http_body,
        d2_the_command_and_the_http_route_answer_and_write_identically,
        fs_the_count_follows_the_owner_and_the_move_ignores_the_cap,
        d5_a_half_pair_or_an_unknown_scheme_exits_2,
    );
}

#[test]
fn reown_offline_392_batch_08() {
    batch!(
        d5_a_full_pair_skips_and_counts_the_slot,
        d5_neither_variable_and_no_flag_is_exit_2_before_the_store_is_opened,
        d5_no_secrets_beside_a_set_variable_is_exit_2_naming_it,
    );
}

#[cfg(feature = "postgres")]
#[test]
fn reown_offline_392_batch_09() {
    batch!(
        the_dump_comparison_ignores_row_order_but_not_rows,
        pg_the_move_and_parity_with_the_http_route,
        pg_the_count_follows_the_owner_on_both_doors_and_ignores_the_cap,
        pg_a_live_node_converges,
    );
}

#[cfg(feature = "postgres")]
#[test]
fn reown_offline_392_batch_10() {
    batch!(
        pg_a_future_migration_row_is_exit_2_with_nothing_changed,
        pg_sslmode_disable_without_the_opt_out_is_exit_2_and_never_prints_the_password,
        pg_an_unreachable_database_is_exit_1,
    );
}
