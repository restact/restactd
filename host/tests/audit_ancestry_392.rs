//! restact#392 / ADR-0118 D11 / ADR-0124: `restactd audit ancestry`. Black-box: every case runs the
//! real `restactd` binary, as the one-shot command or (to seed a store) as a host.
//!
//! How a finding is seeded. The guard (ADR-0118 D1) refuses to create an ancestor above another
//! principal's object, so a claim can only be written by a host that predates the guard or runs
//! with it off. The guard is on exactly when authentication is configured and either a coupled
//! binding mode or `RESTACT_POLICY_INHERITANCE` is on (D2), so these tests boot a real host with
//! HS256 auth and `RESTACT_OBJECT_BINDING=implicit` (inheritance unset): the guard is off, bob
//! writes a descendant, alice writes the ancestor above it, and the store is the one an upgrade
//! from a pre-guard host would leave. Orphans seed the same way (implicit binding lets bob deploy
//! a verb on alice's object, or on an absent one). Precedence flips seed on an open host: two
//! same-level patterns, `px/{id}:v` and `{id}/leaf:v`, deployed in both orders.
//!
//! Every refusal case first runs a passing control (`audit ancestry` on a clean store exits 0), so
//! a refusal here is a refusal of the input and not of an unknown subcommand (which also exits 2),
//! and the refusal text must name the directory, which clap's usage error does not.
//!
//! The cases that deploy verbs need the JS runner (`RESTACT_REQUIRE_JS=1` turns a missing one into
//! a failure). Run: `cargo test -p restactd --test audit_ancestry_392`. PostgreSQL: the host/tests
//! tree has no database harness (the PG legs are `scripts/postgres-test.sh`), so there is no PG
//! cell here.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic, dead_code)]

#[path = "common/private_tempdir.rs"]
mod private_tempdir;
#[path = "../src/require_artifact.rs"]
mod require_artifact;

use std::collections::BTreeMap;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const SECRET: &str = "audit-392-test-secret-0123456789abcdef-xyz";
const PROCESS: &[(&str, &str)] = &[("RESTACT_ISOLATION", "process")];
const INPROC: &[(&str, &str)] = &[];
const BACKENDS: [(&str, &[(&str, &str)]); 2] = [("in-process", INPROC), ("process", PROCESS)];
/// Auth on, binding implicit, inheritance unset: the ancestor-creation guard is off (ADR-0118 D2).
const GUARD_OFF: &[(&str, &str)] = &[("RESTACT_JWT_SECRET", SECRET), ("RESTACT_OBJECT_BINDING", "implicit")];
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
        self.lines().into_iter().find(|l| l.starts_with("ancestry-audit:") && !l.contains("done (") && l.contains(needle))
    }
}

