//! Install layout and script-runner lookup, black-box (design release.md 5.1-5.5, 5.7 cases 5-9,
//! 12, 13 and the boot lines; restact#485).
//!
//! Every case spawns the real `restactd` from a temp prefix `<tmp>/bin/restactd` (a link or copy of
//! `CARGO_BIN_EXE_restactd`) with the working directory set to a DIFFERENT temp directory. When
//! `<tmp>/share/restactd/` exists the layout is installed and the runners come from
//! `<tmp>/share/restactd/runners/`; with no share directory it is the checkout layout.
//!
//! Cases 10 and 11 (a pin mismatch withdraws the tier, a stored runner included) are restact#516
//! and already live in `oss2_discovery_truthfulness.rs`; this file does not repeat them. Case 12
//! (no pin, default file absent, stored runner kept) is pinned here because #516's file has no
//! such cell. Case 14 is the unit test in `host/src/tests/install_layout_tests.rs`; case 15 is the
//! print allowlist (`adr0100_b6_c7b_print_allowlist.rs`).
//!
//! The runner cases need the built components (`scripts/build-js-runner.sh`,
//! `scripts/build-py-runner.sh`, or `RESTACT_JS_RUNNER_WASM` / `RESTACT_PY_RUNNER_WASM` in the TEST
//! process' environment); without one they skip, and `RESTACT_REQUIRE_JS=1` /
//! `RESTACT_REQUIRE_PY=1` turn the skip into a failure. Those variables are stripped from the
//! host's own environment, so they only locate the file to copy into the temp prefix.
//!
//! Boot lines asserted (5.5), all on stdout:
//!   layout: installed (share <prefix>/share/restactd)    layout: checkout (cwd <cwd>)
//!   javascript: <path> sha256 <first 12 hex>…            javascript: off (<reason>)
//!   python: off (RESTACT_PY_RUNNER_WASM=off)             javascript: off (no runner at <path>)

use crate::bound_port;
use crate::drained;
use crate::kill_on_drop::{KillOnDrop, SpawnOwned};
use crate::private_tempdir;
use crate::shared_compile_cache;

use sha2::{Digest, Sha256};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const JS: &str = "text/javascript";
const PY: &str = "text/x-python";

// ---- runner discovery (as oss2_discovery_truthfulness.rs) ---------------------------------------

fn runner_path(var: &str, dir: &str, file: &str) -> Option<PathBuf> {
    if let Ok(p) = std::env::var(var) {
        let pb = PathBuf::from(p);
        if pb.exists() {
            return Some(pb);
        }
    }
    let default = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join(format!("../examples/{dir}/target/wasm32-wasip2/release/{file}"));
    default.exists().then_some(default)
}

fn js_runner_path() -> Option<PathBuf> {
    runner_path("RESTACT_JS_RUNNER_WASM", "js-runner", "js_runner.wasm")
}

fn py_runner_path() -> Option<PathBuf> {
    runner_path("RESTACT_PY_RUNNER_WASM", "py-runner", "py_runner.wasm")
}

macro_rules! require_runner {
    ($path_fn:ident, $require_var:literal, $what:literal) => {
        match $path_fn() {
            Some(p) => p,
            None => {
                let msg = concat!($what, " runner component is not built (scripts/build-*-runner.sh)");
                if std::env::var($require_var).as_deref() == Ok("1") {
                    panic!(concat!($require_var, "=1 but {}"), msg);
                }
                eprintln!("SKIP: {msg}");
                return;
            }
        }
    };
}

fn sha256_of(path: &Path) -> String {
    sha256_bytes(&std::fs::read(path).expect("read file"))
}

fn sha256_bytes(bytes: &[u8]) -> String {
    Sha256::digest(bytes).iter().map(|b| format!("{b:02x}")).collect()
}

// ---- the temp prefix ---------------------------------------------------------------------------

/// `<root>/bin/restactd`, and with `share` also `<root>/share/restactd/runners/`.
struct Prefix {
    root: tempfile::TempDir,
}

impl Prefix {
    fn new(share: bool, js: Option<&Path>, py: Option<&Path>) -> Self {
        // Under the target dir, the binary's own filesystem: a hard link there is free, whereas a
        // copy of the debug binary per test fills a tmpfs /tmp.
        // Cargo creates it only when it compiles the test; something may have cleared it since.
        std::fs::create_dir_all(env!("CARGO_TARGET_TMPDIR")).expect("create CARGO_TARGET_TMPDIR");
        let root = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).expect("prefix tempdir");
        let bin = root.path().join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let exe = bin.join("restactd");
        let src = env!("CARGO_BIN_EXE_restactd");
        // A hard link keeps the copy free; across filesystems fall back to a real copy. Never a
        // symlink: the layout resolves symlinks, which would send it back to target/debug.
        if std::fs::hard_link(src, &exe).is_err() {
            std::fs::copy(src, &exe).expect("copy restactd into the prefix");
        }
        let p = Prefix { root };
        if share {
            let runners = p.share().join("runners");
            std::fs::create_dir_all(&runners).unwrap();
            if let Some(js) = js {
                std::fs::copy(js, runners.join("js_runner.wasm")).unwrap();
            }
            if let Some(py) = py {
                std::fs::copy(py, runners.join("py_runner.wasm")).unwrap();
            }
        }
        p
    }

    fn canonical_root(&self) -> PathBuf {
        self.root.path().canonicalize().expect("canonical prefix")
    }

    fn exe(&self) -> PathBuf {
        self.root.path().join("bin/restactd")
    }

    fn share(&self) -> PathBuf {
        self.canonical_root().join("share/restactd")
    }
}

/// A working directory that is not under the prefix.
fn new_cwd() -> tempfile::TempDir {
    tempfile::tempdir().expect("cwd tempdir")
}

// ---- the host process --------------------------------------------------------------------------

/// Every variable a case could inherit from the developer's shell that changes the lookup.
const SCRUBBED: &[&str] = &[
    "RESTACT_JS_RUNNER_WASM",
    "RESTACT_PY_RUNNER_WASM",
    "RESTACT_JS_RUNNER_SHA",
    "RESTACT_PY_RUNNER_SHA",
    "RESTACT_REQUIRE_SCRIPT_TIERS",
    "RESTACT_SEED_DIRS",
    "RESTACT_DATA_DIR",
    "RESTACT_DATABASE_URL",
    "RESTACT_ISOLATION",
    "RESTACT_JWT_SECRET",
    "RESTACT_WORKER",
    "RESTACT_LOG",
    "RESTACT_LOG_FORMAT",
    "RESTACT_ACCESS_LOG",
    "RESTACT_COMPILE_CACHE_DIR",
    "OTEL_EXPORTER_OTLP_ENDPOINT",
    "OTEL_SDK_DISABLED",
];

/// The wall clock `deploy_source` asks for, and the host ceiling `Host::start` raises to match.
const VERB_WALL_MS: u64 = 120_000;

fn http() -> ureq::Agent {
    ureq::Agent::config_builder().http_status_as_error(false).proxy(None).build().into()
}

fn status_of(r: Result<ureq::http::Response<ureq::Body>, ureq::Error>) -> u16 {
    match r {
        Ok(resp) => resp.status().as_u16(),
        Err(ureq::Error::StatusCode(c)) => c,
        Err(e) => panic!("request failed to get a status: {e}"),
    }
}

fn drain(mut stream: impl Read + Send + 'static) -> Arc<Mutex<Vec<u8>>> {
    let log = Arc::new(Mutex::new(Vec::new()));
    let log2 = log.clone();
    std::thread::spawn(move || {
        let mut buf = [0u8; 8192];
        loop {
            match stream.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => log2.lock().expect("log mutex").extend_from_slice(&buf[..n]),
            }
        }
    });
    log
}

