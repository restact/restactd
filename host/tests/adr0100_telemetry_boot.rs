//! ADR-0100 B.4 (`tracing` foundation, OTel-free stage) — FAILING TESTS,
//! written before `host/src/telemetry.rs` exists.
//!
//! Per the ADR's D1/D2/D3/D9 and the "Testing" section's acceptance
//! criterion 3 ("process-level, not return-value-level, for every stderr
//! grammar"), every test below spawns the REAL `restactd` binary via
//! `env!("CARGO_BIN_EXE_restactd")` and reads its captured stderr —
//! mirroring `host/tests/adr0100_guestlog_accesslog.rs`'s `HostProc` harness
//! shape. Per the test-engineer brief for this increment, this harness is
//! copied (not imported — `cargo test` compiles each `tests/*.rs` as its own
//! binary crate) rather than shared.
//!
//! Fixture note: T2 and T3(iii) need one guest verb invocation each, driven
//! through the js-runner wasm component exactly as the guestlog/accesslog
//! suite does (`RESTACT_JS_RUNNER_WASM` env var, else
//! `examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm` relative
//! to `CARGO_MANIFEST_DIR`) — every other test here needs no wasm artifact at
//! all and runs with nothing but the built `restactd` binary.
//!
//! Run with `cd host && cargo test --test adr0100_telemetry_boot
//! -- --test-threads=1` (each test spawns its own host on its own ephemeral
//! port, so `--test-threads=4` like the sibling suite would also be safe, but
//! the brief pins `--test-threads=1` for this file and that is what CI runs).
//!
//! See this file's header-adjacent `#![allow(...)]` comment in
//! `adr0100_guestlog_accesslog.rs` for why `unwrap`/`expect`/`panic` are
//! allowed in this harness: the workspace's clippy denies target
//! `#[cfg(test)]` unit modules, not a `tests/` integration binary, and a
//! failed `.expect()`/`panic!()` here IS part of the test signal (bounded
//! waits, harness setup) exactly like the in-crate unit tests those knobs
//! already cover.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

#[path = "common/private_tempdir.rs"]
mod private_tempdir;

use std::io::Read;
use std::path::PathBuf;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

// ── JS verb fixture (T2, T3-iii) ────────────────────────────────────────────

/// `log(i)` — whatever the caller sends as the action body becomes the
/// guest-log message, unmodified. Identical to the sibling suite's
/// `LOG_PASSTHROUGH`.
/// The test client: 4xx/5xx come back as ordinary responses (ureq 3 would otherwise turn them
/// into an `Err` that drops the body), and no proxy variable is honoured.
fn http() -> ureq::Agent {
    ureq::Agent::config_builder().http_status_as_error(false).proxy(None).build().into()
}

const LOG_PASSTHROUGH: &str = r#"function invoke(i){ log(i); return "ok"; }"#;

fn js_runner_path() -> Option<PathBuf> {
    if let Ok(p) = std::env::var("RESTACT_JS_RUNNER_WASM") {
        let pb = PathBuf::from(p);
        if pb.exists() {
            return Some(pb);
        }
    }
    let manifest = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let default =
        manifest.join("../examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm");
    if default.exists() {
        Some(default)
    } else {
        None
    }
}

/// `None` short-circuits the (two) tests that need a guest verb with a clear
/// skip message, mirroring `adr0100_guestlog_accesslog.rs`'s
/// `require_js_runner!` — UNLESS `RESTACT_REQUIRE_JS=1` is set, in which case
/// the missing artifact is a HARD FAILURE naming it, never a silent skip.
macro_rules! require_js_runner {
    () => {
        match js_runner_path() {
            Some(p) => p,
            None => {
                let msg = "examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm is \
                     missing — set RESTACT_JS_RUNNER_WASM or run \
                     `scripts/build-js-runner.sh` before `cargo test --test \
                     adr0100_telemetry_boot`.";
                if std::env::var("RESTACT_REQUIRE_JS").as_deref() == Ok("1") {
                    panic!("RESTACT_REQUIRE_JS=1 but {msg}");
                }
                eprintln!("SKIP: {msg}");
                return;
            }
        }
    };
}

// ── Harness: spawn the real restactd binary, capture its stderr ────────

#[path = "support/bound_port.rs"]
mod bound_port;
use bound_port::wait_for_bound_port;

/// Every ADR-0100 telemetry knob this file exercises, explicitly unset on the
/// baseline `Command` so one test's env never leaks into another's
/// expectations by inheritance from the shell (same rationale as the sibling
/// suite's `env_remove` block for the guest-log/access-log knobs).
fn strip_telemetry_env(cmd: &mut Command) {
    cmd.env_remove("OTEL_EXPORTER_OTLP_ENDPOINT")
        .env_remove("OTEL_EXPORTER_OTLP_TRACES_ENDPOINT")
        .env_remove("OTEL_EXPORTER_OTLP_METRICS_ENDPOINT")
        .env_remove("OTEL_EXPORTER_OTLP_LOGS_ENDPOINT")
        .env_remove("OTEL_EXPORTER_OTLP_HEADERS")
        .env_remove("OTEL_SDK_DISABLED")
        .env_remove("RESTACT_LOG")
        .env_remove("RESTACT_LOG_FORMAT")
        .env_remove("RESTACT_ACCESS_LOG")
        .env_remove("RESTACT_ACCESS_LOG_INVOCATIONS")
        .env_remove("RESTACT_GOVERNED_CREATION")
        .env_remove("RESTACT_POLICY_INHERITANCE")
        .env_remove("RESTACT_ISOLATION")
        .env_remove("RESTACT_JWT_SECRET");
}

struct HostProc {
    child: Child,
    base: String,
    log: Arc<Mutex<Vec<u8>>>,
    _data: tempfile::TempDir,
}

