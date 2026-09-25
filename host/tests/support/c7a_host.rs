//! ADR-0100 C.7a — the process-level harness every `adr0100_c7a_*.rs` pin
//! shares: spawn the REAL `restact-host` binary (`CARGO_BIN_EXE_restact-host`,
//! built with `--features otel` when the pins run), capture its stderr, drive
//! a little data-plane traffic, and stop it by SIGTERM or kill.
//!
//! Same shape as `adr0100_telemetry_boot.rs`'s `HostProc` /
//! `spawn_expect_fast_exit` (that file's rationale applies: every OTEL_*
//! variable is removed from the baseline `Command` so the shell never leaks
//! one into a pin). Shared through `#[path]` instead of copied, because five
//! files use it.
//!
//! `free_port()` binds `:0`, reads the port back, and DROPS the listener —
//! it can only ever be a reservation, not a hold, because the port is handed
//! to a *child process* (`RESTACT_BIND`), not reused in this process. That
//! open TOCTOU gap between the drop and the child's own bind is real: it
//! reproduced live (2026-09-25) when `c7a_pin3_...`'s `OtlpStub::start()`
//! (a live `bind(":0")` with no such gap) landed on the exact port
//! `c7a_pin2_...`'s `HostProc::start` had just reserved and not yet bound —
//! and the stub, which answers `200 {}` to ANY path including `/healthz`,
//! made `HostProc::start_in`'s old bare `.is_ok()` health check accept the
//! WRONG process as healthy, so pin 2's own PUT/GET traffic silently landed
//! on pin 3's stub instead of its own host. Two independent guards close it,
//! both below and both test-only (no `host/src/` change): (1) a health
//! response is accepted only when its body is the exact `/healthz` sentinel
//! `"ok\n"` (`site::healthz`'s literal return) — a stub or any other
//! process can 200 on this path, but cannot forge that exact body, and if
//! something else IS answering it, our own bind necessarily lost the race
//! (only one process can hold a TCP listen socket on a given port), so our
//! child is already dead or dying; (2) on the child's own exit, whether
//! detected via `try_wait` or an unmatched health body, `looks_like_stolen_port`
//! recognizes the OS's own `Address already in use` text and RETRIES with a
//! freshly reserved port (bounded by `BIND_RACE_RETRIES` and the existing
//! overall deadline) instead of panicking the test on a race that was never
//! the behavior under test. Approach (a) from the C.7a brief — have the host
//! itself report the real bound port and skip `free_port()` altogether — was
//! ruled out: `lib.rs`'s only boot line (`println!("REST/ACT host (spike) on
//! http://{addr}")`, pinned verbatim by `adr0100_c7a_boot_line_and_query.rs`
//! and the print-allowlist pin) prints the CONFIGURED `RESTACT_BIND` string,
//! not `listener.local_addr()`, goes to stdout (which this harness discards,
//! `Stdio::null()`), and carries no `restact.lifecycle` (or any other
//! tracing) event with the resolved socket address either — reporting the
//! real port would need a `host/src/` change, which this test-only harness
//! fix does not make.
#![allow(dead_code)]

use std::io::Read;
use std::net::TcpListener;
use std::path::PathBuf;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub fn free_port() -> u16 {
    let l = TcpListener::bind("127.0.0.1:0").expect("bind ephemeral port to reserve one");
    l.local_addr().expect("local_addr").port()
}

/// How many times `start_in`/`spawn_expect_exit` will re-reserve a port and
/// retry after losing a `free_port()` bind race, before giving up and
/// failing the test for real. Generous because a real race resolves in one
/// retry; bounded so a GENUINE refusal-to-boot or health failure still fails
/// promptly rather than spinning.
const BIND_RACE_RETRIES: u32 = 20;

/// Does this stderr capture read like OUR OWN bind lost a port race, rather
/// than the behavior under test? The OS's own `io::Error` text for
/// `EADDRINUSE` (Linux: "Address already in use (os error 98)") is stable
/// and specific enough that no legitimate C.7a fatal-boot-refusal message
/// (named variables, redacted URLs — see `adr0100_c7a_boot_line_and_query.rs`
/// / `adr0100_c7a_endpoint_guards.rs`) could ever contain it.
fn looks_like_stolen_port(stderr: &str) -> bool {
    stderr.contains("Address already in use")
}

