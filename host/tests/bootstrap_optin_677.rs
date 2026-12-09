//! restact#677 (Chris, 2026-10-27, R1): example content is OFF by default and `RESTACT_EXAMPLES`
//! turns it on. Example content is everything `bootstrap_all` seeds: the demo verbs, the JS and
//! Python example verbs with their backing objects, the project docs as `docs/<page>` objects and
//! `docs:renderHTML`/`docs:renderPDF`. The JS and Python RUNNERS are not example content: they are
//! the scripting tiers and register whenever their files exist.
//!
//! Black-box: every case runs the real `restactd` binary, with the example files present (the
//! checkout's built artifacts and the fixture docs tree), on both executor backends.
//!
//! The switch reads like `RESTACT_DEMO_NATIVE` and `RESTACT_BUILTIN_SITE` (`env_bool`): `1` or
//! `true`, trimmed, case-insensitive. Any other value, including a junk one, reads as off and the
//! host still starts.
//!
//! Needs the JS runner, the demo and render-html example verbs (`RESTACT_REQUIRE_JS=1` /
//! `RESTACT_REQUIRE_DEMO=1` turn a missing one into a failure). Run:
//! `cargo test -p restactd --test bootstrap_optin_677`.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic, dead_code)]

#[path = "common/private_tempdir.rs"]
mod private_tempdir;
#[path = "../src/tests/require_artifact.rs"]
mod require_artifact;
#[path = "common/shared_compile_cache.rs"]
mod shared_compile_cache;

use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const PROCESS: &[(&str, &str)] = &[("RESTACT_ISOLATION", "process")];
const INPROC: &[(&str, &str)] = &[];
const BACKENDS: [(&str, &[(&str, &str)]); 2] = [("in-process", INPROC), ("process", PROCESS)];
const JS_HELLO: &str = r#"function invoke(i){ return "hello"; }"#;

fn manifest() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

fn example(rel: &str) -> Option<PathBuf> {
    [manifest().join("..").join(rel), manifest().join("../../../..").join(rel)].into_iter().find(|p| p.exists())
}

macro_rules! require_artifacts {
    () => {
        if example("examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm").is_none() {
            require_artifact::missing(require_artifact::Artifact::Js, "js_runner.wasm");
            return;
        }
        if example("examples/py-runner/target/wasm32-wasip2/release/py_runner.wasm").is_none() {
            require_artifact::missing(require_artifact::Artifact::Py, "py_runner.wasm");
            return;
        }
        if example("examples/demo/target/wasm32-wasip1/release/demo.wasm").is_none()
            || example("examples/render-html/target/wasm32-wasip1/release/render_html.wasm").is_none()
        {
            require_artifact::missing(require_artifact::Artifact::Demo, "demo.wasm / render_html.wasm");
            return;
        }
    };
}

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
    ureq::Agent::config_builder().timeout_global(Some(Duration::from_secs(60))).http_status_as_error(false).build().into()
}

struct Host {
    child: Child,
    base: String,
    stdout: Log,
    stderr: Log,
}