impl HostProc {
    /// Start the real `restactd` binary with a fresh data dir on its own
    /// ephemeral port, and wait for `/healthz` to answer — i.e. for a normal
    /// (non-fatal) boot to complete.
    fn start(runner: Option<&PathBuf>, extra_env: &[(&str, &str)]) -> Self {
        let data = private_tempdir::private_tempdir();
        let bin = env!("CARGO_BIN_EXE_restactd");
        let mut cmd = Command::new(bin);
        cmd.env("RESTACT_BIND", "127.0.0.1:0")
            .env("RESTACT_DATA_DIR", data.path())
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        strip_telemetry_env(&mut cmd);
        if let Some(r) = runner {
            cmd.env("RESTACT_JS_RUNNER_WASM", r);
        }
        for (k, v) in extra_env {
            cmd.env(k, v);
        }
        let mut child = cmd.spawn().expect("spawn restactd");
        let stdout = child.stdout.take().expect("piped stdout");
        let stderr = child.stderr.take().expect("piped stderr");
        let stdout_log = Arc::new(Mutex::new(Vec::new()));
        let stdout_log2 = stdout_log.clone();
        std::thread::spawn(move || {
            let mut stdout = stdout;
            let mut buf = [0u8; 8192];
            loop {
                match stdout.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => stdout_log2.lock().expect("log mutex").extend_from_slice(&buf[..n]),
                }
            }
        });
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
        // I-4: read the OS-chosen port off the boot line instead of
        // reserve-and-dropping one before spawn.
        let port = wait_for_bound_port(&mut child, &stdout_log, &log, Duration::from_secs(30));
        let base = format!("http://127.0.0.1:{port}");
        let deadline = Instant::now() + Duration::from_secs(45);
        loop {
            if http().get(&format!("{base}/healthz")).call().is_ok() {
                break;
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
        Self { child, base, log, _data: data }
    }

    fn stderr_text(&self) -> String {
        String::from_utf8_lossy(&self.log.lock().expect("log mutex")).into_owned()
    }

    fn stderr_len(&self) -> usize {
        self.log.lock().expect("log mutex").len()
    }

    /// Poll until the captured buffer stops growing, instead of guessing a
    /// fixed sleep (identical rationale to the sibling suite's `settle`).
    fn settle(&self) {
        let mut last = self.stderr_len();
        let mut stable = 0;
        let deadline = Instant::now() + Duration::from_secs(5);
        while stable < 3 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(40));
            let now = self.stderr_len();
            if now == last {
                stable += 1;
            } else {
                stable = 0;
                last = now;
            }
        }
    }

    fn deploy_js(&self, route: &str, kind: &str, src: &str) -> u16 {
        let url = format!("{}/v1/modules", self.base);
        let req = http().post(&url)
            .header("Content-Type", "text/javascript")
            .query("verb", route)
            .query("kind", kind)
            .query("lang", "text/javascript")
            // restact#342: not a timing test; the 2 s default 504s on a loaded runner.
            .query("wall_ms", "30000");
        status_of(req.send(src))
    }

    fn post_route(&self, route: &str, body: &str) -> u16 {
        let url = format!("{}/v1/{route}", self.base);
        status_of(http().post(&url).send(body))
    }

    fn get_url(&self, path_and_query: &str) -> u16 {
        let url = format!("{}{path_and_query}", self.base);
        status_of(http().get(&url).call())
    }

    /// R-B4-8 (review M6): seed a bare object so the SSE subscribe below has
    /// something in-scope to GET.
    fn put_url(&self, path_and_query: &str, body: &str) -> u16 {
        let url = format!("{}{path_and_query}", self.base);
        status_of(http().put(&url).header("Content-Type", "application/json").send(body))
    }

    /// A GET with `Accept: text/event-stream` — negotiates the SSE
    /// subscribe branch (ADR-0039) instead of the ordinary data-plane read.
    /// Only the status is read (never the streamed body), so this never
    /// blocks on the connection staying open.
    fn get_sse_url(&self, path_and_query: &str) -> u16 {
        let url = format!("{}{path_and_query}", self.base);
        status_of(http().get(&url).header("Accept", "text/event-stream").call())
    }
}

fn status_of(r: Result<ureq::http::Response<ureq::Body>, ureq::Error>) -> u16 {
    match r {
        Ok(resp) => resp.status().as_u16(),
        Err(e) => panic!("request failed to even get a status: {e}"),
    }
}

impl Drop for HostProc {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// For the two fatal-boot-refusal cases (T3-ii, T5): spawn the binary WITHOUT
/// waiting on `/healthz` (a refused boot never opens the listener, so that
/// wait would just burn 45s before panicking with a confusing message) —
/// instead poll `try_wait()` for the process to exit, bounded to 15s, which
/// is generous for a check that runs before the Tokio runtime is even built
/// (`serve()`'s governed-creation interlock, `host/src/lib.rs`).
fn spawn_expect_fast_exit(extra_env: &[(&str, &str)]) -> (String, ExitStatus) {
    let data = private_tempdir::private_tempdir();
    let bin = env!("CARGO_BIN_EXE_restactd");
    // `:0` is a syntactically valid RESTACT_BIND that is never actually
    // bound on this pre-bind-refusal path (this function's own doc comment
    // above) — no reserve-and-drop needed (hardening fix round 1, I-4).
    let mut cmd = Command::new(bin);
    cmd.env("RESTACT_BIND", "127.0.0.1:0")
        .env("RESTACT_DATA_DIR", data.path())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    strip_telemetry_env(&mut cmd);
    for (k, v) in extra_env {
        cmd.env(k, v);
    }
    let mut child = cmd.spawn().expect("spawn restactd");
    let stderr = child.stderr.take().expect("piped stderr");
    let log = Arc::new(Mutex::new(Vec::new()));
    let log2 = log.clone();
    let reader = std::thread::spawn(move || {
        let mut stderr = stderr;
        let mut buf = [0u8; 8192];
        loop {
            match stderr.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => log2.lock().expect("log mutex").extend_from_slice(&buf[..n]),
            }
        }
    });
    let deadline = Instant::now() + Duration::from_secs(15);
    let status = loop {
        if let Some(st) = child.try_wait().expect("try_wait") {
            break st;
        }
        if Instant::now() > deadline {
            let _ = child.kill();
            let _ = child.wait();
            let so_far = String::from_utf8_lossy(&log.lock().expect("log mutex")).into_owned();
            panic!(
                "restactd did not exit within 15s; expected a fast fatal refusal. \
                 stderr so far:\n{so_far}"
            );
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    let _ = reader.join();
    let text = String::from_utf8_lossy(&log.lock().expect("log mutex")).into_owned();
    (text, status)
}

fn lines_starting_with<'a>(haystack: &'a str, prefix: &str) -> Vec<&'a str> {
    haystack.lines().filter(|l| l.starts_with(prefix)).collect()
}