struct Host {
    child: KillOnDrop,
    base: String,
    stdout: Arc<Mutex<Vec<u8>>>,
    stderr: Arc<Mutex<Vec<u8>>>,
}

impl Host {
    /// Spawn `exe` with `cwd` as its working directory on `127.0.0.1:0` and wait for `/healthz`.
    fn start(exe: &Path, cwd: &Path, env: &[(&str, &str)]) -> Host {
        let mut cmd = Command::new(exe);
        cmd.current_dir(cwd)
            .env("RESTACT_BIND", "127.0.0.1:0")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            // These cases check which runner is served, not latency, and sibling tests can starve the
            // CI pod's CPU: the verb wall gets room, with the worker kill and request deadline above it.
            .env("RESTACT_MAX_VERB_WALL_MS", VERB_WALL_MS.to_string())
            .env("RESTACT_WORKER_TIMEOUT_MS", (VERB_WALL_MS + 30_000).to_string())
            .env("RESTACT_REQUEST_TIMEOUT_MS", (VERB_WALL_MS + 50_000).to_string());
        for k in SCRUBBED {
            cmd.env_remove(k);
        }
        for (k, v) in env {
            cmd.env(k, v);
        }
        // Held until the host is healthy, so a cold runner compile is not repeated by every host booted at once.
        let runners: Vec<_> = [("javascript", js_runner_path()), ("python", py_runner_path())]
            .into_iter()
            .filter_map(|(tier, p)| p.map(|p| (tier, p)))
            .collect();
        let warm = shared_compile_cache::first_compile_lock(&cmd, &runners);
        let mut child = cmd.spawn_owned().expect("spawn restactd");
        let stdout = drain(child.stdout.take().unwrap());
        let stderr = drain(child.stderr.take().unwrap());
        let port = bound_port::wait_for_bound_port(&mut child, &stdout, &stderr, Duration::from_secs(45));
        let base = format!("http://127.0.0.1:{port}");
        let deadline = Instant::now() + Duration::from_secs(45);
        loop {
            if let Ok(resp) = http().get(&format!("{base}/healthz")).call() {
                if resp.into_body().read_to_string().ok().as_deref() == Some("ok\n") {
                    break;
                }
            }
            assert!(Instant::now() < deadline, "restactd never became healthy; stderr:\n{}", text(&stderr));
            std::thread::sleep(Duration::from_millis(20));
        }
        warm.warmed(&text(&stdout));
        Host { child, base, stdout, stderr }
    }

    fn stdout_text(&self) -> String {
        text(&self.stdout)
    }

    fn stderr_text(&self) -> String {
        text(&self.stderr)
    }

    /// The first stdout line starting with `prefix`, or a panic that shows what was printed.
    fn line(&self, prefix: &str) -> String {
        let out = self.stdout_text();
        out.lines()
            .find(|l| l.starts_with(prefix))
            .unwrap_or_else(|| panic!("no stdout line starting with {prefix:?}; stdout:\n{out}"))
            .to_string()
    }

    fn languages(&self) -> Vec<String> {
        let body = http()
            .get(&format!("{}/.well-known/restact", self.base))
            .call()
            .expect("discovery")
            .into_body()
            .read_to_string()
            .expect("discovery body");
        let doc: serde_json::Value = serde_json::from_str(&body).expect("discovery json");
        doc["service"]["acceptedSourceLanguages"]
            .as_array()
            .expect("service.acceptedSourceLanguages")
            .iter()
            .map(|v| v.as_str().expect("language").to_string())
            .collect()
    }

    fn deploy_source(&self, route: &str, kind: &str, media: &str, src: &str) -> u16 {
        let url = format!(
            "{}/act/modules?verb={}&kind={kind}&lang={media}&wall_ms={VERB_WALL_MS}",
            self.base,
            route.replace('{', "%7B").replace('}', "%7D"),
        );
        status_of(http().post(&url).header("Content-Type", media).send(src))
    }

    fn get(&self, path: &str) -> (u16, String) {
        match http().get(&format!("{}{path}", self.base)).call() {
            Ok(r) => (r.status().as_u16(), r.into_body().read_to_string().unwrap_or_default()),
            Err(ureq::Error::StatusCode(c)) => (c, String::new()),
            Err(e) => panic!("transport: {e}"),
        }
    }

    fn post(&self, path: &str, body: &str) -> (u16, String) {
        match http().post(&format!("{}{path}", self.base)).send(body) {
            Ok(r) => (r.status().as_u16(), r.into_body().read_to_string().unwrap_or_default()),
            Err(ureq::Error::StatusCode(c)) => (c, String::new()),
            Err(e) => panic!("transport: {e}"),
        }
    }
}

impl Drop for Host {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        // A failing test shows why the host misbehaved, e.g. why a runner did not register (#1485).
        if std::thread::panicking() {
            eprintln!("--- host stderr ---\n{}", self.stderr_text());
        }
    }
}

fn text(log: &Arc<Mutex<Vec<u8>>>) -> String {
    String::from_utf8_lossy(&log.lock().expect("log mutex")).into_owned()
}

const JS_VERB: &str = r#"function invoke(i){ return "js:" + i; }"#;
const PY_VERB: &str = "def invoke(i):\n    return 'py:' + i\n";

// ---- boot lines (5.5): no runner needed --------------------------------------------------------

fn installed_layout_prints_the_share_dir() {
    let prefix = Prefix::new(true, None, None);
    let cwd = new_cwd();
    let host = Host::start(&prefix.exe(), cwd.path(), &[]);
    assert_eq!(host.line("layout:"), format!("layout: installed (share {})", prefix.share().display()));
}

fn checkout_layout_prints_the_working_directory() {
    // No share directory next to the binary: today's behaviour, and the line says so.
    let prefix = Prefix::new(false, None, None);
    let cwd = new_cwd();
    let host = Host::start(&prefix.exe(), cwd.path(), &[]);
    let cwd_canon = cwd.path().canonicalize().unwrap();
    assert_eq!(host.line("layout:"), format!("layout: checkout (cwd {})", cwd_canon.display()));
}

fn a_share_path_that_is_a_file_is_not_an_installed_layout() {
    let prefix = Prefix::new(false, None, None);
    std::fs::create_dir_all(prefix.canonical_root().join("share")).unwrap();
    std::fs::write(prefix.canonical_root().join("share/restactd"), b"not a directory").unwrap();
    let cwd = new_cwd();
    let host = Host::start(&prefix.exe(), cwd.path(), &[]);
    assert!(host.line("layout:").starts_with("layout: checkout ("), "{}", host.stdout_text());
}

fn installed_with_no_runners_says_where_it_looked_and_the_tier_is_off() {
    let prefix = Prefix::new(true, None, None);
    let cwd = new_cwd();
    let host = Host::start(&prefix.exe(), cwd.path(), &[]);
    let runners = prefix.share().join("runners");
    assert_eq!(
        host.line("javascript:"),
        format!("javascript: off (no runner at {})", runners.join("js_runner.wasm").display())
    );
    assert_eq!(
        host.line("python:"),
        format!("python: off (no runner at {})", runners.join("py_runner.wasm").display())
    );
    assert!(!host.languages().iter().any(|l| l == JS || l == PY), "{:?}", host.languages());
    assert_eq!(host.deploy_source("none:js", "function", JS, JS_VERB), 415);
    // A missing DEFAULT file is not a fault: no warning naming the variable.
    assert!(!host.stderr_text().contains("RESTACT_JS_RUNNER_WASM"), "{}", host.stderr_text());
}

