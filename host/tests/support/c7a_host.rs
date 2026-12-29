//! ADR-0100 C.7a — the process-level harness every `adr0100_c7a_*.rs` pin
//! shares: spawn the REAL `restactd` binary (`CARGO_BIN_EXE_restactd`,
//! built with `--features otel` when the pins run), capture its stderr, drive
//! a little data-plane traffic, and stop it by SIGTERM or kill.
//!
//! Same shape as `adr0100_telemetry_boot.rs`'s `HostProc` /
//! `spawn_expect_fast_exit` (that file's rationale applies: every OTEL_*
//! variable is removed from the baseline `Command` so the shell never leaks
//! one into a pin). Shared through `#[path]` instead of copied, because five
//! files use it.
//!
//! **F-PORT closed here (ADR-0100 C.10).** `start_in`/`spawn_expect_exit`
//! used to `free_port()` — bind `:0`, read the port back, and DROP the
//! listener, then hand that number to the CHILD as a fixed `RESTACT_BIND`.
//! That reservation-then-drop left an open TOCTOU gap between the drop and
//! the child's own bind, and it reproduced live (2026-09-25): `c7a_pin3_...`'s
//! `OtlpStub::start()` (a live `bind(":0")` with no such gap) landed on the
//! exact port `c7a_pin2_...`'s `HostProc::start` had just reserved and not
//! yet bound, and the stub — which answers `200 {}` to ANY path including
//! `/healthz` — made a bare body check accept the WRONG process as healthy.
//! `start_in`/`spawn_expect_exit` now hand the child a LITERAL
//! `RESTACT_BIND=127.0.0.1:0` (this file reserves nothing, guesses nothing)
//! and read the REAL port the OS chose off the child's own post-bind boot
//! line via `support/bound_port.rs`'s `wait_for_bound_port` — the same
//! mechanism `adr0100_hardening_f_port_bound_addr.rs`'s `BoundHost` uses.
//! Because the port comes from the kernel at the moment the child actually
//! binds, no other process can ever hold it first: the whole race class
//! (`BIND_RACE_RETRIES`, `looks_like_stolen_port`) is gone, not bounded.
//! `free_port()` itself stays, for a `RESTACT_WORKER` child's
//! `RESTACT_BIND`, which a worker never actually binds — never for a
//! process this harness itself expects to bind and dial, and never as a
//! closed endpoint (that is `closed_port()`, which holds its port).
//!
//! The identity check below still matters for a DIFFERENT reason than
//! before: `lib.rs`'s boot line
//! (`println!("REST:ACT host on http://{addr}")`, pinned verbatim by
//! `adr0100_c7a_boot_line_and_query.rs` and the print-allowlist pin) is how
//! `start_in` learns the real port at all — `wait_for_bound_port` reads it
//! from OUR OWN child's stdout pipe, which no other process can write into
//! — and `start_in` still polls `/healthz` afterward (bounded) so a caller
//! never dials a port the child has bound but not yet started serving.
#![allow(dead_code)]

/// The test client: 4xx/5xx come back as ordinary responses (ureq 3 would otherwise turn them
/// into an `Err` that drops the body), and no proxy variable is honoured.
pub fn http() -> ureq::Agent {
    ureq::Agent::config_builder().http_status_as_error(false).proxy(None).build().into()
}

use crate::kill_on_drop::{KillOnDrop, SpawnOwned};
use crate::{bound_port, drained, shared_compile_cache};
#[path = "worker_parent.rs"]
pub mod worker_parent;
#[allow(unused_imports)]
pub use bound_port::closed_port;

use std::io::Read;
use std::net::TcpListener;
use std::path::PathBuf;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// A released port, free at the moment this returns — for a
/// `RESTACT_WORKER` child's `RESTACT_BIND`, which a worker never actually
/// binds. Not a closed endpoint: another test can take it before the dial,
/// so use `closed_port()` for a target that must refuse (restact#605). Never for a process THIS harness itself spawns and
/// expects to bind and dial — `start_in`/`spawn_expect_exit` use a literal
/// `:0` and read the real port back off the child's own boot line instead
/// (F-PORT, ADR-0100 C.10 — see this file's header comment), because a
/// reserve-then-drop-then-hand-to-a-child step is exactly the TOCTOU gap
/// that bit `c7a_pin2_...`/`c7a_pin3_...` on 2026-09-25.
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
    "OTEL_EXPORTER_OTLP_CERTIFICATE",
    "OTEL_EXPORTER_OTLP_TRACES_CERTIFICATE",
    "OTEL_EXPORTER_OTLP_METRICS_CERTIFICATE",
    "OTEL_EXPORTER_OTLP_LOGS_CERTIFICATE",
    "OTEL_EXPORTER_OTLP_CLIENT_CERTIFICATE",
    "OTEL_EXPORTER_OTLP_TRACES_CLIENT_CERTIFICATE",
    "OTEL_EXPORTER_OTLP_METRICS_CLIENT_CERTIFICATE",
    "OTEL_EXPORTER_OTLP_LOGS_CLIENT_CERTIFICATE",
    "OTEL_EXPORTER_OTLP_CLIENT_KEY",
    "OTEL_EXPORTER_OTLP_TRACES_CLIENT_KEY",
    "OTEL_EXPORTER_OTLP_METRICS_CLIENT_KEY",
    "OTEL_EXPORTER_OTLP_LOGS_CLIENT_KEY",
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