/// Every OTEL_* spelling the SDK or this host reads, plus the stage-B
/// telemetry knobs — removed so a pin sees only what it sets.
pub const STRIPPED_ENV: &[&str] = &[
    "OTEL_EXPORTER_OTLP_ENDPOINT",
    "OTEL_EXPORTER_OTLP_TRACES_ENDPOINT",
    "OTEL_EXPORTER_OTLP_METRICS_ENDPOINT",
    "OTEL_EXPORTER_OTLP_LOGS_ENDPOINT",
    "OTEL_EXPORTER_OTLP_HEADERS",
    "OTEL_EXPORTER_OTLP_TRACES_HEADERS",
    "OTEL_EXPORTER_OTLP_METRICS_HEADERS",
    "OTEL_EXPORTER_OTLP_LOGS_HEADERS",
    "OTEL_EXPORTER_OTLP_PROTOCOL",
    "OTEL_EXPORTER_OTLP_TIMEOUT",
    "OTEL_EXPORTER_OTLP_COMPRESSION",
    "OTEL_SDK_DISABLED",
    "OTEL_SERVICE_NAME",
    "OTEL_RESOURCE_ATTRIBUTES",
    "OTEL_TRACES_SAMPLER",
    "OTEL_TRACES_SAMPLER_ARG",
    "OTEL_TRACES_EXPORTER",
    "OTEL_METRICS_EXPORTER",
    "OTEL_LOGS_EXPORTER",
    "OTEL_BSP_SCHEDULE_DELAY",
    "OTEL_BSP_EXPORT_TIMEOUT",
    "OTEL_METRIC_EXPORT_INTERVAL",
    "RESTACT_LOG",
    "RESTACT_LOG_FORMAT",
    "RESTACT_ACCESS_LOG",
    "RESTACT_ACCESS_LOG_INVOCATIONS",
    "RESTACT_GOVERNED_CREATION",
    "RESTACT_POLICY_INHERITANCE",
    "RESTACT_ISOLATION",
    "RESTACT_JWT_SECRET",
    "RESTACT_WORKER",
];

pub fn base_command(data: &std::path::Path, port: u16) -> Command {
    let bin = env!("CARGO_BIN_EXE_restact-host");
    let mut cmd = Command::new(bin);
    cmd.env("RESTACT_BIND", format!("127.0.0.1:{port}"))
        .env("RESTACT_DATA_DIR", data)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    for k in STRIPPED_ENV {
        cmd.env_remove(k);
    }
    cmd
}

fn capture(child: &mut Child) -> (Arc<Mutex<Vec<u8>>>, std::thread::JoinHandle<()>) {
    let stderr = child.stderr.take().expect("piped stderr");
    let log = Arc::new(Mutex::new(Vec::new()));
    let log2 = log.clone();
    let h = std::thread::spawn(move || {
        let mut stderr = stderr;
        let mut buf = [0u8; 8192];
        loop {
            match stderr.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => log2.lock().expect("log mutex").extend_from_slice(&buf[..n]),
            }
        }
    });
    (log, h)
}

pub struct HostProc {
    pub child: Child,
    pub base: String,
    log: Arc<Mutex<Vec<u8>>>,
    reader: Option<std::thread::JoinHandle<()>>,
    data: Option<tempfile::TempDir>,
}

impl HostProc {
    /// Start the host with a fresh data dir and wait for `/healthz`.
    pub fn start(extra_env: &[(&str, &str)]) -> Self {
        let data = tempfile::tempdir().expect("tempdir");
        let mut h = Self::start_in(data.path(), extra_env);
        h.data = Some(data);
        h
    }