/// T1(e): "the line never opens `warning:` or `notice:`". A literal
/// whole-boot `count_occurrences(stderr, "warning:") == 0` is NOT usable in
/// this worktree (and possibly not in CI): `bootstrap_all`
/// (`host/src/bootstrap.rs`) unconditionally prints
/// `warning: could not bootstrap demo from examples/demo/target/…` whenever
/// `examples/demo`'s wasm32-wasip1 artifact isn't built — a PRE-EXISTING,
/// ADR-0100-unrelated line this test-engineer pass did not build (only the
/// js-runner artifact, per the brief). So this checks the actual property
/// the brief's (e) protects — the telemetry status is never reported through
/// the `warning:`/`notice:` channels — by scoping to lines whose text
/// AFTER that opener is itself the telemetry status, rather than asserting
/// zero unrelated `warning:`/`notice:` lines exist anywhere in the boot log.
fn assert_no_telemetry_line_misopened(stderr: &str) {
    for opener in ["warning:", "notice:"] {
        for line in lines_starting_with(stderr, opener) {
            let rest = line[opener.len()..].trim_start();
            assert!(
                !rest.starts_with("telemetry"),
                "the telemetry status must be reported only via its own `telemetry:` \
                 boot line, never through the `{opener}` channel (D3); offending line: {line}"
            );
        }
    }
}

// ═════════════════════════════════════════════════════════════════════════
// T1 — boot cells (D3's grammar; brief item (e) folded into every case as an
// additional `warning:`/`notice:` = 0 assertion, per the brief's "count both
// at 0 over the whole boot").
// ═════════════════════════════════════════════════════════════════════════

/// T1(a) — RED today: `telemetry.rs` prints no boot line at all, so "exactly
/// one line starting `telemetry:`" finds ZERO, not one. Exercises D2's "no
/// endpoint" cell and D3's boot-line grammar.
#[test]
fn adr0100_t1a_no_otel_vars_boot_line_is_off_no_endpoint() {
    let host = HostProc::start(None, &[]);
    host.settle();
    let stderr = host.stderr_text();

    let telemetry_lines = lines_starting_with(&stderr, "telemetry:");
    assert_eq!(
        telemetry_lines.len(),
        1,
        "expected exactly one boot line starting `telemetry:` with no OTEL vars set; \
         got {}. full stderr:\n{stderr}",
        telemetry_lines.len()
    );
    assert_eq!(
        telemetry_lines.first().copied().unwrap_or(""),
        "telemetry: off (no OTEL_EXPORTER_OTLP_ENDPOINT)",
        "the boot line must be byte-exact per D3's grammar; full stderr:\n{stderr}"
    );
    assert_no_telemetry_line_misopened(&stderr);
}

/// T1(b) — RED today (same reason as T1a): `OTEL_SDK_DISABLED=true` must
/// select the `off (OTEL_SDK_DISABLED)` cell whether or not an endpoint is
/// ALSO set (D2: "it honours OTEL_SDK_DISABLED=true by building none
/// regardless").
#[test]
fn adr0100_t1b_sdk_disabled_boot_line_with_and_without_endpoint() {
    // Without an endpoint.
    {
        let host = HostProc::start(None, &[("OTEL_SDK_DISABLED", "true")]);
        host.settle();
        let stderr = host.stderr_text();
        let telemetry_lines = lines_starting_with(&stderr, "telemetry:");
        assert_eq!(
            telemetry_lines.len(),
            1,
            "expected exactly one boot line with OTEL_SDK_DISABLED=true, no endpoint; \
             got {}. full stderr:\n{stderr}",
            telemetry_lines.len()
        );
        assert_eq!(
            telemetry_lines.first().copied().unwrap_or(""),
            "telemetry: off (OTEL_SDK_DISABLED)",
            "full stderr:\n{stderr}"
        );
        assert_no_telemetry_line_misopened(&stderr);
    }
    // With an endpoint — OTEL_SDK_DISABLED must still win.
    {
        let host = HostProc::start(
            None,
            &[
                ("OTEL_SDK_DISABLED", "true"),
                ("OTEL_EXPORTER_OTLP_ENDPOINT", "http://127.0.0.1:9"),
            ],
        );
        host.settle();
        let stderr = host.stderr_text();
        let telemetry_lines = lines_starting_with(&stderr, "telemetry:");
        assert_eq!(
            telemetry_lines.len(),
            1,
            "expected exactly one boot line with OTEL_SDK_DISABLED=true AND an endpoint set; \
             got {}. full stderr:\n{stderr}",
            telemetry_lines.len()
        );
        assert_eq!(
            telemetry_lines.first().copied().unwrap_or(""),
            "telemetry: off (OTEL_SDK_DISABLED)",
            "OTEL_SDK_DISABLED must win over an endpoint being set (D2); full stderr:\n{stderr}"
        );
        assert_no_telemetry_line_misopened(&stderr);
    }
}

/// T1(c) — RED today: `OTEL_EXPORTER_OTLP_ENDPOINT` set (SDK not disabled)
/// on a build with no `otel` feature compiled selects the NEW stage-B cell
/// `telemetry: off (otel feature not compiled)` — the ruling this brief adds
/// to D3's grammar in the same change.
// ADR-0100 C.7a: this cell exists only on a build WITHOUT the `otel`
// feature; an `otel` build with an endpoint builds the exporter instead
// (the `adr0100_c7a_*` pins cover that side).
#[cfg(not(feature = "otel"))]
#[test]
fn adr0100_t1c_endpoint_set_selects_otel_feature_not_compiled_cell() {
    let host = HostProc::start(None, &[("OTEL_EXPORTER_OTLP_ENDPOINT", "http://127.0.0.1:9")]);
    host.settle();
    let stderr = host.stderr_text();
    let telemetry_lines = lines_starting_with(&stderr, "telemetry:");
    assert_eq!(
        telemetry_lines.len(),
        1,
        "expected exactly one boot line with an endpoint set on a stage-B (no `otel` feature) \
         build; got {}. full stderr:\n{stderr}",
        telemetry_lines.len()
    );
    assert_eq!(
        telemetry_lines.first().copied().unwrap_or(""),
        "telemetry: off (otel feature not compiled)",
        "full stderr:\n{stderr}"
    );
    assert_no_telemetry_line_misopened(&stderr);
}

