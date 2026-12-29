//! Startup seeding on PostgreSQL (restactd#2000, ADR-0193 D11): two nodes booting the same bundle at
//! once converge on one record per entry, and a seed racing a tenant's deploy of the same route ends
//! with exactly one owner, the same on both nodes.
//!
//! The database comes from `RESTACT_DATABASE_URL` in the test process's environment (CI's postgres
//! job sets it); without it the cases skip, and `RESTACT_TEST_REQUIRE_PG=1` turns the skip into a failure.
//! Names carry a per-run suffix so a shared database needs no cleanup.
//! Needs the JS runner. Run: `cargo test -p restactd --features postgres --test admin_durable -- seed_dirs_pg::`.

#![cfg(feature = "postgres")]
use crate::kill_on_drop::{KillOnDrop, SpawnOwned};
use crate::private_tempdir;
use crate::require_artifact;
use crate::shared_compile_cache;

use serde_json::{json, Value};
use std::io::Read;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const SECRET: &str = "seed-dirs-pg-test-secret-0123456789abcdef-xyz";
const SEED_JS: &str = r#"function invoke(i){ return "from-the-seed"; }"#;
const TENANT_JS: &str = r#"function invoke(i){ return "from-the-tenant"; }"#;

type Log = Arc<Mutex<Vec<u8>>>;

fn js_runner() -> Option<PathBuf> {
    let rel = "examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm";
    let m = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    [
        std::env::var("RESTACT_JS_RUNNER_WASM").ok().map(PathBuf::from),
        Some(m.join("..").join(rel)),
        Some(m.join("../../../..").join(rel)),
    ]
    .into_iter()
    .flatten()
    .find(|p| p.exists())
}

pub(super) fn database() -> Option<String> {
    match std::env::var("RESTACT_DATABASE_URL") {
        Ok(u) if !u.is_empty() => Some(u),
        _ => {
            assert!(
                std::env::var("RESTACT_TEST_REQUIRE_PG").is_err(),
                "RESTACT_TEST_REQUIRE_PG is set but RESTACT_DATABASE_URL is not"
            );
            eprintln!("(skip) RESTACT_DATABASE_URL is not set");
            None
        }
    }
}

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

fn text(l: &Log) -> String {
    String::from_utf8_lossy(&l.lock().unwrap()).into_owned()
}

pub(super) struct Node {
    child: KillOnDrop,
    stdout: Log,
    stderr: Log,
    pub(super) base: Option<String>,
}

impl Node {
    fn spawn(url: &str, dirs: Option<&str>) -> Node {
        Node::spawn_with(url, dirs, &[])
    }

    pub(super) fn spawn_with(url: &str, dirs: Option<&str>, env: &[(&str, &str)]) -> Node {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_restactd"));
        for k in [
            "RESTACT_ISOLATION",
            "RESTACT_OBJECT_BINDING",
            "RESTACT_EXAMPLES",
            "RESTACT_DATA_DIR",
            "RESTACT_SEED_DIRS",
            "RESTACT_DEMO_WASM",
            "RESTACT_DOCS_DIR",
        ] {
            cmd.env_remove(k);
        }
        cmd.env("RESTACT_BIND", "127.0.0.1:0")
            .env("RESTACT_DATABASE_URL", url)
            .env("RESTACT_JWT_SECRET", SECRET)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .envs(env.iter().copied());
        if let Some(p) = js_runner() {
            cmd.env("RESTACT_JS_RUNNER_WASM", p);
        }
        if let Some(d) = dirs {
            cmd.env("RESTACT_SEED_DIRS", d);
        }
        // Only a cold cache holds the lock: then this node boots before the next spawns, since two nodes of
        // one test cannot both wait on it. A warm cache leaves the spawns concurrent.
        let warm = shared_compile_cache::first_compile_lock(&cmd, &shared_compile_cache::env_runners(&cmd));
        let cold = warm.holds_lock();
        let mut child = cmd.spawn_owned().expect("spawn restactd");
        let stdout = reader(child.stdout.take().unwrap());
        let stderr = reader(child.stderr.take().unwrap());
        let mut node = Node { child, stdout, stderr, base: None };
        if cold {
            node.wait_up();
            warm.warmed(&text(&node.stdout));
        }
        node
    }

