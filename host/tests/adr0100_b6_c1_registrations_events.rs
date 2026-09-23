//! ADR-0100 B.6 cluster 1 (`host/src/registrations.rs` + `host/src/events.rs`)
//! — the `eprintln!` → `tracing` conversion pins, per
//! `.superpowers/sdd/observability-2026-09/brief-B6-conversion.md`'s
//! "Per-cluster pins" and "Conversion rules".
//!
//! Cluster sites (brief's own list): `registrations.rs:234` (the
//! `postgres`-feature `reload_from_store` line, `LOG_PG_REGISTRATIONS`
//! target), `:594` (quota-exceeded skip), `:608` (firing failed), `:612`
//! (firing task failed), `:673` (schedule claim/persist failed), `:710`
//! (subscription min-gap drop), `:784` (subscription delivery lagged);
//! `events.rs:388` (`warning: durable event log persist failed`).
//!
//! Level policy this file pins for the cluster (stated once, applied
//! consistently): a line whose text names an actual failure (contains
//! "failed") is ERROR; the one line that already opens `warning:` is WARN.
//! **Refined 2026-09-22** ("level by MEANING", the brief's general rule 2):
//! `:594` (quota-exceeded skip) and `:710` (min-gap drop) are LOST WORK, not
//! a mere no-op, so they are WARN too, not INFO — the two JSON pins below
//! were updated accordingly (this is the one authorized pin-file edit this
//! task made; everything else in this file is unchanged from the
//! test-engineer's original). This cluster has no literal `fatal:`/`error:`
//! opening, so "error" here is assigned by the ONE line whose own text says
//! a firing itself failed (`:608`; `:612`/`:673` mirror it structurally in
//! the not-independently-driven section below), not by a literal text
//! prefix.
//! Target: `restact.registrations` for every `registrations.rs` site,
//! `restact.events` for the one `events.rs` site (per this task's brief).
//!
//! Four of the eight sites are driven end-to-end against the REAL binary
//! (byte-identical / JSON / filter, below); the other four
//! (`:234` postgres-only, `:612` a JoinError from a task panic, `:673` an
//! in-process coordinator claim that does not fail without a fault-injected
//! backend, `:784` a broadcast-channel Lagged error that is a genuine timing
//! race) are contorted to drive without a postgres backend or a fault-
//! injection harness this task's scope does not include — each is instead
//! pinned STRUCTURALLY (its literal message text unchanged in source), per
//! the brief's "Where a line cannot be driven without contortion, say so and
//! pin its format string structurally instead" allowance. See the
//! `b6c1_not_independently_driven_sites_keep_their_message_text` test at the
//! bottom of this file for exactly which text is pinned and why.
//!
//! **Pins 1 (byte-identical) are GREEN TODAY BY CONSTRUCTION** — every site
//! this file drives is, today, a plain unconditional `eprintln!`, so of
//! course the process's stderr contains exactly that text; these tests are
//! the RED-when-changed conversion gate (the brief's own framing), not a
//! red-today pin. Pins 2 (JSON), 3 (filter) and 4 (structural, zero
//! `eprintln!`) are RED today, and are the actual "this behavior does not
//! exist yet" pins.
//!
//! Harness: copied from `adr0100_span_stderr_unchanged.rs` (each
//! `tests/*.rs` file compiles as its own binary crate, so this is the
//! established convention in this tree rather than a new one).
//!
//! Run with `cd host && umask 022 && RESTACT_REQUIRE_JS=1 cargo test --test
//! adr0100_b6_c1_registrations_events -- --test-threads=4` (each test spawns
//! its own host on its own ephemeral port).

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::io::Read;
use std::net::TcpListener;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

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

macro_rules! require_js_runner {
    () => {
        match js_runner_path() {
            Some(p) => p,
            None => {
                let msg = "examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm is \
                     missing — set RESTACT_JS_RUNNER_WASM or run \
                     `scripts/build-js-runner.sh` before this test.";
                if std::env::var("RESTACT_REQUIRE_JS").as_deref() == Ok("1") {
                    panic!("RESTACT_REQUIRE_JS=1 but {msg}");
                }
                eprintln!("SKIP: {msg}");
                return;
            }
        }
    };
}