/// A worker only LOADS the lock-stripe seed the server creates at boot; stand in for that boot.
pub fn seed_stripe_key(data: &std::path::Path) {
    use std::io::Write as _;
    use std::os::unix::fs::OpenOptionsExt as _;
    let dir = data.join("store").join("locks");
    std::fs::create_dir_all(&dir).expect("locks dir");
    let path = dir.join("stripe.key");
    if path.exists() {
        return;
    }
    let mut f = std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&path).expect("stripe.key");
    f.write_all(&[0x5a; 32]).expect("write stripe.key");
}

#[allow(dead_code)]
/// The six WASI and table caps a parent always hands a worker (the defaults); a worker spawned
/// without them refuses to start.
pub const WASI_CAP_ENV: [(&str, &str); 6] = [
    ("RESTACT_WASI_MAX_RANDOM_BYTES", "65536"),
    ("RESTACT_WASI_MAX_HANDLES", "10000"),
    ("RESTACT_WASI_MAX_POLL_LIST", "10000"),
    ("RESTACT_WASI_MAX_STREAM_WRITE_BYTES", "65536"),
    ("RESTACT_WASI_MAX_BLOCKING_WRITE_BYTES", "4096"),
    ("RESTACT_WASM_MAX_TABLE_ELEMENTS", "100000"),
];