    /// Start the host on an EXISTING data dir (the caller owns it).
    ///
    /// Loops, bounded by `BIND_RACE_RETRIES` and by an overall 45s deadline
    /// shared across every attempt: each attempt reserves a fresh port via
    /// `free_port()`, spawns the host on it, and waits for `/healthz` to
    /// answer with the REAL sentinel body — see this file's header comment
    /// for why a bare 2xx is not enough (the OTLP stub answers 200 on any
    /// path) and why an unmatched body or the child's own exit is treated as
    /// "we lost the port race", not a test failure.
    pub fn start_in(data: &std::path::Path, extra_env: &[(&str, &str)]) -> Self {
        let deadline = Instant::now() + Duration::from_secs(45);
        for attempt in 1..=BIND_RACE_RETRIES {
            let port = free_port();
            let mut cmd = base_command(data, port);
            for (k, v) in extra_env {
                cmd.env(k, v);
            }
            let mut child = cmd.spawn().expect("spawn restact-host");
            let (log, reader) = capture(&mut child);
            let base = format!("http://127.0.0.1:{port}");
            let mut stolen = false;
            loop {
                if let Ok(resp) = ureq::get(&format!("{base}/healthz")).call() {
                    if resp.into_string().ok().as_deref() == Some("ok\n") {
                        break;
                    }
                    // Something else is answering `/healthz` on the port we
                    // just reserved: our own bind necessarily lost that race
                    // (only one process can hold a TCP listen socket on a
                    // given port), so our child is dead or about to be.
                    stolen = true;
                    break;
                }
                if let Ok(Some(st)) = child.try_wait() {
                    let so_far = String::from_utf8_lossy(&log.lock().expect("log mutex")).into_owned();
                    if attempt < BIND_RACE_RETRIES && looks_like_stolen_port(&so_far) {
                        stolen = true;
                        break;
                    }
                    panic!("restact-host exited ({st}) before becoming healthy; stderr:\n{so_far}");
                }
                if Instant::now() > deadline {
                    let so_far = String::from_utf8_lossy(&log.lock().expect("log mutex")).into_owned();
                    panic!("restact-host did not become healthy in time; stderr so far:\n{so_far}");
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            if !stolen {
                return Self { child, base, log, reader: Some(reader), data: None };
            }
            let _ = child.kill();
            let _ = child.wait();
            let _ = reader.join();
        }
        panic!("restact-host lost {BIND_RACE_RETRIES} consecutive port-bind races; giving up");
    }

    pub fn stderr_text(&self) -> String {
        String::from_utf8_lossy(&self.log.lock().expect("log mutex")).into_owned()
    }

    pub fn pid(&self) -> u32 {
        self.child.id()
    }

    /// `kill -TERM <pid>` — by PID, never by name (never `pkill`).
    pub fn sigterm(&self) {
        let st = Command::new("kill")
            .arg("-TERM")
            .arg(self.pid().to_string())
            .status()
            .expect("run kill -TERM");
        assert!(st.success(), "kill -TERM {} failed: {st}", self.pid());
    }

    /// Wait (bounded) for the process to exit; `None` on timeout (the
    /// process is left running for `Drop` to kill).
    pub fn wait_exit(&mut self, timeout: Duration) -> Option<ExitStatus> {
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(st) = self.child.try_wait().expect("try_wait") {
                if let Some(r) = self.reader.take() {
                    let _ = r.join();
                }
                return Some(st);
            }
            if Instant::now() > deadline {
                return None;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    pub fn put(&self, path: &str, body: &str) -> u16 {
        status_of(
            ureq::put(&format!("{}{path}", self.base))
                .set("Content-Type", "application/json")
                .send_string(body),
        )
    }

    pub fn get(&self, path: &str) -> u16 {
        status_of(ureq::get(&format!("{}{path}", self.base)).call())
    }

    pub fn post(&self, path: &str, body: &str) -> u16 {
        status_of(ureq::post(&format!("{}{path}", self.base)).send_string(body))
    }

    pub fn deploy_js(&self, route: &str, kind: &str, src: &str) -> u16 {
        let req = ureq::post(&format!("{}/v1/modules", self.base))
            .set("Content-Type", "text/javascript")
            .query("verb", route)
            .query("kind", kind)
            .query("lang", "text/javascript");
        status_of(req.send_string(src))
    }

    /// A few data-plane requests, each of which mints an `http.server` root
    /// span (plus `restact.auth` / `restact.store.op` children).
    pub fn drive_traffic(&self, tag: &str) {
        let path = format!("/v1/c7a-traffic/{tag}");
        let put = self.put(&path, r#"{"a":"1"}"#);
        assert!(
            (200..300).contains(&put),
            "PUT {path} should succeed (positive traffic for the export pins); got {put}"
        );
        let get = self.get(&path);
        assert_eq!(get, 200, "GET {path} should succeed; got {get}");
    }
}

pub fn status_of(r: Result<ureq::Response, ureq::Error>) -> u16 {
    match r {
        Ok(resp) => resp.status(),
        Err(ureq::Error::Status(code, _)) => code,
        Err(e) => panic!("request failed to even get a status: {e}"),
    }
}

impl Drop for HostProc {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Spawn the host expecting a FAST refusal (a boot check that runs before
/// the listener opens). Returns `(stderr, Some(status))` on exit within
/// `timeout`, or `(stderr, None)` when the host was still running — then it
/// is killed, so a RED run reports "it booted" instead of hanging.
///
/// Also bounded-retried on the SAME `free_port()` race `start_in` guards
/// against: an exit whose stderr `looks_like_stolen_port` is our own bind
/// losing a port race, not the boot-refusal under test, so it is retried on
/// a freshly reserved port rather than handed to the caller as a (wrong)
/// result.
pub fn spawn_expect_exit(extra_env: &[(&str, &str)], timeout: Duration) -> (String, Option<ExitStatus>) {
    for attempt in 1..=BIND_RACE_RETRIES {
        let data = tempfile::tempdir().expect("tempdir");
        let port = free_port();
        let mut cmd = base_command(data.path(), port);
        for (k, v) in extra_env {
            cmd.env(k, v);
        }
        let mut child = cmd.spawn().expect("spawn restact-host");
        let (log, reader) = capture(&mut child);
        let deadline = Instant::now() + timeout;
        let status = loop {
            if let Some(st) = child.try_wait().expect("try_wait") {
                break Some(st);
            }
            if Instant::now() > deadline {
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
            std::thread::sleep(Duration::from_millis(20));
        };
        let _ = reader.join();
        let text = String::from_utf8_lossy(&log.lock().expect("log mutex")).into_owned();
        if attempt < BIND_RACE_RETRIES && status.is_some() && looks_like_stolen_port(&text) {
            continue;
        }
        return (text, status);
    }
    unreachable!("the loop above always returns on or before its last iteration");
}

pub fn js_runner_path() -> Option<PathBuf> {
    if let Ok(p) = std::env::var("RESTACT_JS_RUNNER_WASM") {
        let pb = PathBuf::from(p);
        if pb.exists() {
            return Some(pb);
        }
    }
    let manifest = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let default =
        manifest.join("../examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm");
    default.exists().then_some(default)
}

/// The js-runner artifact, or a skip — a HARD failure under
/// `RESTACT_REQUIRE_JS=1` (the gate always sets it), never a silent skip.
pub fn require_js_runner() -> Option<PathBuf> {
    match js_runner_path() {
        Some(p) => Some(p),
        None => {
            let msg = "examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm is missing \
                       — run `bash scripts/build-js-runner.sh` first";
            if std::env::var("RESTACT_REQUIRE_JS").as_deref() == Ok("1") {
                panic!("RESTACT_REQUIRE_JS=1 but {msg}");
            }
            eprintln!("SKIP: {msg}");
            None
        }
    }
}

/// The 1-minute load average, or `None` if unreadable.
pub fn loadavg1() -> Option<f64> {
    std::fs::read_to_string("/proc/loadavg")
        .ok()?
        .split_whitespace()
        .next()?
        .parse()
        .ok()
}

/// Every `fatal:`-opened line.
pub fn fatal_lines(stderr: &str) -> Vec<&str> {
    stderr.lines().filter(|l| l.starts_with("fatal:")).collect()
}