fn checkout_with_no_runners_reports_the_cwd_relative_default() {
    let prefix = Prefix::new(false, None, None);
    let cwd = new_cwd();
    let host = Host::start(&prefix.exe(), cwd.path(), &[]);
    let js = host.line("javascript:");
    assert!(js.starts_with("javascript: off (no runner at ") && js.contains("js_runner.wasm"), "{js}");
    let py = host.line("python:");
    assert!(py.starts_with("python: off (no runner at ") && py.contains("py_runner.wasm"), "{py}");
    // The old lines are gone.
    assert!(!host.stdout_text().contains("registered JavaScript runtime"), "{}", host.stdout_text());
    assert!(!host.stdout_text().contains("registered Python runtime"), "{}", host.stdout_text());
}

// ---- case 9: off ---------------------------------------------------------------------------------

fn case9_python_off_omits_the_language_and_refuses_the_media_type() {
    // Provision the Python runner where it would be found so that `off` is what turns it away
    // (without a built runner the language is absent anyway; the boot line still pins `off`).
    let js = js_runner_path();
    let py = py_runner_path();
    let prefix = Prefix::new(true, js.as_deref(), py.as_deref());
    let cwd = new_cwd();
    let host = Host::start(&prefix.exe(), cwd.path(), &[("RESTACT_PY_RUNNER_WASM", "off")]);
    assert_eq!(host.line("python:"), "python: off (RESTACT_PY_RUNNER_WASM=off)");
    assert!(!host.languages().iter().any(|l| l == PY), "{:?}", host.languages());
    assert_eq!(host.deploy_source("off:py", "function", PY, PY_VERB), 415);
}

fn case9_off_is_case_and_padding_insensitive_and_per_tier() {
    let js = require_runner!(js_runner_path, "RESTACT_REQUIRE_JS", "JavaScript");
    let prefix = Prefix::new(true, Some(&js), py_runner_path().as_deref());
    let cwd = new_cwd();
    let host = Host::start(&prefix.exe(), cwd.path(), &[("RESTACT_PY_RUNNER_WASM", " OFF ")]);
    assert!(host.line("python:").starts_with("python: off ("), "{}", host.stdout_text());
    assert!(host.languages().iter().any(|l| l == JS), "turning Python off leaves JavaScript on");
    assert_eq!(host.deploy_source("offp:js", "function", JS, JS_VERB), 201);
}

// ---- case 5 and 6: installed, unrelated cwd ------------------------------------------------------

fn case5_installed_javascript_comes_from_the_share_dir_with_an_unrelated_cwd() {
    let js = require_runner!(js_runner_path, "RESTACT_REQUIRE_JS", "JavaScript");
    let prefix = Prefix::new(true, Some(&js), None);
    let cwd = new_cwd();
    let host = Host::start(&prefix.exe(), cwd.path(), &[]);
    assert_eq!(host.line("layout:"), format!("layout: installed (share {})", prefix.share().display()));
    let want = format!(
        "javascript: {} sha256 {}",
        prefix.share().join("runners/js_runner.wasm").display(),
        &sha256_of(&js)[..12]
    );
    let got = host.line("javascript:");
    assert!(got.starts_with(&want), "want a line starting {want:?}, got {got:?}");
    assert!(host.languages().iter().any(|l| l == JS), "{:?}", host.languages());
    assert_eq!(host.deploy_source("inst:js", "action", JS, JS_VERB), 201);
    assert_eq!(host.post("/act/inst:js", "x"), (200, "js:x".to_string()), "stderr:\n{}", host.stderr_text());
}

fn case5_installed_python_comes_from_the_share_dir_with_an_unrelated_cwd() {
    let py = require_runner!(py_runner_path, "RESTACT_REQUIRE_PY", "Python");
    let prefix = Prefix::new(true, None, Some(&py));
    let cwd = new_cwd();
    let host = Host::start(&prefix.exe(), cwd.path(), &[]);
    let want =
        format!("python: {} sha256 {}", prefix.share().join("runners/py_runner.wasm").display(), &sha256_of(&py)[..12]);
    let got = host.line("python:");
    assert!(got.starts_with(&want), "want a line starting {want:?}, got {got:?}");
    assert!(host.languages().iter().any(|l| l == PY), "{:?}", host.languages());
    assert_eq!(host.deploy_source("inst:py", "action", PY, PY_VERB), 201);
    assert_eq!(host.post("/act/inst:py", "x"), (200, "py:x".to_string()), "stderr:\n{}", host.stderr_text());
}

fn case5_both_tiers_are_listed_together() {
    let js = require_runner!(js_runner_path, "RESTACT_REQUIRE_JS", "JavaScript");
    let py = require_runner!(py_runner_path, "RESTACT_REQUIRE_PY", "Python");
    let prefix = Prefix::new(true, Some(&js), Some(&py));
    let cwd = new_cwd();
    let host = Host::start(&prefix.exe(), cwd.path(), &[]);
    let langs = host.languages();
    assert!(langs.iter().any(|l| l == JS) && langs.iter().any(|l| l == PY), "{langs:?}");
}

fn case6_installed_runner_reaches_the_process_isolation_worker() {
    let js = require_runner!(js_runner_path, "RESTACT_REQUIRE_JS", "JavaScript");
    let prefix = Prefix::new(true, Some(&js), None);
    let cwd = new_cwd();
    let data = private_tempdir::private_tempdir();
    let env = [("RESTACT_ISOLATION", "process"), ("RESTACT_DATA_DIR", data.path().to_str().unwrap())];
    let host = Host::start(&prefix.exe(), cwd.path(), &env);
    assert!(host.line("layout:").starts_with("layout: installed ("), "{}", host.stdout_text());
    assert_eq!(host.deploy_source("iso:js", "action", JS, JS_VERB), 201);
    assert_eq!(
        host.post("/act/iso:js", "w"),
        (200, "js:w".to_string()),
        "the worker ran the verb on the share-dir runner; stderr:\n{}",
        host.stderr_text()
    );
}

// ---- case 7: precedence, and the cwd is never consulted in installed mode -------------------------

/// Plant, under `cwd`, the checkout-default runner path holding bytes that are not the share copy.
fn plant_checkout_runner(cwd: &Path, bytes: &[u8]) -> PathBuf {
    let dir = cwd.join("examples/js-runner/target/wasm32-wasip2/release");
    std::fs::create_dir_all(&dir).unwrap();
    let p = dir.join("js_runner.wasm");
    std::fs::write(&p, bytes).unwrap();
    p
}

/// A valid empty component: a different file from any real runner.
const EMPTY_COMPONENT: &[u8] = b"\0asm\x0d\x00\x01\x00";

fn case7_the_share_copy_wins_over_a_runner_planted_in_the_cwd() {
    let js = require_runner!(js_runner_path, "RESTACT_REQUIRE_JS", "JavaScript");
    let prefix = Prefix::new(true, Some(&js), None);
    let cwd = new_cwd();
    let planted_bytes = py_runner_path().map(|p| std::fs::read(p).unwrap()).unwrap_or_else(|| EMPTY_COMPONENT.to_vec());
    plant_checkout_runner(cwd.path(), &planted_bytes);
    let host = Host::start(&prefix.exe(), cwd.path(), &[]);
    let line = host.line("javascript:");
    let share_hash = &sha256_of(&js)[..12];
    let planted_hash = &sha256_bytes(&planted_bytes)[..12];
    assert!(line.contains(share_hash), "the boot line carries the share copy's hash {share_hash}: {line}");
    assert!(!line.contains(planted_hash), "never the planted copy's hash {planted_hash}: {line}");
    assert_eq!(host.deploy_source("prec:js", "action", JS, JS_VERB), 201);
}