fn free_port() -> u16 {
    let l = TcpListener::bind("127.0.0.1:0").expect("bind ephemeral port to reserve one");
    l.local_addr().expect("local_addr").port()
}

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
        .env_remove("RESTACT_JWT_SECRET")
        .env_remove("RESTACT_QUOTA_CALLS")
        .env_remove("RESTACT_QUOTA_FUEL")
        .env_remove("RESTACT_SCHEDULE_MIN_INTERVAL_SECS")
        .env_remove("RESTACT_SUB_MIN_GAP_MS")
        .env_remove("RESTACT_DURABLE_EVENTS");
}

struct HostProc {
    child: Child,
    base: String,
    log: Arc<Mutex<Vec<u8>>>,
    data: tempfile::TempDir,
}

impl HostProc {
    fn start(runner: &PathBuf, extra_env: &[(&str, &str)]) -> Self {
        let data = tempfile::tempdir().expect("tempdir");
        let port = free_port();
        let bin = env!("CARGO_BIN_EXE_restact-host");
        let mut cmd = Command::new(bin);
        cmd.env("RESTACT_BIND", format!("127.0.0.1:{port}"))
            .env("RESTACT_DATA_DIR", data.path())
            .env("RESTACT_JS_RUNNER_WASM", runner)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped());
        strip_telemetry_env(&mut cmd);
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
            if Instant::now() > deadline {
                let so_far = String::from_utf8_lossy(&log.lock().expect("log mutex")).into_owned();
                panic!("restact-host did not become healthy in time; stderr so far:\n{so_far}");
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        Self {
            child,
            base,
            log,
            data,
        }
    }

    fn stderr_text(&self) -> String {
        String::from_utf8_lossy(&self.log.lock().expect("log mutex")).into_owned()
    }

    fn stderr_len(&self) -> usize {
        self.log.lock().expect("log mutex").len()
    }