    /// Wait for the boot line; panics with the node's output if it exits first.
    pub(super) fn wait_up(&mut self) {
        let deadline = Instant::now() + Duration::from_secs(120);
        loop {
            if let Some(line) = text(&self.stdout).lines().find(|l| l.starts_with("REST:ACT host on http://")) {
                let port: u16 = line.rsplit(':').next().unwrap().parse().unwrap();
                self.base = Some(format!("http://127.0.0.1:{port}"));
                return;
            }
            if let Some(st) = self.child.try_wait().unwrap() {
                std::thread::sleep(Duration::from_millis(150));
                panic!(
                    "a node exited ({:?}) instead of booting:\n{}\n{}",
                    st.code(),
                    text(&self.stdout),
                    text(&self.stderr)
                );
            }
            assert!(
                Instant::now() < deadline,
                "a node neither booted nor exited:\n{}\n{}",
                text(&self.stdout),
                text(&self.stderr)
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn req(&self, method: &str, path: &str, token: Option<&str>, ctype: &str, body: &[u8]) -> (u16, String) {
        let agent: ureq::Agent = ureq::Agent::config_builder()
            .timeout_global(Some(Duration::from_secs(60)))
            .http_status_as_error(false)
            .build()
            .into();
        let mut b = ureq::http::Request::builder()
            .method(method)
            .uri(format!("{}{path}", self.base.as_ref().unwrap()))
            .header("Content-Type", ctype);
        if let Some(t) = token {
            b = b.header("Authorization", format!("Bearer {t}"));
        }
        let r = agent.run(b.body(body).unwrap()).expect("request");
        (r.status().as_u16(), r.into_body().read_to_string().unwrap_or_default())
    }

    fn owner(&self, route: &str) -> String {
        self.owner_as(route, None)
    }

    /// History is a write-gated plane, so a tenant-owned route is read with the owner's token.
    fn owner_as(&self, route: &str, token: Option<&str>) -> String {
        let (c, b) = self.req("GET", &format!("/act/{route}/history"), token, "application/json", b"");
        assert_eq!(c, 200, "history of {route}: {b}");
        serde_json::from_str::<Value>(&b).unwrap()["owner"].as_str().unwrap_or("").to_string()
    }
}

impl Drop for Node {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        if std::thread::panicking() {
            eprintln!("--- node output ---\n{}\n{}", text(&self.stdout), text(&self.stderr));
        }
    }
}

pub(super) fn mint(sub: &str) -> String {
    // no-first-compile-lock: an offline subcommand, which boots no runner.
    let o = Command::new(env!("CARGO_BIN_EXE_restactd"))
        .args(["token", "mint", "--sub", sub, "--ttl", "10m"])
        .env("RESTACT_JWT_SECRET", SECRET)
        .output()
        .expect("token mint");
    assert!(o.status.success(), "token mint failed");
    String::from_utf8_lossy(&o.stdout).trim().to_string()
}

fn bundle(entries: Vec<Value>) -> tempfile::TempDir {
    let d = private_tempdir::private_tempdir();
    std::fs::write(d.path().join("restact-seed.json"), json!({ "restact_seed": 1, "entries": entries }).to_string())
        .unwrap();
    std::fs::write(d.path().join("seed.js"), SEED_JS).unwrap();
    d
}

pub(super) fn suffix() -> String {
    format!(
        "{}x{}",
        std::process::id(),
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos() % 1_000_000_000
    )
}

fn two_nodes_booting_the_same_bundle_at_once_converge() {
    let Some(url) = database() else { return };
    if js_runner().is_none() {
        require_artifact::missing(require_artifact::Artifact::Js, "js_runner.wasm");
        return;
    }
    let s = suffix();
    let (verb, obj) = (format!("sdpg{s}:go"), format!("sdpgo{s}/o"));
    let b =
        bundle(vec![json!({ "verb": verb, "module": "seed.js" }), json!({ "object": obj, "members": { "k": "v" } })]);
    let dirs = b.path().to_str().unwrap().to_string();
    // Warm the runner cache first (a no-op spawn when it is warm), so the two seeded boots below start together.
    drop(Node::spawn(&url, None));
    let (mut n1, mut n2) = (Node::spawn(&url, Some(&dirs)), Node::spawn(&url, Some(&dirs)));
    n1.wait_up();
    n2.wait_up();
    for (i, n) in [&n1, &n2].into_iter().enumerate() {
        assert_eq!(n.owner(&verb), "anonymous", "node {} sees one anonymous owner", i + 1);
        let (c, body) = n.req("GET", &format!("/act/{obj}"), None, "application/json", b"");
        assert_eq!(c, 200, "node {} serves the seeded object: {body}", i + 1);
        let (c, out) = n.req("POST", &format!("/act/{verb}"), None, "application/json", b"{}");
        assert_eq!(c, 200, "node {} runs the seeded verb: {out}", i + 1);
        assert!(out.contains("from-the-seed"), "{out}");
    }
    // A third boot over the converged database changes nothing.
    let mut n3 = Node::spawn(&url, Some(&dirs));
    n3.wait_up();
    assert_eq!(n3.owner(&verb), "anonymous");
}

fn a_seed_racing_a_tenant_deploy_of_the_same_route_ends_with_one_owner() {
    let Some(url) = database() else { return };
    if js_runner().is_none() {
        require_artifact::missing(require_artifact::Artifact::Js, "js_runner.wasm");
        return;
    }
    let s = suffix();
    let route = format!("sdpgr{s}:go");
    let anchor = format!("sdpgr{s}");
    let mut tenant = Node::spawn(&url, None);
    tenant.wait_up();
    let alice = mint("alice");
    let (c, b) = tenant.req("PUT", &format!("/act/{anchor}"), Some(&alice), "application/json", br#"{"k":"v"}"#);
    assert_eq!(c / 100, 2, "the tenant's anchor: {b}");

    let bun = bundle(vec![json!({ "verb": route, "module": "seed.js", "optional": true })]);
    let dirs = bun.path().to_str().unwrap().to_string();
    // The tenant is first to the route; the design fixes the outcome: the seed refuses (optional: a warning)
    // and the tenant keeps the route, whatever the other node does while it boots.
    let q = format!("/act/modules?verb={route}&kind=action&lang=text/javascript&wall_ms=30000");
    let first = tenant.req("POST", &q, Some(&alice), "text/javascript", TENANT_JS.as_bytes()).0;
    assert_eq!(first, 201, "the tenant's first deploy");
    let mut seeded = Node::spawn(&url, Some(&dirs));
    // The tenant keeps redeploying while the other node boots and seeds.
    let mut last = first;
    let end = Instant::now() + Duration::from_secs(120);
    while Instant::now() < end {
        last = tenant.req("POST", &q, Some(&alice), "text/javascript", TENANT_JS.as_bytes()).0;
        assert_eq!(last / 100, 2, "the owner's redeploy is never refused: {last}");
        if text(&seeded.stdout).contains("REST:ACT host on") {
            break;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    seeded.wait_up();
    assert_eq!(last / 100, 2, "the tenant's last deploy was accepted, got {last}");
    let out = format!("{}\n{}", text(&seeded.stdout), text(&seeded.stderr));
    assert!(
        out.lines().any(|l| l.contains("warning") && l.contains(&route)),
        "the seed's refusal is logged and names the route:\n{out}"
    );
    assert_eq!(tenant.owner_as(&route, Some(&alice)), "alice", "the tenant owns {route} on its node");
    assert_eq!(seeded.owner_as(&route, Some(&alice)), "alice", "the tenant owns {route} on the seeding node");
    for (i, n) in [&tenant, &seeded].into_iter().enumerate() {
        let (c, o) = n.req("POST", &format!("/act/{route}"), Some(&alice), "application/json", b"{}");
        assert_eq!(c, 200, "node {} runs {route}: {o}", i + 1);
        assert!(
            o.contains("from-the-tenant") && !o.contains("from-the-seed"),
            "node {} runs the tenant's code: {o}",
            i + 1
        );
    }
}

fn a_seed_racing_a_tenant_deploy_ends_with_the_owner_the_deploys_imply() {
    let Some(url) = database() else { return };
    if js_runner().is_none() {
        require_artifact::missing(require_artifact::Artifact::Js, "js_runner.wasm");
        return;
    }
    // Strict binding would make alice's anchor decide the race for the tenant; implicit leaves only the two writes racing.
    const IMPLICIT: &[(&str, &str)] = &[("RESTACT_OBJECT_BINDING", "implicit")];
    let s = suffix();
    let route = format!("sdpgx{s}:go");
    let anchor = format!("sdpgx{s}");
    let mut tenant = Node::spawn_with(&url, None, IMPLICIT);
    tenant.wait_up();
    let alice = mint("alice");
    let (c, b) = tenant.req("PUT", &format!("/act/{anchor}"), Some(&alice), "application/json", br#"{"k":"v"}"#);
    assert_eq!(c / 100, 2, "the tenant's anchor: {b}");

    let bun = bundle(vec![json!({ "verb": route, "module": "seed.js", "optional": true })]);
    let dirs = bun.path().to_str().unwrap().to_string();
    let mut seeded = Node::spawn_with(&url, Some(&dirs), IMPLICIT);
    // The tenant deploys without pause while the other node boots and seeds, so the owner depends on which write lands first (the deterministic interleave is the unit cell).
    let q = format!("/act/modules?verb={route}&kind=action&lang=text/javascript&wall_ms=30000");
    // Start deploying only once the other node is booting its tiers (its seeding follows), so either write can land first.
    let boot_end = Instant::now() + Duration::from_secs(30);
    while !text(&seeded.stdout).contains("javascript:") && Instant::now() < boot_end {
        std::thread::sleep(Duration::from_millis(1));
    }
    let (mut accepted, mut attempts) = (false, 0u32);
    let end = Instant::now() + Duration::from_secs(120);
    while Instant::now() < end {
        let c = tenant.req("POST", &q, Some(&alice), "text/javascript", TENANT_JS.as_bytes()).0;
        attempts += 1;
        assert!(
            c / 100 == 2 || matches!(c, 403 | 409),
            "a deploy is accepted or refused as not the owner, never anything else: {c}"
        );
        accepted |= c / 100 == 2;
        if text(&seeded.stdout).contains("REST:ACT host on") {
            break;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    seeded.wait_up();
    assert!(attempts > 0);
    eprintln!("race branch: {}", if accepted { "tenant-first" } else { "seed-first" });
    let want = if accepted { "alice" } else { "anonymous" };
    for (i, n) in [&tenant, &seeded].into_iter().enumerate() {
        // A seed-owned route's history is write-gated, so alice is refused it: read it anonymously then.
        let token = accepted.then_some(alice.as_str());
        assert_eq!(
            n.owner_as(&route, token),
            want,
            "node {} agrees: the owner is alice iff a tenant deploy was accepted ({attempts} attempts)",
            i + 1
        );
        let (c, o) = n.req("POST", &format!("/act/{route}"), Some(&alice), "application/json", b"{}");
        assert_eq!(c, 200, "node {} runs {route}: {o}", i + 1);
        let code = if accepted { "from-the-tenant" } else { "from-the-seed" };
        assert!(o.contains(code), "node {} runs the winner's code ({code}): {o}", i + 1);
    }
}

#[test]
fn seed_dirs_pg_batch_01() {
    batch!(
        two_nodes_booting_the_same_bundle_at_once_converge,
        a_seed_racing_a_tenant_deploy_of_the_same_route_ends_with_one_owner,
        a_seed_racing_a_tenant_deploy_ends_with_the_owner_the_deploys_imply,
    );
}