fn case7_security_installed_mode_never_falls_back_to_a_cwd_runner() {
    // The share directory has NO runner; the cwd holds a perfectly good one at the checkout
    // default. An installed binary must not pick it up: a planted file in a writable cwd would
    // otherwise become the interpreter TCB.
    let js = require_runner!(js_runner_path, "RESTACT_REQUIRE_JS", "JavaScript");
    let prefix = Prefix::new(true, None, None);
    let cwd = new_cwd();
    plant_checkout_runner(cwd.path(), &std::fs::read(&js).unwrap());
    let host = Host::start(&prefix.exe(), cwd.path(), &[]);
    assert!(!host.languages().iter().any(|l| l == JS), "{:?}", host.languages());
    assert_eq!(host.deploy_source("plant:js", "action", JS, JS_VERB), 415);
    assert!(host.line("javascript:").starts_with("javascript: off"), "{}", host.stdout_text());
}

fn case7_control_checkout_mode_still_uses_the_cwd_runner() {
    // Same planted file, no share directory: today's behaviour, unchanged. Makes the test above
    // mean something (the planted runner is a good one).
    let js = require_runner!(js_runner_path, "RESTACT_REQUIRE_JS", "JavaScript");
    let prefix = Prefix::new(false, None, None);
    let cwd = new_cwd();
    plant_checkout_runner(cwd.path(), &std::fs::read(&js).unwrap());
    let host = Host::start(&prefix.exe(), cwd.path(), &[]);
    assert!(host.languages().iter().any(|l| l == JS), "{:?}", host.languages());
    assert_eq!(host.deploy_source("ctl:js", "action", JS, JS_VERB), 201);
}

// ---- case 8: explicit path ----------------------------------------------------------------------

fn case8_an_explicit_path_overrides_the_share_dir() {
    let js = require_runner!(js_runner_path, "RESTACT_REQUIRE_JS", "JavaScript");
    let prefix = Prefix::new(true, Some(&js), None);
    let cwd = new_cwd();
    let other = tempfile::tempdir().unwrap();
    let elsewhere = other.path().join("custom_js.wasm");
    std::fs::copy(&js, &elsewhere).unwrap();
    let host = Host::start(&prefix.exe(), cwd.path(), &[("RESTACT_JS_RUNNER_WASM", elsewhere.to_str().unwrap())]);
    assert!(host.languages().iter().any(|l| l == JS));
    let line = host.line("javascript:");
    assert!(line.starts_with(&format!("javascript: {} sha256 ", elsewhere.display())), "{line}");
}

fn case8_an_unreadable_explicit_path_warns_and_turns_the_tier_off_without_falling_back() {
    let js = require_runner!(js_runner_path, "RESTACT_REQUIRE_JS", "JavaScript");
    let prefix = Prefix::new(true, Some(&js), None); // a good runner IS in the share dir
    let cwd = new_cwd();
    let missing = cwd.path().join("no/such/runner.wasm");
    let host = Host::start(&prefix.exe(), cwd.path(), &[("RESTACT_JS_RUNNER_WASM", missing.to_str().unwrap())]);
    let err = host.stderr_text();
    assert!(
        err.contains("RESTACT_JS_RUNNER_WASM") && err.contains(missing.to_str().unwrap()),
        "one warning naming the variable and the path; stderr:\n{err}"
    );
    assert!(host.line("javascript:").starts_with("javascript: off"), "{}", host.stdout_text());
    assert!(!host.languages().iter().any(|l| l == JS), "no fallback to the share dir: {:?}", host.languages());
    assert_eq!(host.deploy_source("exp:js", "action", JS, JS_VERB), 415);
}

// ---- case 12: no pin, default file absent, stored runner kept (characterization) ------------------

fn case12_a_source_build_whose_runner_file_has_gone_keeps_the_stored_runner() {
    // Not #516's pin rule: no pin and the DEFAULT file merely absent. The runner re-affirmed from
    // the stored verb stays, so a source build keeps serving its tier. Green today; pinned so the
    // withdraw rule cannot widen to "any tier without a file".
    let js = require_runner!(js_runner_path, "RESTACT_REQUIRE_JS", "JavaScript");
    let prefix = Prefix::new(false, None, None); // checkout layout
    let cwd = new_cwd();
    let data = private_tempdir::private_tempdir();
    let data_s = data.path().to_str().unwrap().to_string();
    {
        let host = Host::start(
            &prefix.exe(),
            cwd.path(),
            &[("RESTACT_DATA_DIR", &data_s), ("RESTACT_JS_RUNNER_WASM", js.to_str().unwrap())],
        );
        assert_eq!(host.deploy_source("keep:js", "action", JS, JS_VERB), 201);
        assert_eq!(host.post("/act/keep:js", "a"), (200, "js:a".to_string()));
    }
    let host = Host::start(&prefix.exe(), cwd.path(), &[("RESTACT_DATA_DIR", &data_s)]);
    assert!(host.languages().iter().any(|l| l == JS), "the stored runner keeps the tier: {:?}", host.languages());
    assert_eq!(host.post("/act/keep:js", "b"), (200, "js:b".to_string()));
    // The line is honest: the tier is on with the stored runner, so it must not say `off`.
    let line = host.line("javascript:");
    assert!(
        line.starts_with("javascript: stored runner kept (no runner at ")
            && line.ends_with(')')
            && line.contains("js_runner.wasm"),
        "{line}"
    );
    assert!(!line.contains("off"), "{line}");
    assert_eq!(host.deploy_source("keep:js2", "action", JS, JS_VERB), 201, "the tier is on for new deploys too");
}

fn case12_python_a_source_build_whose_runner_file_has_gone_keeps_the_stored_runner() {
    let py = require_runner!(py_runner_path, "RESTACT_REQUIRE_PY", "Python");
    let prefix = Prefix::new(false, None, None);
    let cwd = new_cwd();
    let data = private_tempdir::private_tempdir();
    let data_s = data.path().to_str().unwrap().to_string();
    {
        let host = Host::start(
            &prefix.exe(),
            cwd.path(),
            &[("RESTACT_DATA_DIR", &data_s), ("RESTACT_PY_RUNNER_WASM", py.to_str().unwrap())],
        );
        assert_eq!(host.deploy_source("keep:py", "action", PY, PY_VERB), 201);
        assert_eq!(host.post("/act/keep:py", "a"), (200, "py:a".to_string()));
    }
    let host = Host::start(&prefix.exe(), cwd.path(), &[("RESTACT_DATA_DIR", &data_s)]);
    assert!(host.languages().iter().any(|l| l == PY), "{:?}", host.languages());
    assert_eq!(host.post("/act/keep:py", "b"), (200, "py:b".to_string()));
    let line = host.line("python:");
    assert!(
        line.starts_with("python: stored runner kept (no runner at ")
            && line.ends_with(')')
            && line.contains("py_runner.wasm"),
        "{line}"
    );
    assert_eq!(host.deploy_source("keep:py2", "action", PY, PY_VERB), 201);
}

// ---- review r1: an explicit value withdraws the tier even with a stored runner and no pin --------

/// What the explicit value is for one case.
#[derive(Clone, Copy, Debug)]
enum Bad {
    Missing,
    Garbage,
    Off,
}