    /// Poll until `pred` matches the current stderr text, or `deadline`
    /// elapses — a condition wait keyed on what the assertion actually
    /// reads (the min-gap/quota/schedule-fire lines land on a ~1s timer
    /// tick or an async background delivery loop, not synchronously with
    /// the triggering HTTP response).
    fn wait_for(&self, deadline: Duration, mut pred: impl FnMut(&str) -> bool) -> String {
        let end = Instant::now() + deadline;
        loop {
            let text = self.stderr_text();
            if pred(&text) {
                return text;
            }
            if Instant::now() > end {
                return text;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }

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
        let req = ureq::post(&url)
            .set("Content-Type", "text/javascript")
            .query("verb", route)
            .query("kind", kind)
            .query("lang", "text/javascript");
        status_of(req.send_string(src))
    }

    fn post_route(&self, route: &str, body: &str) -> u16 {
        let url = format!("{}/v1/{route}", self.base);
        status_of(ureq::post(&url).send_string(body))
    }

    /// `POST` a JSON body to an arbitrary `/v1/...` path (schedule/subscription
    /// registration; neither is a verb route). Returns `(status, location)`,
    /// where `location` is the `Location` response header's last path segment
    /// (the registration id) when present.
    fn post_json(&self, path: &str, body: &str) -> (u16, Option<String>) {
        let url = format!("{}{path}", self.base);
        match ureq::post(&url)
            .set("Content-Type", "application/json")
            .send_string(body)
        {
            Ok(resp) => {
                let loc = resp
                    .header("Location")
                    .and_then(|l| l.rsplit('/').next())
                    .map(str::to_string);
                (resp.status(), loc)
            }
            Err(ureq::Error::Status(code, resp)) => {
                let loc = resp
                    .header("Location")
                    .and_then(|l| l.rsplit('/').next())
                    .map(str::to_string);
                (code, loc)
            }
            Err(e) => panic!("request failed to even get a status: {e}"),
        }
    }
}

fn status_of(r: Result<ureq::Response, ureq::Error>) -> u16 {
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

// ═════════════════════════════════════════════════════════════════════════
// Pin 1 — byte-identical stderr, GREEN TODAY (the conversion's regression
// gate: today's plain `eprintln!` obviously prints this text; the implementer
// must keep it identical once converted to a `tracing` event).
// ═════════════════════════════════════════════════════════════════════════

/// `registrations.rs:594` — a schedule fire skipped because its registrant is
/// over quota. Driven with `RESTACT_QUOTA_CALLS=1`: the ONE allowed call is
/// consumed by the verb deploy itself (`quota_debit` bumps both the fuel AND
/// calls tallies, `host/src/quota.rs:311`), so by the time the ~1s schedule
/// timer fires, `quota_exceeded` is already tripped and the target verb is
/// NEVER actually invoked — verified live: `deploy=201, sched=201`, then two
/// `not fired` lines (one per tick within the wait window), never a
/// `firing failed`/success line.
#[test]
fn b6c1_quota_exceeded_stderr_byte_identical() {
    let runner = require_js_runner!();
    let host = HostProc::start(
        &runner,
        &[
            ("RESTACT_QUOTA_CALLS", "1"),
            ("RESTACT_SCHEDULE_MIN_INTERVAL_SECS", "1"),
        ],
    );
    assert_eq!(
        host.deploy_js("b6c1q:t", "action", r#"function invoke(i){ return "ok"; }"#),
        201
    );
    let (status, id) = host.post_json(
        "/v1/schedules",
        r#"{"target":"b6c1q:t","intervalSeconds":1}"#,
    );
    assert_eq!(status, 201);
    let id = id.expect("Location header must carry the schedule id");

    let expected = format!("[schedule {id}] not fired: registrant 'anonymous' over quota");
    let stderr = host.wait_for(Duration::from_secs(8), |t| t.contains(&expected));
    assert!(
        stderr.lines().any(|l| l == expected),
        "expected the byte-identical line {expected:?}; full stderr:\n{stderr}"
    );
}

/// `registrations.rs:608` — a schedule firing whose target invoke() returns
/// an error. Driven by redeploying the SAME route as `kind=function` AFTER
/// the schedule is created (creation itself validates the target exists and
/// is an action, `validate_target`, `registrations.rs:181`) — the fire loop
/// calls `exec.invoke(route, Some(VerbKind::Action), ..)` directly, with no
/// re-validation, so it now hits `InvokeError::MethodMismatch(Function)`,
/// Display `"method does not match verb kind Function"`
/// (`host/src/wasm_exec/types.rs`'s `Display for InvokeError`,
/// `host/src/wasm_exec.rs:2821`) — fully deterministic, verified live.
#[test]
fn b6c1_firing_failed_stderr_byte_identical() {
    let runner = require_js_runner!();
    let host = HostProc::start(&runner, &[("RESTACT_SCHEDULE_MIN_INTERVAL_SECS", "1")]);
    assert_eq!(
        host.deploy_js("b6c1f:t", "action", r#"function invoke(i){ return "ok"; }"#),
        201
    );
    let (status, id) = host.post_json(
        "/v1/schedules",
        r#"{"target":"b6c1f:t","intervalSeconds":1}"#,
    );
    assert_eq!(status, 201);
    let id = id.expect("Location header must carry the schedule id");
    assert_eq!(
        host.deploy_js(
            "b6c1f:t",
            "function",
            r#"function invoke(i){ return "ok"; }"#
        ),
        201
    );

    let expected = format!(
        "[schedule {id} -> b6c1f:t] firing failed: method does not match verb kind Function"
    );
    let stderr = host.wait_for(Duration::from_secs(8), |t| t.contains(&expected));
    assert!(
        stderr.lines().any(|l| l == expected),
        "expected the byte-identical line {expected:?}; full stderr:\n{stderr}"
    );
}

/// `registrations.rs:710` — a subscription delivery dropped inside the
/// node-local min-gap window. Driven with the DEFAULT `RESTACT_SUB_MIN_GAP_MS`
/// (1000): publish twice in quick succession (a 150ms gap between the two
/// `POST`s, well under 1000ms) — the second delivery finds `sub_last_fired`
/// already set from the first and drops. Verified live: exactly one drop
/// line for two publishes 150ms apart.
#[test]
fn b6c1_min_gap_drop_stderr_byte_identical() {
    let runner = require_js_runner!();
    let host = HostProc::start(&runner, &[]);
    assert_eq!(
        host.deploy_js(
            "b6c1g:tgt",
            "action",
            r#"function invoke(i){ return "ok"; }"#
        ),
        201
    );
    assert_eq!(
        host.deploy_js(
            "b6c1g:pub",
            "action",
            r#"function invoke(i){ publish("b6c1/gaptopic","ev1","{}"); return "ok"; }"#
        ),
        201
    );
    let (status, id) = host.post_json(
        "/v1/subscriptions",
        r#"{"target":"b6c1g:tgt","topic":"b6c1/gaptopic","event":"ev1"}"#,
    );
    assert_eq!(status, 201);
    let id = id.expect("Location header must carry the subscription id");

    assert_eq!(host.post_route("b6c1g:pub", ""), 200);
    std::thread::sleep(Duration::from_millis(150));
    assert_eq!(host.post_route("b6c1g:pub", ""), 200);

    let expected = format!("[subscription {id}] dropped a firing inside the 1000ms min gap");
    let stderr = host.wait_for(Duration::from_secs(5), |t| t.contains(&expected));
    assert!(
        stderr.lines().any(|l| l == expected),
        "expected the byte-identical line {expected:?}; full stderr:\n{stderr}"
    );
}

/// `events.rs:388` — the durable event log's `put_attrs` fails. Driven by
/// chmod'ing the `FsStore`'s `state/` directory to remove write permission
/// AFTER boot (so the store itself opened cleanly) but before the second
/// publish — `write_atomic` (`host/src/store.rs:1716`) always creates a
/// FRESH, uniquely-named temp file in that directory before renaming it into
/// place, so removing the directory's write bit makes ANY subsequent
/// `put_attrs` fail deterministically, regardless of whether the durable-log
/// object already existed. Verified live:
/// `warning: durable event log persist failed: Permission denied (os error
/// 13)` after `chmod 0500`. Skipped when running as root (permission bits are
/// meaningless there) rather than false-failing.
#[test]
fn b6c1_durable_persist_failure_stderr_byte_identical() {
    if std::env::var("USER").as_deref() == Ok("root") {
        eprintln!("SKIP: chmod-based fault injection is meaningless as root");
        return;
    }
    let runner = require_js_runner!();
    let host = HostProc::start(&runner, &[("RESTACT_DURABLE_EVENTS", "1")]);
    assert_eq!(
        host.deploy_js(
            "b6c1d:pub",
            "action",
            r#"function invoke(i){ publish("b6c1/durtopic","ev1","{}"); return "ok"; }"#
        ),
        201
    );
    // Baseline: durability on, nothing broken yet — no persist-failure line.
    assert_eq!(host.post_route("b6c1d:pub", ""), 200);
    host.settle();
    let before = host.stderr_text();
    assert!(
        !before.contains("durable event log persist failed"),
        "the baseline publish (state/ still writable) must not fail; stderr:\n{before}"
    );

    let state_dir = host.data.path().join("state");
    assert!(
        state_dir.is_dir(),
        "FsStore must have created state/ at {}",
        state_dir.display()
    );
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&state_dir, std::fs::Permissions::from_mode(0o500))
            .expect("chmod state/ to read-only");
    }
    // The second publish's HTTP response is 200 regardless (fire-and-observe:
    // durability is best-effort and never blocks the live publish, events.rs's
    // own `append` doc comment) — the failure surfaces ONLY on stderr.
    assert_eq!(host.post_route("b6c1d:pub", ""), 200);

    let expected_prefix = "warning: durable event log persist failed: ";
    let stderr = host.wait_for(Duration::from_secs(5), |t| t.contains(expected_prefix));
    // Restore write permission before the temp dir is dropped (Drop deletes it).
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&state_dir, std::fs::Permissions::from_mode(0o700));
    }
    assert!(
        stderr.lines().any(|l| l.starts_with(expected_prefix)),
        "expected a line starting with {expected_prefix:?}; full stderr:\n{stderr}"
    );
}