/// T1(d) — RED today: a PER-SIGNAL endpoint spelling alone (no base
/// `OTEL_EXPORTER_OTLP_ENDPOINT`) counts as "an endpoint is set", landing on
/// the same cell as T1c.
// ADR-0100 C.7a: this cell exists only on a build WITHOUT the `otel`
// feature; an `otel` build with an endpoint builds the exporter instead
// (the `adr0100_c7a_*` pins cover that side).
#[cfg(not(feature = "otel"))]
#[test]
fn adr0100_t1d_per_signal_traces_endpoint_alone_counts_as_an_endpoint() {
    let host =
        HostProc::start(None, &[("OTEL_EXPORTER_OTLP_TRACES_ENDPOINT", "http://127.0.0.1:9")]);
    host.settle();
    let stderr = host.stderr_text();
    let telemetry_lines = lines_starting_with(&stderr, "telemetry:");
    assert_eq!(
        telemetry_lines.len(),
        1,
        "expected exactly one boot line with only OTEL_EXPORTER_OTLP_TRACES_ENDPOINT set; \
         got {}. full stderr:\n{stderr}",
        telemetry_lines.len()
    );
    assert_eq!(
        telemetry_lines.first().copied().unwrap_or(""),
        "telemetry: off (otel feature not compiled)",
        "a per-signal endpoint alone must be treated as \"an endpoint is set\"; \
         full stderr:\n{stderr}"
    );
}

// ═════════════════════════════════════════════════════════════════════════
// T2 — the worker prints nothing (D9): under RESTACT_ISOLATION=process, a
// verb invocation spawns a worker child, and the WHOLE stderr (parent boot
// line + anything the child might wrongly print) must still show exactly
// ONE `telemetry:` line.
// ═════════════════════════════════════════════════════════════════════════

/// RED today for the boot-line reason (count is 0, not 1) — but structured so
/// that once the boot line exists, a regression where the worker ALSO prints
/// one (count becomes 2) reddens this same assertion, which is the actual D9
/// property under test.
#[test]
fn adr0100_t2_worker_child_prints_no_telemetry_line_under_process_isolation() {
    let runner = require_js_runner!();
    let host = HostProc::start(Some(&runner), &[("RESTACT_ISOLATION", "process")]);
    assert_eq!(
        host.deploy_js("t2worker:v", "action", LOG_PASSTHROUGH),
        201,
        "deploy of the passthrough fixture verb should succeed"
    );
    assert_eq!(
        host.post_route("t2worker:v", "hello from the worker"),
        200,
        "invoking the verb (which spawns a RESTACT_ISOLATION=process worker child) should succeed"
    );
    host.settle();
    let stderr = host.stderr_text();
    let telemetry_lines = lines_starting_with(&stderr, "telemetry:");
    assert_eq!(
        telemetry_lines.len(),
        1,
        "the whole stderr (parent boot line + worker child, inherited per D9) must show \
         exactly ONE `telemetry:` line — the parent's boot line only, never one from the \
         worker; got {}. full stderr:\n{stderr}",
        telemetry_lines.len()
    );
}

// ═════════════════════════════════════════════════════════════════════════
// T3 — snapshot baseline (D3 pin (i)): these three grammars are GREEN TODAY
// and must STAY green through the conversion — they are the conversion
// gate, not a new-behavior pin. Marked accordingly per-block below.
// ═════════════════════════════════════════════════════════════════════════

/// T3(i) — `access method=GET path=… subject=… status=…`
/// (`host/src/lib.rs`'s `access_log`), unchanged.
/// green by design: baseline (already true before telemetry.rs exists; this
/// is the conversion gate B.6 must not break).
#[test]
fn adr0100_t3i_access_log_line_is_byte_identical_baseline() {
    let host = HostProc::start(None, &[("RESTACT_ACCESS_LOG", "1")]);
    assert_eq!(host.get_url("/v1"), 200);
    host.settle();
    let stderr = host.stderr_text();
    // Line-anchored on purpose: a substring count would still pass if the
    // formatter prepended a target or span prefix (`restact.access: access …`),
    // which is exactly the regression this gate exists to catch (ADR-0100 D3,
    // RA6). The line must START with the grammar and end with `status=200`.
    let access_lines: Vec<&str> = stderr
        .lines()
        .filter(|l| l.contains("access method=GET path=/v1 subject="))
        .collect();
    assert_eq!(
        access_lines.len(),
        1,
        "exactly one access line expected; full stderr:\n{stderr}"
    );
    let line = access_lines[0];
    assert!(
        line.starts_with("access method=GET path=/v1 subject=") && line.ends_with(" status=200"),
        "the access-log line must be byte-identical today and after conversion — no prefix, \
         no suffix; got {line:?}\nfull stderr:\n{stderr}"
    );
}

/// T3(ii) — a `fatal:` line prints unchanged, and boot still refuses. The
/// brief's example (`an invalid RESTACT_BIND`) does not reproduce a `fatal:`
/// line in this worktree (an unparsable bind address surfaces through
/// `anyhow`'s default `Termination` `Error: …` formatting, not a `fatal:`
/// line) — this test instead drives the `RESTACT_GOVERNED_CREATION=1`
/// without `RESTACT_POLICY_INHERITANCE=1` refusal (`host/src/lib.rs`'s
/// `serve()`, ADR-0085 D2), which is an existing, easily-driven `fatal:` +
/// `std::process::exit(1)` site. See this file's report for the substitution.
/// green by design: baseline (already true; the conversion gate).
#[test]
fn adr0100_t3ii_fatal_boot_refusal_line_is_byte_identical_baseline() {
    let (stderr, status) = spawn_expect_fast_exit(&[
        ("RESTACT_GOVERNED_CREATION", "1"),
        // RESTACT_POLICY_INHERITANCE deliberately left unset.
    ]);
    assert_eq!(
        status.code(),
        Some(1),
        "the governed-creation boot interlock must still refuse to boot; full stderr:\n{stderr}"
    );
    // R-B4-8 (review M5): line-anchored, not a substring — a substring
    // check would still pass if the formatter prepended `restactd: `
    // or a target/span prefix, exactly the regression T3 exists to catch.
    assert!(
        stderr.lines().any(|l| l.starts_with(
            "fatal: RESTACT_GOVERNED_CREATION=1 requires RESTACT_POLICY_INHERITANCE=1"
        )),
        "the fatal: line's text must be unchanged by the telemetry conversion; full stderr:\n{stderr}"
    );
}

