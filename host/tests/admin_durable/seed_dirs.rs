//! Startup seeding from operator directories (restactd#2000, ADR-0193; design D1-D16 in the seed-split
//! program). Black-box: every case runs the real `restactd` binary over temporary bundles, on both executor
//! backends where the behaviour is shared, from a working directory with no checkout files so only
//! `RESTACT_SEED_DIRS` can put content in the store.
//!
//! Cases that need the JS runner or the demo verb skip without it; `RESTACT_REQUIRE_JS=1` /
//! `RESTACT_REQUIRE_DEMO=1` turn the skip into a failure. Run: `cargo test -p restactd --test admin_durable -- seed_dirs::`.

use crate::kill_on_drop::{KillOnDrop, SpawnOwned};
use crate::private_tempdir;
use crate::require_artifact;
use crate::shared_compile_cache;

use serde_json::{json, Value};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const SECRET: &str = "seed-dirs-test-secret-0123456789abcdef-xyz";
const PROCESS: &[(&str, &str)] = &[("RESTACT_ISOLATION", "process")];
const INPROC: &[(&str, &str)] = &[];
const BACKENDS: [(&str, &[(&str, &str)]); 2] = [("in-process", INPROC), ("process", PROCESS)];
const JS_HELLO: &str = r#"function invoke(i){ return "hello"; }"#;
const PROBE: &str = "sdprobe/first";
const DONE_CLEAN: &str = "ancestry-audit: done (0 claimed ancestors, 0 precedence changes, 0 orphan definitions)";

// ---- artifacts ---------------------------------------------------------------------------------

fn manifest_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

fn example(rel: &str) -> Option<PathBuf> {
    [manifest_dir().join("..").join(rel), manifest_dir().join("../../../..").join(rel)].into_iter().find(|p| p.exists())
}

fn js_runner() -> Option<PathBuf> {
    if let Ok(p) = std::env::var("RESTACT_JS_RUNNER_WASM") {
        let pb = PathBuf::from(p);
        if pb.exists() {
            return Some(pb);
        }
    }
    example("examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm")
}

fn demo_wasm() -> Option<PathBuf> {
    example("examples/demo/target/wasm32-wasip1/release/demo.wasm")
}

macro_rules! require_js {
    () => {
        if js_runner().is_none() {
            require_artifact::missing(require_artifact::Artifact::Js, "js_runner.wasm");
            return;
        }
    };
}

macro_rules! require_demo {
    () => {
        if demo_wasm().is_none() {
            require_artifact::missing(require_artifact::Artifact::Demo, "demo.wasm");
            return;
        }
    };
}

// ---- bundles -----------------------------------------------------------------------------------

/// A seed directory: `restact-seed.json` plus the named files (parents created).
fn bundle(manifest: &str, files: &[(&str, &[u8])]) -> tempfile::TempDir {
    let d = private_tempdir::private_tempdir();
    std::fs::write(d.path().join("restact-seed.json"), manifest).unwrap();
    for (name, bytes) in files {
        let p = d.path().join(name);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, bytes).unwrap();
    }
    d
}

fn man(entries: Vec<Value>) -> String {
    json!({ "restact_seed": 1, "entries": entries }).to_string()
}

/// A valid first entry: if a refused plan wrote anything, this object is in the store.
fn probe_entry() -> Value {
    json!({ "object": PROBE, "members": { "k": "v" } })
}

fn dirs_of(ds: &[&tempfile::TempDir]) -> String {
    ds.iter().map(|d| d.path().to_str().unwrap().to_string()).collect::<Vec<_>>().join(":")
}

fn one(d: &tempfile::TempDir) -> String {
    d.path().to_str().unwrap().to_string()
}

// ---- host harness ------------------------------------------------------------------------------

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

fn agent() -> ureq::Agent {
    ureq::Agent::config_builder()
        .timeout_global(Some(Duration::from_secs(60)))
        .http_status_as_error(false)
        .build()
        .into()
}

const SCRUBBED: &[&str] = &[
    "RESTACT_DATABASE_URL",
    "RESTACT_ISOLATION",
    "RESTACT_JWT_SECRET",
    "RESTACT_OBJECT_BINDING",
    "RESTACT_ADMIN_RESET",
    "RESTACT_EXAMPLES",
    "RESTACT_DEMO_WASM",
    "RESTACT_DOCS_DIR",
    "RESTACT_RENDER_WASM",
    "RESTACT_RENDER_PDF_WASM",
    "RESTACT_SEED_DIRS",
    "RESTACT_SECRETS_URL",
    "RESTACT_SECRETS_MOUNT",
    "RESTACT_SECRETS_TOKEN_FILE",
    "RESTACT_PY_RUNNER_WASM",
    "RESTACT_JS_RUNNER_WASM",
    "RESTACT_POLICY_INHERITANCE",
    "RESTACT_RESERVED_SUBJECT_PREFIXES",
];

#[derive(Default)]
struct Opts<'a> {
    dirs: Option<&'a str>,
    env: &'a [(&'a str, &'a str)],
    extra: &'a [(&'a str, &'a str)],
    cwd: Option<&'a Path>,
}

fn command(data: &Path, o: &Opts) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_restactd"));
    for k in SCRUBBED {
        cmd.env_remove(k);
    }
    cmd.env("RESTACT_BIND", "127.0.0.1:0")
        .env("RESTACT_DATA_DIR", data)
        .current_dir(o.cwd.unwrap_or(data))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(p) = js_runner() {
        cmd.env("RESTACT_JS_RUNNER_WASM", p);
    }
    if let Some(d) = o.dirs {
        cmd.env("RESTACT_SEED_DIRS", d);
    }
    for (k, v) in o.env.iter().chain(o.extra) {
        cmd.env(k, v);
    }
    cmd
}

struct Host {
    child: KillOnDrop,
    base: String,
    stdout: Log,
    stderr: Log,
}

enum Boot {
    Up(Host),
    Exited { code: Option<i32>, out: String },
    Hung(String),
}

impl Host {
    fn output(&self) -> String {
        format!("{}\n{}", text(&self.stdout), text(&self.stderr))
    }
    fn req(&self, method: &str, path: &str, token: Option<&str>, ctype: &str, body: &[u8]) -> (u16, String) {
        let mut b = ureq::http::Request::builder()
            .method(method)
            .uri(format!("{}{path}", self.base))
            .header("Content-Type", ctype);
        if let Some(t) = token {
            b = b.header("Authorization", format!("Bearer {t}"));
        }
        let r = agent().run(b.body(body).unwrap()).expect("request");
        let code = r.status().as_u16();
        (code, r.into_body().read_to_string().unwrap_or_default())
    }
    fn get(&self, path: &str) -> (u16, String) {
        self.req("GET", path, None, "application/json", b"")
    }
    fn get_as(&self, path: &str, token: &str) -> (u16, String) {
        self.req("GET", path, Some(token), "application/json", b"")
    }
    fn code(&self, path: &str) -> u16 {
        self.get(path).0
    }
    fn json(&self, path: &str) -> Value {
        let (c, b) = self.get(path);
        assert_eq!(c, 200, "GET {path}: {b}");
        serde_json::from_str(&b).unwrap_or_else(|e| panic!("GET {path} is not JSON ({e}): {b}"))
    }
    fn put_obj(&self, path: &str, token: Option<&str>, body: &str) -> u16 {
        self.req("PUT", &format!("/act/{path}"), token, "application/json", body.as_bytes()).0
    }
    fn deploy_js(&self, verb: &str, token: Option<&str>, src: &str) -> u16 {
        let q = format!("/act/modules?verb={verb}&kind=action&lang=text/javascript&wall_ms=30000");
        self.req("POST", &q, token, "text/javascript", src.as_bytes()).0
    }
    fn reset(&self) -> (u16, String) {
        self.req("POST", "/admin/reset", None, "application/json", b"")
    }
    /// The route's owner, read with the owner's token (history is a write-gated plane) or, for an anonymous owner, without one.
    fn owner(&self, route: &str, token: Option<&str>) -> String {
        let path = format!("/act/{route}/history");
        let (c, b) = self.req("GET", &path, token, "application/json", b"");
        assert_eq!(c, 200, "GET {path}: {b}");
        serde_json::from_str::<Value>(&b).unwrap_or_default()["owner"].as_str().unwrap_or("").to_string()
    }
    fn seed_lines(&self) -> Vec<String> {
        self.output().lines().filter(|l| l.starts_with("seed:")).map(String::from).collect()
    }
}

impl Drop for Host {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        if std::thread::panicking() {
            eprintln!("--- host output ---\n{}", self.output());
        }
    }
}