// ═════════════════════════════════════════════════════════════════════════
// Pin 2 — RESTACT_LOG_FORMAT=json: RED today (a plain `eprintln!` is not a
// `tracing` event, so it neither parses as JSON nor carries `target`/`level`).
// ═════════════════════════════════════════════════════════════════════════

/// Shared assertion: under `RESTACT_LOG_FORMAT=json`, find the FIRST line
/// whose parsed `message` field equals `expected_message` and assert its
/// `target`/`level`. RED today because the line is still plain text (fails
/// to parse as JSON at all).
fn assert_json_line(
    stderr: &str,
    expected_message: &str,
    expected_target: &str,
    expected_level: &str,
) {
    let mut found = None;
    for line in stderr.lines() {
        if line.starts_with("telemetry:") || line.starts_with("warning: could not bootstrap demo") {
            continue;
        }
        let Ok(v) = serde_json::from_str::<serde_json::Value>(line) else {
            continue;
        };
        if v.get("message").and_then(|m| m.as_str()) == Some(expected_message) {
            found = Some(v);
            break;
        }
    }
    let v = found.unwrap_or_else(|| {
        panic!(
            "RESTACT_LOG_FORMAT=json: no JSON line had message == {expected_message:?}; full \
             stderr:\n{stderr}"
        )
    });
    assert_eq!(
        v["target"], expected_target,
        "wrong target for {expected_message:?}: {v}"
    );
    assert_eq!(
        v["level"], expected_level,
        "wrong level for {expected_message:?}: {v}"
    );
}