/// T3(iii) — a `[guest … log …]` line (`host/src/wasm_exec.rs`), unchanged.
/// green by design: baseline (already true; the conversion gate).
#[test]
fn adr0100_t3iii_guest_log_line_is_byte_identical_baseline() {
    let runner = require_js_runner!();
    let host = HostProc::start(Some(&runner), &[]);
    assert_eq!(host.deploy_js("t3guest:v", "action", LOG_PASSTHROUGH), 201);
    assert_eq!(host.post_route("t3guest:v", "hello"), 200);
    host.settle();
    let stderr = host.stderr_text();
    let guest_lines = lines_starting_with(&stderr, "[guest t3guest:v log");
    assert_eq!(
        guest_lines.len(),
        1,
        "exactly one `[guest …]` line should carry this invocation's log record; \
         full stderr:\n{stderr}"
    );
    // R-B4-8 (review M5): the WHOLE line, not a `.contains("hello")`
    // substring check — a trailing field or suffix appended after the
    // message would still pass a substring check, which is exactly the
    // regression this pin exists to catch.
    assert_eq!(
        guest_lines[0], "[guest t3guest:v log info] hello",
        "the guest-log line must be byte-identical to today's grammar; full stderr:\n{stderr}"
    );
}

// ═════════════════════════════════════════════════════════════════════════
// R-B4-3 (review I4) — the ONE path on which `TelemetryError` is ever
// observable: an invalid `RESTACT_LOG` EnvFilter directive refuses to boot
// with a `fatal:` line, never a `telemetry:` line (init fails before ever
// reaching the boot-line eprintln).
// ═════════════════════════════════════════════════════════════════════════

#[test]
fn adr0100_i4_invalid_restact_log_filter_is_a_fatal_boot_refusal() {
    let (stderr, status) = spawn_expect_fast_exit(&[("RESTACT_LOG", "=debug")]);
    assert_eq!(
        status.code(),
        Some(1),
        "an invalid RESTACT_LOG filter must refuse to boot; full stderr:\n{stderr}"
    );
    assert!(
        stderr
            .lines()
            .any(|l| l.starts_with("fatal: telemetry initialization failed:")),
        "expected a `fatal: telemetry initialization failed: …` line; full stderr:\n{stderr}"
    );
    assert!(
        lines_starting_with(&stderr, "telemetry:").is_empty(),
        "a failed telemetry init must never ALSO print a telemetry: boot line — that would mean \
         the failure happened after the line, contradicting the boot refusal; full stderr:\n{stderr}"
    );
}

// ═════════════════════════════════════════════════════════════════════════
// T4 — RESTACT_LOG_FORMAT=json: every stderr line AFTER the (plain-text)
// boot line parses as a JSON object with level/target/message, and the
// access event's `message` matches the text-format grammar.
// ═════════════════════════════════════════════════════════════════════════

/// RED today (ADR-0100 B.6 cluster 7a): this test's ONE exemption — "the demo-bootstrap
/// warning is a pre-conversion `eprintln!` … removed when B.6 converts
/// `bootstrap.rs`" — is REMOVED in this commit, ahead of the cluster 7a
/// implementer converting `bootstrap.rs`. Before that conversion lands,
/// `bootstrap_all`'s "warning: could not bootstrap demo from …" line (still a
/// raw `eprintln!`, fired by every one of this job's runs because
/// `examples/demo`'s wasm is not built here) is plain text under
/// `RESTACT_LOG_FORMAT=json`, so the "every line after the boot line parses"
/// loop below hits it and panics — the intended RED. Once cluster 7a lands
/// (`bootstrap.rs`'s nine `eprintln!` sites become `tracing` events), this
/// line becomes one more parseable JSON object like every other converted
/// line, with no exemption needed, and the test goes green again with NO
/// special-casing left in it.
#[test]
fn adr0100_t4_json_format_every_line_after_boot_parses_and_access_message_matches_text() {
    let host = HostProc::start(None, &[("RESTACT_LOG_FORMAT", "json"), ("RESTACT_ACCESS_LOG", "1")]);
    assert_eq!(host.get_url("/v1"), 200);
    host.settle();
    let stderr = host.stderr_text();
    let lines: Vec<&str> = stderr.lines().filter(|l| !l.trim().is_empty()).collect();
    assert!(!lines.is_empty(), "expected at least the boot line on stderr; got none");

    // The boot line stays plain text in every format (D3's grammar is
    // stated unconditionally, and it is the one line JSON mode does not
    // wrap — it is printed before/outside the tracing subscriber's event
    // stream). Every OTHER line must be one parseable JSON object.
    let mut saw_access_message = false;
    for line in &lines {
        if line.starts_with("telemetry:") {
            continue;
        }
        // The demo-bootstrap exemption that used to sit here is GONE
        // (ADR-0100 B.6 cluster 7a): once `bootstrap.rs` converts, this line
        // is an ordinary JSON event like every other converted line, and
        // tolerating it here would hide a real regression if it (or any
        // other line) ever reverted to plain `eprintln!` text.
        let v: serde_json::Value = serde_json::from_str(line).unwrap_or_else(|e| {
            panic!("RESTACT_LOG_FORMAT=json: line did not parse as JSON ({e}): {line:?}")
        });
        let obj = v.as_object().unwrap_or_else(|| panic!("expected a JSON object, got: {line}"));
        for field in ["level", "target", "message"] {
            assert!(
                obj.contains_key(field),
                "JSON line missing required field `{field}`: {line}"
            );
        }
        if let Some(msg) = obj.get("message").and_then(|m| m.as_str()) {
            if msg.starts_with("access method=GET path=/v1 subject=") {
                saw_access_message = true;
            }
        }
    }
    assert!(
        saw_access_message,
        "expected one JSON line whose `message` field equals the text-format access-log \
         grammar (`access method=GET path=/v1 subject=…`); full stderr:\n{stderr}"
    );
}

// ═════════════════════════════════════════════════════════════════════════
// T5 — RESTACT_LOG=error hides the (info-level) access line but not a
// fatal: line — the EnvFilter is live.
// ═════════════════════════════════════════════════════════════════════════