/// Run `restactd <args>`. Every variable the audit reads is cleared first.
fn run(args: &[&str], dir: Option<&Path>, env: &[(&str, &str)]) -> Out {
    let mut c = audit_cmd(args, dir, env);
    let mut child = c.spawn().expect("spawn restactd");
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
    let mut c = Command::new(env!("CARGO_BIN_EXE_restactd"));
    c.args(args)
        .env_remove("RESTACT_DATA_DIR")
        .env_remove("RESTACT_DATABASE_URL")
        .env_remove("RESTACT_ISOLATION")
        .env_remove("RESTACT_JWT_SECRET")
        .env_remove("RESTACT_OBJECT_BINDING")
        .env_remove("RESTACT_POLICY_INHERITANCE")
        .env_remove("RESTACT_ADMIN_REOWN")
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

fn mint(sub: &str) -> String {
    let o = run(&["token", "mint", "--sub", sub, "--ttl", "10m"], None, &[("RESTACT_JWT_SECRET", SECRET)]);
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
    base: String,
    stdout: Log,
    stderr: Log,
}

fn agent() -> ureq::Agent {
    ureq::Agent::config_builder().timeout_global(Some(Duration::from_secs(60))).http_status_as_error(false).build().into()
}

impl Host {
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
    /// Deploy a JS verb; `verb` is URL-encoded here (`{id}` needs it).
    fn deploy(&self, token: Option<&str>, verb: &str) -> u16 {
        let v = verb.replace('{', "%7B").replace('}', "%7D");
        let q = format!("/v1/modules?verb={v}&kind=action&lang=text/javascript&wall_ms=30000");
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
            return Host { child, base, stdout, stderr };
        }
        if let Some(st) = child.try_wait().unwrap() {
            std::thread::sleep(Duration::from_millis(100));
            panic!("host exited ({:?}) instead of booting:\n{}", st.code(), text(&stderr));
        }
        assert!(Instant::now() < deadline, "restactd neither booted nor exited in 90s");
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
    let env: Vec<(&str, &str)> = GUARD_OFF.iter().chain(backend.iter()).copied().collect();
    let h = boot(dir, &env);
    let (alice, bob, carol) = (mint("alice"), mint("bob"), mint("carol"));
    for p in ["/v1/area/x/leaf", "/v1/area/x/other"] {
        assert_eq!(h.put(Some(&bob), p) / 100, 2, "bob writes {p}");
    }
    assert_eq!(h.put(Some(&carol), "/v1/area/x/deep/c") / 100, 2, "carol writes below area/x");
    sleep_past_a_second();
    assert_eq!(h.put(Some(&alice), "/v1/area/x") / 100, 2, "alice writes the ancestor (the guard is off)");
    assert_eq!(h.put(Some(&alice), "/v1/solo") / 100, 2);
    assert_eq!(h.put(Some(&alice), "/v1/solo/a") / 100, 2, "alice below her own object is no claim");
    if with_verb {
        assert_eq!(h.deploy(Some(&alice), "area/x:hello"), 201, "alice binds a verb to the claimed ancestor");
    }
    h.stop();
}

/// The mirror: the ancestor exists first, bob writes below it afterwards (class `before`).
fn seed_claim_before(dir: &Path) {
    let h = boot(dir, GUARD_OFF);
    let (alice, bob) = (mint("alice"), mint("bob"));
    assert_eq!(h.put(Some(&alice), "/v1/early/x") / 100, 2);
    sleep_past_a_second();
    assert_eq!(h.put(Some(&bob), "/v1/early/x/leaf") / 100, 2);
    h.stop();
}

/// Two orphan definitions and one sound one: `ghost:hello` (anchor object absent), `held:evil` (bob's
/// verb on alice's object) and `mine:hello` (alice's verb on alice's object). Needs the JS runner.
fn seed_orphans(dir: &Path, backend: &[(&str, &str)]) {
    let env: Vec<(&str, &str)> = GUARD_OFF.iter().chain(backend.iter()).copied().collect();
    let h = boot(dir, &env);
    let (alice, bob) = (mint("alice"), mint("bob"));
    assert_eq!(h.put(Some(&alice), "/v1/held") / 100, 2);
    assert_eq!(h.put(Some(&alice), "/v1/mine") / 100, 2);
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
    assert_eq!(h.put(None, "/v1/px") / 100, 2);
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
        assert_eq!(h.put(None, &format!("/v1/{o}")) / 100, 2);
    }
    for v in ["px/{id}:v", "qx/{id}:v"] {
        assert_eq!(h.deploy(None, v), 201, "deploy {v}");
    }
    h.stop();
}