#[test]
fn b6c1_json_format_quota_exceeded_is_an_info_event_on_restact_registrations() {
    let runner = require_js_runner!();
    let host = HostProc::start(
        &runner,
        &[
            ("RESTACT_QUOTA_CALLS", "1"),
            ("RESTACT_SCHEDULE_MIN_INTERVAL_SECS", "1"),
            ("RESTACT_LOG_FORMAT", "json"),
        ],
    );
    assert_eq!(
        host.deploy_js(
            "b6c1qj:t",
            "action",
            r#"function invoke(i){ return "ok"; }"#
        ),
        201
    );
    let (status, id) = host.post_json(
        "/v1/schedules",
        r#"{"target":"b6c1qj:t","intervalSeconds":1}"#,
    );
    assert_eq!(status, 201);
    let id = id.expect("Location header must carry the schedule id");
    let expected_msg = format!("[schedule {id}] not fired: registrant 'anonymous' over quota");

    let stderr = host.wait_for(Duration::from_secs(8), |t| t.contains(&expected_msg));
    assert_json_line(&stderr, &expected_msg, "restact.registrations", "WARN");
}

#[test]
fn b6c1_json_format_firing_failed_is_an_error_event_on_restact_registrations() {
    let runner = require_js_runner!();
    let host = HostProc::start(
        &runner,
        &[
            ("RESTACT_SCHEDULE_MIN_INTERVAL_SECS", "1"),
            ("RESTACT_LOG_FORMAT", "json"),
        ],
    );
    assert_eq!(
        host.deploy_js(
            "b6c1fj:t",
            "action",
            r#"function invoke(i){ return "ok"; }"#
        ),
        201
    );
    let (status, id) = host.post_json(
        "/v1/schedules",
        r#"{"target":"b6c1fj:t","intervalSeconds":1}"#,
    );
    assert_eq!(status, 201);
    let id = id.expect("Location header must carry the schedule id");
    assert_eq!(
        host.deploy_js(
            "b6c1fj:t",
            "function",
            r#"function invoke(i){ return "ok"; }"#
        ),
        201
    );
    let expected_msg = format!(
        "[schedule {id} -> b6c1fj:t] firing failed: method does not match verb kind Function"
    );

    let stderr = host.wait_for(Duration::from_secs(8), |t| t.contains(&expected_msg));
    assert_json_line(&stderr, &expected_msg, "restact.registrations", "ERROR");
}

#[test]
fn b6c1_json_format_min_gap_drop_is_an_info_event_on_restact_registrations() {
    let runner = require_js_runner!();
    let host = HostProc::start(&runner, &[("RESTACT_LOG_FORMAT", "json")]);
    assert_eq!(
        host.deploy_js(
            "b6c1gj:tgt",
            "action",
            r#"function invoke(i){ return "ok"; }"#
        ),
        201
    );
    assert_eq!(
        host.deploy_js(
            "b6c1gj:pub",
            "action",
            r#"function invoke(i){ publish("b6c1/gaptopicj","ev1","{}"); return "ok"; }"#
        ),
        201
    );
    let (status, id) = host.post_json(
        "/v1/subscriptions",
        r#"{"target":"b6c1gj:tgt","topic":"b6c1/gaptopicj","event":"ev1"}"#,
    );
    assert_eq!(status, 201);
    let id = id.expect("Location header must carry the subscription id");
    assert_eq!(host.post_route("b6c1gj:pub", ""), 200);
    std::thread::sleep(Duration::from_millis(150));
    assert_eq!(host.post_route("b6c1gj:pub", ""), 200);
    let expected_msg = format!("[subscription {id}] dropped a firing inside the 1000ms min gap");

    let stderr = host.wait_for(Duration::from_secs(5), |t| t.contains(&expected_msg));
    assert_json_line(&stderr, &expected_msg, "restact.registrations", "WARN");
}

