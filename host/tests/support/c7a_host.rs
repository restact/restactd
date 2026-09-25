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
//! made `HostProc::start_in`'s FIRST fix (a bare `"ok\n"`-body check) accept
//! the WRONG process as healthy anyway: `"ok\n"` is `site::healthz`'s
//! literal return, but EVERY `restact-host` — this repo's other test hosts,
//! another agent's, a stray dev instance — answers it identically. A
//! same-port collision between two REAL host children (the loser dying with
//! `EADDRINUSE`, the winner's `/healthz` accepted by the loser's harness) is
//! therefore invisible to a body check; round 2 of the C.7a review proved it
//! with a forced-collision probe that made a D2 absence pin pass while the
//! host under test had already died (N-1).
//!
//! The guard that actually works identifies the CHILD, not the RESPONSE:
//! `lib.rs`'s boot line (`println!("REST/ACT host (spike) on http://{addr}")`,
//! pinned verbatim by `adr0100_c7a_boot_line_and_query.rs` and the
//! print-allowlist pin) prints only AFTER `TcpListener::bind` has actually
//! succeeded, and `addr` is exactly the `127.0.0.1:{port}` this harness set
//! as `RESTACT_BIND`. `base_command` pipes the child's stdout (drained by a
//! background reader for the child's whole life, so the pipe never fills),
//! and `start_in` accepts a health response as OUR OWN host's only once that
//! exact line has appeared in OUR captured stdout — a buffer nothing but our
//! own spawned child ever writes to, so no other process, real host or
//! stub, can put a line into it. Until that line appears, a `/healthz`
//! success is not trusted (kept polling) and the child's own exit —
//! detected via `try_wait`, only after its stderr reader has drained so the
//! stolen-port check below reads the complete message (N-2) — is checked
//! for the OS's own `Address already in use` text
//! (`looks_like_stolen_port`); a match RETRIES with a freshly reserved port
//! (bounded by `BIND_RACE_RETRIES` and the existing overall deadline)
//! instead of panicking the test on a race that was never the behavior
//! under test. This needs no `host/src/` change: the post-bind identity
//! line already exists and already goes to a pipe this harness controls.
//! The ONLY thing that would need a host change is skipping `free_port()`
//! entirely by having the host itself resolve and report a `:0` bind before
//! this harness ever guesses a port — genuinely out of reach here, since
//! nothing on the child's stdout/stderr today carries the *resolved* address
//! for an as-yet-unchosen port (the boot line reports the address it was
//! TOLD to bind, not one it invented).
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
        // Piped, not `Stdio::null()`: `start_in`'s N-1 fix identifies OUR OWN
        // child (as opposed to another process that stole our reserved port)
        // by the post-bind boot line lib.rs prints to stdout — see this
        // file's header comment. Drained for the child's whole life by
        // `spawn_reader` (never read in bulk, never left to fill the pipe).
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for k in STRIPPED_ENV {
        cmd.env_remove(k);
    }
    cmd
}

/// Drain `stream` into a growable buffer on a background thread for as long
/// as it stays open, returning the buffer and the thread's handle. Used for
/// both the child's stderr (always) and its stdout (`start_in`'s identity
/// check) — reading in a thread, unconditionally, is what keeps a full OS
/// pipe from ever blocking the child.
fn spawn_reader(mut stream: impl Read + Send + 'static) -> (Arc<Mutex<Vec<u8>>>, std::thread::JoinHandle<()>) {
    let log = Arc::new(Mutex::new(Vec::new()));
    let log2 = log.clone();
    let h = std::thread::spawn(move || {
        let mut buf = [0u8; 8192];
        loop {
            match stream.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => log2.lock().expect("log mutex").extend_from_slice(&buf[..n]),
            }
        }
    });
    (log, h)
}

fn capture(child: &mut Child) -> (Arc<Mutex<Vec<u8>>>, std::thread::JoinHandle<()>) {
    spawn_reader(child.stderr.take().expect("piped stderr"))
}