/// Boot 1 deploys a verb with the good runner; boot 2, same data dir, no pin, names `bad`
/// explicitly. release.md 5.1: an explicit value means that path only, never a fallback, so the
/// stored runner must not keep the tier on. 5.3: the already-deployed verb keeps running.
#[allow(clippy::too_many_arguments)]
fn explicit_value_withdraws_the_tier(
    runner: &Path,
    wasm_var: &str,
    media: &str,
    label: &str,
    src: &str,
    out_prefix: &str,
    bad: Bad,
    isolation: Option<&str>,
) {
    let prefix = Prefix::new(false, None, None);
    let cwd = new_cwd();
    let data = private_tempdir::private_tempdir();
    let data_s = data.path().to_str().unwrap().to_string();
    let junk_dir = tempfile::tempdir().unwrap();
    let mut base: Vec<(&str, String)> = vec![("RESTACT_DATA_DIR", data_s)];
    if let Some(iso) = isolation {
        base.push(("RESTACT_ISOLATION", iso.to_string()));
    }
    let as_refs =
        |v: &[(&str, String)]| -> Vec<(String, String)> { v.iter().map(|(k, x)| (k.to_string(), x.clone())).collect() };
    let start = |extra: Option<String>| {
        let mut all = as_refs(&base);
        if let Some(e) = extra {
            all.push((wasm_var.to_string(), e));
        }
        let pairs: Vec<(&str, &str)> = all.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
        Host::start(&prefix.exe(), cwd.path(), &pairs)
    };
    {
        let host = start(Some(runner.to_str().unwrap().to_string()));
        assert_eq!(host.deploy_source("exp:stored", "action", media, src), 201);
        assert_eq!(host.post("/act/exp:stored", "a"), (200, format!("{out_prefix}a")));
    }
    let value = match bad {
        Bad::Missing => junk_dir.path().join("no/such/runner.wasm").to_str().unwrap().to_string(),
        Bad::Garbage => {
            let p = junk_dir.path().join("garbage.wasm");
            std::fs::write(&p, b"this is not a wasm component").unwrap();
            p.to_str().unwrap().to_string()
        }
        Bad::Off => "off".to_string(),
    };
    let host = start(Some(value));
    let ctx = format!(
        "{bad:?} isolation={isolation:?}; stdout:
{}
stderr:
{}",
        host.stdout_text(),
        host.stderr_text()
    );
    assert!(
        !host.languages().iter().any(|l| l == media),
        "discovery must drop {media}: {:?} ({ctx})",
        host.languages()
    );
    assert_eq!(host.deploy_source("exp:fresh", "action", media, src), 415, "a new deploy is refused ({ctx})");
    let line = host.line(&format!("{label}:"));
    assert!(line.starts_with(&format!("{label}: off (")), "{line} ({ctx})");
    assert_eq!(
        host.post("/act/exp:stored", "b"),
        (200, format!("{out_prefix}b")),
        "the deployed verb keeps running ({ctx})"
    );
}

macro_rules! explicit_withdraw_rows {
    ($($name:ident: $runner:ident, $req:literal, $what:literal, $var:literal, $media:ident, $label:literal, $src:ident, $out:literal, $bad:expr, $iso:expr;)*) => {
        #[test]
        fn r1_explicit_withdraw_rows_matrix() {
            $(
                (|| {
                    let r = require_runner!($runner, $req, $what);
                    explicit_value_withdraws_the_tier(&r, $var, $media, $label, $src, $out, $bad, $iso);
                })();
            )*
        }
    };
}

explicit_withdraw_rows! {
    r1_js_missing_explicit_path_withdraws_the_stored_runner_in_process: js_runner_path, "RESTACT_REQUIRE_JS", "JavaScript", "RESTACT_JS_RUNNER_WASM", JS, "javascript", JS_VERB, "js:", Bad::Missing, None;
    r1_js_missing_explicit_path_withdraws_the_stored_runner_under_process_isolation: js_runner_path, "RESTACT_REQUIRE_JS", "JavaScript", "RESTACT_JS_RUNNER_WASM", JS, "javascript", JS_VERB, "js:", Bad::Missing, Some("process");
    r1_js_garbage_explicit_file_withdraws_the_stored_runner_in_process: js_runner_path, "RESTACT_REQUIRE_JS", "JavaScript", "RESTACT_JS_RUNNER_WASM", JS, "javascript", JS_VERB, "js:", Bad::Garbage, None;
    r1_js_garbage_explicit_file_withdraws_the_stored_runner_under_process_isolation: js_runner_path, "RESTACT_REQUIRE_JS", "JavaScript", "RESTACT_JS_RUNNER_WASM", JS, "javascript", JS_VERB, "js:", Bad::Garbage, Some("process");
    r1_js_off_withdraws_the_stored_runner_in_process: js_runner_path, "RESTACT_REQUIRE_JS", "JavaScript", "RESTACT_JS_RUNNER_WASM", JS, "javascript", JS_VERB, "js:", Bad::Off, None;
    r1_js_off_withdraws_the_stored_runner_under_process_isolation: js_runner_path, "RESTACT_REQUIRE_JS", "JavaScript", "RESTACT_JS_RUNNER_WASM", JS, "javascript", JS_VERB, "js:", Bad::Off, Some("process");
    r1_py_missing_explicit_path_withdraws_the_stored_runner_in_process: py_runner_path, "RESTACT_REQUIRE_PY", "Python", "RESTACT_PY_RUNNER_WASM", PY, "python", PY_VERB, "py:", Bad::Missing, None;
    r1_py_missing_explicit_path_withdraws_the_stored_runner_under_process_isolation: py_runner_path, "RESTACT_REQUIRE_PY", "Python", "RESTACT_PY_RUNNER_WASM", PY, "python", PY_VERB, "py:", Bad::Missing, Some("process");
    r1_py_garbage_explicit_file_withdraws_the_stored_runner_in_process: py_runner_path, "RESTACT_REQUIRE_PY", "Python", "RESTACT_PY_RUNNER_WASM", PY, "python", PY_VERB, "py:", Bad::Garbage, None;
    r1_py_garbage_explicit_file_withdraws_the_stored_runner_under_process_isolation: py_runner_path, "RESTACT_REQUIRE_PY", "Python", "RESTACT_PY_RUNNER_WASM", PY, "python", PY_VERB, "py:", Bad::Garbage, Some("process");
    r1_py_off_withdraws_the_stored_runner_in_process: py_runner_path, "RESTACT_REQUIRE_PY", "Python", "RESTACT_PY_RUNNER_WASM", PY, "python", PY_VERB, "py:", Bad::Off, None;
    r1_py_off_withdraws_the_stored_runner_under_process_isolation: py_runner_path, "RESTACT_REQUIRE_PY", "Python", "RESTACT_PY_RUNNER_WASM", PY, "python", PY_VERB, "py:", Bad::Off, Some("process");
}

// ---- case 13: no layout seeds from the cwd on its own ------------------------------------------

const HELLO_JS: &str = r#"function invoke(i){ return "hello from the cwd"; }"#;

/// An `examples` bundle in the cwd: `hello:greet` from `hello.js`.
fn plant_examples_bundle(cwd: &Path) {
    let dir = cwd.join("examples");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("hello.js"), HELLO_JS).unwrap();
    std::fs::write(
        dir.join("restact-seed.json"),
        r#"{"restact_seed":1,"entries":[{"verb":"hello:greet","kind":"function","module":"hello.js","compose":"deny","object":"allow","llm":"allow","optional":true}]}"#,
    )
    .unwrap();
}