#[test]
fn b6c1_json_format_durable_persist_failure_is_a_warn_event_on_restact_events() {
    if std::env::var("USER").as_deref() == Ok("root") {
        eprintln!("SKIP: chmod-based fault injection is meaningless as root");
        return;
    }
    let runner = require_js_runner!();
    let host = HostProc::start(
        &runner,
        &[
            ("RESTACT_DURABLE_EVENTS", "1"),
            ("RESTACT_LOG_FORMAT", "json"),
        ],
    );
    assert_eq!(
        host.deploy_js(
            "b6c1dj:pub",
            "action",
            r#"function invoke(i){ publish("b6c1/durtopicj","ev1","{}"); return "ok"; }"#
        ),
        201
    );
    assert_eq!(host.post_route("b6c1dj:pub", ""), 200);
    host.settle();
    let state_dir = host.data.path().join("state");
    assert!(state_dir.is_dir());
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&state_dir, std::fs::Permissions::from_mode(0o500))
            .expect("chmod state/ to read-only");
    }
    assert_eq!(host.post_route("b6c1dj:pub", ""), 200);
    let stderr = host.wait_for(Duration::from_secs(5), |t| {
        t.contains("durable event log persist failed")
    });
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&state_dir, std::fs::Permissions::from_mode(0o700));
    }

    // The persisted error text (`{e}`) is OS-error-text-dependent
    // ("Permission denied (os error 13)" on Linux); this pin only checks the
    // fixed prefix + target/level, not the OS-supplied suffix.
    let mut found = None;
    for line in stderr.lines() {
        if line.starts_with("telemetry:") || line.starts_with("warning: could not bootstrap demo") {
            continue;
        }
        let Ok(v) = serde_json::from_str::<serde_json::Value>(line) else {
            continue;
        };
        if v.get("message")
            .and_then(|m| m.as_str())
            .is_some_and(|m| m.starts_with("warning: durable event log persist failed: "))
        {
            found = Some(v);
            break;
        }
    }
    let v = found.unwrap_or_else(|| {
        panic!("RESTACT_LOG_FORMAT=json: no JSON line's message started with the persist-failure prefix; full stderr:\n{stderr}")
    });
    assert_eq!(v["target"], "restact.events", "wrong target: {v}");
    assert_eq!(v["level"], "WARN", "wrong level: {v}");
}

// ═════════════════════════════════════════════════════════════════════════
// Pin 3 — RESTACT_LOG=error: RED today (a plain `eprintln!` ignores the
// filter entirely, so an info-level cluster line is NOT hidden today — the
// opposite of what this pin requires once converted).
// ═════════════════════════════════════════════════════════════════════════

/// The sub-error half: `RESTACT_LOG=error` must hide the quota-exceeded
/// line (WARN, per the 2026-09-22 refinement above) once it is a real
/// `tracing` event.
#[test]
fn b6c1_restact_log_error_hides_the_warn_level_quota_line() {
    let runner = require_js_runner!();
    let host = HostProc::start(
        &runner,
        &[
            ("RESTACT_QUOTA_CALLS", "1"),
            ("RESTACT_SCHEDULE_MIN_INTERVAL_SECS", "1"),
            ("RESTACT_LOG", "error"),
        ],
    );
    assert_eq!(
        host.deploy_js(
            "b6c1qe:t",
            "action",
            r#"function invoke(i){ return "ok"; }"#
        ),
        201
    );
    let (status, _id) = host.post_json(
        "/v1/schedules",
        r#"{"target":"b6c1qe:t","intervalSeconds":1}"#,
    );
    assert_eq!(status, 201);

    // Wait past two ~1s ticks (the window the byte-identical sibling test
    // proved is enough to observe the line under the default filter), then
    // assert it is ABSENT.
    std::thread::sleep(Duration::from_millis(2500));
    let stderr = host.stderr_text();
    assert!(
        !stderr.contains("not fired: registrant 'anonymous' over quota"),
        "RESTACT_LOG=error must hide the WARN-level quota-exceeded line via a live EnvFilter; \
         full stderr:\n{stderr}"
    );
}