pub fn base_command(data: &std::path::Path, port: u16) -> Command {
    let bin = env!("CARGO_BIN_EXE_restactd");
    let mut cmd = Command::new(bin);
    cmd.env("RESTACT_BIND", format!("127.0.0.1:{port}"))
        .env("RESTACT_DATA_DIR", data)
        // Piped, not `Stdio::null()`: `start_in` reads the REAL bound port
        // off the post-bind boot line lib.rs prints to stdout (F-PORT, see
        // this file's header comment). Drained for the child's whole life by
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
    pub child: KillOnDrop,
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
        let data = crate::private_tempdir::private_tempdir();
        let mut h = Self::start_in(data.path(), extra_env);
        h.data = Some(data);
        h
    }

    /// [`Self::start`] with the data dir on tmpfs where available.
    pub fn start_fast(extra_env: &[(&str, &str)]) -> Self {
        let data = crate::private_tempdir::private_tempdir_fast();
        let mut h = Self::start_in(data.path(), extra_env);
        h.data = Some(data);
        h
    }

    /// Start the host on an EXISTING data dir (the caller owns it).
    ///
    /// F-PORT (ADR-0100 C.10): hands the child a literal
    /// `RESTACT_BIND=127.0.0.1:0` (`base_command(data, 0)`) — no port is
    /// reserved or guessed by this harness — and reads the REAL port the OS
    /// chose off the child's own post-bind boot line
    /// (`bound_port::wait_for_bound_port`, bounded 45s), the same mechanism
    /// `adr0100_hardening_f_port_bound_addr.rs`'s `BoundHost` uses. That line
    /// comes exclusively from OUR OWN child's stdout pipe, so no other
    /// process can put it there. Once the real port is known, polls
    /// `/healthz` (bounded, a further 45s) so a caller never dials a port
    /// the child has bound but not yet started serving.
    pub fn start_in(data: &std::path::Path, extra_env: &[(&str, &str)]) -> Self {
        let mut cmd = base_command(data, 0);
        for (k, v) in extra_env {
            cmd.env(k, v);
        }
        let warm = shared_compile_cache::first_compile_lock(&cmd, &shared_compile_cache::env_runners(&cmd));
        let mut child = cmd.spawn_owned().expect("spawn restactd");
        let (log, reader) = capture(&mut child);
        let (stdout_log, stdout_reader) = capture_stdout(&mut child);
        // A panic below unwinds through this struct's `Drop`, which kills and reaps exactly this pid, so a boot
        // that times out leaves no orphan holding the descriptors (a `flock`, say) it inherited.
        let mut h = Self {
            child,
            base: String::new(),
            log,
            reader: Some(reader),
            stdout_reader: Some(stdout_reader),
            data: None,
        };
        let port = bound_port::wait_for_bound_port(&mut h.child, &stdout_log, &h.log, Duration::from_secs(45));
        h.base = format!("http://127.0.0.1:{port}");
        let deadline = Instant::now() + Duration::from_secs(45);
        loop {
            if let Ok(resp) = http().get(&format!("{}/healthz", h.base)).call() {
                if resp.into_body().read_to_string().ok().as_deref() == Some("ok\n") {
                    break;
                }
            }
            if let Ok(Some(st)) = h.child.try_wait() {
                panic!("restactd exited ({st}) before becoming healthy; stderr:\n{}", h.stderr_text());
            }
            if Instant::now() > deadline {
                panic!("restactd did not become healthy in time; stderr so far:\n{}", h.stderr_text());
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        warm.warmed(&String::from_utf8_lossy(&stdout_log.lock().expect("log mutex")));
        h
    }

    pub fn stderr_text(&self) -> String {
        String::from_utf8_lossy(&self.log.lock().expect("log mutex")).into_owned()
    }

    pub fn pid(&self) -> u32 {
        self.child.id()
    }

    /// `kill -TERM <pid>` — by PID, never by name (never `pkill`).
    pub fn sigterm(&self) {
        let st = Command::new("kill").arg("-TERM").arg(self.pid().to_string()).status().expect("run kill -TERM");
        assert!(st.success(), "kill -TERM {} failed: {st}", self.pid());
    }

    /// Wait (bounded) for the process to exit; `None` on timeout (the
    /// process is left running for `Drop` to kill).
    pub fn wait_exit(&mut self, timeout: Duration) -> Option<ExitStatus> {
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(st) = self.child.try_wait().expect("try_wait") {
                drained::finish(&mut self.reader, &self.log, "stderr");
                return Some(st);
            }
            if Instant::now() > deadline {
                return None;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    pub fn put(&self, path: &str, body: &str) -> u16 {
        status_of(http().put(&format!("{}{path}", self.base)).header("Content-Type", "application/json").send(body))
    }

    pub fn get(&self, path: &str) -> u16 {
        status_of(http().get(&format!("{}{path}", self.base)).call())
    }

    pub fn post(&self, path: &str, body: &str) -> u16 {
        status_of(http().post(&format!("{}{path}", self.base)).send(body))
    }

    pub fn deploy_js(&self, route: &str, kind: &str, src: &str) -> u16 {
        let req = http()
            .post(&format!("{}/act/modules", self.base))
            .header("Content-Type", "text/javascript")
            .query("verb", route)
            .query("kind", kind)
            .query("lang", "text/javascript")
            // restact#342: not a timing test; the 2 s default 504s on a loaded runner.
            .query("wall_ms", "30000");
        // A publishing fixture holds `event` only when the deployment names it.
        let req = if kind == "action" { req.query("event", "allow") } else { req };
        status_of(req.send(src))
    }

    /// A few data-plane requests, each of which mints an `http.server` root
    /// span (plus `restact.auth` / `restact.store.op` children).
    pub fn drive_traffic(&self, tag: &str) {
        let path = format!("/act/c7a-traffic/{tag}");
        let put = self.put(&path, r#"{"a":"1"}"#);
        assert!(
            (200..300).contains(&put),
            "PUT {path} should succeed (positive traffic for the export pins); got {put}"
        );
        let get = self.get(&path);
        assert_eq!(get, 200, "GET {path} should succeed; got {get}");
    }
}

pub fn status_of(r: Result<ureq::http::Response<ureq::Body>, ureq::Error>) -> u16 {
    match r {
        Ok(resp) => resp.status().as_u16(),
        Err(ureq::Error::StatusCode(c)) => c,
        Err(e) => panic!("request failed to even get a status: {e}"),
    }
}

impl Drop for HostProc {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        // A failing test shows why the host misbehaved, e.g. why a runner did not register (#1485).
        if std::thread::panicking() {
            eprintln!("--- host stderr ---\n{}", self.stderr_text());
        }
    }
}

/// Spawn the host expecting a FAST refusal (a boot check that runs before
/// the listener opens). Returns `(stderr, Some(status))` on exit within
/// `timeout`, or `(stderr, None)` when the host was still running — then it
/// is killed, so a RED run reports "it booted" instead of hanging.
///
/// F-PORT (ADR-0100 C.10): a literal `RESTACT_BIND=127.0.0.1:0`
/// (`base_command(data, 0)`) — never a `free_port()` reservation — because
/// this function's whole premise (the refusal fires before the listener
/// opens) means no port is ever actually bound, so there is nothing for a
/// second process to race for and no retry loop is needed.
pub fn spawn_expect_exit(extra_env: &[(&str, &str)], timeout: Duration) -> (String, Option<ExitStatus>) {
    let data = crate::private_tempdir::private_tempdir();
    let mut cmd = base_command(data.path(), 0);
    for (k, v) in extra_env {
        cmd.env(k, v);
    }
    // A refusal never warms the cache, so the lock is only held for the boot attempt.
    let _first_compile = shared_compile_cache::first_compile_lock(&cmd, &shared_compile_cache::env_runners(&cmd));
    let mut child = cmd.spawn_owned().expect("spawn restactd");
    let (log, reader) = capture(&mut child);
    // Drained for the whole spawn even though this function never reads it
    // back: `base_command` pipes stdout (for `start_in`'s boot-line read),
    // so any writer to it here must still be kept from filling the pipe and
    // blocking a boot-refusal that DOES print something.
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
    let default = manifest.join("../examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm");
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
    std::fs::read_to_string("/proc/loadavg").ok()?.split_whitespace().next()?.parse().ok()
}

/// Every `fatal:`-opened line.
pub fn fatal_lines(stderr: &str) -> Vec<&str> {
    stderr.lines().filter(|l| l.starts_with("fatal:")).collect()
}