fn case13_installed_mode_does_not_deploy_example_verbs_found_in_the_cwd() {
    // Unset RESTACT_SEED_DIRS seeds nothing in every layout (ADR-0193 D1). The runner is named
    // explicitly so the cwd's `examples` bundle is the only thing that differs from the controls.
    let js = require_runner!(js_runner_path, "RESTACT_REQUIRE_JS", "JavaScript");
    let prefix = Prefix::new(true, Some(&js), None);
    let cwd = new_cwd();
    plant_examples_bundle(cwd.path());
    let runner = prefix.share().join("runners/js_runner.wasm");
    let host = Host::start(&prefix.exe(), cwd.path(), &[("RESTACT_JS_RUNNER_WASM", runner.to_str().unwrap())]);
    assert!(host.languages().iter().any(|l| l == JS), "the tier is on, so the 404 is not for want of a runner");
    let (code, body) = host.get("/act/hello:greet");
    assert_eq!(code, 404, "no layout seeds from its working directory; body: {body}");
    assert!(!host.stdout_text().contains("seed: "), "{}", host.stdout_text());
    assert!(host.line("layout:").starts_with("layout: installed ("), "{}", host.stdout_text());
}

fn case13_an_explicit_seed_dir_does_deploy_in_installed_mode() {
    let js = require_runner!(js_runner_path, "RESTACT_REQUIRE_JS", "JavaScript");
    let prefix = Prefix::new(true, Some(&js), None);
    let cwd = new_cwd();
    plant_examples_bundle(cwd.path());
    let bundle = cwd.path().join("examples");
    let runner = prefix.share().join("runners/js_runner.wasm");
    let host = Host::start(
        &prefix.exe(),
        cwd.path(),
        &[("RESTACT_SEED_DIRS", bundle.to_str().unwrap()), ("RESTACT_JS_RUNNER_WASM", runner.to_str().unwrap())],
    );
    let (code, body) = host.get("/act/hello:greet");
    assert_eq!((code, body.contains("hello from the cwd")), (200, true), "stderr:\n{}", host.stderr_text());
    assert!(host.stdout_text().lines().any(|l| l.starts_with("seed: ")), "{}", host.stdout_text());
}

fn case13_control_checkout_mode_seeds_nothing_unset_and_resolves_a_relative_dir_against_the_cwd() {
    let js = require_runner!(js_runner_path, "RESTACT_REQUIRE_JS", "JavaScript");
    let prefix = Prefix::new(false, None, None);
    let cwd = new_cwd();
    plant_examples_bundle(cwd.path());
    let unset = Host::start(&prefix.exe(), cwd.path(), &[("RESTACT_JS_RUNNER_WASM", js.to_str().unwrap())]);
    let (code, _) = unset.get("/act/hello:greet");
    assert_eq!(code, 404, "checkout mode no longer seeds from the cwd on its own; stderr:\n{}", unset.stderr_text());
    drop(unset);
    let rel = Host::start(
        &prefix.exe(),
        cwd.path(),
        &[("RESTACT_SEED_DIRS", "examples"), ("RESTACT_JS_RUNNER_WASM", js.to_str().unwrap())],
    );
    let (code, _) = rel.get("/act/hello:greet");
    assert_eq!(code, 200, "a relative seed dir resolves against the working directory; stderr:\n{}", rel.stderr_text());
    assert!(rel.line("layout:").starts_with("layout: checkout ("), "{}", rel.stdout_text());
}

// ---- audit parity (release cut T1 delta): `restactd audit ancestry` reads the same seeds --------------

const AUDIT_SECRET: &str = "install-layout-485-secret-0123456789abcdef";

/// The repository's examples bundle: its manifest and the playground scripts it names.
fn repo_examples() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../examples")
}

/// Run `exe args` as a one-shot in `cwd`, with the scrubbed environment plus `env`.
fn run_once(exe: &Path, cwd: &Path, args: &[&str], env: &[(&str, &str)]) -> (i32, String, String) {
    let mut cmd = Command::new(exe);
    cmd.current_dir(cwd).args(args).stdin(Stdio::null());
    for k in SCRUBBED {
        cmd.env_remove(k);
    }
    cmd.env_remove("RESTACT_OBJECT_BINDING").env_remove("RESTACT_POLICY_INHERITANCE");
    for (k, v) in env {
        cmd.env(k, v);
    }
    let o = cmd.output().expect("run restactd");
    (
        o.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&o.stdout).into_owned(),
        String::from_utf8_lossy(&o.stderr).into_owned(),
    )
}

/// An installed host seeds the example verbs from an EXPLICIT seed dir on an HS256 store, and alice
/// writes `counters/alice1` below the anonymous `counters` backing object the seed created.
fn seed_counters_claim_installed(prefix: &Prefix, data: &Path) {
    let cwd = new_cwd();
    let examples = repo_examples();
    let runner = prefix.share().join("runners/js_runner.wasm");
    let env = [
        ("RESTACT_JWT_SECRET", AUDIT_SECRET),
        ("RESTACT_SEED_DIRS", examples.to_str().unwrap()),
        ("RESTACT_DATA_DIR", data.to_str().unwrap()),
        // Named explicitly: this helper seeds; the lookup is not what the audit cases test.
        ("RESTACT_JS_RUNNER_WASM", runner.to_str().unwrap()),
    ];
    let host = Host::start(&prefix.exe(), cwd.path(), &env);
    assert!(host.stdout_text().lines().any(|l| l.starts_with("seed: ")), "control: seeded\n{}", host.stdout_text());
    let (code, token, err) = run_once(
        &prefix.exe(),
        cwd.path(),
        &["token", "mint", "--sub", "alice", "--ttl", "10m"],
        &[("RESTACT_JWT_SECRET", AUDIT_SECRET)],
    );
    assert_eq!(code, 0, "token mint: {err}");
    let status = status_of(
        http()
            .put(&format!("{}/act/counters/alice1", host.base))
            .header("Authorization", &format!("Bearer {}", token.trim()))
            .header("Content-Type", "application/json")
            .send("{}"),
    );
    assert_eq!(status / 100, 2, "alice writes below counters: {status}");
}

fn audit_installed_mode_classifies_the_same_seeds_as_the_server() {
    let js = require_runner!(js_runner_path, "RESTACT_REQUIRE_JS", "JavaScript");
    let prefix = Prefix::new(true, Some(&js), None);
    let data = private_tempdir::private_tempdir();
    seed_counters_claim_installed(&prefix, data.path());

    let examples = repo_examples();
    let cwd = new_cwd();
    // The audit given the server's own seed dirs recognizes the claim as a seed's.
    let same = [
        ("RESTACT_JWT_SECRET", AUDIT_SECRET),
        ("RESTACT_SEED_DIRS", examples.to_str().unwrap()),
        ("RESTACT_DATA_DIR", data.path().to_str().unwrap()),
    ];
    let (code, out, err) = run_once(&prefix.exe(), cwd.path(), &["audit", "ancestry"], &same);
    assert_eq!(code, 0, "control: same seeds, no finding\n{out}\n{err}");
}