/// RED today: `RESTACT_LOG` is read nowhere, so the access line (currently a
/// direct, unconditional `eprintln!`) still reaches stderr regardless of
/// `RESTACT_LOG=error` — the "must be hidden" assertion fails.
#[test]
fn adr0100_t5_restact_log_error_hides_access_but_not_fatal() {
    // (a) RED — the access line (info) must be filtered out.
    {
        let host = HostProc::start(None, &[("RESTACT_LOG", "error"), ("RESTACT_ACCESS_LOG", "1")]);
        assert_eq!(host.get_url("/v1"), 200);
        host.settle();
        let stderr = host.stderr_text();
        assert!(
            !stderr.contains("access method=GET path=/v1 subject="),
            "RESTACT_LOG=error must hide the info-level access line via a live EnvFilter; \
             full stderr:\n{stderr}"
        );
    }
    // (b) positive control — a fatal: line (error-or-above) must NOT be
    // hidden by the same filter. Already true today (fatal is unconditional,
    // unaffected by an as-yet-nonexistent filter); must stay true.
    {
        let (stderr, status) =
            spawn_expect_fast_exit(&[("RESTACT_LOG", "error"), ("RESTACT_GOVERNED_CREATION", "1")]);
        assert_eq!(status.code(), Some(1), "the boot refusal must still occur; stderr:\n{stderr}");
        // R-B4-8 (review M5): same anchored form as T3(ii) — line-anchored,
        // not a substring.
        assert!(
            stderr.lines().any(|l| l.starts_with(
                "fatal: RESTACT_GOVERNED_CREATION=1 requires RESTACT_POLICY_INHERITANCE=1"
            )),
            "RESTACT_LOG=error must not hide a fatal: line; full stderr:\n{stderr}"
        );
    }
}

// ═════════════════════════════════════════════════════════════════════════
// R-B4-8 (review M6) — the one `access_log` call site with no test:
// `access method=GET-SSE path=…` (`host/src/lib.rs`'s SSE-subscribe
// branch). All nine `access_log` callers share the one format string
// (verified by the sibling `adr0100_guestlog_accesslog` suite), so this is
// a byte-identity gap the B.4 pilot surfaced rather than introduced —
// closed here.
// ═════════════════════════════════════════════════════════════════════════

#[test]
fn adr0100_m6_get_sse_access_line_is_logged() {
    let host = HostProc::start(None, &[("RESTACT_ACCESS_LOG", "1")]);
    assert_eq!(
        host.put_url("/v1/m6sse/1", r#"{"v":"1"}"#),
        201,
        "seed object PUT should succeed"
    );
    assert_eq!(
        host.get_sse_url("/v1/m6sse/1"),
        200,
        "an SSE subscribe on an existing bare object should open the event stream"
    );
    host.settle();
    let stderr = host.stderr_text();
    let sse_lines = lines_starting_with(&stderr, "access method=GET-SSE path=");
    assert_eq!(
        sse_lines.len(),
        1,
        "exactly one `access method=GET-SSE path=…` line expected; full stderr:\n{stderr}"
    );
}

// ═════════════════════════════════════════════════════════════════════════
// T6 — structural (source-shape) pins. Reads files under CARGO_MANIFEST_DIR
// directly (no include_str! of a nonexistent module, so this crate still
// compiles when telemetry.rs is absent).
// ═════════════════════════════════════════════════════════════════════════

fn read_src(rel: &str) -> String {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(rel);
    std::fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("failed to read {}: {e}", path.display()))
}

/// T6(i) — RED today via `telemetry.rs`'s EXISTENCE assertion (the one
/// permitted exception to "fails at an assertion, not at compile time" — a
/// nonexistent file can't be read at all). Once the implementer creates the
/// file, the rest of this test starts exercising the actual pin: exactly one
/// `"RESTACT_WORKER"` literal inside it, and the four PRE-EXISTING reads
/// (`lib.rs` x1, `boot.rs` x1, `wasm_exec.rs` x1, `egress.rs` x1 — today's counts, verified
/// live in this worktree; the ADR's own line numbers have drifted since it
/// was written, so this pins occurrence COUNTS per file, not line numbers)
/// unchanged.
#[test]
fn adr0100_t6i_telemetry_rs_exists_with_exactly_one_restact_worker_read() {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("src/telemetry.rs");
    assert!(
        path.exists(),
        "host/src/telemetry.rs does not exist yet (ADR-0100 D1); this is the ONE test in this \
         file allowed to fail on an existence check rather than a behavioral assertion"
    );
    let telemetry_src = read_src("src/telemetry.rs");
    let count = telemetry_src.matches("\"RESTACT_WORKER\"").count();
    assert_eq!(
        count, 1,
        "telemetry.rs must contain EXACTLY ONE `\"RESTACT_WORKER\"` literal (the single \
         `pub(crate) fn is_worker()` accessor, ADR-0100 D1); found {count}"
    );

    // The four pre-existing reads, unchanged (counts verified live in this
    // worktree before this file was written: lib.rs=1, boot.rs=1, wasm_exec.rs=1,
    // egress.rs=1 — NOT counting process_exec.rs's unrelated
    // `cmd.env("RESTACT_WORKER", "1")` WRITE, which the brief's D1 citation
    // does not include in "reads").
    // `run` (lib.rs) and `env_wants_cross_process_locks` (boot.rs) each read it once.
    let lib_count = read_src("src/lib.rs").matches("\"RESTACT_WORKER\"").count();
    let boot_count = read_src("src/boot.rs").matches("\"RESTACT_WORKER\"").count();
    let wasm_exec_count = read_src("src/wasm_exec.rs").matches("\"RESTACT_WORKER\"").count();
    let egress_count = read_src("src/egress.rs").matches("\"RESTACT_WORKER\"").count();
    assert_eq!(lib_count, 1, "lib.rs's `run` keeps one RESTACT_WORKER read");
    assert_eq!(boot_count, 1, "boot.rs's `env_wants_cross_process_locks` carries the other RESTACT_WORKER read");
    assert_eq!(
        wasm_exec_count, 1,
        "wasm_exec.rs's pre-existing RESTACT_WORKER read must stay at 1"
    );
    assert_eq!(egress_count, 1, "egress.rs's pre-existing RESTACT_WORKER read must stay at 1");
}

/// The worker-spawn `env_remove` chain's byte window in `process_exec.rs` —
/// the SAME window T6(ii)'s narrowed exemption (R-B4-4 / review I5) and
/// T6(iii)'s spelling pin both read, so the exemption enforces exactly the
/// rule `telemetry.rs`'s own doc comment states ("except process_exec.rs's
/// worker-spawn env_remove block") rather than the whole file.
fn process_exec_env_remove_window(text: &str) -> (usize, usize) {
    let start = text.find(".env_remove(\"RESTACT_ISOLATION\")").unwrap_or_else(|| {
        panic!("could not locate the worker-spawn env_remove chain in process_exec.rs")
    });
    // The chain is a handful of `.env_remove(...)` calls in a row; a
    // generous fixed window covers it comfortably without depending on an
    // exact end marker (which the implementer's edit will move anyway).
    let end = (start + 4000).min(text.len());
    (start, end)
}