fn start(mut cmd: Command, wait: Duration) -> Boot {
    // Held until the host is up, so hosts booted at once do not each compile the runner cold.
    let warm = shared_compile_cache::first_compile_lock(&cmd, &shared_compile_cache::env_runners(&cmd));
    let mut child = cmd.spawn_owned().expect("spawn restactd");
    let stdout = reader(child.stdout.take().unwrap());
    let stderr = reader(child.stderr.take().unwrap());
    let deadline = Instant::now() + wait;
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
            return Boot::Up(Host { child, base, stdout, stderr });
        }
        if let Some(st) = child.try_wait().unwrap() {
            std::thread::sleep(Duration::from_millis(150));
            return Boot::Exited { code: st.code(), out: format!("{}\n{}", text(&stdout), text(&stderr)) };
        }
        if Instant::now() > deadline {
            let out = format!("{}\n{}", text(&stdout), text(&stderr));
            let _ = child.kill();
            let _ = child.wait();
            return Boot::Hung(out);
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn try_boot(data: &Path, o: &Opts) -> Boot {
    start(command(data, o), Duration::from_secs(90))
}

fn boot(data: &Path, o: &Opts) -> Host {
    match try_boot(data, o) {
        Boot::Up(h) => h,
        Boot::Exited { code, out } => panic!("host exited ({code:?}) instead of booting:\n{out}"),
        Boot::Hung(out) => panic!("host neither booted nor exited:\n{out}"),
    }
}

/// The host must refuse to boot with exit 1; returns what it printed. A host that came up (the seed
/// variable is unknown, or the plan accepted the input) fails the case.
fn refused(data: &Path, o: &Opts) -> String {
    match start(command(data, o), Duration::from_secs(60)) {
        Boot::Exited { code, out } => {
            assert_eq!(code, Some(1), "wanted exit 1, got {code:?}:\n{out}");
            out
        }
        Boot::Up(h) => panic!("the host booted instead of refusing:\n{}", h.output()),
        Boot::Hung(out) => panic!("the host neither booted nor exited:\n{out}"),
    }
}

fn store_mentions(data: &Path, needle: &str) -> bool {
    fn walk(p: &Path, n: &[u8]) -> bool {
        let Ok(rd) = std::fs::read_dir(p) else { return false };
        for e in rd.flatten() {
            let q = e.path();
            if q.is_dir() {
                if walk(&q, n) {
                    return true;
                }
            } else if let Ok(b) = std::fs::read(&q) {
                if b.windows(n.len()).any(|w| w == n) {
                    return true;
                }
            }
        }
        false
    }
    walk(&data.join("store"), needle.as_bytes())
}

fn run_cli(args: &[&str], env: &[(&str, &str)], cwd: &Path) -> (i32, String, String) {
    // no-first-compile-lock: an offline subcommand, which boots no runner.
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_restactd"));
    for k in SCRUBBED {
        cmd.env_remove(k);
    }
    let o =
        cmd.args(args).envs(env.iter().copied()).current_dir(cwd).stdin(Stdio::null()).output().expect("run restactd");
    (
        o.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&o.stdout).into_owned(),
        String::from_utf8_lossy(&o.stderr).into_owned(),
    )
}

fn mint(sub: &str, cwd: &Path) -> String {
    let (c, out, err) =
        run_cli(&["token", "mint", "--sub", sub, "--ttl", "10m"], &[("RESTACT_JWT_SECRET", SECRET)], cwd);
    assert_eq!(c, 0, "token mint: {err}");
    out.trim().to_string()
}

fn list(v: &Value) -> Vec<String> {
    match v {
        Value::String(s) => vec![s.clone()],
        Value::Array(a) => a.iter().filter_map(|x| x.as_str().map(String::from)).collect(),
        _ => vec![],
    }
}

fn strip_times(v: &mut Value) {
    match v {
        Value::Object(m) => {
            m.retain(|k, _| !k.ends_with("AtUnix"));
            m.values_mut().for_each(strip_times);
        }
        Value::Array(a) => a.iter_mut().for_each(strip_times),
        _ => {}
    }
}

fn caps(h: &Host, route: &str) -> String {
    h.json(&format!("/act/{route}/meta"))["verb"]["capabilities"].to_string()
}

fn snapshot(h: &Host, routes: &[&str], objects: &[&str]) -> Vec<Value> {
    let mut out = vec![];
    for r in routes {
        for plane in ["history", "policy", "meta"] {
            let mut v = h.json(&format!("/act/{r}/{plane}"));
            strip_times(&mut v);
            out.push(v);
        }
    }
    for o in objects {
        out.push(h.json(&format!("/act/{o}")));
    }
    out
}

fn scratch() -> tempfile::TempDir {
    private_tempdir::private_tempdir()
}

// ---- 1 and 17: the variable is the only switch --------------------------------------------------

fn unset_or_empty_variable_seeds_nothing_and_the_tiers_still_register() {
    let b = bundle(&man(vec![json!({ "object": "sdobj/a", "members": { "k": "v" } })]), &[]);
    for (name, backend) in BACKENDS {
        // Control: the same bundle, named, is seeded, so the absences below are the variable.
        let d = scratch();
        let h = boot(d.path(), &Opts { dirs: Some(&one(&b)), env: backend, ..Default::default() });
        assert_eq!(h.code("/act/sdobj/a"), 200, "[{name}] control: a named bundle seeds");
        assert!(!h.seed_lines().is_empty(), "[{name}] control: a seed: summary line is printed:\n{}", h.output());
        drop(h);

        for dirs in [None, Some("")] {
            // The bundle sits in the working directory: nothing may look there.
            let cwd = scratch();
            std::fs::copy(b.path().join("restact-seed.json"), cwd.path().join("restact-seed.json")).unwrap();
            let d = scratch();
            let h = boot(d.path(), &Opts { dirs, env: backend, cwd: Some(cwd.path()), ..Default::default() });
            assert_eq!(h.code("/act/sdobj/a"), 404, "[{name}] RESTACT_SEED_DIRS={dirs:?} seeds nothing");
            assert!(
                h.seed_lines().is_empty(),
                "[{name}] RESTACT_SEED_DIRS={dirs:?} prints no seed: line:\n{}",
                h.output()
            );
            if js_runner().is_some() {
                assert_eq!(
                    h.deploy_js("mine:hello", None, JS_HELLO),
                    201,
                    "[{name}] the JS tier registers with nothing seeded"
                );
            }
        }
    }
}

fn examples_switch_alone_seeds_nothing() {
    let docs = manifest_dir().join("../scripts/fixtures/docs");
    for (name, backend) in BACKENDS {
        let d = scratch();
        let mut env: Vec<(&str, String)> =
            vec![("RESTACT_EXAMPLES", "1".into()), ("RESTACT_DOCS_DIR", docs.to_str().unwrap().into())];
        if let Some(p) = demo_wasm() {
            env.push(("RESTACT_DEMO_WASM", p.to_str().unwrap().into()));
        }
        let pairs: Vec<(&str, &str)> = env.iter().map(|(k, v)| (*k, v.as_str())).collect();
        let h = boot(d.path(), &Opts { env: backend, extra: &pairs, ..Default::default() });
        assert!(
            !h.output().contains("bootstrapped"),
            "[{name}] RESTACT_EXAMPLES prints no bootstrap line:\n{}",
            h.output()
        );
        assert_eq!(h.code("/act/docs/README"), 404, "[{name}] no docs object from RESTACT_EXAMPLES/RESTACT_DOCS_DIR");
        assert_eq!(h.code("/act/hello:greet/meta"), 404, "[{name}] no example verb from RESTACT_EXAMPLES");
        assert_eq!(h.code("/act/demo:run/meta"), 404, "[{name}] no demo verb from RESTACT_DEMO_WASM");
    }
}

// ---- 2: the records match the manifest ---------------------------------------------------------

