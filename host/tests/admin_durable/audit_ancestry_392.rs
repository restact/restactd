//! restact#392 / ADR-0118 D11 / ADR-0124: `restactd audit ancestry`. Black-box: every case runs the
//! real `restactd` binary, as the one-shot command or (to seed a store) as a host.
//!
//! How a finding is seeded. The guard (ADR-0118 D1) is on wherever authentication is configured
//! and refuses to create an ancestor above another principal's object. These tests boot a real host
//! with HS256 auth and `RESTACT_OBJECT_BINDING=implicit`: bob writes a descendant, then alice, a
//! `RESTACT_ADMIN_REOWN` subject, writes the ancestor above it with the operator exemption. The
//! audit's own environment names no operator, so her ancestor is counted. Orphans seed on the same
//! host (implicit binding lets bob deploy a verb on alice's object, or on an absent one). Precedence
//! flips seed on an open host: two same-level patterns, `px/{id}:v` and `{id}/leaf:v`, deployed in
//! both orders.
//!
//! Every refusal case first runs a passing control (`audit ancestry` on a clean store exits 0), so
//! a refusal here is a refusal of the input and not of an unknown subcommand (which also exits 2),
//! and the refusal text must name the directory, which clap's usage error does not.
//!
//! The cases that deploy verbs need the JS runner (`RESTACT_REQUIRE_JS=1` turns a missing one into
//! a failure). Run: `cargo test -p restactd --test admin_durable -- audit_ancestry_392::`. PostgreSQL: the host/tests
//! tree has no database harness (the PG legs are `scripts/postgres-test.sh`), so there is no PG
//! cell here.

use crate::bloat_log::bloat_log;
use crate::drained;
use crate::kill_on_drop::{KillOnDrop, SpawnOwned};
use crate::private_tempdir;
use crate::require_artifact;
use crate::shared_compile_cache;

use std::collections::BTreeMap;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

const SECRET: &str = "audit-392-test-secret-0123456789abcdef-xyz";
const PROCESS: &[(&str, &str)] = &[("RESTACT_ISOLATION", "process")];
const INPROC: &[(&str, &str)] = &[];
const BACKENDS: [(&str, &[(&str, &str)]); 2] = [("in-process", INPROC), ("process", PROCESS)];
/// Auth on, binding implicit: the guard counts stored objects and not definitions (ADR-0118 D3).
const IMPLICIT: &[(&str, &str)] = &[("RESTACT_JWT_SECRET", SECRET), ("RESTACT_OBJECT_BINDING", "implicit")];
/// Lets alice create above another principal's object, with the request's exemption header.
const OPERATOR: (&str, &str) = ("RESTACT_ADMIN_REOWN", "sub:alice");
const DONE_CLEAN: &str = "ancestry-audit: done (0 claimed ancestors, 0 precedence changes, 0 orphan definitions)";
const JS_HELLO: &str = r#"function invoke(i){ return "hello"; }"#;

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