/// A clean store with several principals' objects and no ancestor above a foreign object.
fn seed_clean(dir: &Path) {
    let h = boot(dir, GUARD_OFF);
    let (alice, bob) = (mint("alice"), mint("bob"));
    for (t, p) in [(&alice, "/v1/a1"), (&alice, "/v1/a1/b"), (&bob, "/v1/b1"), (&bob, "/v1/b2/leaf")] {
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

fn tokens(line: &str) -> Vec<String> {
    line.split(|c: char| !c.is_alphanumeric() && c != '/' && c != '-' && c != '_').filter(|s| !s.is_empty()).map(String::from).collect()
}

// ---- 1. a clean store ---------------------------------------------------------------------------

#[test]
fn clean_store_exits_zero_with_the_done_line_and_opens_no_listener() {
    for (name, backend) in BACKENDS {
        let d = private_tempdir::private_tempdir();
        seed_clean(d.path());
        let mut env: Vec<(&str, &str)> = backend.to_vec();
        env.push(("RESTACT_BIND", "127.0.0.1:9318"));
        let mut child = audit_cmd(&["audit", "ancestry"], Some(d.path()), &env).spawn().expect("spawn");
        let mut served = false;
        let end = Instant::now() + Duration::from_secs(60);
        let status = loop {
            if std::net::TcpStream::connect_timeout(&"127.0.0.1:9318".parse().unwrap(), Duration::from_millis(50)).is_ok() {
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
        assert_eq!(so.lines().filter(|l| !l.trim().is_empty()).last().unwrap_or(""), DONE_CLEAN, "[{name}] stdout: {so:?}");
        assert!(!served, "[{name}] the audit opened a listener on RESTACT_BIND");
        assert!(std::net::TcpStream::connect("127.0.0.1:9318").is_err(), "[{name}] a listener is up after the audit");
    }
}

// ---- 2. a seeded claim --------------------------------------------------------------------------

#[test]
fn seeded_claim_after_exits_three_and_names_the_ancestor_class_counts_and_remedy() {
    for (name, backend) in BACKENDS {
        let d = private_tempdir::private_tempdir();
        seed_claim_after(d.path(), backend, false);
        let o = audit(d.path(), backend);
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

#[test]
fn seeded_claim_before_is_classed_before() {
    let d = private_tempdir::private_tempdir();
    seed_claim_before(d.path());
    let o = audit(d.path(), INPROC);
    assert_eq!(o.code, 3, "{}", o.dump());
    let f = o.finding("early/x").unwrap_or_else(|| panic!("no finding line names early/x\n{}", o.dump()));
    let t = tokens(f);
    assert!(t.iter().any(|w| w == "before"), "the ancestor was created first, so the class is `before`: {f}");
    assert!(!t.iter().any(|w| w == "after" || w == "unknown"), "one class only: {f}");
}

#[test]
fn a_claimed_ancestor_that_hosts_a_verb_says_so() {
    require_js!();
    let d = private_tempdir::private_tempdir();
    seed_claim_after(d.path(), INPROC, true);
    let o = audit(d.path(), INPROC);
    assert_eq!(o.code, 3, "{}", o.dump());
    let f = o.finding("area/x").unwrap_or_else(|| panic!("no finding line names area/x\n{}", o.dump()));
    assert!(f.to_lowercase().contains("verb"), "the line says what the ancestor hosts (a bound verb): {f}");
    // The verb hangs off a claimed ancestor, so it is no orphan: its anchor exists and is its owner's.
    assert_eq!(o.last(), "ancestry-audit: done (1 claimed ancestors, 0 precedence changes, 0 orphan definitions)", "{}", o.dump());
}

#[test]
fn an_operator_matched_owner_is_marked_exempt() {
    let d = private_tempdir::private_tempdir();
    seed_claim_after(d.path(), INPROC, false);
    let plain = audit(d.path(), INPROC);
    assert_eq!(plain.code, 3, "control: {}", plain.dump());
    assert!(!plain.finding("area/x").expect("control finding").contains("exempt"), "control: {}", plain.dump());
    let o = audit(d.path(), &[("RESTACT_ADMIN_REOWN", "sub:alice")]);
    let f = o.finding("area/x").unwrap_or_else(|| panic!("no finding line names area/x\n{}", o.dump()));
    assert!(f.contains("exempt"), "alice is a RESTACT_ADMIN_REOWN subject, so her ancestor is marked exempt: {f}");
    // Another owner stays unmarked: naming alice exempts nobody else.
    let o2 = audit(d.path(), &[("RESTACT_ADMIN_REOWN", "sub:bob")]);
    let f2 = o2.finding("area/x").unwrap_or_else(|| panic!("no finding line names area/x\n{}", o2.dump()));
    assert!(!f2.contains("exempt"), "bob is the operator, alice owns the ancestor: {f2}");
}

// ---- 3. orphan definitions ----------------------------------------------------------------------

#[test]
fn orphan_definitions_exit_three_and_are_counted() {
    require_js!();
    for (name, backend) in BACKENDS {
        let d = private_tempdir::private_tempdir();
        seed_orphans(d.path(), backend);
        let o = audit(d.path(), backend);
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

// ---- 4. precedence flips ------------------------------------------------------------------------

#[test]
fn a_crossed_same_level_pair_exits_three_in_either_deploy_order_and_names_all_three_winners() {
    require_js!();
    for literal_first in [true, false] {
        let d = private_tempdir::private_tempdir();
        seed_crossed_pair(d.path(), literal_first);
        let o = audit(d.path(), INPROC);
        assert_eq!(o.code, 3, "[literal first: {literal_first}] {}", o.dump());
        let f = o
            .finding("deploy-order")
            .unwrap_or_else(|| panic!("[literal first: {literal_first}] no finding line names the deploy-order winner\n{}", o.dump()));
        assert!(f.contains("route-order"), "{f}");
        assert!(f.contains("D8"), "{f}");
        assert!(f.contains("px/{id}") && f.contains("{id}/leaf"), "the line names both patterns: {f}");
        assert_eq!(o.last(), "ancestry-audit: done (0 claimed ancestors, 1 precedence changes, 0 orphan definitions)", "{}", o.dump());
    }
}

#[test]
fn an_uncrossed_pair_is_no_precedence_change() {
    require_js!();
    let d = private_tempdir::private_tempdir();
    seed_uncrossed(d.path());
    let o = audit(d.path(), INPROC);
    assert_eq!(o.code, 0, "{}", o.dump());
    assert_eq!(o.last(), DONE_CLEAN, "{}", o.dump());
}

const BOOT_LINE: &str = "1 same-level pattern pairs resolve differently since ADR-0118; run restactd audit ancestry to list them";

#[test]
fn a_serving_host_prints_the_one_boot_line_only_when_pairs_differ() {
    require_js!();
    let flip = private_tempdir::private_tempdir();
    seed_crossed_pair(flip.path(), true);
    let h = boot(flip.path(), &[]);
    assert!(h.healthy());
    let out = h.output();
    assert_eq!(out.lines().filter(|l| l.contains("same-level pattern pairs")).count(), 1, "one boot line:\n{out}");
    assert!(out.lines().any(|l| l.trim_end() == BOOT_LINE || l.contains(BOOT_LINE)), "the boot line:\n{out}");
    h.stop();

    let clean = private_tempdir::private_tempdir();
    seed_uncrossed(clean.path());
    let h = boot(clean.path(), &[]);
    assert!(h.healthy());
    let out = h.output();
    assert!(!out.contains("same-level pattern pairs"), "no boot line on a clean store:\n{out}");
    assert!(!out.contains("restactd audit ancestry"), "no hint on a clean store:\n{out}");
    h.stop();
}

// ---- 5. exit 1 and exit 2 -----------------------------------------------------------------------

#[test]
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

#[test]
fn a_directory_that_is_not_a_store_root_is_exit_two_with_nothing_on_stdout() {
    let ok = private_tempdir::private_tempdir();
    seed_clean(ok.path());
    assert_eq!(audit(ok.path(), INPROC).code, 0, "control: the store audits clean");

    let parent = private_tempdir::private_tempdir();
    let missing = parent.path().join("no-such-dir");
    let empty = parent.path().join("empty");
    std::fs::create_dir(&empty).unwrap();
    let nofmt = parent.path().join("no-format");
    std::fs::create_dir(&nofmt).unwrap();
    std::fs::write(nofmt.join("objects.json"), "{}").unwrap();
    let foreign = parent.path().join("foreign-format");
    std::fs::create_dir(&foreign).unwrap();
    std::fs::write(foreign.join("format.json"), r#"{"format":"restact-fsstore/999","createdAt":1}"#).unwrap();

    for (what, dir) in [("missing", &missing), ("empty", &empty), ("no format.json", &nofmt), ("unknown format", &foreign)] {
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
            assert!(!dir.join("format.json").exists(), "[{what}] the audit stamped a format.json");
        }
    }
}

#[test]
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

#[test]
fn the_audit_writes_nothing_to_the_store_even_with_findings() {
    require_js!();
    for (name, backend) in BACKENDS {
        let d = private_tempdir::private_tempdir();
        seed_claim_after(d.path(), backend, false);
        // Add orphans to the same store so every finding class is present.
        {
            let env: Vec<(&str, &str)> = GUARD_OFF.iter().chain(backend.iter()).copied().collect();
            let h = boot(d.path(), &env);
            assert_eq!(h.deploy(Some(&mint("alice")), "ghost:hello"), 201);
            h.stop();
        }
        let before = tree(d.path());
        let o = audit(d.path(), backend);
        assert_eq!(o.code, 3, "[{name}] control: the run had findings\n{}", o.dump());
        assert_eq!(before, tree(d.path()), "[{name}] the store tree (objects, indexes, locks) changed under an audit");
    }
}

#[test]
fn the_audit_runs_beside_a_live_server_and_leaves_it_serving() {
    let d = private_tempdir::private_tempdir();
    seed_claim_after(d.path(), INPROC, false);
    let h = boot(d.path(), GUARD_OFF);
    assert!(h.healthy());
    let lock_before = tree(&d.path().join("locks"));
    assert!(!lock_before.is_empty(), "control: the live host holds a lock file");
    let o = audit(d.path(), INPROC);
    assert_eq!(o.code, 3, "the audit does not need the data-dir lock\n{}", o.dump());
    assert!(o.finding("area/x").is_some(), "{}", o.dump());
    assert_eq!(lock_before, tree(&d.path().join("locks")), "the audit rewrote the lock");
    assert!(h.healthy(), "the host stopped answering:\n{}", h.output());
    assert_eq!(h.put(Some(&mint("alice")), "/v1/after-audit") / 100, 2, "the host still takes writes");
    // And a clean audit beside a live server exits 0.
    let c = private_tempdir::private_tempdir();
    seed_clean(c.path());
    let h2 = boot(c.path(), GUARD_OFF);
    let o = audit(c.path(), INPROC);
    assert_eq!(o.code, 0, "{}", o.dump());
    assert_eq!(o.last(), DONE_CLEAN, "{}", o.dump());
    assert!(h2.healthy());
    h2.stop();
    h.stop();
}