/// T6(ii) — no `OTEL_`-prefixed literal outside `telemetry.rs`, and outside
/// `process_exec.rs` ONLY inside its worker-spawn `env_remove` window (R-B4-4
/// / review I5: the exemption used to cover the WHOLE of `process_exec.rs`,
/// so an `env::var("OTEL_EXPORTER_OTLP_ENDPOINT")` read anywhere else in that
/// file would have passed this pin — narrowed to the same window T6(iii)
/// computes, so an offender outside the window reddens this test even
/// though it's in the "allowed" file).
/// green by design: baseline (vacuously true today — zero `OTEL_` literals
/// exist anywhere in `host/src/` yet — but this is a REAL regression pin: it
/// reddens the moment an OTEL_ name is spelled in a fourth file, e.g. if the
/// implementer inlines a per-signal endpoint check directly in `lib.rs`
/// instead of confining it to the facade).
#[test]
fn adr0100_t6ii_no_otel_literal_outside_telemetry_and_process_exec() {
    let src_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut offenders = Vec::new();
    visit_rs_files(&src_dir, &mut |path| {
        let rel = path.strip_prefix(&src_dir).unwrap_or(path);
        let rel_str = rel.to_string_lossy().into_owned();
        if rel_str == "telemetry.rs" {
            return;
        }
        let text = std::fs::read_to_string(path).unwrap_or_default();
        if rel_str == "process_exec.rs" {
            let (win_start, win_end) = process_exec_env_remove_window(&text);
            for (byte_idx, _) in text.match_indices("OTEL_") {
                if byte_idx >= win_start && byte_idx < win_end {
                    continue;
                }
                let line_no = text[..byte_idx].matches('\n').count() + 1;
                let line = text.lines().nth(line_no - 1).unwrap_or("").trim();
                offenders.push(format!("{rel_str}:{line_no}: {line} (outside the env_remove window)"));
            }
            return;
        }
        for (i, line) in text.lines().enumerate() {
            if line.contains("OTEL_") {
                offenders.push(format!("{rel_str}:{}: {}", i + 1, line.trim()));
            }
        }
    });
    assert!(
        offenders.is_empty(),
        "an `OTEL_`-prefixed literal appeared outside telemetry.rs, or outside \
         process_exec.rs's env_remove window (ADR-0100 D1 pin (ii), narrowed by I5): {offenders:?}"
    );
}

/// T6(iii) — `process_exec.rs`'s `env_remove` chain gains all NINE OTEL
/// spellings (the union of ADR-0100 D9's
/// text and the B.4 brief): the base endpoint and its three per-signal
/// spellings, `OTEL_EXPORTER_OTLP_HEADERS` and ITS three per-signal
/// spellings (headers may carry credentials, so they matter most), and
/// `OTEL_SDK_DISABLED`. The worker never exports through the single
/// accessor anyway; this is defence in depth and credential hygiene.
/// RED today: process_exec.rs's env_remove chain names none of these.
#[test]
fn adr0100_t6iii_process_exec_env_removes_nine_otel_spellings() {
    let text = read_src("src/process_exec.rs");
    let (block_start, window_end) = process_exec_env_remove_window(&text);
    let block = &text[block_start..window_end];

    let required = [
        "OTEL_EXPORTER_OTLP_ENDPOINT",
        "OTEL_EXPORTER_OTLP_TRACES_ENDPOINT",
        "OTEL_EXPORTER_OTLP_METRICS_ENDPOINT",
        "OTEL_EXPORTER_OTLP_LOGS_ENDPOINT",
        "OTEL_EXPORTER_OTLP_HEADERS",
        "OTEL_EXPORTER_OTLP_TRACES_HEADERS",
        "OTEL_EXPORTER_OTLP_METRICS_HEADERS",
        "OTEL_EXPORTER_OTLP_LOGS_HEADERS",
        "OTEL_SDK_DISABLED",
    ];
    let missing: Vec<&str> =
        required.iter().copied().filter(|name| !block.contains(name)).collect();
    assert!(
        missing.is_empty(),
        "process_exec.rs's worker-spawn env_remove chain is missing these OTEL spellings: \
         {missing:?} (ADR-0100 D9 \"env_remove extension\")"
    );
}

fn visit_rs_files(dir: &std::path::Path, f: &mut dyn FnMut(&std::path::Path)) {
    let entries = match std::fs::read_dir(dir) {
        Ok(e) => e,
        Err(_) => return,
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            visit_rs_files(&path, f);
        } else if path.extension().and_then(|e| e.to_str()) == Some("rs") {
            f(&path);
        }
    }
}

// ═════════════════════════════════════════════════════════════════════════
// T7 — idempotence is the IMPLEMENTER's unit test (the `telemetry::init` API
// does not exist yet, so there is nothing process-level for this
// test-engineer pass to pin). Left as a documented no-op per the brief.
// ═════════════════════════════════════════════════════════════════════════

