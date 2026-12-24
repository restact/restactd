//! The reference host serves no website (ADR-0194): the stock binary ignores the old switch
//! variables, the removed surface is gone from the source and the worker-environment guard, and an
//! unmatched path gets the one 404 body.
//!
//! Run with `cargo test -p restactd --test protocol_misc -- no_builtin_site::`.

use crate::bound_port;
use crate::kill_on_drop::{KillOnDrop, SpawnOwned};
use crate::private_tempdir;

use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use bound_port::wait_for_bound_port;

/// The names ADR-0194 D1 removes. Assembled from parts so this file never matches its own scan.
fn removed_names() -> Vec<String> {
    vec![
        format!("with_{}_{}", "builtin", "site"),
        format!("RESTACT_{}_{}", "BUILTIN", "SITE"),
        format!("RESTACT_{}_{}", "SITE", "DIR"),
        format!("{}_{}", "repo", "doc"),
        format!("{}_{}", "site", "routes"),
    ]
}

fn http() -> ureq::Agent {
    ureq::Agent::config_builder().http_status_as_error(false).proxy(None).build().into()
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

struct HostProc {
    child: KillOnDrop,
    base: String,
    log: Arc<Mutex<Vec<u8>>>,
    _data: tempfile::TempDir,
}

impl HostProc {
    /// Spawn the stock binary in `cwd` with a fresh data dir; the old variables come only from `extra_env`.
    fn start(cwd: &Path, extra_env: &[(&str, &str)]) -> Self {
        let data = private_tempdir::private_tempdir();
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_restactd"));
        cmd.current_dir(cwd)
            .env("RESTACT_BIND", "127.0.0.1:0")
            .env("RESTACT_DATA_DIR", data.path())
            .env_remove(removed_names()[1].as_str())
            .env_remove(removed_names()[2].as_str())
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        for (k, v) in extra_env {
            cmd.env(k, v);
        }
        let mut child = cmd.spawn_owned().expect("spawn restactd");
        let out = drain(child.stdout.take().expect("piped stdout"));
        let log = drain(child.stderr.take().expect("piped stderr"));
        let port = wait_for_bound_port(&mut child, &out, &log, Duration::from_secs(45));
        let base = format!("http://127.0.0.1:{port}");
        let deadline = Instant::now() + Duration::from_secs(45);
        loop {
            if http().get(&format!("{base}/healthz")).call().is_ok() {
                break;
            }
            if let Ok(Some(st)) = child.try_wait() {
                let so_far = String::from_utf8_lossy(&log.lock().expect("log mutex")).into_owned();
                panic!("restactd exited ({st}) before becoming healthy; stderr:\n{so_far}");
            }
            if Instant::now() > deadline {
                let _ = child.kill();
                let _ = child.wait();
                panic!("restactd did not become healthy in time");
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        Self { child, base, log, _data: data }
    }

    fn send(&self, method: &str, path: &str) -> (u16, Option<String>, String) {
        let url = format!("{}{path}", self.base);
        let req = ureq::http::Request::builder().method(method).uri(&url).body(()).expect("request");
        match http().run(req) {
            Ok(resp) => {
                let status = resp.status().as_u16();
                let ctype = resp.headers().get("content-type").map(|v| v.to_str().unwrap().to_string());
                (status, ctype, resp.into_body().read_to_string().unwrap_or_default())
            }
            Err(e) => panic!(
                "{method} {path} failed: {e}; host stderr:\n{}",
                String::from_utf8_lossy(&self.log.lock().unwrap())
            ),
        }
    }
}

impl Drop for HostProc {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// ADR-0106 D4's body, byte for byte.
fn not_found_body(path: &str) -> String {
    format!(
        "{{\"detail\":\"no resource at {path}\",\"restact_code\":\"not-found\",\"restact_verb\":\"\",\"status\":404,\"title\":\"Not Found\",\"type\":\"about:blank\"}}"
    )
}

/// The old on-switch no longer turns anything on: the variables are ignored, so every former site
/// and working-directory path is the one 404, and a file in the working directory is never read.
fn the_removed_switch_variables_are_ignored_by_the_stock_binary() {
    let cwd = private_tempdir::private_tempdir();
    std::fs::create_dir_all(cwd.path().join("docs")).unwrap();
    std::fs::write(cwd.path().join("docs/probe.md"), b"NO-SITE-PROBE-DOC-CANARY").unwrap();
    let site_dir = private_tempdir::private_tempdir();
    std::fs::write(site_dir.path().join("index.html"), b"NO-SITE-INDEX-CANARY").unwrap();
    let names = removed_names();
    let host = HostProc::start(
        cwd.path(),
        &[(names[1].as_str(), "1"), (names[2].as_str(), site_dir.path().to_str().unwrap())],
    );

    // Control: the host is up and serving its real surface, so the 404s below are not a dead host.
    let (status, _, _) = host.send("GET", "/healthz");
    assert_eq!(status, 200, "GET /healthz must answer on a host started with the old variables");

    for path in ["/", "/index.html", "/playground.html", "/docs/probe.md", "/style.css", "/examples/hello.js"] {
        let (status, ctype, body) = host.send("GET", path);
        assert_eq!(status, 404, "GET {path} with the old switch set; body: {body}");
        assert_eq!(body, not_found_body(path), "GET {path}: the one 404 body, byte for byte");
        assert!(
            ctype.as_deref().is_some_and(|c| c.starts_with("application/problem+json")),
            "GET {path}: content-type {ctype:?}"
        );
        assert!(!body.contains("CANARY"), "GET {path} must serve no file; body: {body}");
    }
    let (status, _, body) = host.send("POST", "/index.html");
    assert_eq!(status, 404, "POST /index.html answers 404, not 405; body: {body}");
    assert_eq!(body, not_found_body("/index.html"));
}

fn host_src() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("src")
}

fn rs_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let mut entries: Vec<_> = std::fs::read_dir(dir).unwrap().map(|e| e.unwrap().path()).collect();
    entries.sort();
    for p in entries {
        if p.is_dir() {
            rs_files(&p, out);
        } else if p.extension().is_some_and(|e| e == "rs") {
            out.push(p);
        }
    }
}

/// No source under host/src (tests and comments included) names the removed surface.
fn no_source_names_the_removed_site_surface() {
    let mut files = Vec::new();
    rs_files(&host_src(), &mut files);
    assert!(files.len() > 50, "the scan must walk host/src, found {} files", files.len());
    let mut hits = Vec::new();
    for f in &files {
        let text = std::fs::read_to_string(f).unwrap();
        for name in removed_names() {
            if text.contains(&name) {
                hits.push(format!("{} names {name}", f.strip_prefix(host_src()).unwrap().display()));
            }
        }
    }
    assert!(hits.is_empty(), "the built-in site surface is removed, yet:\n{}", hits.join("\n"));
}

/// The worker-environment guard classifies variables the host reads; the removed ones are no longer
/// read, so they appear in no list.
fn the_worker_env_guard_lists_neither_removed_variable() {
    let text = std::fs::read_to_string(host_src().join("process_exec.rs")).unwrap();
    let names = removed_names();
    for var in [&names[1], &names[2]] {
        assert!(!text.contains(var.as_str()), "process_exec.rs still lists {var}");
    }
    assert!(!text.contains("\"site.rs\""), "process_exec.rs still lists the deleted site.rs as a server-only source");
}

/// The configuration reference documents no variable the host no longer reads.
fn the_configuration_reference_has_no_row_for_a_removed_variable() {
    let doc = Path::new(env!("CARGO_MANIFEST_DIR")).join("../docs/configuration.md");
    let text = std::fs::read_to_string(doc).unwrap();
    let names = removed_names();
    for var in [&names[1], &names[2]] {
        assert!(!text.contains(var.as_str()), "docs/configuration.md still documents {var}");
    }
}

/// The deleted module's file is gone.
fn the_site_module_file_is_deleted() {
    assert!(!host_src().join("site.rs").exists(), "host/src/site.rs must be deleted");
}

#[test]
fn no_builtin_site_batch_01() {
    batch!(
        the_removed_switch_variables_are_ignored_by_the_stock_binary,
        no_source_names_the_removed_site_surface,
        the_worker_env_guard_lists_neither_removed_variable,
    );
}

#[test]
fn no_builtin_site_batch_02() {
    batch!(the_configuration_reference_has_no_row_for_a_removed_variable, the_site_module_file_is_deleted,);
}
