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
    pub fn start_in(data: &std::path::Path, extra_env: &[(&str, &str)]) -> Self {
        let port = free_port();
        let mut cmd = base_command(data, port);
        for (k, v) in extra_env {
            cmd.env(k, v);
        }
        let mut child = cmd.spawn().expect("spawn restact-host");
        let (log, reader) = capture(&mut child);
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
        Self { child, base, log, reader: Some(reader), data: None }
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
pub fn spawn_expect_exit(extra_env: &[(&str, &str)], timeout: Duration) -> (String, Option<ExitStatus>) {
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
    (text, status)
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
