//! ADR-0106 test plan step 9 — the stock binary's `RESTACT_BUILTIN_SITE`
//! wiring, which `configure_host()` (`host/src/lib.rs`) is meant to read
//! (D2). Process-level/black-box: spawns the REAL `restact-host` binary
//! (`env!("CARGO_BIN_EXE_restact-host")`) in a temporary working directory,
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
//! simpler local copy).
//!
//! **RED on current main.** `configure_host()` does not read
//! `RESTACT_BUILTIN_SITE` at all yet (ADR-0106 D2 is unimplemented), and the
//! site/`repo_doc` are mounted unconditionally (no `HostBuilder` switch
//! governs them), so every case below that expects the site OFF —
//! "unset", "=0", "=yes", "`RESTACT_SITE_DIR` alone" — currently observes
//! the site's real 200 response where a 404 is expected. The "=1"/"=true"
//! positive control already passes (the site is already on today).
//!
//! Run with `cd host && umask 022 && cargo test --test adr0106_builtin_site_env`.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::io::Read;
use std::net::TcpListener;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

struct HostProc {
    child: Child,
    base: String,
    log: Arc<Mutex<Vec<u8>>>,
    _data: tempfile::TempDir,
}

impl HostProc {
    /// Spawn `restact-host` with CWD `cwd`, a fresh data dir, and
    /// `RESTACT_BUILTIN_SITE` scrubbed from the inherited environment unless
    /// `extra_env` sets it (so an ambient shell value never leaks into an
    /// "unset" case).
    fn start(cwd: &std::path::Path, extra_env: &[(&str, &str)]) -> Self {
        let data = tempfile::tempdir().expect("data tempdir");
        let port = {
            let l = TcpListener::bind("127.0.0.1:0").expect("bind ephemeral port to reserve one");
            l.local_addr().expect("local_addr").port()
        };
        let bin = env!("CARGO_BIN_EXE_restact-host");
        let mut cmd = Command::new(bin);
        cmd.current_dir(cwd)
            .env("RESTACT_BIND", format!("127.0.0.1:{port}"))
            .env("RESTACT_DATA_DIR", data.path())
            .env_remove("RESTACT_BUILTIN_SITE")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped());
        for (k, v) in extra_env {
            cmd.env(k, v);
        }
        let mut child = cmd.spawn().expect("spawn restact-host");
        let stderr = child.stderr.take().expect("piped stderr");
        let log = Arc::new(Mutex::new(Vec::new()));
        let log2 = log.clone();
        std::thread::spawn(move || {
            let mut stderr = stderr;
            let mut buf = [0u8; 8192];
            loop {
                match stderr.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => log2.lock().expect("log mutex").extend_from_slice(&buf[..n]),
                }
            }
        });
        let base = format!("http://127.0.0.1:{port}");
        let deadline = Instant::now() + Duration::from_secs(45);
        loop {
            if ureq::get(&format!("{base}/healthz")).call().is_ok() {
                break;
            }
            if let Ok(Some(st)) = child.try_wait() {
                let so_far = String::from_utf8_lossy(&log.lock().expect("log mutex")).into_owned();
                panic!("restact-host exited ({st}) before becoming healthy; stderr:\n{so_far}");
            }
            if Instant::now() > deadline {
                let so_far = String::from_utf8_lossy(&log.lock().expect("log mutex")).into_owned();
                panic!("restact-host did not become healthy in time; stderr so far:\n{so_far}");
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        Self { child, base, log, _data: data }
    }

    fn get(&self, path: &str) -> (u16, String) {
        match ureq::get(&format!("{}{path}", self.base)).call() {
            Ok(resp) => {
                let status = resp.status();
                (status, resp.into_string().unwrap_or_default())
            }
            Err(ureq::Error::Status(code, resp)) => (code, resp.into_string().unwrap_or_default()),
            Err(e) => panic!("GET {path} failed to even get a status: {e}"),
        }
    }

    #[allow(dead_code)]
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
    let cwd = tempfile::tempdir().expect("cwd tempdir");
    std::fs::create_dir_all(cwd.path().join("docs")).expect("mkdir docs");
    std::fs::write(cwd.path().join("docs/probe.md"), b"ADR-0106-PROBE-DOC-CANARY")
        .expect("write docs/probe.md");

    let site_dir = tempfile::tempdir().expect("site tempdir");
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