// ═════════════════════════════════════════════════════════════════════════
// B.5b item 7 — RESTACT_LOG_FORMAT=json: the access line for `GET /v1` (the
// object COLLECTION endpoint, `list_objects_handler`) carries a non-empty
// `span_id` once its request is wrapped in a span.
//
// `GET /v1` is deliberately chosen over the `/v1/{*path}` wildcard: it was
// originally picked because `http_server_span_middleware` was scoped to the
// wildcard route only, making a wildcard GET vacuously green. B3
// later made `http.server` ROUTER-WIDE, so `GET /v1` now
// gets exactly the same span coverage every other route does — the pin
// below is a plain regression guard today, not a B.5b RED, but the request
// choice is kept for continuity with the rest of this file's history.
//
// Minor 10: the hex check accepted UPPERCASE hex
// (`is_ascii_hexdigit`, which is true for `A-F` too) even though
// `telemetry.rs`'s own formatter (`format!("{:x}", …)`) can only ever
// produce lowercase — a regression to `{:X}` would slip past this pin
// undetected. It also never asserted `trace_id == ""` (stage B mints no
// OTel trace id at all, D2/D9 — `telemetry.rs`'s own unit tests pin this at
// `trace_id`'s point of definition, but nothing here did for a REAL access
// line under a real span). Both strengthened below; still green today
// (production is already correct on both counts) — the mutation this makes
// catchable is a FUTURE regression, not a currently-live gap.
// ═════════════════════════════════════════════════════════════════════════
#[test]
fn adr0100_b5b_json_format_access_line_for_the_object_collection_get_has_a_nonempty_span_id() {
    let host = HostProc::start(None, &[("RESTACT_LOG_FORMAT", "json"), ("RESTACT_ACCESS_LOG", "1")]);
    assert_eq!(host.get_url("/v1"), 200);
    host.settle();
    let stderr = host.stderr_text();

    let mut access_span_id: Option<String> = None;
    let mut access_trace_id: Option<String> = None;
    for line in stderr.lines().filter(|l| !l.trim().is_empty()) {
        if line.starts_with("telemetry:") || line.starts_with("warning: could not bootstrap demo from ") {
            continue;
        }
        let Ok(v) = serde_json::from_str::<serde_json::Value>(line) else {
            continue;
        };
        let msg = v.get("message").and_then(|m| m.as_str()).unwrap_or("");
        if msg.starts_with("access method=GET path=/v1 subject=") {
            access_span_id = v.get("span_id").and_then(|s| s.as_str()).map(str::to_string);
            access_trace_id = v.get("trace_id").and_then(|s| s.as_str()).map(str::to_string);
        }
    }
    let access_span_id = access_span_id
        .unwrap_or_else(|| panic!("expected a JSON access line for GET /v1; full stderr:\n{stderr}"));
    assert!(
        !access_span_id.is_empty()
            && access_span_id.chars().all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()),
        "GET /v1's access line must carry a non-empty LOWERCASE-hex span_id once the request is \
         wrapped in a span (ADR-0100 B.5b — router-wide http.server, B3); got {access_span_id:?}; \
         full stderr:\n{stderr}"
    );
    assert_eq!(
        access_trace_id.as_deref(),
        Some(""),
        "stage B mints no OTel trace id (D2/D9) — the canonical trace_id must stay the empty \
         string even on a line that DOES carry a real span_id; got {access_trace_id:?}; full \
         stderr:\n{stderr}"
    );
}

// ═════════════════════════════════════════════════════════════════════════
// B.6 step 0 — ADR-0100 D3 regression fix (orchestrator ruling, 2026-09-22):
// since B.4 installed the process's one subscriber, a bare `RESTACT_LOG`
// default of `"info"` admits EVERY target at INFO, so a THIRD-PARTY crate's
// own `tracing` events reach stderr too — e.g. `rmcp` (3.1.4,
// `service.rs:1342`) unconditionally logs
// `tracing::info!(?peer_info, "Service initialized as server")` on target
// `rmcp::service` whenever a Streamable HTTP session is created. Before B.4
// that line went nowhere (no subscriber existed at all) — D3's
// byte-identical rule is broken by the bare `"info"` default. The fix
// narrows the DEFAULT ONLY (an explicit `RESTACT_LOG` is still taken
// verbatim — T5 above already pins that) to admit this crate's own targets
// at `info` and every other target at `warn`.
// ═════════════════════════════════════════════════════════════════════════

/// One `POST /mcp` JSON-RPC `initialize` call over the real process's HTTP
/// listener — the cheapest reliable trigger for a third-party info-level
/// `tracing` event. Mirrors `mcp_facet.rs`'s own `initialize_body`/
/// `mcp_call` test fixtures, copied (not imported) per this file's own
/// stated convention (its header comment) of copying rather than sharing
/// test plumbing across `tests/*.rs` binaries.
fn mcp_initialize(host: &HostProc) -> u16 {
    let url = format!("{}/mcp", host.base);
    let body = serde_json::json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "protocolVersion": "2025-11-25",
            "capabilities": {},
            "clientInfo": {"name": "adr0100-d3-test", "version": "0.0.0"}
        }
    });
    let resp = http().post(&url)
        .header("Content-Type", "application/json")
        .header("Accept", "application/json, text/event-stream")
        .header("mcp-protocol-version", "2025-11-25")
        .send(&body.to_string());
    status_of(resp)
}

/// RED today: the current default (a bare `"info"` `EnvFilter` directive)
/// admits every target at INFO, so rmcp's own session-start log reaches
/// stderr exactly like `restact.access` does — this assertion (that it must
/// NOT) fails until the default directive is narrowed to this crate's own
/// targets.
#[test]
fn adr0100_d3_default_filter_hides_third_party_info_events() {
    let host = HostProc::start(None, &[("RESTACT_MCP", "1")]);
    assert_eq!(
        mcp_initialize(&host),
        200,
        "the initialize call itself must succeed"
    );
    host.settle();
    let stderr = host.stderr_text();
    assert!(
        !stderr.contains("Service initialized as server"),
        "a third-party crate's own INFO event (rmcp's session-start log) must not reach stderr \
         under the DEFAULT RESTACT_LOG (unset) — ADR-0100 D3 is byte-identical to before B.4, \
         when this event went nowhere; full stderr:\n{stderr}"
    );
}

/// Positive control: an EXPLICIT `RESTACT_LOG=info` is taken verbatim (never
/// narrowed by the default's own crate allowlist), so the same third-party
/// event DOES reach stderr once an operator asks for `info` by name.
#[test]
fn adr0100_d3_explicit_restact_log_info_still_admits_third_party_events() {
    let host = HostProc::start(None, &[("RESTACT_MCP", "1"), ("RESTACT_LOG", "info")]);
    assert_eq!(
        mcp_initialize(&host),
        200,
        "the initialize call itself must succeed"
    );
    host.settle();
    let stderr = host.stderr_text();
    assert!(
        stderr.contains("Service initialized as server"),
        "an EXPLICIT RESTACT_LOG=info must be taken verbatim, not narrowed by the default's own \
         allowlist — the third-party event must still reach stderr; full stderr:\n{stderr}"
    );
}

/// Positive control: this crate's OWN `restact.access` target keeps reaching
/// stderr at INFO under the (now-narrowed) default — the fix must admit
/// `restact`-prefixed targets, not silence them along with everything else.
#[test]
fn adr0100_d3_default_filter_still_admits_restact_access() {
    let host = HostProc::start(None, &[("RESTACT_ACCESS_LOG", "1")]);
    assert_eq!(host.get_url("/v1"), 200);
    host.settle();
    let stderr = host.stderr_text();
    assert!(
        stderr.contains("access method=GET path=/v1 subject="),
        "the default filter must still admit this crate's own `restact.access` target at info; \
         full stderr:\n{stderr}"
    );
}
