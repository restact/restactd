//! ADR-0106 test plan step 9 — the stock binary's `RESTACT_BUILTIN_SITE`
//! wiring, which `configure_host()` (`host/src/lib.rs`) is meant to read
//! (D2). Process-level/black-box: spawns the REAL `restactd` binary
//! (`env!("CARGO_BIN_EXE_restactd")`) in a temporary working directory,
//! because `repo_doc`'s disclosure surface (`host/src/site.rs`) resolves
//! relative to the CHILD's own CWD, not this test process's — so this
//! harness sets `Command::current_dir` explicitly.
//!
//! Spawn shape follows `support/c7a_host.rs`'s `HostProc` (piped stderr on a
//! background reader, poll `/healthz` with a bounded deadline, kill on
//! `Drop`) and `adr0100_logbridge_credential_leak.rs`'s choice to define its
//! OWN local `HostProc` rather than thread a new parameter through the
//! five-file-shared `support/c7a_host.rs`: this file is the only caller that
//! needs a controlled `current_dir`, and `support/c7a_host.rs`'s own header
//! comment already documents its identity-line-vs-stolen-port precautions
//! as more machinery than a single-purpose harness needs (no retry-on-race
//! loop here, matching `adr0100_logbridge_credential_leak.rs`'s own
//! simpler local copy). The bind is `127.0.0.1:0` and the port comes off the
//! boot line via `support/bound_port.rs` (restact#465), not a reserved-and-dropped port.
//!
//! **GREEN, pinning D2's implementation.** `configure_host()` reads
//! `RESTACT_BUILTIN_SITE` and passes the result to `HostBuilder`'s
//! `builtin_site` switch, which governs whether the site/`repo_doc` are
//! mounted, so every case below that expects the site OFF — "unset", "=0",
//! "=yes", "`RESTACT_SITE_DIR` alone" — observes a 404. The "=1"/"=true"
//! cases are the positive control (the site answers with its real 200
//! response).
//!
//! Run with `cd host && cargo test --test adr0106_builtin_site_env`.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

#[path = "common/private_tempdir.rs"]
mod private_tempdir;

use std::io::Read;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// The test client: 4xx/5xx come back as ordinary responses (ureq 3 would otherwise turn them
/// into an `Err` that drops the body), and no proxy variable is honoured.
fn http() -> ureq::Agent {
    ureq::Agent::config_builder().http_status_as_error(false).proxy(None).build().into()
}

#[path = "common/shared_compile_cache.rs"]
mod shared_compile_cache;
#[path = "support/bound_port.rs"]
mod bound_port;
use bound_port::wait_for_bound_port;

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
    child: Child,
    base: String,
    log: Arc<Mutex<Vec<u8>>>,
    _data: tempfile::TempDir,
}

impl HostProc {
    /// Spawn `restactd` with CWD `cwd`, a fresh data dir, and
    /// `RESTACT_BUILTIN_SITE` scrubbed from the inherited environment unless
    /// `extra_env` sets it (so an ambient shell value never leaks into an
    /// "unset" case).
    fn start(cwd: &std::path::Path, extra_env: &[(&str, &str)]) -> Self {
        let data = private_tempdir::private_tempdir();
        let bin = env!("CARGO_BIN_EXE_restactd");
        let mut cmd = Command::new(bin);
        cmd.current_dir(cwd)
            .env("RESTACT_BIND", "127.0.0.1:0")
            .env("RESTACT_DATA_DIR", data.path())
            .env_remove("RESTACT_BUILTIN_SITE")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        for (k, v) in extra_env {
            cmd.env(k, v);
        }
        let warm = shared_compile_cache::first_compile_lock(&cmd, &shared_compile_cache::env_runners(&cmd));
        let mut child = cmd.spawn().expect("spawn restactd");
        let out = drain(child.stdout.take().expect("piped stdout"));
        let log = drain(child.stderr.take().expect("piped stderr"));
        // The port is the one the OS bound, read off the boot line, never one this
        // harness reserved and dropped (restact#465): a reserved-then-dropped port
        // can be taken by a parallel test's host before this child binds it.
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
                // Kill and reap this child by its own pid before panicking, so a boot that
                // never turns healthy leaves no orphan behind (restact#544).
                let _ = child.kill();
                let _ = child.wait();
                let so_far = String::from_utf8_lossy(&log.lock().expect("log mutex")).into_owned();
                panic!("restactd did not become healthy in time; stderr so far:\n{so_far}");
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        warm.warmed(&String::from_utf8_lossy(&out.lock().expect("out mutex")));
        Self { child, base, log, _data: data }
    }

    fn get(&self, path: &str) -> (u16, String) {
        match http().get(&format!("{}{path}", self.base)).call() {
            Ok(resp) => {
                let status = resp.status().as_u16();
                (status, resp.into_body().read_to_string().unwrap_or_default())
            }
            Err(e) => panic!("GET {path} failed to even get a status: {e}; host stderr:\n{}", self.stderr_text()),
        }
    }