fn audit_installed_mode_never_takes_seeds_from_the_cwd() {
    // No host seeds from `examples` in its cwd on its own (case 13), so the audit must not recognize
    // them either: otherwise it would call a stranger's file "bootstrap".
    let js = require_runner!(js_runner_path, "RESTACT_REQUIRE_JS", "JavaScript");
    let prefix = Prefix::new(true, Some(&js), None);
    let data = private_tempdir::private_tempdir();
    seed_counters_claim_installed(&prefix, data.path());

    // A cwd that DOES hold byte-identical example sources and manifest at the checkout's own bundle location (`examples/`).
    let cwd = new_cwd();
    let dst = cwd.path().join("examples");
    let scripts = dst.join("playground/examples");
    std::fs::create_dir_all(&scripts).unwrap();
    std::fs::copy(repo_examples().join("restact-seed.json"), dst.join("restact-seed.json")).unwrap();
    for e in std::fs::read_dir(repo_examples().join("playground/examples")).unwrap() {
        let e = e.unwrap();
        if e.file_type().unwrap().is_file() {
            std::fs::copy(e.path(), scripts.join(e.file_name())).unwrap();
        }
    }
    let env = [("RESTACT_JWT_SECRET", AUDIT_SECRET), ("RESTACT_DATA_DIR", data.path().to_str().unwrap())];
    let (code, out, err) = run_once(&prefix.exe(), cwd.path(), &["audit", "ancestry"], &env);
    assert_eq!(code, 3, "nothing is seeded from the cwd, so the claim is counted\n{out}\n{err}");
    assert!(!out.contains("host-bootstrap"), "nothing is classed host-bootstrap\n{out}");

    // The checkout layout reads no cwd default either.
    let checkout = Prefix::new(false, None, None);
    let (code, out, err) = run_once(&checkout.exe(), cwd.path(), &["audit", "ancestry"], &env);
    assert_eq!(code, 3, "checkout mode seeds and recognises nothing from the cwd\n{out}\n{err}");
}

// ---- RESTACT_REQUIRE_SCRIPT_TIERS ----------------------------------------------------------------