macro_rules! require_stock {
    () => {
        // The stock-host cells assert on the whole example bootstrap (demo verbs, docs, renderers,
        // Python verbs), which needs every example artifact. CI's otel job builds only the JS runner,
        // so they skip there and run in full under host-tests (RESTACT_REQUIRE_DEMO / _PY).
        if example("examples/py-runner/target/wasm32-wasip2/release/py_runner.wasm").is_none() {
            require_artifact::missing(require_artifact::Artifact::Py, "py_runner.wasm");
            return;
        }
        if [
            "examples/demo/target/wasm32-wasip1/release/demo.wasm",
            "examples/render-html/target/wasm32-wasip1/release/render_html.wasm",
            "examples/render-pdf/target/wasm32-wasip1/release/render_pdf.wasm",
        ]
        .iter()
        .any(|p| example(p).is_none())
        {
            require_artifact::missing(
                require_artifact::Artifact::Demo,
                "demo.wasm / render_html.wasm / render_pdf.wasm",
            );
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
        self.stdout.lines().filter(|l| !l.trim().is_empty()).collect()
    }
    fn last(&self) -> &str {
        self.lines().last().copied().unwrap_or("")
    }
    /// The finding lines that name `needle`.
    fn finding(&self, needle: &str) -> Option<&str> {
        self.lines()
            .into_iter()
            .find(|l| l.starts_with("ancestry-audit:") && !l.contains("done (") && l.contains(needle))
    }
}

/// Run `restactd <args>`. Every variable the audit reads is cleared first.
fn run(args: &[&str], dir: Option<&Path>, env: &[(&str, &str)]) -> Out {
    let mut c = audit_cmd(args, dir, env);
    let mut child = c.spawn_owned().expect("spawn restactd");
    let pid = child.id();
    let done = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let d2 = done.clone();
    std::thread::spawn(move || {
        let end = Instant::now() + Duration::from_secs(120);
        while Instant::now() < end {
            if d2.load(std::sync::atomic::Ordering::SeqCst) {
                return;
            }
            std::thread::sleep(Duration::from_millis(200));
        }
        let _ = Command::new("kill").arg("-KILL").arg(pid.to_string()).status();
    });
    drop(child.stdin.take());
    let o = child.wait_with_output().expect("wait restactd");
    done.store(true, std::sync::atomic::Ordering::SeqCst);
    Out {
        code: o.status.code().unwrap_or(-1),
        stdout: String::from_utf8_lossy(&o.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&o.stderr).into_owned(),
    }
}

fn audit_cmd(args: &[&str], dir: Option<&Path>, env: &[(&str, &str)]) -> Command {
    // no-first-compile-lock: an offline command, it boots no runner
    let mut c = Command::new(env!("CARGO_BIN_EXE_restactd"));
    c.args(args)
        .env_remove("RESTACT_DATA_DIR")
        .env_remove("RESTACT_DATABASE_URL")
        .env_remove("RESTACT_ISOLATION")
        .env_remove("RESTACT_JWT_SECRET")
        .env_remove("RESTACT_OBJECT_BINDING")
        .env_remove("RESTACT_POLICY_INHERITANCE")
        .env_remove("RESTACT_ADMIN_REOWN")
        .env_remove("RESTACT_SEED_DIRS")
        .env_remove("RESTACT_BIND")
        .env_remove("RESTACT_PG_ALLOW_PLAINTEXT")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(d) = dir {
        c.env("RESTACT_DATA_DIR", d);
    }
    for (k, v) in env {
        c.env(k, v);
    }
    c
}

fn audit(dir: &Path, env: &[(&str, &str)]) -> Out {
    run(&["audit", "ancestry"], Some(dir), env)
}

/// The audit's environment for a store written by a host with HS256 auth and the default (strict)
/// binding: ADR-0118 D2's guard is on, so claims and orphans are in scope (ADR-0124 D1: the audit
/// reads the same variables the server does).
fn guard_on(extra: &[(&str, &str)]) -> Vec<(&'static str, String)> {
    let mut v: Vec<(&'static str, String)> = vec![("RESTACT_JWT_SECRET", SECRET.to_string())];
    for (k, val) in extra {
        let k: &'static str = Box::leak(k.to_string().into_boxed_str());
        v.push((k, val.to_string()));
    }
    v
}

fn audit_with(dir: &Path, env: &[(&str, String)]) -> Out {
    let e: Vec<(&str, &str)> = env.iter().map(|(k, v)| (*k, v.as_str())).collect();
    audit(dir, &e)
}

fn mint(sub: &str) -> String {
    let o = run(&["token", "mint", "--sub", sub, "--ttl", "10m"], None, &[("RESTACT_JWT_SECRET", SECRET)]);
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
    base: String,
    stdout: Log,
    stderr: Log,
    stdout_reader: Option<std::thread::JoinHandle<()>>,
    stderr_reader: Option<std::thread::JoinHandle<()>>,
}

fn agent() -> ureq::Agent {
    ureq::Agent::config_builder()
        .timeout_global(Some(Duration::from_secs(60)))
        .http_status_as_error(false)
        .build()
        .into()
}

impl Host {
    /// After the host has exited, wait for both readers to reach EOF so `output` is the whole log.
    fn drain_exited(&mut self) {
        drained::finish(&mut self.stdout_reader, &self.stdout, "stdout");
        drained::finish(&mut self.stderr_reader, &self.stderr, "stderr");
    }
    /// Everything the host has printed so far.
    fn output(&self) -> String {
        format!("{}\n{}", text(&self.stdout), text(&self.stderr))
    }
    fn call(&self, token: Option<&str>, method: &str, path: &str, ctype: &str, body: &[u8]) -> u16 {
        let mut r = ureq::http::Request::builder().method(method).uri(format!("{}{path}", self.base));
        if let Some(t) = token {
            r = r.header("Authorization", format!("Bearer {t}"));
        }
        let r = r.header("Content-Type", ctype).body(body).unwrap();
        agent().run(r).expect("request").status().as_u16()
    }
    fn put(&self, token: Option<&str>, path: &str) -> u16 {
        self.call(token, "PUT", path, "application/json", br#"{"k":"v"}"#)
    }
    /// A `put` that carries the operator exemption from the ancestor-creation guard.
    fn put_exempt(&self, token: &str, path: &str) -> u16 {
        let r = ureq::http::Request::builder()
            .method("PUT")
            .uri(format!("{}{path}", self.base))
            .header("Authorization", format!("Bearer {token}"))
            .header("x-restact-operator-exempt", "ancestor-claim")
            .header("Content-Type", "application/json")
            .body(&br#"{"k":"v"}"#[..])
            .unwrap();
        agent().run(r).expect("request").status().as_u16()
    }
    /// Deploy a JS verb; `verb` is URL-encoded here (`{id}` needs it).
    fn deploy(&self, token: Option<&str>, verb: &str) -> u16 {
        let v = verb.replace('{', "%7B").replace('}', "%7D");
        let q = format!("/act/modules?verb={v}&kind=action&lang=text/javascript&wall_ms=30000");
        self.call(token, "POST", &q, "text/javascript", JS_HELLO.as_bytes())
    }
    fn healthy(&self) -> bool {
        matches!(agent().get(&format!("{}/healthz", self.base)).call(), Ok(r) if r.status().as_u16() == 200)
    }
    /// SIGTERM, then wait for the PROCESS to be gone (the data-dir lock is released at exit).
    fn stop(mut self) {
        let _ = Command::new("kill").arg("-TERM").arg(self.child.id().to_string()).status();
        let end = Instant::now() + Duration::from_secs(30);
        while self.child.try_wait().unwrap().is_none() {
            assert!(Instant::now() < end, "host did not exit after SIGTERM:\n{}", self.output());
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

impl Drop for Host {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        // A failing test shows why the host misbehaved, e.g. why a runner did not register (#1485).
        if std::thread::panicking() {
            eprintln!("--- host output ---\n{}", self.output());
        }
    }
}

fn boot(dir: &Path, env: &[(&str, &str)]) -> Host {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_restactd"));
    cmd.env("RESTACT_BIND", "127.0.0.1:0")
        .env_remove("RESTACT_DATABASE_URL")
        .env_remove("RESTACT_ISOLATION")
        .env_remove("RESTACT_JWT_SECRET")
        .env_remove("RESTACT_OBJECT_BINDING")
        .env_remove("RESTACT_POLICY_INHERITANCE")
        .env_remove("RESTACT_ADMIN_REOWN")
        .env_remove("RESTACT_SEED_DIRS")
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
    let warm = shared_compile_cache::first_compile_lock(&cmd, &shared_compile_cache::env_runners(&cmd));
    let mut child = cmd.spawn_owned().expect("spawn restactd");
    let (stdout, stdout_reader) = drained::spawn_reader(child.stdout.take().unwrap());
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
            return Host { child, base, stdout, stderr, stdout_reader, stderr_reader };
        }
        if let Some(st) = child.try_wait().unwrap() {
            drained::finish(&mut stderr_reader, &stderr, "stderr");
            panic!("host exited ({:?}) instead of booting:\n{}", st.code(), text(&stderr));
        }
        assert!(Instant::now() < deadline, "restactd neither booted nor exited in 90s; stderr:\n{}", text(&stderr));
        std::thread::sleep(Duration::from_millis(20));
    }
}

// ---- seeding -----------------------------------------------------------------------------------

fn sleep_past_a_second() {
    // `$provenance.created.at` has one-second resolution (ADR-0118 D11), so a class needs a gap.
    std::thread::sleep(Duration::from_millis(1300));
}

/// A claim whose ancestor is created AFTER its descendants (class `after`): bob (twice) and carol
/// write below `area/x`, then alice writes `area/x` itself. `solo` is alice's alone (no claim).
/// The host is stopped before returning.
fn seed_claim_after(dir: &Path, backend: &[(&str, &str)], with_verb: bool) {
    let env: Vec<(&str, &str)> = IMPLICIT.iter().chain(backend.iter()).copied().chain([OPERATOR]).collect();
    let h = boot(dir, &env);
    let (alice, bob, carol) = (mint("alice"), mint("bob"), mint("carol"));
    for p in ["/act/area/x/leaf", "/act/area/x/other"] {
        assert_eq!(h.put(Some(&bob), p) / 100, 2, "bob writes {p}");
    }
    assert_eq!(h.put(Some(&carol), "/act/area/x/deep/c") / 100, 2, "carol writes below area/x");
    sleep_past_a_second();
    assert_eq!(h.put(Some(&alice), "/act/area/x"), 409, "control: the guard refuses the ancestor without the header");
    assert_eq!(h.put_exempt(&alice, "/act/area/x") / 100, 2, "alice writes the ancestor under the exemption");
    assert_eq!(h.put(Some(&alice), "/act/solo") / 100, 2);
    assert_eq!(h.put(Some(&alice), "/act/solo/a") / 100, 2, "alice below her own object is no claim");
    if with_verb {
        assert_eq!(h.deploy(Some(&alice), "area/x:hello"), 201, "alice binds a verb to the claimed ancestor");
    }
    h.stop();
}

/// The mirror: the ancestor exists first, bob writes below it afterwards (class `before`).
fn seed_claim_before(dir: &Path) {
    let h = boot(dir, IMPLICIT);
    let (alice, bob) = (mint("alice"), mint("bob"));
    assert_eq!(h.put(Some(&alice), "/act/early/x") / 100, 2);
    sleep_past_a_second();
    assert_eq!(h.put(Some(&bob), "/act/early/x/leaf") / 100, 2);
    h.stop();
}

/// Two orphan definitions and one sound one: `ghost:hello` (anchor object absent), `held:evil` (bob's
/// verb on alice's object) and `mine:hello` (alice's verb on alice's object). Needs the JS runner.
fn seed_orphans(dir: &Path, backend: &[(&str, &str)]) {
    let env: Vec<(&str, &str)> = IMPLICIT.iter().chain(backend.iter()).copied().collect();
    let h = boot(dir, &env);
    let (alice, bob) = (mint("alice"), mint("bob"));
    assert_eq!(h.put(Some(&alice), "/act/held") / 100, 2);
    assert_eq!(h.put(Some(&alice), "/act/mine") / 100, 2);
    assert_eq!(h.deploy(Some(&alice), "ghost:hello"), 201, "implicit binding allows a verb on an absent object");
    assert_eq!(h.deploy(Some(&bob), "held:evil"), 201, "implicit binding allows a verb on another's object");
    assert_eq!(h.deploy(Some(&alice), "mine:hello"), 201);
    h.stop();
}

/// An open host holding the crossed same-level pair `px/{id}:v` and `{id}/leaf:v` (both match
/// `px/leaf`), deployed in the given order. Before D8 the winner followed deploy or registry
/// order; D8's winner is the left-to-right literal, `px/{id}`. Both anchors exist (`px`), so
/// neither definition is an orphan.
fn seed_crossed_pair(dir: &Path, literal_first: bool) {
    let h = boot(dir, &[]);
    assert_eq!(h.put(None, "/act/px") / 100, 2);
    let (a, b) = ("px/{id}:v", "{id}/leaf:v");
    let order = if literal_first { [a, b] } else { [b, a] };
    for v in order {
        assert_eq!(h.deploy(None, v), 201, "deploy {v}");
    }
    h.stop();
}

/// A store with definitions but no crossed pair: `px/{id}:v` and `qx/{id}:v` never match one path.
fn seed_uncrossed(dir: &Path) {
    let h = boot(dir, &[]);
    for o in ["px", "qx"] {
        assert_eq!(h.put(None, &format!("/act/{o}")) / 100, 2);
    }
    for v in ["px/{id}:v", "qx/{id}:v"] {
        assert_eq!(h.deploy(None, v), 201, "deploy {v}");
    }
    h.stop();
}

/// A clean store with several principals' objects and no ancestor above a foreign object.
fn seed_clean(dir: &Path) {
    let h = boot(dir, IMPLICIT);
    let (alice, bob) = (mint("alice"), mint("bob"));
    for (t, p) in [(&alice, "/act/a1"), (&alice, "/act/a1/b"), (&bob, "/act/b1"), (&bob, "/act/b2/leaf")] {
        assert_eq!(h.put(Some(t), p) / 100, 2, "write {p}");
    }
    h.stop();
}

// ---- file helpers ------------------------------------------------------------------------------

/// Every file under `dir` as relative path to bytes; a directory is an empty entry.
fn tree(dir: &Path) -> BTreeMap<String, Option<Vec<u8>>> {
    fn walk(root: &Path, cur: &Path, out: &mut BTreeMap<String, Option<Vec<u8>>>) {
        for e in std::fs::read_dir(cur).unwrap() {
            let e = e.unwrap();
            let p = e.path();
            let rel = p.strip_prefix(root).unwrap().to_string_lossy().into_owned();
            if e.file_type().unwrap().is_dir() {
                out.insert(format!("{rel}/"), None);
                walk(root, &p, out);
            } else {
                out.insert(rel, Some(std::fs::read(&p).unwrap()));
            }
        }
    }
    let mut out = BTreeMap::new();
    walk(dir, dir, &mut out);
    out
}

/// Fail with the names of the entries that appeared, vanished or changed, not a byte dump.
fn assert_same_tree(what: &str, before: &BTreeMap<String, Option<Vec<u8>>>, after: &BTreeMap<String, Option<Vec<u8>>>) {
    let added: Vec<_> = after.keys().filter(|k| !before.contains_key(*k)).collect();
    let gone: Vec<_> = before.keys().filter(|k| !after.contains_key(*k)).collect();
    let changed: Vec<_> =
        before.iter().filter(|(k, v)| after.get(*k).is_some_and(|a| a != *v)).map(|(k, _)| k).collect();
    assert!(
        added.is_empty() && gone.is_empty() && changed.is_empty(),
        "{what}: added {added:?}, removed {gone:?}, changed {changed:?}"
    );
}

fn tokens(line: &str) -> Vec<String> {
    line.split(|c: char| !c.is_alphanumeric() && c != '/' && c != '-' && c != '_')
        .filter(|s| !s.is_empty())
        .map(String::from)
        .collect()
}

// ---- 1. a clean store ---------------------------------------------------------------------------

fn clean_store_exits_zero_with_the_done_line_and_opens_no_listener() {
    for (name, backend) in BACKENDS {
        let d = private_tempdir::private_tempdir();
        seed_clean(d.path());
        let mut env: Vec<(&str, &str)> = backend.to_vec();
        env.push(("RESTACT_JWT_SECRET", SECRET));
        env.push(("RESTACT_BIND", "127.0.0.1:9318"));
        let mut child = audit_cmd(&["audit", "ancestry"], Some(d.path()), &env).spawn_owned().expect("spawn");
        let mut served = false;
        let end = Instant::now() + Duration::from_secs(60);
        let status = loop {
            if std::net::TcpStream::connect_timeout(&"127.0.0.1:9318".parse().unwrap(), Duration::from_millis(50))
                .is_ok()
            {
                served = true;
            }
            if let Some(s) = child.try_wait().unwrap() {
                break s;
            }
            assert!(Instant::now() < end, "[{name}] the audit did not exit");
            std::thread::sleep(Duration::from_millis(10));
        };
        let mut so = String::new();
        child.stdout.take().unwrap().read_to_string(&mut so).unwrap();
        let mut se = String::new();
        child.stderr.take().unwrap().read_to_string(&mut se).unwrap();
        assert_eq!(status.code(), Some(0), "[{name}] clean store\nstdout: {so:?}\nstderr: {se:?}");
        assert_eq!(so.lines().rfind(|l| !l.trim().is_empty()).unwrap_or(""), DONE_CLEAN, "[{name}] stdout: {so:?}");
        assert!(!served, "[{name}] the audit opened a listener on RESTACT_BIND");
        assert!(std::net::TcpStream::connect("127.0.0.1:9318").is_err(), "[{name}] a listener is up after the audit");
    }
}

// ---- 2. a seeded claim --------------------------------------------------------------------------

fn seeded_claim_after_exits_three_and_names_the_ancestor_class_counts_and_remedy() {
    for (name, backend) in BACKENDS {
        let d = private_tempdir::private_tempdir();
        seed_claim_after(d.path(), backend, false);
        let o = audit_with(d.path(), &guard_on(backend));
        assert_eq!(o.code, 3, "[{name}] {}", o.dump());
        let f = o.finding("area/x").unwrap_or_else(|| panic!("[{name}] no finding line names area/x\n{}", o.dump()));
        assert!(f.starts_with("ancestry-audit:"), "[{name}] {f}");
        let t = tokens(f);
        assert!(t.iter().any(|w| w == "alice"), "[{name}] the line names the owner alice: {f}");
        assert!(t.iter().any(|w| w == "after"), "[{name}] the class is `after` (the ancestor was created later): {f}");
        assert!(!t.iter().any(|w| w == "before" || w == "unknown"), "[{name}] one class only: {f}");
        assert!(t.iter().any(|w| w == "3"), "[{name}] three descendants: {f}");
        assert!(t.iter().any(|w| w == "2"), "[{name}] two other owners (bob, carol): {f}");
        assert!(f.contains("POST /admin/reown"), "[{name}] the line carries the remediation: {f}");
        assert!(!f.contains("exempt"), "[{name}] no operator is configured, so nothing is exempt: {f}");
        assert!(o.finding("solo").is_none(), "[{name}] alice below her own object is no claim\n{}", o.dump());
        assert_eq!(
            o.last(),
            "ancestry-audit: done (1 claimed ancestors, 0 precedence changes, 0 orphan definitions)",
            "[{name}] {}",
            o.dump()
        );
    }
}

fn seeded_claim_before_is_classed_before() {
    let d = private_tempdir::private_tempdir();
    seed_claim_before(d.path());
    let o = audit_with(d.path(), &guard_on(INPROC));
    assert_eq!(o.code, 3, "{}", o.dump());
    let f = o.finding("early/x").unwrap_or_else(|| panic!("no finding line names early/x\n{}", o.dump()));
    let t = tokens(f);
    assert!(t.iter().any(|w| w == "before"), "the ancestor was created first, so the class is `before`: {f}");
    assert!(!t.iter().any(|w| w == "after" || w == "unknown"), "one class only: {f}");
}

fn a_claimed_ancestor_that_hosts_a_verb_says_so() {
    require_js!();
    let d = private_tempdir::private_tempdir();
    seed_claim_after(d.path(), INPROC, true);
    let o = audit_with(d.path(), &guard_on(INPROC));
    assert_eq!(o.code, 3, "{}", o.dump());
    let f = o.finding("area/x").unwrap_or_else(|| panic!("no finding line names area/x\n{}", o.dump()));
    assert!(f.to_lowercase().contains("verb"), "the line says what the ancestor hosts (a bound verb): {f}");
    // The verb hangs off a claimed ancestor, so it is no orphan: its anchor exists and is its owner's.
    assert_eq!(
        o.last(),
        "ancestry-audit: done (1 claimed ancestors, 0 precedence changes, 0 orphan definitions)",
        "{}",
        o.dump()
    );
}

fn an_operator_matched_owner_is_marked_exempt() {
    let d = private_tempdir::private_tempdir();
    seed_claim_after(d.path(), INPROC, false);
    let plain = audit_with(d.path(), &guard_on(INPROC));
    assert_eq!(plain.code, 3, "control: {}", plain.dump());
    assert!(!plain.finding("area/x").expect("control finding").contains("exempt"), "control: {}", plain.dump());
    let o = audit_with(d.path(), &guard_on(&[("RESTACT_ADMIN_REOWN", "sub:alice")]));
    let f = o.finding("area/x").unwrap_or_else(|| panic!("no finding line names area/x\n{}", o.dump()));
    assert!(f.contains("exempt"), "alice is a RESTACT_ADMIN_REOWN subject, so her ancestor is marked exempt: {f}");
    // Another owner stays unmarked: naming alice exempts nobody else.
    let o2 = audit_with(d.path(), &guard_on(&[("RESTACT_ADMIN_REOWN", "sub:bob")]));
    let f2 = o2.finding("area/x").unwrap_or_else(|| panic!("no finding line names area/x\n{}", o2.dump()));
    assert!(!f2.contains("exempt"), "bob is the operator, alice owns the ancestor: {f2}");
}

// ---- 3. orphan definitions ----------------------------------------------------------------------

fn orphan_definitions_exit_three_and_are_counted() {
    require_js!();
    for (name, backend) in BACKENDS {
        let d = private_tempdir::private_tempdir();
        seed_orphans(d.path(), backend);
        let o = audit_with(d.path(), &guard_on(backend));
        assert_eq!(o.code, 3, "[{name}] {}", o.dump());
        assert_eq!(
            o.last(),
            "ancestry-audit: done (0 claimed ancestors, 0 precedence changes, 2 orphan definitions)",
            "[{name}] the absent anchor and the foreign anchor count, the sound definition does not\n{}",
            o.dump()
        );
        assert!(o.finding("ghost").is_some(), "[{name}] a finding names the verb on the absent anchor\n{}", o.dump());
        assert!(o.finding("held").is_some(), "[{name}] a finding names the verb on alice's object\n{}", o.dump());
        assert!(o.finding("mine").is_none(), "[{name}] alice's verb on alice's object is sound\n{}", o.dump());
    }
}

/// The guard lists definitions from the stored records, so a record the registry load skips (its
/// blob gone) is still an orphan, and the audit still exits 3.
fn an_orphan_whose_blob_is_missing_is_still_listed() {
    require_js!();
    for (name, backend) in BACKENDS {
        let d = private_tempdir::private_tempdir();
        seed_orphans(d.path(), backend);
        let blobs = d.path().join("store").join("blobs");
        let mut gone = 0;
        for e in std::fs::read_dir(&blobs).unwrap() {
            let p = e.unwrap().path();
            if p.is_file() {
                std::fs::remove_file(p).unwrap();
                gone += 1;
            }
        }
        assert!(gone > 0, "[{name}] no blob to delete");
        let o = audit_with(d.path(), &guard_on(backend));
        assert_eq!(o.code, 3, "[{name}] {}", o.dump());
        assert_eq!(
            o.last(),
            "ancestry-audit: done (0 claimed ancestors, 0 precedence changes, 2 orphan definitions)",
            "[{name}] {}",
            o.dump()
        );
        assert!(o.finding("held").is_some(), "[{name}] {}", o.dump());
    }
}

// ---- 4. precedence flips ------------------------------------------------------------------------

fn a_crossed_same_level_pair_exits_three_in_either_deploy_order_and_names_all_three_winners() {
    require_js!();
    for literal_first in [true, false] {
        let d = private_tempdir::private_tempdir();
        seed_crossed_pair(d.path(), literal_first);
        let o = audit(d.path(), INPROC);
        assert_eq!(o.code, 3, "[literal first: {literal_first}] {}", o.dump());
        let f = o.finding("deploy-order").unwrap_or_else(|| {
            panic!("[literal first: {literal_first}] no finding line names the deploy-order winner\n{}", o.dump())
        });
        assert!(f.contains("route-order"), "{f}");
        assert!(f.contains("leftmost-literal"), "{f}");
        assert!(f.contains("px/{id}") && f.contains("{id}/leaf"), "the line names both patterns: {f}");
        assert_eq!(
            o.last(),
            "ancestry-audit: done (0 claimed ancestors, 1 precedence changes, 0 orphan definitions)",
            "{}",
            o.dump()
        );
    }
}

fn an_uncrossed_pair_is_no_precedence_change() {
    require_js!();
    let d = private_tempdir::private_tempdir();
    seed_uncrossed(d.path());
    let o = audit(d.path(), INPROC);
    assert_eq!(o.code, 0, "{}", o.dump());
    assert_eq!(o.last(), DONE_CLEAN, "{}", o.dump());
}

const BOOT_LINE: &str = "1 same-level pattern pairs are won by the leftmost literal where literal count alone would tie or pick the other route; run restactd audit ancestry to list them";

fn a_serving_host_prints_the_one_boot_line_only_when_pairs_differ() {
    require_js!();
    // The count runs off the serving path; a debug marker says it finished (the line precedes it).
    let env = [("RESTACT_LOG", "warn,restactd=info,restact.=info,restact.boot=debug")];
    let wait_count = |h: &Host, n: u32| {
        let marker = format!("precedence count finished: {n}");
        let end = Instant::now() + Duration::from_secs(120);
        while !h.output().contains(&marker) {
            assert!(Instant::now() < end, "the precedence count never finished:\n{}", h.output());
            std::thread::sleep(Duration::from_millis(20));
        }
    };
    let flip = private_tempdir::private_tempdir();
    seed_crossed_pair(flip.path(), true);
    let h = boot(flip.path(), &env);
    assert!(h.healthy());
    wait_count(&h, 1);
    let out = h.output();
    assert_eq!(out.lines().filter(|l| l.contains("same-level pattern pairs")).count(), 1, "one boot line:\n{out}");
    assert!(out.lines().any(|l| l.trim_end() == BOOT_LINE || l.contains(BOOT_LINE)), "the boot line:\n{out}");
    // R8: the line carries the `warning:` prefix the sibling boot warnings use.
    let line = out.lines().find(|l| l.contains(BOOT_LINE)).unwrap();
    assert!(line.trim_start().starts_with("warning:"), "the boot line must start `warning:`: {line:?}");
    h.stop();

    let clean = private_tempdir::private_tempdir();
    seed_uncrossed(clean.path());
    let h = boot(clean.path(), &env);
    assert!(h.healthy());
    wait_count(&h, 0);
    let out = h.output();
    assert!(!out.contains("same-level pattern pairs"), "no boot line on a clean store:\n{out}");
    assert!(!out.contains("restactd audit ancestry"), "no hint on a clean store:\n{out}");
    h.stop();
}

// ---- 5. exit 1 and exit 2 -----------------------------------------------------------------------

fn a_half_restored_store_is_exit_one_and_names_the_directory() {
    let ok = private_tempdir::private_tempdir();
    seed_clean(ok.path());
    assert_eq!(audit(ok.path(), INPROC).code, 0, "control: the store audits clean");
    std::fs::write(ok.path().join("RESTORE-IN-PROGRESS.json"), "{}").unwrap();
    let o = audit(ok.path(), INPROC);
    assert_eq!(o.code, 1, "{}", o.dump());
    assert!(o.stderr.contains(ok.path().to_str().unwrap()), "stderr names the directory: {}", o.dump());
    assert!(o.stderr.contains("restore"), "stderr names the command that finishes the restore: {}", o.dump());
    assert!(o.stdout.is_empty(), "nothing on stdout: {}", o.dump());
    // Checked first: an otherwise empty directory is still exit 1, not 2.
    let bare = private_tempdir::private_tempdir();
    std::fs::write(bare.path().join("RESTORE-IN-PROGRESS.json"), "{}").unwrap();
    let o = audit(bare.path(), INPROC);
    assert_eq!(o.code, 1, "RESTORE-IN-PROGRESS.json is checked before the store root: {}", o.dump());
}

fn a_directory_that_is_not_a_store_root_is_exit_two_with_nothing_on_stdout() {
    let ok = private_tempdir::private_tempdir();
    seed_clean(ok.path());
    assert_eq!(audit(ok.path(), INPROC).code, 0, "control: the store audits clean");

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

    for (what, dir) in [
        ("missing", &missing),
        ("empty", &empty),
        ("no format.json", &nofmt),
        ("unknown format", &foreign),
        ("old layout", &old_layout),
    ] {
        let before = if dir.exists() { Some(tree(dir)) } else { None };
        let o = audit(dir, INPROC);
        assert_eq!(o.code, 2, "[{what}] {}", o.dump());
        assert!(o.stdout.is_empty(), "[{what}] nothing on stdout: {}", o.dump());
        assert!(o.stderr.contains(dir.to_str().unwrap()), "[{what}] one stderr line names the directory: {}", o.dump());
        // 6. never creates or stamps a store
        match before {
            None => assert!(!dir.exists(), "[{what}] the audit created the directory"),
            Some(b) => {
                assert_eq!(b, tree(dir), "[{what}] the directory changed");
                assert!(!dir.join("locks").exists(), "[{what}] the audit took a lock");
            }
        }
        if what != "unknown format" {
            assert!(!dir.join("store").join("format.json").exists(), "[{what}] the audit stamped a format.json");
        }
    }
}

fn usage_errors_are_exit_two_with_nothing_on_stdout() {
    let ok = private_tempdir::private_tempdir();
    seed_clean(ok.path());
    assert_eq!(audit(ok.path(), INPROC).code, 0, "control: `audit ancestry` is a command");
    for args in [&["audit"][..], &["audit", "bogus"], &["audit", "ancestry", "extra-positional"]] {
        let o = run(args, Some(ok.path()), INPROC);
        assert_eq!(o.code, 2, "{args:?}: {}", o.dump());
        assert!(o.stdout.is_empty(), "{args:?}: nothing on stdout: {}", o.dump());
        assert!(!o.stderr.is_empty(), "{args:?}: a usage message on stderr");
    }
}

// ---- 6/7. read-only, and beside a live server ------------------------------------------------

fn the_audit_writes_nothing_to_the_store_even_with_findings() {
    require_js!();
    for (name, backend) in BACKENDS {
        let d = private_tempdir::private_tempdir();
        seed_claim_after(d.path(), backend, false);
        // Add orphans to the same store so every finding class is present.
        {
            let env: Vec<(&str, &str)> = IMPLICIT.iter().chain(backend.iter()).copied().collect();
            let h = boot(d.path(), &env);
            assert_eq!(h.deploy(Some(&mint("alice")), "ghost:hello"), 201);
            h.stop();
        }
        bloat_log(d.path());
        let before = tree(d.path());
        let o = audit_with(d.path(), &guard_on(backend));
        assert_eq!(o.code, 3, "[{name}] control: the run had findings\n{}", o.dump());
        assert_eq!(before, tree(d.path()), "[{name}] the store tree (objects, indexes, locks) changed under an audit");
    }
}

fn the_audit_runs_beside_a_live_server_and_leaves_it_serving() {
    let d = private_tempdir::private_tempdir();
    seed_claim_after(d.path(), INPROC, false);
    let h = boot(d.path(), IMPLICIT);
    assert!(h.healthy());
    let lock_before = tree(&d.path().join("locks"));
    assert!(!lock_before.is_empty(), "control: the live host holds a lock file");
    let o = audit_with(d.path(), &guard_on(INPROC));
    assert_eq!(o.code, 3, "the audit does not need the data-dir lock\n{}", o.dump());
    assert!(o.finding("area/x").is_some(), "{}", o.dump());
    assert_eq!(lock_before, tree(&d.path().join("locks")), "the audit rewrote the lock");
    assert!(h.healthy(), "the host stopped answering:\n{}", h.output());
    assert_eq!(h.put(Some(&mint("alice")), "/act/after-audit") / 100, 2, "the host still takes writes");
    // And a clean audit beside a live server exits 0.
    let c = private_tempdir::private_tempdir();
    seed_clean(c.path());
    let h2 = boot(c.path(), IMPLICIT);
    let o = audit(c.path(), INPROC);
    assert_eq!(o.code, 0, "{}", o.dump());
    assert_eq!(o.last(), DONE_CLEAN, "{}", o.dump());
    assert!(h2.healthy());
    h2.stop();
    h.stop();
}

// ==== #392 review round 1 ===========================================================================

/// The `ancestry-audit:` lines of a run, the done line included.
fn audit_lines(o: &Out) -> Vec<&str> {
    o.lines().into_iter().filter(|l| l.starts_with("ancestry-audit:")).collect()
}

/// Claims plus an orphan definition in one store (written by an implicit-binding host). Needs the JS runner.
fn seed_claim_and_orphan(dir: &Path) {
    seed_claim_after(dir, INPROC, false);
    let h = boot(dir, IMPLICIT);
    assert_eq!(
        h.deploy(Some(&mint("alice")), "ghost:hello"),
        201,
        "implicit binding allows a verb on an absent object"
    );
    h.stop();
}

/// Both a note and the zero done line: what a guard-off audit of a store full of claims and orphans prints.
fn assert_guard_off_clean(what: &str, o: &Out) {
    assert_eq!(o.code, 0, "[{what}] {}", o.dump());
    assert_eq!(o.last(), DONE_CLEAN, "[{what}] {}", o.dump());
    assert!(o.finding("area/x").is_none(), "[{what}] a claim is out of scope with the guard off\n{}", o.dump());
    assert!(o.finding("ghost").is_none(), "[{what}] an orphan is out of scope with the guard off\n{}", o.dump());
    let l = audit_lines(o);
    assert_eq!(l.len(), 2, "[{what}] one note that the guard does not apply, then the done line: {l:?}");
    assert!(!l[0].contains("done ("), "[{what}] the note comes first: {l:?}");
}

// R1: the audit applies ADR-0118 D2's switch from its own environment.

fn guard_on_by_authentication_alone_counts_claims_but_not_orphans() {
    require_js!();
    let d = private_tempdir::private_tempdir();
    seed_claim_and_orphan(d.path());
    let o = audit(d.path(), IMPLICIT);
    assert_eq!(o.code, 3, "{}", o.dump());
    assert!(o.finding("area/x").is_some(), "authentication turns the guard on\n{}", o.dump());
    assert!(o.finding("ghost").is_none(), "an orphan counts only under a coupled binding mode (D3)\n{}", o.dump());
    assert_eq!(audit_lines(&o).len(), 2, "no guard note when the guard applies: {:?}", audit_lines(&o));
}

fn guard_off_without_auth_lists_and_counts_no_claim_or_orphan_and_says_so() {
    require_js!();
    let d = private_tempdir::private_tempdir();
    seed_claim_and_orphan(d.path());
    // No authentication configured: the guard does not apply, whatever the stored owners are.
    assert_guard_off_clean("open", &audit(d.path(), INPROC));
}

fn precedence_changes_are_listed_and_counted_with_the_guard_off_or_on() {
    require_js!();
    let d = private_tempdir::private_tempdir();
    seed_crossed_pair(d.path(), true);
    // Only the open audit has the guard off, so only it prints the note.
    for (what, env, lines) in [("open", INPROC, 3), ("auth + implicit", IMPLICIT, 2)] {
        let o = audit(d.path(), env);
        assert_eq!(o.code, 3, "[{what}] D8 applies in every mode: {}", o.dump());
        assert_eq!(
            o.last(),
            "ancestry-audit: done (0 claimed ancestors, 1 precedence changes, 0 orphan definitions)",
            "[{what}] {}",
            o.dump()
        );
        assert!(o.finding("deploy-order").is_some(), "[{what}] the pair is listed\n{}", o.dump());
        assert_eq!(
            audit_lines(&o).len(),
            lines,
            "[{what}] a note with the guard off, the pair, the done line: {:?}",
            audit_lines(&o)
        );
    }
}

fn guard_on_by_inheritance_under_implicit_binding_counts_claims_but_not_orphans() {
    require_js!();
    let d = private_tempdir::private_tempdir();
    seed_claim_and_orphan(d.path());
    let mut env: Vec<(&str, &str)> = IMPLICIT.to_vec();
    env.push(("RESTACT_POLICY_INHERITANCE", "1"));
    let o = audit(d.path(), &env);
    assert_eq!(o.code, 3, "{}", o.dump());
    assert!(o.finding("area/x").is_some(), "inheritance turns the guard on, so the claim is listed\n{}", o.dump());
    assert!(o.finding("ghost").is_none(), "an orphan counts only under a coupled binding mode (D3)\n{}", o.dump());
    assert_eq!(
        o.last(),
        "ancestry-audit: done (1 claimed ancestors, 0 precedence changes, 0 orphan definitions)",
        "{}",
        o.dump()
    );
    assert_eq!(audit_lines(&o).len(), 2, "no guard note when the guard applies: {:?}", audit_lines(&o));
}

fn guard_on_by_strict_binding_prints_no_note() {
    require_js!();
    let d = private_tempdir::private_tempdir();
    seed_claim_and_orphan(d.path());
    let o = audit_with(d.path(), &guard_on(&[("RESTACT_OBJECT_BINDING", "strict")]));
    assert_eq!(o.code, 3, "{}", o.dump());
    assert_eq!(
        o.last(),
        "ancestry-audit: done (1 claimed ancestors, 0 precedence changes, 1 orphan definitions)",
        "{}",
        o.dump()
    );
    assert_eq!(audit_lines(&o).len(), 3, "claim, orphan, done; no note: {:?}", audit_lines(&o));
}

/// The audit reads the variables as the server does, so it refuses the removed `auto-create` mode
/// the way the server's boot does, with or without authentication, and audits nothing.
fn the_removed_auto_create_binding_is_refused_as_the_server_refuses_it() {
    let d = private_tempdir::private_tempdir();
    seed_claim_after(d.path(), INPROC, false);
    for env in [
        vec![("RESTACT_OBJECT_BINDING", "auto-create".to_string())],
        guard_on(&[("RESTACT_OBJECT_BINDING", "auto-create")]),
    ] {
        let o = audit_with(d.path(), &env);
        assert_eq!(o.code, 2, "{}", o.dump());
        assert!(o.stderr.contains("would refuse this environment"), "{}", o.dump());
        assert!(o.stderr.contains("RESTACT_OBJECT_BINDING=auto-create was removed"), "{}", o.dump());
        assert!(!o.stdout.contains("ancestry-audit:"), "nothing is audited: {}", o.dump());
    }
}

// R2: the operator matchers use the computed `auth_configured`.

fn without_auth_admin_reown_exempts_nobody_and_is_refused_as_the_server_refuses_it() {
    let d = private_tempdir::private_tempdir();
    seed_claim_after(d.path(), INPROC, false);
    // The server refuses RESTACT_ADMIN_REOWN on an open host ("an open host has one identity"); the
    // audit reads it the same way and says so on stderr instead of honouring it.
    let o = audit(d.path(), &[("RESTACT_ADMIN_REOWN", "sub:alice")]);
    assert!(
        o.stderr.contains("RESTACT_ADMIN_REOWN refused"),
        "stderr must say the variable is refused without auth: {}",
        o.dump()
    );
    assert!(!o.stdout.contains("exempt"), "no owner is exempt on an open host: {}", o.dump());
}

// R3: a stock bootstrap host audits clean.

fn a_stock_open_host_store_audits_clean_on_both_backends() {
    require_js!();
    require_stock!();
    for (name, backend) in BACKENDS {
        let d = private_tempdir::private_tempdir();
        // The default bootstrap: demo, render, docs and (with the runner) the JS examples; no auth, no seeding.
        seed_stock(d.path(), backend);
        let o = audit_stock(d.path(), &fixture_docs(), backend);
        assert_eq!(o.code, 0, "[{name}] a stock bootstrap store has no finding: {}", o.dump());
        assert_eq!(o.last(), DONE_CLEAN, "[{name}] {}", o.dump());
    }
}

// R4: no page-token key is needed.

fn a_store_without_the_page_token_key_audits_like_any_other() {
    require_js!();
    let d = private_tempdir::private_tempdir();
    seed_claim_after(d.path(), INPROC, false);
    let key = d.path().join("store").join("page-token.key");
    assert!(key.exists(), "control: the serving host created the key");
    let with_key = audit_with(d.path(), &guard_on(INPROC));
    assert_eq!(with_key.code, 3, "control: {}", with_key.dump());
    std::fs::remove_file(&key).unwrap();
    let before = tree(d.path());
    let o = audit_with(d.path(), &guard_on(INPROC));
    assert_eq!(o.code, 3, "a missing key is no reason to refuse: {}", o.dump());
    assert!(o.finding("area/x").is_some(), "{}", o.dump());
    assert!(!key.exists(), "the audit must not create the key");
    assert_eq!(before, tree(d.path()), "the audit changed the tree");
    // And a clean store without the key exits 0.
    let c = private_tempdir::private_tempdir();
    seed_clean(c.path());
    std::fs::remove_file(c.path().join("store").join("page-token.key")).unwrap();
    let o = audit_with(c.path(), &guard_on(INPROC));
    assert_eq!(o.code, 0, "{}", o.dump());
    assert_eq!(o.last(), DONE_CLEAN, "{}", o.dump());
}

fn an_offline_checkpoint_snapshot_audits_and_carries_no_key() {
    let d = private_tempdir::private_tempdir();
    seed_claim_after(d.path(), INPROC, false);
    let out = private_tempdir::private_tempdir();
    let snap = out.path().join("snap");
    let cp = run(&["checkpoint", "--out", snap.to_str().unwrap()], Some(d.path()), &[]);
    assert_eq!(cp.code, 0, "checkpoint: {}", cp.dump());
    assert!(
        !snap.join("page-token.key").exists() && !snap.join("store").join("page-token.key").exists(),
        "control: a snapshot never carries the key"
    );
    let before = tree(&snap);
    let o = audit_with(&snap, &guard_on(INPROC));
    assert_eq!(o.code, 3, "a snapshot is auditable: {}", o.dump());
    assert!(o.finding("area/x").is_some(), "{}", o.dump());
    assert_eq!(before, tree(&snap), "the audit changed the snapshot");
}

// PostgreSQL: host/tests has no database harness (the PG legs are scripts/postgres-test.sh), so
// the `host_keys`-row-absent cell cannot live here; the same `worker_key` call is what both
// backends share, and the two filesystem cells above pin it.

// R5: read-only by construction.

fn the_audit_takes_no_cross_process_lock_whatever_isolation_env_it_inherits() {
    for (what, env) in
        [("RESTACT_ISOLATION=process", ("RESTACT_ISOLATION", "process")), ("RESTACT_WORKER=1", ("RESTACT_WORKER", "1"))]
    {
        let d = private_tempdir::private_tempdir();
        seed_clean(d.path());
        let before = tree(d.path());
        let e = guard_on(&[env]);
        let o = audit_with(d.path(), &e);
        assert_eq!(o.code, 0, "[{what}] control: {}", o.dump());
        assert_same_tree(&format!("[{what}] the audit touched the store (locks/ included)"), &before, &tree(d.path()));
    }
}

fn the_audit_creates_neither_blobs_nor_state_on_a_stamped_root_missing_them() {
    for gone in ["blobs", "state"] {
        let d = private_tempdir::private_tempdir();
        seed_clean(d.path());
        std::fs::remove_dir_all(d.path().join("store").join(gone)).unwrap();
        let before = tree(d.path());
        let o = audit_with(d.path(), &guard_on(INPROC));
        assert!(o.code == 0 || o.code == 2, "[{gone} missing] {}", o.dump());
        assert_same_tree(&format!("[{gone} missing]"), &before, &tree(d.path()));
        assert!(!d.path().join("store").join(gone).exists(), "[{gone} missing] the audit created {gone}/");
    }
}

fn the_audit_leaves_an_interrupted_reset_for_the_server() {
    let d = private_tempdir::private_tempdir();
    seed_clean(d.path());
    let store = d.path().join("store");
    std::fs::rename(store.join("state"), store.join("state.wiped")).unwrap();
    std::fs::create_dir(store.join("state")).unwrap();
    let before = tree(d.path());
    let o = audit_with(d.path(), &guard_on(INPROC));
    assert!(o.last().starts_with("ancestry-audit: done"), "the audit ran\n{}", o.dump());
    assert_same_tree("an interrupted reset", &before, &tree(d.path()));
}

// R6: the precedence count is bounded and never blocks serving.

/// Rewrite `deployments.json` of a store holding one JS verb into `n` verbs, cloning its record.
fn fan_out_deployments(dir: &Path, routes: &[String]) {
    let p = dir.join("store").join("deployments.json");
    let recs: Vec<serde_json::Value> = serde_json::from_slice(&std::fs::read(&p).unwrap()).unwrap();
    let t = recs.iter().find(|r| r["route"] == "seed:v").expect("the seed verb").clone();
    let out: Vec<serde_json::Value> = routes
        .iter()
        .map(|r| {
            let mut c = t.clone();
            c["route"] = serde_json::Value::String(r.clone());
            c
        })
        .collect();
    std::fs::write(&p, serde_json::to_vec(&out).unwrap()).unwrap();
}

fn store_with_one_js_verb(dir: &Path) {
    let h = boot(dir, &[]);
    assert_eq!(h.put(None, "/act/seed") / 100, 2);
    assert_eq!(h.deploy(None, "seed:v"), 201);
    h.stop();
}

fn thousands_of_crossed_patterns_do_not_hold_up_serving() {
    require_js!();
    const COUNT_LINE: &str = "4000000 same-level pattern pairs";
    let n = 2000; // `r/a<i>/{id}:v` x n and `r/{id}/b<i>:v` x n: n*n = 4M crossed pairs, all counted
    let crossed: Vec<String> = (0..n).flat_map(|i| [format!("r/a{i}/{{id}}:v"), format!("r/{{id}}/b{i}:v")]).collect();
    let d = private_tempdir::private_tempdir();
    store_with_one_js_verb(d.path());
    fan_out_deployments(d.path(), &crossed);
    // Control: the count finishes and prints its line.
    let h = boot(d.path(), &[]);
    let end = Instant::now() + Duration::from_secs(120);
    while !h.output().contains(COUNT_LINE) {
        assert!(Instant::now() < end, "the precedence count never finished:\n{}", h.output());
        std::thread::sleep(Duration::from_millis(20));
    }
    h.stop();
    // A host killed as soon as it answers /healthz has not printed the line. One that waits for the count prints it
    // first on every boot; on a busy machine the count can win a race now and then, so one boot in three settles it.
    let served_first = (0..3).any(|_| {
        let mut h = boot(d.path(), &[]);
        h.child.kill().unwrap();
        h.child.wait().unwrap();
        h.drain_exited();
        !h.output().contains(COUNT_LINE)
    });
    assert!(served_first, "on three boots the precedence count finished before the host served");
}

// R7: output nits.

fn host_authored_text_is_not_escaped_and_stored_route_values_are() {
    require_js!();
    let d = private_tempdir::private_tempdir();
    seed_crossed_pair(d.path(), true);
    // Make the tie certain: both records carry the same deploy second.
    let p = d.path().join("store").join("deployments.json");
    let mut recs: Vec<serde_json::Value> = serde_json::from_slice(&std::fs::read(&p).unwrap()).unwrap();
    for r in recs.iter_mut() {
        r["created_at_unix"] = serde_json::json!(1_700_000_000u64);
    }
    std::fs::write(&p, serde_json::to_vec(&recs).unwrap()).unwrap();
    let o = audit(d.path(), INPROC);
    let f = o.finding("deploy-order").unwrap_or_else(|| panic!("no precedence line\n{}", o.dump()));
    assert!(f.contains("deploy-order tie (deployed in the same second)"), "host text is printed as written: {f}");
    assert!(!f.contains("\\x20"), "no escape in host-authored text: {f}");
}

// ==== R9: exact-match bootstrap classification (Chris, 2026-10-27) ====================================

/// The env a stock host's startup seeding reads: the repository bundles, with `docs` as the docs bundle. The audit is
/// given the SAME value so it can recompute what the seed writes (ADR-0193 D9).
fn bootstrap_env(docs: &Path) -> Vec<(String, String)> {
    let dirs = std::env::join_paths([manifest().join("../examples"), docs.to_path_buf()]).unwrap();
    vec![("RESTACT_SEED_DIRS".to_string(), dirs.to_string_lossy().into_owned())]
}

fn fixture_docs() -> PathBuf {
    manifest().join("../scripts/fixtures/docs")
}

fn refs(v: &[(String, String)]) -> Vec<(&str, &str)> {
    v.iter().map(|(k, x)| (k.as_str(), x.as_str())).collect()
}

/// Boot a stock host (default bootstrap) with `extra` env, then stop it.
fn seed_stock(dir: &Path, extra: &[(&str, &str)]) {
    let be = bootstrap_env(&fixture_docs());
    let mut env = refs(&be);
    env.extend_from_slice(extra);
    let h = boot(dir, &env);
    assert!(h.healthy());
    assert!(h.output().lines().any(|l| l.starts_with("seed: ")), "control: the seed ran:\n{}", h.output());
    h.stop();
}

fn audit_stock(dir: &Path, docs: &Path, extra: &[(&str, &str)]) -> Out {
    let be = bootstrap_env(docs);
    let mut env = refs(&be);
    env.extend_from_slice(extra);
    audit(dir, &env)
}

const HS: &[(&str, &str)] = &[("RESTACT_JWT_SECRET", SECRET)];

fn a_stock_hs256_host_audits_clean_and_lists_its_bootstrap_as_host_bootstrap() {
    require_js!();
    require_stock!();
    for (name, backend) in BACKENDS {
        let d = private_tempdir::private_tempdir();
        let env: Vec<(&str, &str)> = HS.iter().chain(backend.iter()).copied().collect();
        seed_stock(d.path(), &env);
        let o = audit_stock(d.path(), &fixture_docs(), &env);
        assert_eq!(o.code, 0, "[{name}] {}", o.dump());
        assert_eq!(o.last(), DONE_CLEAN, "[{name}] {}", o.dump());
        assert!(
            audit_lines(&o).iter().any(|l| l.contains("host-bootstrap") && l.contains("docs")),
            "[{name}] the docs tree is listed with class host-bootstrap\n{}",
            o.dump()
        );
    }
}

/// The stock HS256 store (audited clean as a control), then an open host restarted over it writes
/// `path` anonymously, the way a pre-auth deployment would have.
fn seed_stock_then_open_write(dir: &Path, path: &str, body: &[u8]) {
    seed_stock(dir, HS);
    assert_eq!(audit_stock(dir, &fixture_docs(), HS).code, 0, "control: the stock HS256 store audits clean first");
    let be = bootstrap_env(&fixture_docs());
    let h = boot(dir, &refs(&be));
    assert_eq!(h.call(None, "PUT", path, "application/json", body) / 100, 2, "anonymous write {path}");
    h.stop();
}

/// A counted finding that is not a host-bootstrap line, and a done line that is not clean.
fn assert_counted(o: &Out) {
    assert_eq!(o.code, 3, "{}", o.dump());
    assert_ne!(o.last(), DONE_CLEAN, "{}", o.dump());
    let counted = audit_lines(o).into_iter().filter(|l| !l.contains("done (") && !l.contains("host-bootstrap")).count();
    assert!(counted >= 1, "a finding that is not host-bootstrap must remain\n{}", o.dump());
}

fn an_extra_anonymous_docs_object_is_counted() {
    require_js!();
    require_stock!();
    let d = private_tempdir::private_tempdir();
    seed_stock_then_open_write(d.path(), "/act/docs/extra", br#"{"k":"v"}"#);
    assert_counted(&audit_stock(d.path(), &fixture_docs(), HS));
}

fn an_edited_bootstrap_doc_is_counted() {
    require_js!();
    require_stock!();
    let d = private_tempdir::private_tempdir();
    seed_stock_then_open_write(d.path(), "/act/docs/README", br#"{"document":"tampered","title":"x"}"#);
    assert_counted(&audit_stock(d.path(), &fixture_docs(), HS));
}

fn an_unreadable_docs_dir_is_the_fail_safe_case() {
    require_js!();
    require_stock!();
    let d = private_tempdir::private_tempdir();
    seed_stock(d.path(), HS);
    // Control: with the real docs dir the same store audits clean.
    assert_eq!(audit_stock(d.path(), &fixture_docs(), HS).code, 0, "control");
    // A docs bundle that lists nothing: the store's docs objects match no seed.
    let empty = private_tempdir::private_tempdir();
    std::fs::write(empty.path().join("restact-seed.json"), r#"{"restact_seed":1,"entries":[]}"#).unwrap();
    let o = audit_stock(d.path(), empty.path(), HS);
    assert_eq!(o.code, 3, "nothing to match against, so the bootstrap objects are reported: {}", o.dump());
    assert!(
        !o.stdout.contains("host-bootstrap"),
        "no docs object is classed host-bootstrap without a seed for it:\n{}",
        o.dump()
    );
}

// ==== round 2 ===========================================================================================

fn a_stop_does_not_wait_for_the_boot_precedence_count() {
    require_js!();
    // 6000 same-length patterns of one verb name in one bucket, half of them crossing the other half:
    // the count takes a few seconds in a debug build, and the restore before it stays well inside `boot`'s limit.
    let n = 3000;
    let routes: Vec<String> = (0..n).flat_map(|i| [format!("r/a{i}/{{id}}:v"), format!("r/{{id}}/b{i}:v")]).collect();
    let d = private_tempdir::private_tempdir();
    store_with_one_js_verb(d.path());
    fan_out_deployments(d.path(), &routes);
    // The uncancelled count time on this very store: from serving to the `warning:` line.
    let h = boot(d.path(), &[]);
    assert!(h.healthy());
    let t0 = Instant::now();
    while !h.output().contains("same-level pattern pairs") {
        assert!(t0.elapsed() < Duration::from_secs(300), "the count never finished");
        std::thread::sleep(Duration::from_millis(20));
    }
    let count = t0.elapsed().as_secs_f64();
    h.stop();
    assert!(count > 1.0, "the store is too small to tell a stop from a finished count ({count:.2}s)");
    let mut h = boot(d.path(), &[]);
    assert!(h.healthy());
    let t = Instant::now();
    let pid = h.child.id().to_string();
    let _ = Command::new("kill").arg("-TERM").arg(&pid).status();
    let end = Instant::now() + Duration::from_secs(60);
    while h.child.try_wait().unwrap().is_none() {
        assert!(Instant::now() < end, "host did not exit after SIGTERM");
        std::thread::sleep(Duration::from_millis(50));
    }
    let took = t.elapsed().as_secs_f64();
    h.drain_exited();
    eprintln!("stop took {took:.2}s, the count {count:.2}s");
    assert!(took < count / 2.0, "a stop took {took:.1}s; the whole count takes {count:.1}s");
    assert!(!h.output().contains("same-level pattern pairs"), "a cancelled count prints no line:\n{}", h.output());
}

fn governed_creation_without_inheritance_is_refused_as_the_server_refuses_it() {
    let d = private_tempdir::private_tempdir();
    seed_clean(d.path());
    assert_eq!(audit_with(d.path(), &guard_on(INPROC)).code, 0, "control");
    let o = audit_with(d.path(), &guard_on(&[("RESTACT_GOVERNED_CREATION", "1")]));
    assert_eq!(o.code, 2, "{}", o.dump());
    assert!(o.stderr.contains("RESTACT_GOVERNED_CREATION"), "{}", o.dump());
    assert!(o.stdout.is_empty(), "{}", o.dump());
}

/// Real bootstrap records reach the verb comparison only as orphans whose anchors exist without an
/// `$owner` (a store written before owner stamping). Build that store from a stock open one.
fn stock_with_ownerless_anchors(dir: &Path) {
    seed_stock(dir, &[]);
    let guard: Vec<(&str, &str)> = HS.iter().copied().chain([("RESTACT_OBJECT_BINDING", "strict")]).collect();
    let o = audit_stock(dir, &fixture_docs(), &guard);
    let anchors: std::collections::BTreeSet<String> = o
        .stdout
        .lines()
        .filter_map(|l| l.split("the anchor object is absent; remedy: POST /admin/reown on ").nth(1))
        .filter_map(|r| r.split(',').next().map(str::to_string))
        .collect();
    assert!(anchors.len() >= 3, "control: the open store has absent anchors: {}", o.dump());
    let be = bootstrap_env(&fixture_docs());
    let h = boot(dir, &refs(&be));
    for a in &anchors {
        assert_eq!(h.call(None, "PUT", &format!("/act/{a}"), "application/json", b"{}") / 100, 2, "anchor {a}");
    }
    h.stop();
    for e in std::fs::read_dir(dir.join("store").join("state")).unwrap() {
        let p = e.unwrap().path();
        let Ok(mut j) = serde_json::from_slice::<serde_json::Value>(&std::fs::read(&p).unwrap()) else { continue };
        let Some(m) = j.as_object_mut() else { continue };
        if m.get("$owner").is_some_and(|v| v == "anonymous") && m.keys().all(|k| k.starts_with('$')) {
            m.remove("$owner");
            std::fs::write(&p, serde_json::to_vec(&j).unwrap()).unwrap();
        }
    }
}

fn real_bootstrap_verb_records_match_and_a_tampered_one_is_counted() {
    require_js!();
    require_stock!();
    let guard: Vec<(&str, &str)> = HS.iter().copied().chain([("RESTACT_OBJECT_BINDING", "strict")]).collect();
    let d = private_tempdir::private_tempdir();
    stock_with_ownerless_anchors(d.path());
    let o = audit_stock(d.path(), &fixture_docs(), &guard);
    assert_eq!(o.code, 0, "untouched: every bootstrap verb is host-bootstrap\n{}", o.dump());
    assert!(
        o.stdout.contains("orphan definition counters/{id}:increment owner anonymous class host-bootstrap"),
        "{}",
        o.dump()
    );

    let be = bootstrap_env(&fixture_docs());
    let h = boot(d.path(), &refs(&be));
    let src = std::fs::read(manifest().join("../examples/playground/examples/counter.js")).unwrap();
    let q =
        "/act/modules?verb=counters/%7Bid%7D:increment&kind=action&lang=text/javascript&calls=demo:run&runs_as=owner";
    assert_eq!(h.call(None, "POST", q, "text/javascript", &src), 201);
    h.stop();
    let o = audit_stock(d.path(), &fixture_docs(), &guard);
    assert_eq!(o.code, 3, "{}", o.dump());
    assert!(
        o.stdout.lines().any(|l| l.contains("counters/{id}:increment") && !l.contains("host-bootstrap")),
        "{}",
        o.dump()
    );
    assert!(o.stdout.lines().any(|l| l.contains("hello:greet") && l.contains("class host-bootstrap")), "{}", o.dump());
}

// ==== restact#677 R1/R2: the seed variable and the `counters` claim =====================================

/// A stock HS256 store (examples on) in which alice has written `counters/alice1` beneath the
/// anonymous `counters` backing object that bootstrap created. With `tamper`, an open host restarted
/// over it then adds an attribute to `counters`, so it no longer matches what bootstrap writes.
fn seed_counters_claim(dir: &Path, tamper: bool) {
    seed_counters_claim_with(dir, &[], |h| {
        if tamper {
            assert_eq!(
                h.call(None, "PUT", "/act/counters", "application/json", br#"{"extra":"attr"}"#) / 100,
                2,
                "tamper"
            );
        }
    });
}

/// `seed_counters_claim` with alice also writing each of `deeper` (paths below `counters`), and `open`
/// run against an open host restarted over the store afterwards.
fn seed_counters_claim_with(dir: &Path, deeper: &[&str], open: impl Fn(&Host)) {
    seed_stock(dir, HS);
    let be = bootstrap_env(&fixture_docs());
    let mut env = refs(&be);
    env.extend_from_slice(HS);
    let h = boot(dir, &env);
    let alice = mint("alice");
    assert_eq!(h.put(Some(&alice), "/act/counters/alice1") / 100, 2, "alice writes below the anonymous counters");
    for p in deeper {
        assert_eq!(h.put(Some(&alice), p) / 100, 2, "alice writes {p}");
    }
    h.stop();
    let h = boot(dir, &refs(&be));
    open(&h);
    h.stop();
}

/// The audit with the stock seed env but `RESTACT_SEED_DIRS` removed (the audit then recognises no seed, ADR-0193 D9).
fn audit_switch_off(dir: &Path) -> Out {
    let be: Vec<(String, String)> =
        bootstrap_env(&fixture_docs()).into_iter().filter(|(k, _)| k != "RESTACT_SEED_DIRS").collect();
    let mut env = refs(&be);
    env.extend_from_slice(HS);
    audit(dir, &env)
}

/// The finding lines that name the claimed ancestor `counters` (not a descendant or a verb route).
fn counters_claim_lines(o: &Out) -> Vec<&str> {
    audit_lines(o)
        .into_iter()
        .filter(|l| {
            !l.contains("done (")
                && !l.contains("counters/{id}")
                && !l.contains("counters-py")
                && l.contains("counters")
        })
        .collect()
}

fn with_no_seed_dirs_an_anonymous_counters_with_a_descendant_is_a_counted_claim() {
    require_js!();
    require_stock!();
    let d = private_tempdir::private_tempdir();
    seed_counters_claim(d.path(), false);
    // Control: with the seed dirs set, the same store is clean (R2), so the exit below is the variable.
    assert_eq!(audit_stock(d.path(), &fixture_docs(), HS).code, 0, "control: seed dirs set, the claim is bootstrap's");
    let o = audit_switch_off(d.path());
    assert_eq!(o.code, 3, "the seed would not have written counters: {}", o.dump());
    assert_ne!(o.last(), DONE_CLEAN, "{}", o.dump());
    let claim = counters_claim_lines(&o);
    assert!(!claim.is_empty(), "a finding names counters\n{}", o.dump());
    assert!(
        claim.iter().all(|l| !l.contains("host-bootstrap")),
        "no class host-bootstrap with the no seed dirs\n{}",
        o.dump()
    );
    assert!(
        !o.stdout.contains("host-bootstrap"),
        "nothing is classed host-bootstrap with the no seed dirs\n{}",
        o.dump()
    );
}

fn with_seed_dirs_an_exact_counters_claim_is_listed_host_bootstrap_not_counted() {
    require_js!();
    require_stock!();
    let d = private_tempdir::private_tempdir();
    seed_counters_claim(d.path(), false);
    let o = audit_stock(d.path(), &fixture_docs(), HS);
    assert_eq!(o.code, 0, "the claim is not counted: {}", o.dump());
    assert_eq!(o.last(), DONE_CLEAN, "{}", o.dump());
    let claim = counters_claim_lines(&o);
    assert!(
        claim.iter().any(|l| l.contains("host-bootstrap") && l.contains("claim")),
        "the claim is listed with class host-bootstrap, naming counters\n{}",
        o.dump()
    );
    assert!(
        claim.iter().all(|l| !l.contains("written by this host's bootstrap")
            && l.contains("instances under the bootstrap object counters")),
        "an instance claim is not worded as bootstrap's own write\n{}",
        o.dump()
    );
}

fn with_seed_dirs_a_tampered_counters_claim_is_counted() {
    require_js!();
    require_stock!();
    let d = private_tempdir::private_tempdir();
    seed_counters_claim(d.path(), true);
    let o = audit_stock(d.path(), &fixture_docs(), HS);
    assert_eq!(o.code, 3, "counters carries an attribute bootstrap does not write: {}", o.dump());
    assert_ne!(o.last(), DONE_CLEAN, "{}", o.dump());
    let claim = counters_claim_lines(&o);
    assert!(!claim.is_empty(), "a finding names counters\n{}", o.dump());
    assert!(
        claim.iter().any(|l| !l.contains("host-bootstrap")),
        "the tampered claim is not host-bootstrap\n{}",
        o.dump()
    );
}

fn with_seed_dirs_a_deeper_descendant_under_counters_is_counted_and_named() {
    require_js!();
    require_stock!();
    let d = private_tempdir::private_tempdir();
    seed_counters_claim_with(d.path(), &["/act/counters/alice1/x"], |_| {});
    let o = audit_stock(d.path(), &fixture_docs(), HS);
    assert_eq!(o.code, 3, "a descendant below counters/<id> is not an instance of the binding: {}", o.dump());
    let claim = counters_claim_lines(&o);
    assert!(
        claim.iter().any(|l| !l.contains("host-bootstrap")),
        "the counters line is not host-bootstrap\n{}",
        o.dump()
    );
    assert!(
        claim.iter().any(|l| l.contains("differs") && l.contains("counters/alice1/x")),
        "names the deeper object\n{}",
        o.dump()
    );
}

fn with_seed_dirs_a_policy_on_counters_makes_the_claim_counted() {
    require_js!();
    require_stock!();
    let d = private_tempdir::private_tempdir();
    seed_counters_claim_with(d.path(), &[], |h| {
        assert_eq!(
            h.call(None, "PUT", "/act/counters", "application/json", br#"{"$policy":{"read":["owner"]}}"#) / 100,
            2,
            "policy"
        );
    });
    let o = audit_stock(d.path(), &fixture_docs(), HS);
    assert_eq!(o.code, 3, "counters carries a policy bootstrap does not write: {}", o.dump());
    assert!(counters_claim_lines(&o).iter().any(|l| !l.contains("host-bootstrap")), "{}", o.dump());
}

fn with_seed_dirs_a_redeployed_counters_verb_makes_the_claim_counted() {
    require_js!();
    require_stock!();
    let d = private_tempdir::private_tempdir();
    seed_counters_claim_with(d.path(), &[], |h| {
        assert_eq!(h.deploy(None, "counters/{id}:increment") / 100, 2, "redeploy with other code");
    });
    let o = audit_stock(d.path(), &fixture_docs(), HS);
    assert_eq!(o.code, 3, "the bound verb no longer matches bootstrap: {}", o.dump());
    assert!(counters_claim_lines(&o).iter().any(|l| !l.contains("host-bootstrap")), "{}", o.dump());
}

#[test]
fn audit_ancestry_392_batch_01() {
    batch!(
        clean_store_exits_zero_with_the_done_line_and_opens_no_listener,
        seeded_claim_after_exits_three_and_names_the_ancestor_class_counts_and_remedy,
        seeded_claim_before_is_classed_before,
        a_claimed_ancestor_that_hosts_a_verb_says_so,
    );
}

#[test]
fn audit_ancestry_392_batch_02() {
    batch!(
        an_operator_matched_owner_is_marked_exempt,
        orphan_definitions_exit_three_and_are_counted,
        an_orphan_whose_blob_is_missing_is_still_listed,
        a_crossed_same_level_pair_exits_three_in_either_deploy_order_and_names_all_three_winners,
    );
}

#[test]
fn audit_ancestry_392_batch_03() {
    batch!(
        an_uncrossed_pair_is_no_precedence_change,
        a_serving_host_prints_the_one_boot_line_only_when_pairs_differ,
        a_half_restored_store_is_exit_one_and_names_the_directory,
        a_directory_that_is_not_a_store_root_is_exit_two_with_nothing_on_stdout,
    );
}

#[test]
fn audit_ancestry_392_batch_04() {
    batch!(
        usage_errors_are_exit_two_with_nothing_on_stdout,
        the_audit_writes_nothing_to_the_store_even_with_findings,
        the_audit_runs_beside_a_live_server_and_leaves_it_serving,
        guard_on_by_authentication_alone_counts_claims_but_not_orphans,
    );
}

#[test]
fn audit_ancestry_392_batch_05() {
    batch!(
        guard_off_without_auth_lists_and_counts_no_claim_or_orphan_and_says_so,
        precedence_changes_are_listed_and_counted_with_the_guard_off_or_on,
        guard_on_by_inheritance_under_implicit_binding_counts_claims_but_not_orphans,
        guard_on_by_strict_binding_prints_no_note,
    );
}

#[test]
fn audit_ancestry_392_batch_06() {
    batch!(
        the_removed_auto_create_binding_is_refused_as_the_server_refuses_it,
        without_auth_admin_reown_exempts_nobody_and_is_refused_as_the_server_refuses_it,
        a_stock_open_host_store_audits_clean_on_both_backends,
        a_store_without_the_page_token_key_audits_like_any_other,
    );
}

#[test]
fn audit_ancestry_392_batch_07() {
    batch!(
        an_offline_checkpoint_snapshot_audits_and_carries_no_key,
        the_audit_takes_no_cross_process_lock_whatever_isolation_env_it_inherits,
        the_audit_creates_neither_blobs_nor_state_on_a_stamped_root_missing_them,
        the_audit_leaves_an_interrupted_reset_for_the_server,
        thousands_of_crossed_patterns_do_not_hold_up_serving,
    );
}

#[test]
fn audit_ancestry_392_batch_08() {
    batch!(
        host_authored_text_is_not_escaped_and_stored_route_values_are,
        a_stock_hs256_host_audits_clean_and_lists_its_bootstrap_as_host_bootstrap,
        an_extra_anonymous_docs_object_is_counted,
        an_edited_bootstrap_doc_is_counted,
    );
}

#[test]
fn audit_ancestry_392_batch_09() {
    batch!(
        an_unreadable_docs_dir_is_the_fail_safe_case,
        a_stop_does_not_wait_for_the_boot_precedence_count,
        governed_creation_without_inheritance_is_refused_as_the_server_refuses_it,
        real_bootstrap_verb_records_match_and_a_tampered_one_is_counted,
    );
}

#[test]
fn audit_ancestry_392_batch_10() {
    batch!(
        with_no_seed_dirs_an_anonymous_counters_with_a_descendant_is_a_counted_claim,
        with_seed_dirs_an_exact_counters_claim_is_listed_host_bootstrap_not_counted,
        with_seed_dirs_a_tampered_counters_claim_is_counted,
        with_seed_dirs_a_deeper_descendant_under_counters_is_counted_and_named,
    );
}

#[test]
fn audit_ancestry_392_batch_11() {
    batch!(
        with_seed_dirs_a_policy_on_counters_makes_the_claim_counted,
        with_seed_dirs_a_redeployed_counters_verb_makes_the_claim_counted,
    );
}