/// The positive control: `RESTACT_LOG=error` must NOT hide the firing-failed
/// line (ERROR, per this cluster's level policy) — proving the filter test
/// above is not vacuously true because RESTACT_LOG=error silences
/// everything.
#[test]
fn b6c1_restact_log_error_does_not_hide_the_error_level_firing_failed_line() {
    let runner = require_js_runner!();
    let host = HostProc::start(
        &runner,
        &[
            ("RESTACT_SCHEDULE_MIN_INTERVAL_SECS", "1"),
            ("RESTACT_LOG", "error"),
        ],
    );
    assert_eq!(
        host.deploy_js(
            "b6c1fe:t",
            "action",
            r#"function invoke(i){ return "ok"; }"#
        ),
        201
    );
    let (status, id) = host.post_json(
        "/v1/schedules",
        r#"{"target":"b6c1fe:t","intervalSeconds":1}"#,
    );
    assert_eq!(status, 201);
    let id = id.expect("Location header must carry the schedule id");
    assert_eq!(
        host.deploy_js(
            "b6c1fe:t",
            "function",
            r#"function invoke(i){ return "ok"; }"#
        ),
        201
    );
    let expected = format!(
        "[schedule {id} -> b6c1fe:t] firing failed: method does not match verb kind Function"
    );

    let stderr = host.wait_for(Duration::from_secs(8), |t| t.contains(&expected));
    assert!(
        stderr.lines().any(|l| l == expected),
        "RESTACT_LOG=error must NOT hide an ERROR-level line; full stderr:\n{stderr}"
    );
}

/// Bonus coverage: the WARN-level durable-persist-failure line is ALSO
/// hidden by `RESTACT_LOG=error` (WARN < ERROR) — reinforces that the filter
/// is a real level gate, not merely "some lines are exempt".
#[test]
fn b6c1_restact_log_error_hides_the_warn_level_durable_persist_line() {
    if std::env::var("USER").as_deref() == Ok("root") {
        eprintln!("SKIP: chmod-based fault injection is meaningless as root");
        return;
    }
    let runner = require_js_runner!();
    let host = HostProc::start(
        &runner,
        &[("RESTACT_DURABLE_EVENTS", "1"), ("RESTACT_LOG", "error")],
    );
    assert_eq!(
        host.deploy_js(
            "b6c1de:pub",
            "action",
            r#"function invoke(i){ publish("b6c1/durtopice","ev1","{}"); return "ok"; }"#
        ),
        201
    );
    assert_eq!(host.post_route("b6c1de:pub", ""), 200);
    host.settle();
    let state_dir = host.data.path().join("state");
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&state_dir, std::fs::Permissions::from_mode(0o500))
            .expect("chmod state/ to read-only");
    }
    assert_eq!(host.post_route("b6c1de:pub", ""), 200);
    std::thread::sleep(Duration::from_millis(500));
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&state_dir, std::fs::Permissions::from_mode(0o700));
    }
    let stderr = host.stderr_text();
    assert!(
        !stderr.contains("durable event log persist failed"),
        "RESTACT_LOG=error must hide the WARN-level durable-persist line too; full stderr:\n{stderr}"
    );
}

// ═════════════════════════════════════════════════════════════════════════
// Pin 4 — structural: zero `eprintln!` left in this cluster's PRODUCTION
// code. RED today (8 sites: 7 in registrations.rs, 1 in events.rs).
// ═════════════════════════════════════════════════════════════════════════

/// Counts `eprintln!` occurrences in `rel`'s source, skipping the body of a
/// column-0 `#[cfg(test)]` + `mod … {` block (the SAME recognition rule
/// `spans_tests.rs`'s `no_restact_dotted_literal_exists_outside_the_facade_file`
/// pin uses) — this pin polices PRODUCTION code, not the test module a file
/// may carry (e.g. `events.rs`'s `#[cfg(test)] mod tests { … }`).
fn count_production_eprintln(rel: &str) -> Vec<String> {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(rel);
    let text = std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("read {rel}: {e}"));
    let lines: Vec<&str> = text.lines().collect();
    let mut in_test_mod = false;
    let mut offenders = Vec::new();
    for (lineno, line) in lines.iter().enumerate() {
        if in_test_mod {
            if line.starts_with('}') {
                in_test_mod = false;
            }
            continue;
        }
        let next_is_inline_mod = lines
            .get(lineno + 1)
            .is_some_and(|n| n.starts_with("mod ") && n.trim_end().ends_with('{'));
        if *line == "#[cfg(test)]" && next_is_inline_mod {
            in_test_mod = true;
            continue;
        }
        if line.contains("eprintln!") {
            offenders.push(format!("{rel}:{}: {}", lineno + 1, line.trim()));
        }
    }
    offenders
}