fn object_entries_are_written_as_anonymous_with_members_text_and_policy_as_written() {
    let body = "line one\nline two \u{e9}\n";
    let m = man(vec![
        json!({ "object": "sdobj/a", "members": { "k": "v", "n": 3, "nested": { "x": [1, 2] } }, "text": { "body": "body.txt" } }),
        json!({ "object": "sdobj/pol", "members": { "k": "p", "$policy": { "read": ["sub:alice"], "write": ["sub:alice"] } } }),
        json!({ "object": "sdobj/empty" }),
    ]);
    let b = bundle(&m, &[("body.txt", body.as_bytes())]);
    for (name, backend) in BACKENDS {
        let d = scratch();
        let env = [backend, &[("RESTACT_JWT_SECRET", SECRET)]].concat();
        let h = boot(d.path(), &Opts { dirs: Some(&one(&b)), env: &env, ..Default::default() });
        let alice = mint("alice", d.path());
        let a = {
            let (c, b) = h.get_as("/act/sdobj/a", &alice);
            assert_eq!(c, 200, "[{name}] {b}");
            serde_json::from_str::<Value>(&b).unwrap()
        };
        assert_eq!(a["k"], "v", "[{name}] members as written");
        assert_eq!(a["n"], 3, "[{name}] numbers as written");
        assert_eq!(a["nested"], json!({ "x": [1, 2] }), "[{name}] nested members as written");
        assert_eq!(a["body"], body, "[{name}] a text member is the file's text");
        assert_eq!(
            h.get_as("/act/sdobj/empty", &alice).0,
            200,
            "[{name}] an entry with no members creates an empty object"
        );
        // ?meta=policy is a manage gate (404 to anyone but the anonymous owner's operator), so the stored policy is
        // observed through what it decides, with matchers that differ from the default (public read, owner write):
        // only alice may read and write, though she is not the owner.
        let (c, p) = h.get("/act/sdobj/pol");
        assert!(
            c == 401 || c == 403 || c == 404,
            "[{name}] the seeded read matcher refuses an anonymous caller, got {c}: {p}"
        );
        let (c, p) = h.get_as("/act/sdobj/pol", &alice);
        assert_eq!(c, 200, "[{name}] the seeded read matcher admits alice: {p}");
        assert_eq!(
            serde_json::from_str::<Value>(&p).unwrap()["k"],
            "p",
            "[{name}] the seeded member is stored as written: {p}"
        );
        assert_eq!(
            h.put_obj("sdobj/pol", Some(&alice), r#"{"k":"alice"}"#) / 100,
            2,
            "[{name}] the seeded write matcher admits alice"
        );
        assert!(h.get_as("/act/sdobj/pol", &alice).1.contains("\"alice\""), "[{name}] and her write landed");
        let bob = mint("bob", d.path());
        assert_eq!(
            h.put_obj("sdobj/pol", Some(&bob), r#"{"k":"bob"}"#) / 100,
            4,
            "[{name}] the seeded write matcher refuses everyone else"
        );
        // The owner is anonymous, never the tenant: alice cannot write the seeded object (and nothing is taken from her).
        let w = h.put_obj("sdobj/a", Some(&alice), r#"{"k":"alice"}"#);
        assert!(w == 401 || w == 403, "[{name}] a tenant may not write an anonymous-owned seed, got {w}");
        assert_eq!(h.json("/act/sdobj/a")["k"], "v", "[{name}] the seed is unchanged");
        assert_eq!(
            h.seed_lines().iter().filter(|l| l.contains("objects 3")).count(),
            1,
            "[{name}] one summary line counts three objects:\n{}",
            h.output()
        );
    }
}

fn script_entries_get_the_documented_defaults_and_options() {
    require_js!();
    let m = man(vec![
        json!({ "verb": "sdjs:plain", "module": "hello.js" }),
        json!({ "verb": "sdjs:fn", "module": "hello.js", "kind": "function", "exec": "role:editor", "produces": "text/plain", "object": "allow", "description": "a seeded function" }),
        json!({ "verb": "sdjs:ev", "module": "hello.js", "event": "allow" }),
        json!({ "verb": "sdjs:calls", "module": "hello.js", "calls": ["sdjs:plain"], "compose": "allow" }),
    ]);
    let b = bundle(&m, &[("hello.js", JS_HELLO.as_bytes())]);
    for (name, backend) in BACKENDS {
        let d = scratch();
        let h = boot(d.path(), &Opts { dirs: Some(&one(&b)), env: backend, ..Default::default() });
        for r in ["sdjs:plain", "sdjs:fn", "sdjs:ev", "sdjs:calls"] {
            assert_eq!(h.owner(r, None), "anonymous", "[{name}] {r} is owned by anonymous");
            let hist = h.json(&format!("/act/{r}/history"));
            assert!(hist.get("deployedBy").is_none(), "[{name}] {r} has no deployer: {hist}");
        }
        assert_eq!(
            list(&h.json("/act/sdjs:plain/policy")["execute"]),
            vec!["public"],
            "[{name}] the default execute is public (not owner_only)"
        );
        assert_eq!(
            list(&h.json("/act/sdjs:fn/policy")["execute"]),
            vec!["role:editor"],
            "[{name}] exec replaces the execute matcher"
        );
        assert_eq!(h.json("/act/sdjs:plain/meta")["verb"]["kind"], "action", "[{name}] the default kind is action");
        assert_eq!(h.json("/act/sdjs:fn/meta")["verb"]["kind"], "function", "[{name}] kind function");
        assert_eq!(h.json("/act/sdjs:fn/meta")["verb"]["produces"], "text/plain", "[{name}] produces");
        let plain = caps(&h, "sdjs:plain");
        for g in ["plugin/object", "plugin/event", "plugin/llm", "plugin/compose"] {
            assert!(!plain.contains(g), "[{name}] every grant is deny unless listed; sdjs:plain has {g}: {plain}");
        }
        let f = caps(&h, "sdjs:fn");
        assert!(
            f.contains("plugin/object") && !f.contains("plugin/event") && !f.contains("plugin/compose"),
            "[{name}] object allow only: {f}"
        );
        assert!(caps(&h, "sdjs:ev").contains("plugin/event"), "[{name}] event allow");
        let c = h.json("/act/sdjs:calls/meta")["verb"].clone();
        assert!(c["callGraph"].to_string().contains("sdjs:plain"), "[{name}] calls are recorded: {c}");
        assert!(c["capabilities"].to_string().contains("plugin/compose"), "[{name}] compose allow: {c}");
        let (code, out) = h.req("POST", "/act/sdjs:plain", None, "application/json", b"{}");
        assert_eq!(code, 200, "[{name}] a seeded public verb runs for an anonymous caller: {out}");
        assert!(out.contains("hello"), "[{name}] and returns its script's answer: {out}");
    }
}

fn wasm_entries_deploy_with_their_grants_and_calls() {
    require_demo!();
    let wasm = std::fs::read(demo_wasm().unwrap()).unwrap();
    let m = man(vec![
        json!({ "verb": "sd:other", "module": "demo.wasm", "compose": "allow", "object": "allow", "event": "allow", "llm": "allow" }),
        json!({ "verb": "sd:run", "module": "demo.wasm", "calls": ["sd:other"], "compose": "allow", "object": "allow", "event": "allow", "llm": "allow" }),
    ]);
    let b = bundle(&m, &[("demo.wasm", &wasm)]);
    for (name, backend) in BACKENDS {
        let d = scratch();
        let h = boot(d.path(), &Opts { dirs: Some(&one(&b)), env: backend, ..Default::default() });
        assert_eq!(h.owner("sd:run", None), "anonymous", "[{name}]");
        assert!(
            h.json("/act/sd:run/meta")["verb"]["callGraph"].to_string().contains("sd:other"),
            "[{name}] calls recorded"
        );
        assert_eq!(list(&h.json("/act/sd:run/policy")["execute"]), vec!["public"], "[{name}] default execute");
        let (c, out) = h.req("POST", "/act/sd:run", None, "text/plain", b"count w x y z");
        assert_eq!(c / 100, 2, "[{name}] the seeded wasm verb runs: {out}");
    }
}

// ---- 3: restart --------------------------------------------------------------------------------

fn a_restart_over_the_same_data_dir_reapplies_without_duplicating() {
    require_js!();
    let m = man(vec![
        json!({ "verb": "sdrt:go", "module": "hello.js", "exec": "role:editor" }),
        json!({ "object": "sdrt/o", "members": { "k": "v" } }),
    ]);
    let b = bundle(&m, &[("hello.js", JS_HELLO.as_bytes())]);
    for (name, backend) in BACKENDS {
        let d = scratch();
        let o = Opts { dirs: Some(&one(&b)), env: backend, ..Default::default() };
        let first = {
            let h = boot(d.path(), &o);
            let s = snapshot(&h, &["sdrt:go"], &["sdrt/o"]);
            assert!(
                h.json("/act/sdrt:go/history")["history"].as_array().unwrap().is_empty(),
                "[{name}] a first boot has no superseded code"
            );
            s
        };
        let h = boot(d.path(), &o);
        let second = snapshot(&h, &["sdrt:go"], &["sdrt/o"]);
        assert_eq!(first, second, "[{name}] the records and objects are the same after a restart");
        assert!(
            h.json("/act/sdrt:go/history")["history"].as_array().unwrap().is_empty(),
            "[{name}] a restart adds no history entry"
        );
        let (_, listing) = h.get("/act?prefix=sdrt/");
        assert_eq!(listing.matches("sdrt/o").count(), 1, "[{name}] the object is listed once: {listing}");
    }
}

// ---- 4, 5, 6: a tenant's state is never taken ---------------------------------------------------

fn a_route_a_tenant_deployed_first_is_refused_and_keeps_its_owner() {
    require_js!();
    let m = |optional: bool| man(vec![json!({ "verb": "sdten:mine", "module": "seed.js", "optional": optional })]);
    let seed_js: &[u8] = br#"function invoke(i){ return "from-the-seed"; }"#;
    for (name, backend) in BACKENDS {
        let d = scratch();
        let env = [backend, &[("RESTACT_JWT_SECRET", SECRET)]].concat();
        {
            let h = boot(d.path(), &Opts { env: &env, ..Default::default() });
            let alice = mint("alice", d.path());
            // Strict binding (the default under auth) needs the anchor object first.
            assert_eq!(h.put_obj("sdten", Some(&alice), r#"{"k":"v"}"#) / 100, 2, "[{name}] the tenant's anchor");
            assert_eq!(
                h.deploy_js("sdten:mine", Some(&alice), r#"function invoke(i){ return "from-the-tenant"; }"#),
                201,
                "[{name}] the tenant deploys first"
            );
        }
        let req = bundle(&m(false), &[("seed.js", seed_js)]);
        let out = refused(d.path(), &Opts { dirs: Some(&one(&req)), env: &env, ..Default::default() });
        assert!(out.contains("sdten:mine"), "[{name}] a required entry's refusal names the route:\n{out}");

        let opt = bundle(&m(true), &[("seed.js", seed_js)]);
        let h = boot(d.path(), &Opts { dirs: Some(&one(&opt)), env: &env, ..Default::default() });
        assert!(
            h.output().lines().any(|l| l.contains("warning") && l.contains("sdten:mine")),
            "[{name}] an optional entry warns and names the route:\n{}",
            h.output()
        );
        let alice = mint("alice", d.path());
        assert_eq!(h.owner("sdten:mine", Some(&alice)), "alice", "[{name}] the tenant keeps the route");
        let (c, out) = h.req("POST", "/act/sdten:mine", Some(&alice), "application/json", b"{}");
        assert_eq!(c, 200, "[{name}] {out}");
        assert!(
            out.contains("from-the-tenant") && !out.contains("from-the-seed"),
            "[{name}] the tenant's code still runs: {out}"
        );
    }
}

fn strict_binding_refuses_a_seed_on_a_tenant_anchor_and_creates_an_absent_one() {
    require_js!();
    let m = |optional: bool| {
        man(vec![
            json!({ "verb": "notes:get", "module": "seed.js", "kind": "function", "optional": optional }),
            json!({ "verb": "ctrl:hello", "module": "seed.js", "kind": "function", "optional": true }),
        ])
    };
    for (name, backend) in BACKENDS {
        let d = scratch();
        let env = [backend, &[("RESTACT_JWT_SECRET", SECRET), ("RESTACT_OBJECT_BINDING", "strict")]].concat();
        {
            let h = boot(d.path(), &Opts { env: &env, ..Default::default() });
            let alice = mint("alice", d.path());
            assert_eq!(
                h.put_obj("notes", Some(&alice), r#"{"title":"alice's note"}"#) / 100,
                2,
                "[{name}] the tenant creates the anchor"
            );
        }
        let req = bundle(&m(false), &[("seed.js", br#"function invoke(i){ return {}; }"#)]);
        let out = refused(d.path(), &Opts { dirs: Some(&one(&req)), env: &env, ..Default::default() });
        assert!(out.contains("notes"), "[{name}] the refusal names the anchor's route:\n{out}");

        let opt = bundle(&m(true), &[("seed.js", br#"function invoke(i){ return {}; }"#)]);
        let h = boot(d.path(), &Opts { dirs: Some(&one(&opt)), env: &env, ..Default::default() });
        let alice = mint("alice", d.path());
        assert!(
            h.output().lines().any(|l| l.contains("warning") && l.contains("notes:get")),
            "[{name}] the optional refusal warns:\n{}",
            h.output()
        );
        assert_eq!(
            h.get_as("/act/notes:get/meta", &alice).0,
            404,
            "[{name}] no accessor is installed on the tenant's object"
        );
        let n = h.get_as("/act/notes", &alice);
        assert_eq!(n.0, 200, "[{name}] {}", n.1);
        assert!(n.1.contains("alice's note"), "[{name}] the tenant's object is unchanged: {}", n.1);
        // Control: an absent anchor is created as anonymous and the verb deploys.
        assert_eq!(h.get_as("/act/ctrl:hello/meta", &alice).0, 200, "[{name}] the seed on an absent anchor deploys");
        assert_eq!(h.owner("ctrl:hello", None), "anonymous", "[{name}] ... as anonymous");
        assert_eq!(h.get_as("/act/ctrl", &alice).0, 200, "[{name}] ... and its anchor object exists");
    }
}

fn a_tenant_object_whose_policy_excludes_anonymous_refuses_the_seed() {
    let pol = r#"{"k":"mine","$policy":{"read":["public"],"write":["owner"]}}"#;
    let m =
        |optional: bool| man(vec![json!({ "object": "sdpol/obj", "members": { "k": "seed" }, "optional": optional })]);
    for (name, backend) in BACKENDS {
        let d = scratch();
        let env = [backend, &[("RESTACT_JWT_SECRET", SECRET)]].concat();
        {
            let h = boot(d.path(), &Opts { env: &env, ..Default::default() });
            let alice = mint("alice", d.path());
            assert_eq!(
                h.put_obj("sdpol/obj", Some(&alice), pol) / 100,
                2,
                "[{name}] the tenant creates a write-restricted object"
            );
        }
        let req = bundle(&m(false), &[]);
        let out = refused(d.path(), &Opts { dirs: Some(&one(&req)), env: &env, ..Default::default() });
        assert!(out.contains("sdpol/obj"), "[{name}] the refusal names the path:\n{out}");
        let opt = bundle(&m(true), &[]);
        let h = boot(d.path(), &Opts { dirs: Some(&one(&opt)), env: &env, ..Default::default() });
        assert!(
            h.output().lines().any(|l| l.contains("warning") && l.contains("sdpol/obj")),
            "[{name}] the optional refusal warns:\n{}",
            h.output()
        );
        assert_eq!(h.json("/act/sdpol/obj")["k"], "mine", "[{name}] the tenant's member is unchanged");
    }
}

// ---- 7: plan errors ----------------------------------------------------------------------------

struct Case {
    name: String,
    dirs: String,
    _keep: Vec<tempfile::TempDir>,
}

fn raw(name: &str, manifest: &str) -> Case {
    let b = bundle(manifest, &[("ok.js", JS_HELLO.as_bytes()), ("body.txt", b"text")]);
    Case { name: name.into(), dirs: one(&b), _keep: vec![b] }
}

fn entry(name: &str, e: Value) -> Case {
    raw(name, &man(vec![probe_entry(), e]))
}

fn verb(route: &str) -> Value {
    json!({ "verb": route, "module": "ok.js" })
}

fn with(mut v: Value, k: &str, x: Value) -> Value {
    v[k] = x;
    v
}

fn plan_cases() -> Vec<Case> {
    let mut c = vec![
        raw("invalid JSON", "{ not json"),
        raw("duplicate key", r#"{"restact_seed":1,"restact_seed":1,"entries":[]}"#),
        raw("unknown top-level field", r#"{"restact_seed":1,"entries":[],"extra":1}"#),
        raw("restact_seed 2", r#"{"restact_seed":2,"entries":[]}"#),
        raw("restact_seed as a string", r#"{"restact_seed":"1","entries":[]}"#),
        raw("no restact_seed", r#"{"entries":[]}"#),
        entry("unknown entry field", with(verb("sdbad:a"), "bogus", json!(1))),
        entry("absolute module path", json!({ "verb": "sdbad:a", "module": "/etc/hostname" })),
        entry("dotdot module path", json!({ "verb": "sdbad:a", "module": "../ok.js" })),
        entry("dot module component", json!({ "verb": "sdbad:a", "module": "./ok.js" })),
        entry("module is a directory", json!({ "verb": "sdbad:a", "module": "." })),
        entry("missing required file", json!({ "verb": "sdbad:a", "module": "nope.js" })),
        entry("missing required text file", json!({ "object": "sdbad/t", "text": { "body": "nope.txt" } })),
        entry("module with a bad extension", json!({ "verb": "sdbad:a", "module": "body.txt" })),
        entry("verb and object together", json!({ "verb": "sdbad:a", "object": "sdbad/x", "module": "ok.js" })),
        entry("neither verb nor object", json!({ "members": {} })),
        entry("root scope", verb(":x")),
        entry("root scope with a wildcard", verb("{id}:x")),
        entry("leading wildcard", verb("{id}/a:go")),
        entry("non-canonical route", verb("a//b:go")),
        entry("route with a trailing slash", verb("a/b/:go")),
        entry("non-canonical object path", json!({ "object": "sdbad//x" })),
        entry("object path with a trailing slash", json!({ "object": "sdbad/x/" })),
        entry("object path over 1024 bytes", json!({ "object": format!("sdbad/{}", "x".repeat(1020)) })),
        entry("object path of the root", json!({ "object": "" })),
        entry("object path with NUL", json!({ "object": "sdbad/a\u{0}b" })),
        entry("object path with a control character", json!({ "object": "sdbad/a\u{7}b" })),
        entry("object path with a colon", json!({ "object": "sdbad/a:b" })),
        entry("object path with @", json!({ "object": "@shared/x" })),
        entry("$owner member", json!({ "object": "sdbad/o", "members": { "$owner": "alice" } })),
        entry("another $ member", json!({ "object": "sdbad/o", "members": { "$provenance": {} } })),
        entry("null member", json!({ "object": "sdbad/o", "members": { "k": null } })),
        entry(
            "member also in text",
            json!({ "object": "sdbad/o", "members": { "body": "x" }, "text": { "body": "body.txt" } }),
        ),
        entry(
            "malformed $policy",
            json!({ "object": "sdbad/o", "members": { "$policy": { "read": "not-a-matcher:" } } }),
        ),
        entry("$policy without read", json!({ "object": "sdbad/o", "members": { "$policy": { "write": ["owner"] } } })),
        entry("bad produces", with(verb("sdbad:a"), "produces", json!("not a media type"))),
        entry("bad calls entry", with(verb("sdbad:a"), "calls", json!(["!!"]))),
        entry("empty calls element", with(verb("sdbad:a"), "calls", json!([""]))),
        entry(
            "calls over 256",
            with(verb("sdbad:a"), "calls", json!((0..257).map(|i| format!("sdc/o{i}:f")).collect::<Vec<_>>())),
        ),
        entry("bad exec token", with(verb("sdbad:a"), "exec", json!("bogus:matcher"))),
        entry("empty exec", with(verb("sdbad:a"), "exec", json!(""))),
        entry("unknown kind", with(verb("sdbad:a"), "kind", json!("widget"))),
        entry("kind other than function or action", with(verb("sdbad:a"), "kind", json!("native"))),
        entry("grant yes", with(verb("sdbad:a"), "object", json!("yes"))),
        entry("grant true", with(verb("sdbad:a"), "event", json!(true))),
        entry("grant ALLOW", with(verb("sdbad:a"), "llm", json!("ALLOW"))),
        entry("compose grant of null", with(verb("sdbad:a"), "compose", json!(null))),
    ];
    for (field, value) in [
        ("runs_as", json!("owner")),
        ("invoker", json!(true)),
        ("input_schema", json!({})),
        ("output_schema", json!({})),
        ("requires", json!(["x"])),
        ("http", json!(true)),
        ("owner", json!("alice")),
    ] {
        c.push(entry(&format!("refused field {field}"), with(verb("sdbad:a"), field, value)));
    }
    c.push(raw("duplicate route", &man(vec![probe_entry(), verb("sddup:a"), verb("sddup:a")])));
    c.push(raw(
        "duplicate route, spelled differently",
        &man(vec![probe_entry(), verb("sddup/{id}:a"), verb("sddup/{id}:a")]),
    ));
    c.push(raw(
        "duplicate object path",
        &man(vec![probe_entry(), json!({ "object": "sddup/o" }), json!({ "object": "sddup/o" })]),
    ));
    c.push(raw("the probe path twice", &man(vec![probe_entry(), probe_entry()])));
    // Raw text the JSON builder would normalise away.
    let tail = r#"{"object":"sdbad/o","members":{"n":9007199254740993}}"#;
    c.push(raw("integer past 2^53", &format!(r#"{{"restact_seed":1,"entries":[{},{tail}]}}"#, probe_entry())));
    let deep = format!("{}1{}", "[".repeat(65), "]".repeat(65));
    c.push(raw(
        "depth over 64",
        &format!(
            r#"{{"restact_seed":1,"entries":[{},{{"object":"sdbad/o","members":{{"d":{deep}}}}}]}}"#,
            probe_entry()
        ),
    ));
    c.push(raw(
        "the RawValue key",
        &format!(r#"{{"restact_seed":1,"entries":[{},{{"object":"sdbad/o","members":{{"$serde_json::private::RawValue":"x"}}}}]}}"#, probe_entry()),
    ));
    c.push(raw(
        "a manifest over 1 MiB",
        &format!(r#"{{"restact_seed":1,"entries":[{}],"pad":"{}"}}"#, probe_entry(), "x".repeat(1 << 20)),
    ));
    c.push(raw(
        "more than 4096 entries",
        &man((0..4097).map(|i| json!({ "object": format!("sdmany/o{i}") })).collect()),
    ));

    // A symlink out of the root.
    let outside = bundle("{}", &[("secret.js", JS_HELLO.as_bytes())]);
    let esc = bundle(&man(vec![probe_entry(), json!({ "verb": "sdbad:a", "module": "esc.js" })]), &[]);
    std::os::unix::fs::symlink(outside.path().join("secret.js"), esc.path().join("esc.js")).unwrap();
    c.push(Case { name: "symlink out of the root".into(), dirs: one(&esc), _keep: vec![esc, outside] });
    let outside = bundle("{}", &[("t.txt", b"outside")]);
    let esc = bundle(&man(vec![probe_entry(), json!({ "object": "sdbad/o", "text": { "body": "esc.txt" } })]), &[]);
    std::os::unix::fs::symlink(outside.path().join("t.txt"), esc.path().join("esc.txt")).unwrap();
    c.push(Case { name: "text symlink out of the root".into(), dirs: one(&esc), _keep: vec![esc, outside] });
    let esc = bundle(&man(vec![probe_entry(), json!({ "verb": "sdbad:a", "module": "viaabs.js" })]), &[]);
    std::os::unix::fs::symlink("/etc/hostname", esc.path().join("viaabs.js")).unwrap();
    c.push(Case { name: "symlink to an absolute path".into(), dirs: one(&esc), _keep: vec![esc] });

    // Directory-level errors.
    let ok = bundle(&man(vec![probe_entry()]), &[]);
    let ok2 = bundle(&man(vec![json!({ "object": "sdother/o" })]), &[]);
    c.push(Case { name: "empty list element".into(), dirs: format!("{}::{}", one(&ok), one(&ok2)), _keep: vec![] });
    c.push(Case { name: "leading empty element".into(), dirs: format!(":{}", one(&ok)), _keep: vec![] });
    c.push(Case { name: "duplicate directory".into(), dirs: format!("{}:{}", one(&ok), one(&ok)), _keep: vec![] });
    let alias_parent = scratch();
    let alias = alias_parent.path().join("alias");
    std::os::unix::fs::symlink(ok.path(), &alias).unwrap();
    c.push(Case {
        name: "duplicate directory through a symlink".into(),
        dirs: format!("{}:{}", one(&ok), alias.display()),
        _keep: vec![],
    });
    c.push(Case {
        name: "missing directory".into(),
        dirs: format!("{}:{}", one(&ok), ok.path().join("absent").display()),
        _keep: vec![],
    });
    let empty = scratch();
    c.push(Case {
        name: "directory with no manifest".into(),
        dirs: format!("{}:{}", one(&ok), one(&empty)),
        _keep: vec![],
    });
    let file_dir = scratch();
    std::fs::write(file_dir.path().join("f"), "x").unwrap();
    c.push(Case {
        name: "a file named as a directory".into(),
        dirs: file_dir.path().join("f").to_str().unwrap().into(),
        _keep: vec![],
    });
    let dir_manifest = scratch();
    std::fs::create_dir(dir_manifest.path().join("restact-seed.json")).unwrap();
    c.push(Case { name: "the manifest is a directory".into(), dirs: one(&dir_manifest), _keep: vec![] });
    // The later directory's error leaves the earlier directory's entries unapplied.
    let bad_second = bundle("{ not json", &[]);
    c.push(Case {
        name: "a bad second directory after a good first".into(),
        dirs: format!("{}:{}", one(&ok), one(&bad_second)),
        _keep: vec![ok, ok2, alias_parent, empty, file_dir, dir_manifest, bad_second],
    });
    c
}

fn every_plan_error_exits_one_and_writes_nothing() {
    let cases = plan_cases();
    // Control: a good bundle boots, so each refusal below is its input and not an unknown variable.
    let good = bundle(&man(vec![probe_entry()]), &[]);
    let gd = scratch();
    assert_eq!(
        boot(gd.path(), &Opts { dirs: Some(&one(&good)), ..Default::default() }).code(&format!("/act/{PROBE}")),
        200,
        "control: the probe object is seeded by a good bundle"
    );
    drop(gd);

    let mut failures = vec![];
    for c in &cases {
        let d = scratch();
        let o = Opts { dirs: Some(&c.dirs), ..Default::default() };
        match start(command(d.path(), &o), Duration::from_secs(60)) {
            Boot::Exited { code: Some(1), out } => {
                if store_mentions(d.path(), "sdprobe") {
                    failures.push(format!("{}: exited 1 but the store holds the earlier valid entry:\n{out}", c.name));
                }
                if out.trim().is_empty() {
                    failures.push(format!("{}: exited 1 with no output", c.name));
                }
            }
            Boot::Exited { code, out } => failures.push(format!("{}: exit {code:?}, wanted 1:\n{out}", c.name)),
            Boot::Up(h) => failures.push(format!(
                "{}: the host booted instead of refusing ({} bytes of output)",
                c.name,
                h.output().len()
            )),
            Boot::Hung(out) => failures.push(format!("{}: neither booted nor exited:\n{out}", c.name)),
        }
    }
    assert!(
        failures.is_empty(),
        "{} of {} plan errors were not refused with exit 1 and nothing written:\n{}",
        failures.len(),
        cases.len(),
        failures.join("\n---\n")
    );
}

fn a_refused_plan_under_process_isolation_also_exits_one() {
    let b = bundle("{ not json", &[]);
    let d = scratch();
    refused(d.path(), &Opts { dirs: Some(&one(&b)), env: PROCESS, ..Default::default() });
}

// ---- 8, 9: file kinds and symlinks -------------------------------------------------------------

fn a_fifo_named_as_a_module_or_text_file_is_refused_promptly() {
    for (kind, e) in [
        ("module", json!({ "verb": "sdfifo:a", "module": "pipe.js" })),
        ("text", json!({ "object": "sdfifo/o", "text": { "body": "pipe.js" } })),
    ] {
        let b = bundle(&man(vec![probe_entry(), e]), &[]);
        let st = Command::new("mkfifo").arg(b.path().join("pipe.js")).status().expect("mkfifo");
        assert!(st.success());
        let d = scratch();
        let t0 = Instant::now();
        let out = refused(d.path(), &Opts { dirs: Some(&one(&b)), ..Default::default() });
        assert!(t0.elapsed() < Duration::from_secs(30), "a FIFO as a {kind} must not hang the boot");
        assert!(out.contains("pipe.js") || out.contains("sdfifo"), "the refusal names the entry or file:\n{out}");
        assert!(!store_mentions(d.path(), "sdprobe"), "nothing is written");
    }
}

fn symlinks_inside_the_root_resolve_including_a_configmap_layout() {
    let m = man(vec![
        json!({ "object": "sdln/direct", "text": { "body": "link.txt" } }),
        json!({ "object": "sdln/cm", "text": { "body": "cm.txt" } }),
    ]);
    let b = bundle(&m, &[("real/body.txt", b"through a link"), ("..2026_x/cm.txt", b"through the data link")]);
    std::os::unix::fs::symlink("real/body.txt", b.path().join("link.txt")).unwrap();
    std::os::unix::fs::symlink("..2026_x", b.path().join("..data")).unwrap();
    std::os::unix::fs::symlink("..data/cm.txt", b.path().join("cm.txt")).unwrap();
    // The manifest itself is a ConfigMap key, too.
    std::fs::rename(b.path().join("restact-seed.json"), b.path().join("..2026_x/restact-seed.json")).unwrap();
    std::os::unix::fs::symlink("..data/restact-seed.json", b.path().join("restact-seed.json")).unwrap();
    for (name, backend) in BACKENDS {
        let d = scratch();
        let h = boot(d.path(), &Opts { dirs: Some(&one(&b)), env: backend, ..Default::default() });
        assert_eq!(h.json("/act/sdln/direct")["body"], "through a link", "[{name}] a link inside the root resolves");
        assert_eq!(h.json("/act/sdln/cm")["body"], "through the data link", "[{name}] a ..data layout resolves");
    }
}

// ---- 10, 11: the secrets mount and size caps ---------------------------------------------------

fn objects_and_verbs_under_the_secrets_mount_are_refused_at_plan() {
    for (kind, e) in [
        ("object", json!({ "object": "vault/leak", "members": { "value": "plain text" } })),
        ("verb anchor", json!({ "verb": "vault/x:go", "module": "ok.js" })),
    ] {
        let b = bundle(&man(vec![probe_entry(), e]), &[("ok.js", JS_HELLO.as_bytes())]);
        let sec = scratch();
        let url = format!("file:{}", sec.path().join("secrets.json").display());
        let env = [("RESTACT_SECRETS_URL", url.as_str()), ("RESTACT_SECRETS_MOUNT", "vault")];
        // Control: the same entry outside the mount is accepted, so the refusal is the mount.
        let outside = bundle(
            &man(vec![if kind == "object" {
                json!({ "object": "novault/leak", "members": { "value": "x" } })
            } else {
                json!({ "verb": "novault/x:go", "module": "ok.js" })
            }]),
            &[("ok.js", JS_HELLO.as_bytes())],
        );
        let d = scratch();
        boot(d.path(), &Opts { dirs: Some(&one(&outside)), env: &env, ..Default::default() });
        let d = scratch();
        let out = refused(d.path(), &Opts { dirs: Some(&one(&b)), env: &env, ..Default::default() });
        assert!(out.contains("vault"), "the {kind} refusal names the mount:\n{out}");
        assert!(!store_mentions(d.path(), "sdprobe"), "nothing is written");
    }
}

fn a_script_over_256_kib_and_a_module_over_10_mib_are_refused_at_plan() {
    let pad = |n: usize| {
        let mut s = String::from("function invoke(i){ return 1; }\n//");
        s.push_str(&"x".repeat(n - s.len()));
        s.into_bytes()
    };
    for (what, file, bytes, limit) in [
        ("script", "big.js", pad((256 << 10) + 1), 256 << 10),
        ("module", "big.wasm", vec![0u8; (10 << 20) + 1], 10 << 20),
    ] {
        let b = bundle(&man(vec![probe_entry(), json!({ "verb": "sdbig:a", "module": file })]), &[(file, &bytes)]);
        let d = scratch();
        let out = refused(d.path(), &Opts { dirs: Some(&one(&b)), ..Default::default() });
        assert!(out.contains(file) || out.contains("sdbig"), "the {what} refusal names the entry:\n{out}");
        assert!(!store_mentions(d.path(), "sdprobe"), "nothing is written for an oversized {what} (cap {limit})");
    }
    // Control: a script of exactly 256 KiB is not refused for its size.
    if js_runner().is_some() {
        let b = bundle(&man(vec![json!({ "verb": "sdbig:ok", "module": "ok.js" })]), &[("ok.js", &pad(256 << 10))]);
        let d = scratch();
        let h = boot(d.path(), &Opts { dirs: Some(&one(&b)), ..Default::default() });
        assert_eq!(h.code("/act/sdbig:ok/meta"), 200, "a script at the cap is seeded");
    }
}

// ---- 12: optional entries ----------------------------------------------------------------------

fn optional_entries_with_a_missing_file_or_an_absent_tier_skip_and_the_boot_is_healthy() {
    let m = man(vec![
        json!({ "object": "sdop/a", "text": { "body": "missing.txt" }, "optional": true }),
        json!({ "verb": "sdop:js", "module": "ok.js", "optional": true }),
        json!({ "object": "sdop/ok", "members": { "k": "v" } }),
    ]);
    let b = bundle(&m, &[("ok.js", JS_HELLO.as_bytes())]);
    for (name, backend) in BACKENDS {
        let d = scratch();
        let h = boot(
            d.path(),
            &Opts {
                dirs: Some(&one(&b)),
                env: backend,
                extra: &[("RESTACT_JS_RUNNER_WASM", "off")],
                ..Default::default()
            },
        );
        assert_eq!(h.code("/act/sdop/ok"), 200, "[{name}] the valid entry is seeded");
        assert_eq!(h.code("/act/sdop/a"), 404, "[{name}] the entry with a missing file is skipped whole");
        assert_eq!(h.code("/act/sdop:js/meta"), 404, "[{name}] the script entry is skipped without its tier");
        let out = h.output();
        assert!(
            out.lines().any(|l| l.contains("seed:") && l.contains("sdop/a")),
            "[{name}] a skip line names the object:\n{out}"
        );
        assert!(
            out.lines().any(|l| l.contains("seed:") && l.contains("sdop:js")),
            "[{name}] a skip line names the verb:\n{out}"
        );
        assert!(
            h.seed_lines().iter().any(|l| l.contains("skipped 2") && l.contains("failed 0")),
            "[{name}] the summary counts two skips and no failure:\n{out}"
        );
    }
    // A required script with its tier off is a boot failure.
    let req = bundle(&man(vec![json!({ "verb": "sdop:js", "module": "ok.js" })]), &[("ok.js", JS_HELLO.as_bytes())]);
    let d = scratch();
    let out = refused(
        d.path(),
        &Opts { dirs: Some(&one(&req)), extra: &[("RESTACT_JS_RUNNER_WASM", "off")], ..Default::default() },
    );
    assert!(out.contains("sdop:js"), "the refusal names the route:\n{out}");
}

// ---- 13: order across directories --------------------------------------------------------------

fn a_hook_seeded_in_an_earlier_directory_fires_on_an_object_seeded_in_a_later_one() {
    require_js!();
    let hook = br#"function invoke(i){ obj.setAt("sdhklog/fired","by","hook"); return "ok"; }"#;
    let first = bundle(
        &man(vec![json!({ "verb": "sdhk/{id}:onCreate", "module": "hook.js", "object": "allow" })]),
        &[("hook.js", hook)],
    );
    let second = bundle(&man(vec![json!({ "object": "sdhk/one", "members": { "k": "v" } })]), &[]);
    for (name, backend) in BACKENDS {
        let d = scratch();
        let h = boot(d.path(), &Opts { dirs: Some(&dirs_of(&[&first, &second])), env: backend, ..Default::default() });
        let end = Instant::now() + Duration::from_secs(10);
        while h.code("/act/sdhklog/fired") != 200 && Instant::now() < end {
            std::thread::sleep(Duration::from_millis(100));
        }
        assert_eq!(
            h.code("/act/sdhklog/fired"),
            200,
            "[{name}] the hook fired on the later directory's object:\n{}",
            h.output()
        );
        // Control: the other order seeds the object first, so the hook has nothing to fire on.
        let d = scratch();
        let h = boot(d.path(), &Opts { dirs: Some(&dirs_of(&[&second, &first])), env: backend, ..Default::default() });
        std::thread::sleep(Duration::from_millis(500));
        assert_eq!(h.code("/act/sdhk/one"), 200, "[{name}] control: the object is seeded");
        assert_eq!(
            h.code("/act/sdhklog/fired"),
            404,
            "[{name}] control: a hook seeded after the object does not fire for it"
        );
    }
}

// ---- 14: reset ---------------------------------------------------------------------------------

fn reset_applies_the_seeds_again_and_a_broken_manifest_wipes_nothing() {
    let m = man(vec![json!({ "object": "sdrs/a", "members": { "k": "v" } })]);
    let b = bundle(&m, &[]);
    for (name, backend) in BACKENDS {
        let d = scratch();
        let env = [backend, &[("RESTACT_ADMIN_RESET", "public")]].concat();
        let h = boot(d.path(), &Opts { dirs: Some(&one(&b)), env: &env, ..Default::default() });
        assert_eq!(h.put_obj("sdrs-tenant/x", None, r#"{"k":1}"#) / 100, 2, "[{name}] a tenant object");
        assert_eq!(
            h.put_obj("sdrs/a", None, r#"{"k":"edited"}"#) / 100,
            2,
            "[{name}] an edit of a seeded object (open host)"
        );
        let (c, body) = h.reset();
        assert_eq!(c, 200, "[{name}] {body}");
        assert_eq!(h.code("/act/sdrs-tenant/x"), 404, "[{name}] the wipe removed the tenant object");
        assert_eq!(h.json("/act/sdrs/a")["k"], "v", "[{name}] the reset applied the seeds again");

        // A manifest broken after boot: 500 before the wipe, nothing wiped.
        assert_eq!(h.put_obj("sdrs-tenant/y", None, r#"{"k":2}"#) / 100, 2);
        let manifest = b.path().join("restact-seed.json");
        std::fs::write(&manifest, "{ broken").unwrap();
        let (c, body) = h.reset();
        assert_eq!(c, 500, "[{name}] a manifest that no longer plans refuses the reset: {body}");
        assert_eq!(h.code("/act/sdrs-tenant/y"), 200, "[{name}] nothing was wiped");
        assert_eq!(h.code("/act/sdrs/a"), 200, "[{name}] the seeded object is still there");
        std::fs::write(&manifest, &m).unwrap();
        assert_eq!(h.reset().0, 200, "[{name}] the repaired manifest resets again");
    }
}

fn a_required_entry_that_fails_after_the_wipe_answers_500_and_the_host_keeps_serving() {
    require_js!();
    let m = man(vec![
        json!({ "object": "sdrf/a", "members": { "k": "v" } }),
        json!({ "verb": "sdrf:go", "module": "s.js" }),
    ]);
    let b = bundle(&m, &[("s.js", JS_HELLO.as_bytes())]);
    for (name, backend) in BACKENDS {
        // The bundle is shared by both backends and the failure below breaks its script.
        std::fs::write(b.path().join("s.js"), JS_HELLO).unwrap();
        let d = scratch();
        let env = [backend, &[("RESTACT_ADMIN_RESET", "public")]].concat();
        let h = boot(d.path(), &Opts { dirs: Some(&one(&b)), env: &env, ..Default::default() });
        assert_eq!(h.code("/act/sdrf:go/meta"), 200, "[{name}] control: the script verb is seeded at boot");
        assert_eq!(h.put_obj("sdrf-tenant/x", None, r#"{"k":1}"#) / 100, 2);
        // The file still plans (it is readable and small) but no longer compiles: the failure is at apply.
        std::fs::write(b.path().join("s.js"), "function invoke( {{{").unwrap();
        let (c, body) = h.reset();
        assert_eq!(c, 500, "[{name}] {body}");
        assert!(body.contains("store reset"), "[{name}] the detail says the store was reset: {body}");
        assert_eq!(h.code("/act/sdrf-tenant/x"), 404, "[{name}] the wipe happened");
        assert_eq!(h.code("/healthz"), 200, "[{name}] the host keeps serving");
        assert_eq!(h.code("/act/sdrf/a"), 200, "[{name}] entries before the failure stay applied");
    }
}

// ---- 15: audit ---------------------------------------------------------------------------------

fn audit_counts_seeds_as_host_bootstrap_only_with_the_same_seed_dirs() {
    require_js!();
    let m = man(vec![
        json!({ "object": "sdaud" }),
        json!({ "object": "sdaudp", "members": { "$policy": { "read": ["public"], "write": ["public"] } } }),
        json!({ "verb": "sdaud/{id}:act", "module": "act.js" }),
        json!({ "verb": "sdaudp/{id}:act", "module": "act.js" }),
    ]);
    let b = bundle(&m, &[("act.js", JS_HELLO.as_bytes())]);
    for (name, backend) in BACKENDS {
        let d = scratch();
        // Auth with implicit binding: the ancestor guard is off, so a tenant's descendant under a seed exists.
        let env = [backend, &[("RESTACT_JWT_SECRET", SECRET), ("RESTACT_OBJECT_BINDING", "implicit")]].concat();
        {
            let h = boot(d.path(), &Opts { dirs: Some(&one(&b)), env: &env, ..Default::default() });
            let alice = mint("alice", d.path());
            assert_eq!(
                h.put_obj("sdaud/one", Some(&alice), r#"{"k":"v"}"#) / 100,
                2,
                "[{name}] a tenant instance under the seeded binding object"
            );
            assert_eq!(
                h.put_obj("sdaudp/one", Some(&alice), r#"{"k":"v"}"#) / 100,
                2,
                "[{name}] a tenant instance under the seeded $policy object"
            );
        }
        // The audit lists claims only while the ancestor guard is on, so it runs under strict binding.
        let aenv = [backend, &[("RESTACT_JWT_SECRET", SECRET), ("RESTACT_OBJECT_BINDING", "strict")]].concat();
        let denv: Vec<(&str, &str)> =
            aenv.iter().copied().chain([("RESTACT_DATA_DIR", d.path().to_str().unwrap())]).collect();
        let sd = one(&b);
        let with_dirs: Vec<(&str, &str)> = denv.iter().copied().chain([("RESTACT_SEED_DIRS", sd.as_str())]).collect();
        let cwd = scratch();
        let (c, out, err) = run_cli(&["audit", "ancestry"], &with_dirs, cwd.path());
        assert_eq!(c, 0, "[{name}] the seeded state audits clean with the same RESTACT_SEED_DIRS:\n{out}\n{err}");
        assert_eq!(out.lines().last().unwrap_or(""), DONE_CLEAN, "[{name}]\n{out}");
        assert!(
            out.lines().any(|l| l.contains("claimed ancestor sdaud owner") && l.contains("class host-bootstrap")),
            "[{name}] the seeds are listed as host-bootstrap:\n{out}"
        );
        assert!(
            out.lines().any(|l| l.contains("claimed ancestor sdaudp owner") && l.contains("class host-bootstrap")),
            "[{name}] the seed with a $policy is host-bootstrap:\n{out}"
        );

        // Without the seed directories nothing matches: the seeds are counted.
        let (c, out, err) = run_cli(&["audit", "ancestry"], &denv, cwd.path());
        assert_eq!(c, 3, "[{name}] without RESTACT_SEED_DIRS the seeded objects are counted:\n{out}\n{err}");
        assert_ne!(out.lines().last().unwrap_or(""), DONE_CLEAN, "[{name}]");

        // A plan error is exit 1 and prints nothing on stdout.
        let bad = bundle("{ not json", &[]);
        let bd = one(&bad);
        let bad_env: Vec<(&str, &str)> = denv.iter().copied().chain([("RESTACT_SEED_DIRS", bd.as_str())]).collect();
        let (c, out, err) = run_cli(&["audit", "ancestry"], &bad_env, cwd.path());
        assert_eq!(c, 1, "[{name}] a plan error is exit 1: {err}");
        assert!(out.trim().is_empty(), "[{name}] and nothing reaches stdout: {out}");
    }
}

fn audit_does_not_count_a_seed_whose_policy_a_tenant_changed_as_host_bootstrap() {
    require_js!();
    let m = man(vec![
        json!({ "object": "sdaudq", "members": { "$policy": { "read": ["public"], "write": ["public"] } } }),
        json!({ "verb": "sdaudq/{id}:act", "module": "act.js" }),
    ]);
    let b = bundle(&m, &[("act.js", JS_HELLO.as_bytes())]);
    for (name, backend) in BACKENDS {
        let d = scratch();
        // Only the seed's owner (anonymous) may write its $policy, so the change is made on the open host before
        // authentication is configured; a tenant then writes under the changed seed.
        {
            let h = boot(d.path(), &Opts { dirs: Some(&one(&b)), env: backend, ..Default::default() });
            let changed = r#"{"$policy":{"read":["public"],"write":["public","sub:alice"]}}"#;
            let (c, body) = h.req("PUT", "/act/sdaudq", None, "application/json", changed.as_bytes());
            assert_eq!(c / 100, 2, "[{name}] the seeded policy is changed: {c} {body}");
        }
        let env = [backend, &[("RESTACT_JWT_SECRET", SECRET), ("RESTACT_OBJECT_BINDING", "implicit")]].concat();
        {
            let h = boot(d.path(), &Opts { env: &env, ..Default::default() });
            let alice = mint("alice", d.path());
            assert_eq!(
                h.put_obj("sdaudq/one", Some(&alice), r#"{"k":"v"}"#) / 100,
                2,
                "[{name}] a tenant instance under the seeded object"
            );
        }
        let sd = one(&b);
        let denv: Vec<(&str, &str)> =
            [backend, &[("RESTACT_JWT_SECRET", SECRET), ("RESTACT_OBJECT_BINDING", "strict")]]
                .concat()
                .into_iter()
                .chain([("RESTACT_DATA_DIR", d.path().to_str().unwrap()), ("RESTACT_SEED_DIRS", sd.as_str())])
                .collect();
        let cwd = scratch();
        let (c, out, err) = run_cli(&["audit", "ancestry"], &denv, cwd.path());
        assert_eq!(c, 3, "[{name}] a seed object whose policy was changed is a claim, not bootstrap:\n{out}\n{err}");
        assert!(out.lines().any(|l| l.contains("sdaudq")), "[{name}] the object is named in the audit:\n{out}");
        assert!(
            !out.lines().any(|l| l.contains("claimed ancestor sdaudq owner") && l.contains("class host-bootstrap")),
            "[{name}] it is not listed as host-bootstrap:\n{out}"
        );
    }
}

fn audit_refuses_a_malformed_route_byte_bound_as_a_configuration_error() {
    require_js!();
    let m = man(vec![json!({ "object": "sdaudr" })]);
    let b = bundle(&m, &[]);
    let d = scratch();
    let cwd = scratch();
    let sd = one(&b);
    // The audit opens the store before it plans, so the directory holds a real store.
    drop(boot(d.path(), &Opts { dirs: Some(&sd), ..Default::default() }));
    let env = [
        ("RESTACT_DATA_DIR", d.path().to_str().unwrap()),
        ("RESTACT_SEED_DIRS", sd.as_str()),
        ("RESTACT_MAX_ROUTE_BYTES", "lots"),
    ];
    let (c, out, err) = run_cli(&["audit", "ancestry"], &env, cwd.path());
    assert_eq!(
        c, 2,
        "a malformed RESTACT_MAX_ROUTE_BYTES is a configuration error like the audit's others:\n{out}\n{err}"
    );
    assert!(err.contains("RESTACT_MAX_ROUTE_BYTES"), "the refusal names the variable: {err}");
}

// ---- 16: both backends agree -------------------------------------------------------------------

fn in_process_and_process_isolation_store_the_same_state() {
    require_js!();
    let m = man(vec![
        json!({ "verb": "sdiso:a", "module": "ok.js", "exec": "role:editor", "object": "allow" }),
        json!({ "verb": "sdiso/{id}:b", "module": "ok.js", "kind": "function", "produces": "text/plain" }),
        json!({ "object": "sdiso/o", "members": { "k": "v", "$policy": { "read": ["public"], "write": ["owner"] } }, "text": { "body": "t.txt" } }),
    ]);
    let b = bundle(&m, &[("ok.js", JS_HELLO.as_bytes()), ("t.txt", b"text")]);
    let mut snaps = vec![];
    for (_, backend) in BACKENDS {
        let d = scratch();
        let h = boot(d.path(), &Opts { dirs: Some(&one(&b)), env: backend, ..Default::default() });
        snaps.push(snapshot(&h, &["sdiso:a", "sdiso/{id}:b"], &["sdiso/o"]));
    }
    assert_eq!(snaps[0], snaps[1], "the records and objects do not depend on the executor backend");
}

#[test]
fn seed_dirs_batch_01() {
    batch!(
        unset_or_empty_variable_seeds_nothing_and_the_tiers_still_register,
        examples_switch_alone_seeds_nothing,
        object_entries_are_written_as_anonymous_with_members_text_and_policy_as_written,
        script_entries_get_the_documented_defaults_and_options,
    );
}

#[test]
fn seed_dirs_batch_02() {
    batch!(
        wasm_entries_deploy_with_their_grants_and_calls,
        a_restart_over_the_same_data_dir_reapplies_without_duplicating,
        a_route_a_tenant_deployed_first_is_refused_and_keeps_its_owner,
        strict_binding_refuses_a_seed_on_a_tenant_anchor_and_creates_an_absent_one,
    );
}

#[test]
fn seed_dirs_batch_03() {
    batch!(
        a_tenant_object_whose_policy_excludes_anonymous_refuses_the_seed,
        every_plan_error_exits_one_and_writes_nothing,
        a_refused_plan_under_process_isolation_also_exits_one,
        a_fifo_named_as_a_module_or_text_file_is_refused_promptly,
    );
}

#[test]
fn seed_dirs_batch_04() {
    batch!(
        symlinks_inside_the_root_resolve_including_a_configmap_layout,
        objects_and_verbs_under_the_secrets_mount_are_refused_at_plan,
        a_script_over_256_kib_and_a_module_over_10_mib_are_refused_at_plan,
        optional_entries_with_a_missing_file_or_an_absent_tier_skip_and_the_boot_is_healthy,
    );
}

#[test]
fn seed_dirs_batch_05() {
    batch!(
        a_hook_seeded_in_an_earlier_directory_fires_on_an_object_seeded_in_a_later_one,
        reset_applies_the_seeds_again_and_a_broken_manifest_wipes_nothing,
        a_required_entry_that_fails_after_the_wipe_answers_500_and_the_host_keeps_serving,
        audit_counts_seeds_as_host_bootstrap_only_with_the_same_seed_dirs,
    );
}

#[test]
fn seed_dirs_batch_06() {
    batch!(
        audit_does_not_count_a_seed_whose_policy_a_tenant_changed_as_host_bootstrap,
        audit_refuses_a_malformed_route_byte_bound_as_a_configuration_error,
        in_process_and_process_isolation_store_the_same_state,
    );
}