/// The one `fatal:` line of a boot that must end with exit status 1 before the server listens.
fn refused(exe: &Path, cwd: &Path, env: &[(&str, &str)]) -> String {
    let mut cmd = Command::new(exe);
    cmd.current_dir(cwd)
        .env("RESTACT_BIND", "127.0.0.1:0")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for k in SCRUBBED {
        cmd.env_remove(k);
    }
    for (k, v) in env {
        cmd.env(k, v);
    }
    let _warm = shared_compile_cache::first_compile_lock(&cmd, &shared_compile_cache::env_runners(&cmd));
    let mut child = cmd.spawn_owned().expect("spawn restactd");
    let (out, mut out_reader) = drained::spawn_reader(child.stdout.take().unwrap());
    let (err, mut err_reader) = drained::spawn_reader(child.stderr.take().unwrap());
    let deadline = Instant::now() + Duration::from_secs(120);
    let status = loop {
        if let Some(st) = child.try_wait().expect("wait for restactd") {
            break Some(st);
        }
        if text(&out).contains("REST:ACT host on http://") || Instant::now() > deadline {
            break None;
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    if status.is_none() {
        let _ = child.kill();
        let _ = child.wait();
    }
    drained::finish(&mut out_reader, &out, "stdout");
    drained::finish(&mut err_reader, &err, "stderr");
    let (o, e) = (text(&out), text(&err));
    let st = status.unwrap_or_else(|| panic!("the host did not refuse to start; stdout:\n{o}\nstderr:\n{e}"));
    assert_eq!(st.code(), Some(1), "stderr:\n{e}");
    let fatal: Vec<&str> = e.lines().filter_map(|l| l.split_once("fatal: ").map(|(_, m)| m)).collect();
    assert_eq!(fatal.len(), 1, "one fatal line; stderr:\n{e}");
    fatal[0].to_string()
}

fn requires(tier: &str, name: &str, reason: &str) -> String {
    format!(
        "RESTACT_REQUIRE_SCRIPT_TIERS requires {tier}, but the {name} runner did not register: {reason}; refusing to start"
    )
}

fn a_required_tier_without_a_runner_file_refuses_the_boot_in_both_layouts() {
    let cwd = new_cwd();
    let installed = Prefix::new(true, None, None);
    for (tier, name, file) in [("js", "JavaScript", "js_runner.wasm"), ("python", "Python", "py_runner.wasm")] {
        let path = installed.share().join("runners").join(file);
        assert_eq!(
            refused(&installed.exe(), cwd.path(), &[("RESTACT_REQUIRE_SCRIPT_TIERS", tier)]),
            requires(tier, name, &format!("no runner at {}", path.display()))
        );
    }
    let checkout = Prefix::new(false, None, None);
    let line = refused(&checkout.exe(), cwd.path(), &[("RESTACT_REQUIRE_SCRIPT_TIERS", "js")]);
    assert!(
        line.starts_with(
            "RESTACT_REQUIRE_SCRIPT_TIERS requires js, but the JavaScript runner did not register: no runner at "
        ) && line.contains("js_runner.wasm"),
        "{line}"
    );
}

fn a_required_tier_that_is_turned_off_refuses_the_boot_on_both_backends() {
    let (prefix, cwd) = (Prefix::new(true, None, None), new_cwd());
    let data = private_tempdir::private_tempdir();
    let isolated = [("RESTACT_ISOLATION", "process"), ("RESTACT_DATA_DIR", data.path().to_str().unwrap())];
    for backend in [&[][..], &isolated[..]] {
        for (tier, var) in [("js", "RESTACT_JS_RUNNER_WASM"), ("python", "RESTACT_PY_RUNNER_WASM")] {
            let env = [backend, &[("RESTACT_REQUIRE_SCRIPT_TIERS", tier), (var, " Off ")]].concat();
            assert_eq!(
                refused(&prefix.exe(), cwd.path(), &env),
                format!(
                    "RESTACT_REQUIRE_SCRIPT_TIERS requires {tier}, but {var}=off turns that tier off; refusing to start"
                )
            );
        }
    }
}

fn a_required_tier_whose_named_file_cannot_register_refuses_the_boot_with_the_reason() {
    let (prefix, cwd) = (Prefix::new(true, None, None), new_cwd());
    let missing = cwd.path().join("missing.wasm");
    let line = refused(
        &prefix.exe(),
        cwd.path(),
        &[("RESTACT_REQUIRE_SCRIPT_TIERS", "js"), ("RESTACT_JS_RUNNER_WASM", missing.to_str().unwrap())],
    );
    assert!(line.contains(&format!("did not register: cannot read {}: ", missing.display())), "{line}");

    let junk = cwd.path().canonicalize().unwrap().join("junk.wasm");
    std::fs::write(&junk, b"not a component").unwrap();
    let env = [("RESTACT_REQUIRE_SCRIPT_TIERS", "js"), ("RESTACT_JS_RUNNER_WASM", junk.to_str().unwrap())];
    let line = refused(&prefix.exe(), cwd.path(), &env);
    let start = format!(
        "RESTACT_REQUIRE_SCRIPT_TIERS requires js, but the JavaScript runner did not register: {}: ",
        junk.display()
    );
    assert!(line.starts_with(&start) && line.len() > start.len() + "; refusing to start".len(), "{line}");

    let pin = "0".repeat(64);
    assert_eq!(
        refused(&prefix.exe(), cwd.path(), &[env[0], env[1], ("RESTACT_JS_RUNNER_SHA", &pin)]),
        requires(
            "js",
            "JavaScript",
            &format!(
                "sha256 of {} is {} but RESTACT_JS_RUNNER_SHA pins {pin}",
                junk.display(),
                sha256_bytes(b"not a component")
            )
        )
    );
}

fn a_malformed_tier_list_refuses_the_boot() {
    let (prefix, cwd) = (Prefix::new(true, None, None), new_cwd());
    for value in ["js,ruby", "JS", "javascript", "js,", ","] {
        assert_eq!(
            refused(&prefix.exe(), cwd.path(), &[("RESTACT_REQUIRE_SCRIPT_TIERS", value)]),
            format!(
                "RESTACT_REQUIRE_SCRIPT_TIERS='{value}' is not a comma-separated list of js and python; refusing to start"
            )
        );
    }
}

fn an_empty_tier_list_requires_nothing() {
    let (prefix, cwd) = (Prefix::new(true, None, None), new_cwd());
    let host = Host::start(&prefix.exe(), cwd.path(), &[("RESTACT_REQUIRE_SCRIPT_TIERS", " ")]);
    assert!(host.line("javascript:").starts_with("javascript: off (no runner at "), "{}", host.stdout_text());
}

fn a_refused_tier_leaves_the_store_unseeded() {
    let (prefix, cwd) = (Prefix::new(true, None, None), new_cwd());
    let seeds = cwd.path().join("seeds");
    std::fs::create_dir_all(&seeds).unwrap();
    let manifest = br#"{"restact_seed":1,"entries":[{"object":"seeded/note","members":{"n":1}}]}"#;
    std::fs::write(seeds.join("restact-seed.json"), manifest).unwrap();
    let data = private_tempdir::private_tempdir();
    let data_s = data.path().to_str().unwrap();
    let env = [("RESTACT_SEED_DIRS", seeds.to_str().unwrap()), ("RESTACT_DATA_DIR", data_s)];
    refused(&prefix.exe(), cwd.path(), &[env[0], env[1], ("RESTACT_REQUIRE_SCRIPT_TIERS", "js")]);
    {
        let host = Host::start(&prefix.exe(), cwd.path(), &[env[1]]);
        assert_eq!(host.get("/act/seeded/note").0, 404);
    }
    let host = Host::start(&prefix.exe(), cwd.path(), &env);
    assert_eq!(host.get("/act/seeded/note").0, 200, "the control: the same seeds apply when nothing is required");
}

fn required_tiers_that_register_boot() {
    let js = require_runner!(js_runner_path, "RESTACT_REQUIRE_JS", "JavaScript");
    let py = require_runner!(py_runner_path, "RESTACT_REQUIRE_PY", "Python");
    let (prefix, cwd) = (Prefix::new(true, Some(&js), Some(&py)), new_cwd());
    let host = Host::start(&prefix.exe(), cwd.path(), &[("RESTACT_REQUIRE_SCRIPT_TIERS", " js , python ,js")]);
    let languages = host.languages();
    assert!(languages.iter().any(|l| l == JS) && languages.iter().any(|l| l == PY), "{languages:?}");
}

fn a_stored_runner_does_not_satisfy_a_required_tier() {
    let js = require_runner!(js_runner_path, "RESTACT_REQUIRE_JS", "JavaScript");
    let (prefix, cwd) = (Prefix::new(false, None, None), new_cwd());
    let data = private_tempdir::private_tempdir();
    let data_s = data.path().to_str().unwrap();
    {
        let host = Host::start(
            &prefix.exe(),
            cwd.path(),
            &[("RESTACT_DATA_DIR", data_s), ("RESTACT_JS_RUNNER_WASM", js.to_str().unwrap())],
        );
        assert_eq!(host.deploy_source("keep:js", "action", JS, JS_VERB), 201);
    }
    let line =
        refused(&prefix.exe(), cwd.path(), &[("RESTACT_DATA_DIR", data_s), ("RESTACT_REQUIRE_SCRIPT_TIERS", "js")]);
    assert!(line.contains("the JavaScript runner did not register: no runner at "), "{line}");
}

fn a_required_tier_that_a_reset_cannot_register_leaves_the_host_serving() {
    let js = require_runner!(js_runner_path, "RESTACT_REQUIRE_JS", "JavaScript");
    let (prefix, cwd) = (Prefix::new(true, None, None), new_cwd());
    let named = cwd.path().join("named.wasm");
    std::fs::copy(&js, &named).unwrap();
    let env = [
        ("RESTACT_REQUIRE_SCRIPT_TIERS", "js"),
        ("RESTACT_JS_RUNNER_WASM", named.to_str().unwrap()),
        ("RESTACT_ADMIN_RESET", "public"),
    ];
    let host = Host::start(&prefix.exe(), cwd.path(), &env);
    assert!(host.languages().iter().any(|l| l == JS), "precondition: the tier is on");
    std::fs::remove_file(&named).unwrap();
    assert_eq!(host.post("/admin/reset", "").0, 200, "stderr:\n{}", host.stderr_text());
    assert!(!host.languages().iter().any(|l| l == JS), "the tier is gone: {:?}", host.languages());
    let deadline = Instant::now() + Duration::from_secs(10);
    while !host.stderr_text().contains("named by RESTACT_JS_RUNNER_WASM cannot be read") {
        assert!(Instant::now() < deadline, "the reset warns; stderr:\n{}", host.stderr_text());
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(host.get("/healthz").0, 200);
    assert_eq!(host.get("/readyz").0, 200);
}

#[test]
fn install_layout_boot_batch_07() {
    batch!(
        a_required_tier_without_a_runner_file_refuses_the_boot_in_both_layouts,
        a_required_tier_that_is_turned_off_refuses_the_boot_on_both_backends,
        a_required_tier_whose_named_file_cannot_register_refuses_the_boot_with_the_reason,
        a_malformed_tier_list_refuses_the_boot,
        an_empty_tier_list_requires_nothing,
    );
}

#[test]
fn install_layout_boot_batch_08() {
    batch!(
        a_refused_tier_leaves_the_store_unseeded,
        required_tiers_that_register_boot,
        a_stored_runner_does_not_satisfy_a_required_tier,
        a_required_tier_that_a_reset_cannot_register_leaves_the_host_serving,
    );
}

#[test]
fn install_layout_boot_batch_01() {
    batch!(
        installed_layout_prints_the_share_dir,
        checkout_layout_prints_the_working_directory,
        a_share_path_that_is_a_file_is_not_an_installed_layout,
        installed_with_no_runners_says_where_it_looked_and_the_tier_is_off,
    );
}

#[test]
fn install_layout_boot_batch_02() {
    batch!(
        checkout_with_no_runners_reports_the_cwd_relative_default,
        case9_python_off_omits_the_language_and_refuses_the_media_type,
        case9_off_is_case_and_padding_insensitive_and_per_tier,
        case5_installed_javascript_comes_from_the_share_dir_with_an_unrelated_cwd,
    );
}

#[test]
fn install_layout_boot_batch_03() {
    batch!(
        case5_installed_python_comes_from_the_share_dir_with_an_unrelated_cwd,
        case5_both_tiers_are_listed_together,
        case6_installed_runner_reaches_the_process_isolation_worker,
        case7_the_share_copy_wins_over_a_runner_planted_in_the_cwd,
    );
}

#[test]
fn install_layout_boot_batch_04() {
    batch!(
        case7_security_installed_mode_never_falls_back_to_a_cwd_runner,
        case7_control_checkout_mode_still_uses_the_cwd_runner,
        case8_an_explicit_path_overrides_the_share_dir,
        case8_an_unreadable_explicit_path_warns_and_turns_the_tier_off_without_falling_back,
    );
}

#[test]
fn install_layout_boot_batch_05() {
    batch!(
        case12_a_source_build_whose_runner_file_has_gone_keeps_the_stored_runner,
        case12_python_a_source_build_whose_runner_file_has_gone_keeps_the_stored_runner,
        case13_installed_mode_does_not_deploy_example_verbs_found_in_the_cwd,
        case13_an_explicit_seed_dir_does_deploy_in_installed_mode,
    );
}

#[test]
fn install_layout_boot_batch_06() {
    batch!(
        case13_control_checkout_mode_seeds_nothing_unset_and_resolves_a_relative_dir_against_the_cwd,
        audit_installed_mode_classifies_the_same_seeds_as_the_server,
        audit_installed_mode_never_takes_seeds_from_the_cwd,
    );
}