#[test]
fn b6c1_zero_eprintln_remains_in_registrations_and_events_production_code() {
    let mut offenders = count_production_eprintln("src/registrations.rs");
    offenders.extend(count_production_eprintln("src/events.rs"));
    assert!(
        offenders.is_empty(),
        "ADR-0100 B.6 cluster 1: every `eprintln!` in registrations.rs/events.rs production \
         code must convert to a `tracing` event (brief's conversion rule 7 — the boot-path-only \
         allowlist in main.rs/lib.rs's `init` does not apply to this cluster); remaining: \
         {offenders:?}"
    );
}

// ═════════════════════════════════════════════════════════════════════════
// The four sites NOT independently process-driven above (postgres-only, a
// forced task panic, an in-process coordinator claim that does not fail
// without a fault-injected backend, and a genuine timing race on a broadcast
// channel) — pinned structurally: their message text must stay verbatim
// (conversion rule 1) wherever the implementer's `tracing` call ends up.
// ═════════════════════════════════════════════════════════════════════════

#[test]
fn b6c1_not_independently_driven_sites_keep_their_message_text() {
    let regs = std::fs::read_to_string(
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("src/registrations.rs"),
    )
    .expect("read registrations.rs");

    // :234 — postgres-feature only (the brief names this site as such); not
    // reachable without a postgres backend + a peer-node registration
    // change, which this task's scope (an external-process harness against
    // the default in-memory/FsStore backend) cannot drive. Level: ERROR
    // (names an actual failure: "reload_failed").
    assert!(
        regs.contains("reload_failed err="),
        "registrations.rs:234's message text ('{{}} reload_failed err={{e}}', target \
         LOG_PG_REGISTRATIONS) must survive the conversion verbatim (postgres-feature-only, not \
         independently process-driven by this file)"
    );

    // :612 — a JoinError from the `run_wasm_blocking` spawned task itself
    // failing (panicking/being cancelled), not from the invocation's own
    // Result — forcing this without an artificial panic inside the
    // production code is exactly the "contortion" the brief allows pinning
    // around. Level: ERROR ("firing task failed").
    assert!(
        regs.contains("firing task failed: {e}"),
        "registrations.rs:612's message text ('[{{}} {{}}] firing task failed: {{e}}') must \
         survive the conversion verbatim (a forced JoinError needs an artificial task panic; \
         not independently process-driven by this file)"
    );

    // :673 — `state.coordinator.claim_schedule` returning `Err`; the
    // in-process coordinator (no postgres backend) does not fail this call
    // without a fault-injected store, so this is likewise not independently
    // driven here. Level: ERROR ("claim/persist failed").
    assert!(
        regs.contains("claim/persist failed: {e}"),
        "registrations.rs:673's message text ('[schedule {{}}] claim/persist failed: {{e}}') \
         must survive the conversion verbatim (needs a fault-injected coordinator/store; not \
         independently process-driven by this file)"
    );

    // :784 — a `broadcast::error::RecvError::Lagged` on the subscription
    // delivery loop's tap receiver: genuinely timing-dependent (the loop's
    // OWN receiver must fall behind the tap's 256-slot ring, which requires
    // either a very fast publish burst or a slow delivery target racing
    // against scheduler latency) — a real race, not a deterministic
    // fault-injection point like the chmod trick this file uses for
    // `events.rs:388`. Level: WARN (lost work — a best-effort skip/resume, not itself
    // named a failure).
    let events =
        std::fs::read_to_string(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("src/events.rs"))
            .expect("read events.rs");
    let _ = events; // events.rs carries no remaining not-independently-driven site.
    assert!(
        regs.contains("subscription delivery lagged; {n} events skipped"),
        "registrations.rs:784's message text ('subscription delivery lagged; {{n}} events \
         skipped') must survive the conversion verbatim (a genuine broadcast-channel timing \
         race, not independently process-driven by this file)"
    );
}