impl Host {
    fn output(&self) -> String {
        format!("{}\n{}", text(&self.stdout), text(&self.stderr))
    }
    fn call(&self, method: &str, path: &str, ctype: &str, body: &[u8]) -> u16 {
        let r = ureq::http::Request::builder()
            .method(method)
            .uri(format!("{}{path}", self.base))
            .header("Content-Type", ctype)
            .body(body)
            .unwrap();
        agent().run(r).expect("request").status().as_u16()
    }
    fn get(&self, path: &str) -> u16 {
        self.call("GET", path, "application/json", b"")
    }
    /// The demo verb is an action; the body is incidental.
    fn demo_run(&self) -> u16 {
        self.call("POST", "/v1/demo:run", "text/plain", b"count w x y z")
    }
    fn deploy_js(&self, verb: &str) -> u16 {
        let q = format!("/v1/modules?verb={verb}&kind=action&lang=text/javascript&wall_ms=30000");
        self.call("POST", &q, "text/javascript", JS_HELLO.as_bytes())
    }
    fn deploy_py(&self, verb: &str) -> u16 {
        let q = format!("/v1/modules?verb={verb}&kind=function&lang=text/x-python&wall_ms=30000");
        self.call("POST", &q, "text/x-python", b"def invoke(input):\n    return 'hello'\n")
    }
    fn reset(&self) -> u16 {
        self.call("POST", "/admin/reset", "application/json", b"")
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

/// Boot a host over `dir` with the example files present and `RESTACT_EXAMPLES` set per `examples`
/// (`None` leaves it unset). `extra` is appended last.
fn boot(dir: &Path, examples: Option<&str>, extra: &[(&str, &str)]) -> Host {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_restactd"));
    cmd.env("RESTACT_BIND", "127.0.0.1:0")
        .env_remove("RESTACT_DATABASE_URL")
        .env_remove("RESTACT_ISOLATION")
        .env_remove("RESTACT_JWT_SECRET")
        .env_remove("RESTACT_OBJECT_BINDING")
        .env_remove("RESTACT_ADMIN_RESET")
        .env_remove("RESTACT_EXAMPLES")
        .env("RESTACT_DATA_DIR", dir)
        .env("RESTACT_DOCS_DIR", manifest().join("../scripts/fixtures/docs"))
        .env("RESTACT_SITE_DIR", manifest().join("../site"))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for (k, rel) in [
        ("RESTACT_DEMO_WASM", "examples/demo/target/wasm32-wasip1/release/demo.wasm"),
        ("RESTACT_RENDER_WASM", "examples/render-html/target/wasm32-wasip1/release/render_html.wasm"),
        ("RESTACT_RENDER_PDF_WASM", "examples/render-pdf/target/wasm32-wasip1/release/render_pdf.wasm"),
        ("RESTACT_JS_RUNNER_WASM", "examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm"),
        ("RESTACT_PY_RUNNER_WASM", "examples/py-runner/target/wasm32-wasip2/release/py_runner.wasm"),
    ] {
        if let Some(p) = example(rel) {
            cmd.env(k, p);
        }
    }
    if let Some(v) = examples {
        cmd.env("RESTACT_EXAMPLES", v);
    }
    for (k, v) in extra {
        cmd.env(k, v);
    }
    // Held until the host is healthy, so a cold runner compile is not repeated by every host booted at once.
    let runners: Vec<_> = [("javascript", "examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm"), ("python", "examples/py-runner/target/wasm32-wasip2/release/py_runner.wasm")]
        .into_iter()
        .filter_map(|(tier, rel)| example(rel).map(|p| (tier, p)))
        .collect();
    let warm = shared_compile_cache::first_compile_lock(&cmd, &runners);
    let mut child = cmd.spawn().expect("spawn restactd");
    let stdout = reader(child.stdout.take().unwrap());
    let stderr = reader(child.stderr.take().unwrap());
    let deadline = Instant::now() + Duration::from_secs(90);
    loop {
        if let Some(line) = text(&stdout).lines().find(|l| l.starts_with("REST:ACT host on http://")) {
            let port: u16 = line.rsplit(':').next().unwrap().parse().unwrap();
            let base = format!("http://127.0.0.1:{port}");
            let h = Instant::now() + Duration::from_secs(30);
            while ureq::get(&format!("{base}/healthz")).config().timeout_global(Some(Duration::from_secs(2))).build().call().is_err() {
                assert!(Instant::now() < h, "booted host never became healthy");
                std::thread::sleep(Duration::from_millis(30));
            }
            warm.warmed(&text(&stdout));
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

/// Control: with the switch on, every example surface answers, so a 404 under "off" is the switch
/// and not a missing file.
fn assert_examples_present(name: &str, h: &Host) {
    assert!(h.output().contains("bootstrapped"), "[{name}] a 'bootstrapped ...' line is printed:\n{}", h.output());
    assert_eq!(h.demo_run() / 100, 2, "[{name}] demo:run is deployed");
    assert_eq!(h.get("/v1/hello:greet"), 200, "[{name}] hello:greet is deployed");
    assert_eq!(h.get("/v1/whoami:me"), 200, "[{name}] whoami:me is deployed");
    assert_eq!(h.get("/v1/docs/README"), 200, "[{name}] the docs object is seeded");
    assert_eq!(h.get("/v1/docs/README:renderHTML"), 200, "[{name}] docs:renderHTML is deployed");
}

/// The switch is off: none of the example surfaces exist, and no boot line claims they do.
fn assert_examples_absent(name: &str, h: &Host) {
    let out = h.output();
    assert!(!out.contains("bootstrapped"), "[{name}] no 'bootstrapped ...' line is printed:\n{out}");
    assert_eq!(h.demo_run(), 404, "[{name}] no demo:run");
    assert_eq!(h.get("/v1/hello:greet"), 404, "[{name}] no hello:greet");
    assert_eq!(h.get("/v1/whoami:me"), 404, "[{name}] no whoami:me");
    assert_eq!(h.get("/v1/docs/README"), 404, "[{name}] no docs/<page> object");
    assert_eq!(h.get("/v1/docs/README:renderHTML"), 404, "[{name}] no docs:renderHTML");
    let disc = ureq::get(&format!("{}/.well-known/restact", h.base)).call().unwrap().into_body().read_to_string().unwrap();
    assert!(!disc.contains("docs:renderHTML"), "[{name}] discovery does not list docs:renderHTML");
    assert!(!disc.contains("hello:greet"), "[{name}] discovery does not list hello:greet");
}

// ---- 1. default off -------------------------------------------------------------------------------

#[test]
fn default_off_seeds_no_example_content_but_registers_the_runner() {
    require_artifacts!();
    for (name, backend) in BACKENDS {
        // Control: the same files, switch on, seed everything (so the absences below are the switch).
        let d = private_tempdir::private_tempdir();
        assert_examples_present(name, &boot(d.path(), Some("1"), backend));

        let d = private_tempdir::private_tempdir();
        let h = boot(d.path(), None, backend);
        assert_examples_absent(name, &h);
        // The JS runner is the scripting tier, not example content: a deploy still works.
        assert_eq!(h.deploy_js("mine:hello"), 201, "[{name}] the runner is registered with the switch off");
        assert_eq!(h.call("POST", "/v1/mine:hello", "application/json", b"{}"), 200, "[{name}] the deployed verb runs");
        assert_eq!(h.deploy_py("minepy:hello"), 201, "[{name}] the Python runner is registered with the switch off");
    }
}

// ---- 2. opt-in ------------------------------------------------------------------------------------

#[test]
fn examples_one_and_true_seed_everything_in_any_case_and_padding() {
    require_artifacts!();
    for (name, backend) in BACKENDS {
        for v in ["1", "true", "TRUE", "True", " 1 ", " true "] {
            let d = private_tempdir::private_tempdir();
            let h = boot(d.path(), Some(v), backend);
            assert_examples_present(&format!("{name} RESTACT_EXAMPLES={v:?}"), &h);
        }
    }
}

// ---- 3. strict parse (the same reading as RESTACT_DEMO_NATIVE: junk is off and the host starts) ---

#[test]
fn examples_yes_zero_empty_and_junk_all_mean_off_and_the_host_starts() {
    require_artifacts!();
    for (name, backend) in BACKENDS {
        // Control: the sibling switch reads the same junk as off and starts.
        let d = private_tempdir::private_tempdir();
        let h = boot(d.path(), None, &[backend, &[("RESTACT_DEMO_NATIVE", "yes")]].concat());
        assert!(h.get("/healthz") == 200, "[{name}] control: RESTACT_DEMO_NATIVE=yes starts");
        for v in ["yes", "0", "", "false", "on", "2", "enabled"] {
            let d = private_tempdir::private_tempdir();
            let h = boot(d.path(), Some(v), backend);
            assert_examples_absent(&format!("{name} RESTACT_EXAMPLES={v:?}"), &h);
        }
    }
}

// ---- 4. reset follows the switch ------------------------------------------------------------------

#[test]
fn admin_reset_with_the_switch_off_reseeds_nothing_and_with_it_on_reseeds() {
    require_artifacts!();
    for (name, backend) in BACKENDS {
        let admin = [backend, &[("RESTACT_ADMIN_RESET", "public")]].concat();

        let d = private_tempdir::private_tempdir();
        let h = boot(d.path(), None, &admin);
        assert_eq!(h.reset(), 200, "[{name}] reset is reachable (control: the route is configured)");
        assert_examples_absent(&format!("{name} off, after reset"), &h);
        assert_eq!(h.deploy_js("mine:hello"), 201, "[{name}] the runner is registered again after the reset");
        assert_eq!(h.deploy_py("minepy:hello"), 201, "[{name}] the Python runner is registered again after the reset");

        let d = private_tempdir::private_tempdir();
        let h = boot(d.path(), Some("1"), &admin);
        assert_eq!(h.demo_run() / 100, 2, "[{name}] control: seeded at boot");
        assert_eq!(h.reset(), 200);
        assert_eq!(h.demo_run() / 100, 2, "[{name}] on: reset re-seeds demo:run");
        assert_eq!(h.get("/v1/hello:greet"), 200, "[{name}] on: reset re-seeds hello:greet");
        assert_eq!(h.get("/v1/docs/README:renderHTML"), 200, "[{name}] on: reset re-seeds docs");
    }
}