fn capture_stdout(child: &mut Child) -> (Arc<Mutex<Vec<u8>>>, std::thread::JoinHandle<()>) {
    spawn_reader(child.stdout.take().expect("piped stdout"))
}

pub struct HostProc {
    pub child: Child,
    pub base: String,
    log: Arc<Mutex<Vec<u8>>>,
    reader: Option<std::thread::JoinHandle<()>>,
    // Kept only to keep the child's stdout pipe drained for its whole life
    // (never read back) -- the identity check that needs its CONTENT runs
    // during `start_in`, before this struct exists.
    stdout_reader: Option<std::thread::JoinHandle<()>>,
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
    /// `free_port()`, spawns the host on it, and waits for OUR OWN child to
    /// print its post-bind identity line before trusting `/healthz` at all —
    /// see this file's header comment for why a health response alone (even
    /// with the right body) can be a DIFFERENT, real `restact-host` that won
    /// the same port race. An exit that reads like a lost bind race
    /// (`looks_like_stolen_port`, checked only once the stderr reader has
    /// actually drained it — N-2) retries on a freshly reserved port instead
    /// of failing the test for a race that was never the behavior under
    /// test.
    pub fn start_in(data: &std::path::Path, extra_env: &[(&str, &str)]) -> Self {
        let deadline = Instant::now() + Duration::from_secs(45);
        for attempt in 1..=BIND_RACE_RETRIES {
            let port = free_port();
            let identity_line = format!("REST/ACT host (spike) on http://127.0.0.1:{port}");
            let mut cmd = base_command(data, port);
            for (k, v) in extra_env {
                cmd.env(k, v);
            }
            let mut child = cmd.spawn().expect("spawn restact-host");
            let (log, reader) = capture(&mut child);
            let (stdout_log, stdout_reader) = capture_stdout(&mut child);
            let base = format!("http://127.0.0.1:{port}");
            let mut stolen = false;
            loop {
                let is_ours = String::from_utf8_lossy(&stdout_log.lock().expect("stdout mutex"))
                    .lines()
                    .any(|l| l == identity_line);
                if is_ours {
                    // Only NOW can a health response be trusted as coming
                    // from the process we spawned: the identity line comes
                    // exclusively from OUR child's own stdout pipe, which no
                    // other process can write into.
                    if let Ok(resp) = ureq::get(&format!("{base}/healthz")).call() {
                        if resp.into_string().ok().as_deref() == Some("ok\n") {
                            break;
                        }
                    }
                }
                // Checked unconditionally (never gated on `is_ours`), so a
                // child that dies AFTER proving its identity (a genuine
                // `/healthz` regression) still fails the test instead of
                // spinning until the outer deadline with no diagnosis.
                if let Ok(Some(st)) = child.try_wait() {
                    // Let the stderr reader finish draining (N-2) before
                    // reading it, so a real `EADDRINUSE` message is never
                    // read half-written and misclassified either way.
                    let stderr_deadline = Instant::now() + Duration::from_secs(5);
                    while !reader.is_finished() && Instant::now() < stderr_deadline {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    let so_far = String::from_utf8_lossy(&log.lock().expect("log mutex")).into_owned();
                    // A retry is only ever safe pre-identity: once OUR OWN
                    // child has proven it bound the port, its later exit is
                    // a real failure, never a stolen-port race.
                    if !is_ours && attempt < BIND_RACE_RETRIES && looks_like_stolen_port(&so_far) {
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
                return Self { child, base, log, reader: Some(reader), stdout_reader: Some(stdout_reader), data: None };
            }
            let _ = child.kill();
            let _ = child.wait();
            let _ = reader.join();
            let _ = stdout_reader.join();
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
        // Drained for the whole spawn even though this function never reads
        // it back: `base_command` pipes stdout (for `start_in`'s identity
        // check), so any writer to it here must still be kept from filling
        // the pipe and blocking a boot-refusal that DOES print something.
        let (_stdout_log, stdout_reader) = capture_stdout(&mut child);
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
        let _ = stdout_reader.join();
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