    fn stderr_text(&self) -> String {
        String::from_utf8_lossy(&self.log.lock().expect("log mutex")).into_owned()
    }
}

impl Drop for HostProc {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// A fresh fixture: the child's own CWD holds `docs/probe.md` (the
/// repo-doc disclosure canary — `docs` is one of `repo_doc`'s six
/// safelisted top-level dirs), and a separate `RESTACT_SITE_DIR` holds
/// `index.html` (the site's own canary). Returns `(cwd, site_dir)` — both
/// tempdirs must outlive the child.
fn fixture() -> (tempfile::TempDir, tempfile::TempDir) {
    let cwd = private_tempdir::private_tempdir();
    std::fs::create_dir_all(cwd.path().join("docs")).expect("mkdir docs");
    std::fs::write(cwd.path().join("docs/probe.md"), b"ADR-0106-PROBE-DOC-CANARY")
        .expect("write docs/probe.md");

    let site_dir = private_tempdir::private_tempdir();
    std::fs::write(site_dir.path().join("index.html"), b"ADR-0106-SITE-INDEX-CANARY")
        .expect("write index.html");

    (cwd, site_dir)
}

#[test]
fn unset_builtin_site_serves_neither_the_site_nor_repo_docs() {
    let (cwd, site_dir) = fixture();
    let host = HostProc::start(cwd.path(), &[("RESTACT_SITE_DIR", site_dir.path().to_str().unwrap())]);

    let (status, body) = host.get("/");
    assert_eq!(status, 404, "GET / with RESTACT_BUILTIN_SITE unset; body: {body}");
    assert!(body.contains("no resource at /"), "body: {body}");

    let (status2, body2) = host.get("/docs/probe.md");
    assert_eq!(status2, 404, "GET /docs/probe.md with RESTACT_BUILTIN_SITE unset; body: {body2}");
    assert!(
        !body2.contains("ADR-0106-PROBE-DOC-CANARY"),
        "the repo doc must never disclose when the switch is unset; body: {body2}"
    );
}

/// Positive control: proves the fixture CAN disclose, so the "off" cases
/// above/below are a real refusal, not an absent fixture.
#[test]
fn builtin_site_1_and_true_turn_the_site_on() {
    for v in ["1", "true"] {
        let (cwd, site_dir) = fixture();
        let host = HostProc::start(
            cwd.path(),
            &[
                ("RESTACT_SITE_DIR", site_dir.path().to_str().unwrap()),
                ("RESTACT_BUILTIN_SITE", v),
            ],
        );

        let (status, body) = host.get("/");
        assert_eq!(status, 200, "RESTACT_BUILTIN_SITE={v}: GET /; body: {body}");
        assert!(body.contains("ADR-0106-SITE-INDEX-CANARY"), "RESTACT_BUILTIN_SITE={v}: body: {body}");

        let (status2, body2) = host.get("/docs/probe.md");
        assert_eq!(status2, 200, "RESTACT_BUILTIN_SITE={v}: GET /docs/probe.md; body: {body2}");
        assert!(
            body2.contains("ADR-0106-PROBE-DOC-CANARY"),
            "RESTACT_BUILTIN_SITE={v}: body: {body2}"
        );
    }
}

/// Pins the fail-closed parse (D2: only `1`/`true`, case-insensitive after
/// trim, turn it on — `0` and a typo like `yes` must stay off).
#[test]
fn builtin_site_0_and_yes_stay_off() {
    for v in ["0", "yes"] {
        let (cwd, site_dir) = fixture();
        let host = HostProc::start(
            cwd.path(),
            &[
                ("RESTACT_SITE_DIR", site_dir.path().to_str().unwrap()),
                ("RESTACT_BUILTIN_SITE", v),
            ],
        );

        let (status, body) = host.get("/");
        assert_eq!(status, 404, "RESTACT_BUILTIN_SITE={v} must stay off (fail-closed parse); body: {body}");
        assert!(!body.contains("ADR-0106-SITE-INDEX-CANARY"), "RESTACT_BUILTIN_SITE={v}: body: {body}");
    }
}

/// Pins D2's "`RESTACT_SITE_DIR` alone does not turn the site on" rule.
#[test]
fn restact_site_dir_alone_does_not_imply_the_switch() {
    let (cwd, site_dir) = fixture();
    let host = HostProc::start(cwd.path(), &[("RESTACT_SITE_DIR", site_dir.path().to_str().unwrap())]);

    let (status, body) = host.get("/");
    assert_eq!(status, 404, "RESTACT_SITE_DIR alone must not turn the site on; body: {body}");
    assert!(!body.contains("ADR-0106-SITE-INDEX-CANARY"), "body: {body}");
}
