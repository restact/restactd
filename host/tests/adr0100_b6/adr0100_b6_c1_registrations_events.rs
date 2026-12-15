//! ADR-0100 B.6 cluster 1 (`host/src/registrations.rs` + `host/src/events.rs`)
//! — the `eprintln!` → `tracing` conversion pins, per
//! the conversion brief's
//! "Per-cluster pins" and "Conversion rules".
//!
//! Cluster sites (brief's own list; source line numbers below are the
//! CURRENT, post-conversion ones — they drift as spans/instrument blocks are
//! added around a site, so `SITE_TABLE`'s `fragment`s, not these numbers, are
//! what every test below actually keys on): `registrations.rs:234` (the
//! `postgres`-feature `reload_from_store` line, `LOG_PG_REGISTRATIONS`
//! MESSAGE-TEXT PREFIX — its target is `TARGET_REGISTRATIONS`, minted in
//! `facade.rs`, a different constant from the message prefix), `:598`
//! (quota-exceeded skip), `:613` (firing failed), `:618` (firing task
//! failed), `:683` (schedule claim/persist failed), `:724` (subscription
//! min-gap drop), `:799` (subscription delivery lagged); `events.rs:388`
//! (`warning: durable event log persist failed`).
//!
//! Level policy this file pins for the cluster (stated once, applied
//! consistently; **level is assigned by MEANING, the brief's general rule
//! 2, never by whether the text happens to contain the word "failed"** —
//! `events.rs:388` contains "failed" and is WARN, not ERROR, because the
//! live publish already succeeded and only durability degraded): `:613`
//! (firing failed), `:618` (firing task failed) and `:683` (claim/persist
//! failed) are ERROR — the operation itself did not happen. `:598`
//! (quota-exceeded skip), `:724` (min-gap drop), `:799` (lagged) and
//! `events.rs:388` (durable persist failure) are WARN — each is LOST WORK or
//! a degraded condition, not a hard failure of the request/response that
//! triggered it. `:234` (postgres reload failure) is ERROR (an actual
//! failure to reload). **Refined 2026-09-22**: `:598`/`:724` were originally
//! judged INFO by a stale "contains 'failed'" heuristic; the two JSON pins
//! below assert WARN.
//! Target: `TARGET_REGISTRATIONS` (`restact.registrations`) for every
//! `registrations.rs` site EXCEPT `:613`, and `TARGET_EVENTS`
//! (`restact.events`) for the one `events.rs` site (per this task's brief).
//! **Rule 8 (ADR-0100 D4's never-list, ADR text: "guest-
//! authored text never rides an exportable target"): `:613`'s `{e}` renders
//! an `InvokeError`'s Display, which for the dominant real-world case
//! (`InvokeError::Guest{code,message}`, a verb's own `throw`) is
//! GUEST-authored text — so `:613` alone targets the literal
//! `restact.guest.registrations`, minted as `TARGET_GUEST_REGISTRATIONS`
//! since 8bd15bb, `SITE_TABLE` below. Every OTHER c1 site was checked for
//! guest-derived args and found host-only: `:234`'s `{e}` is a local
//! store-read/deserialize error, `:618`'s is a `JoinError` from the firing
//! task's OWN panic (host text, not guest, per the 2026-09-23 ruling —
//! stays `TARGET_REGISTRATIONS`), `:683`'s is a coordinator/store
//! persistence error, `:598`/`:724`/`:799` carry only registration metadata
//! (kind/id/owner/gap-ms/skip-count, never verb output), and `events.rs:388`
//! is a local filesystem `io::Error`. None of those needs a `restact.guest.*`
//! target.
//!
//! Four of the eight sites are driven end-to-end against the REAL binary
//! (byte-identical / JSON / filter, below); the other four
//! (`:234` postgres-only, `:618` a JoinError from a task panic, `:683` an
//! in-process coordinator claim that does not fail without a fault-injected
//! backend, `:799` a broadcast-channel Lagged error that is a genuine timing
//! race) are contorted to drive without a postgres backend or a fault-
//! injection harness this task's scope does not include — each of those
//! four is pinned STRUCTURALLY for its message text (its literal format
//! string unchanged in source), per the brief's "Where a line cannot be
//! driven without contortion, say so and pin its format string structurally
//! instead" allowance, in
//! `b6c1_not_independently_driven_sites_keep_their_message_text` near the
//! bottom of this file. **All eight** sites — driven and not — additionally
//! get a LEVEL/TARGET/ARGS structural pin via the shared `site_pin` helper
//! (rule 9, the review I-1's fix) in `SITE_TABLE`/
//! `b6c1_every_converted_site_has_pinned_level_target_and_args` below: the
//! message-text-only checks (here and in the JSON pins) cannot see `:683`
//! quietly dropped to `debug!`, `:618`'s args swapped, or `:799` retargeted
//! — `SITE_TABLE` is what catches those.
//!
//! **This cluster is ALREADY CONVERTED at this file's HEAD** (feature commit
//! `188cb68`) — every pin below (byte-identical, JSON, filter, structural
//! zero-`eprintln!`, and `SITE_TABLE`) is GREEN today; each remains the
//! RED-WHEN-REGRESSED gate the brief's own framing describes (a level
//! lowered, a target retargeted, an arg swapped, or a reverted `eprintln!`
//! turns the matching pin red), not a "this behavior does not exist yet"
//! pin — with the ONE exception this task's rule 8 adds: `SITE_TABLE`'s
//! `:613` row targets `restact.guest.registrations`, minted as
//! `TARGET_GUEST_REGISTRATIONS` in `facade.rs` since 8bd15bb — green now,
//! not red, but still the one site in this cluster whose target is a
//! bare literal rather than a resolved facade constant name in the
//! `SITE_TABLE` spec below (both resolve to the same string).
//!
//! Harness: copied from `adr0100_span_stderr_unchanged.rs` (each
//! `tests/*.rs` file compiles as its own binary crate, so this is the
//! established convention in this tree rather than a new one).
//!
//! Run with `cd host && RESTACT_REQUIRE_JS=1 cargo test --test
//! adr0100_b6_c1_registrations_events -- --test-threads=4` (each test spawns
//! its own host on its own ephemeral port).


/// The test client: 4xx/5xx come back as ordinary responses (ureq 3 would otherwise turn them
/// into an `Err` that drops the body), and no proxy variable is honoured.
fn http() -> ureq::Agent {
    ureq::Agent::config_builder().http_status_as_error(false).proxy(None).build().into()
}

use crate::drained;
use crate::site_pin;

use crate::private_tempdir;

use std::io::Read;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Root detection via `id -u` (the review Minor m-3): `$USER` is unset
/// in the Docker default environment even when running as uid 0, which would
/// make the chmod-based fault-injection tests false-red there (and the
/// quota-hide sibling's absence pin would then pass vacuously). `id -u`
/// answers the REAL effective uid regardless of `$USER`.
fn running_as_root() -> bool {
    std::process::Command::new("id")
        .arg("-u")
        .output()
        .ok()
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .map(|s| s.trim() == "0")
        .unwrap_or(false)
}

/// Restores a chmod'd-read-only directory to `0700` on drop, so a failed
/// `assert!`/`assert_eq!` between the chmod and the manual restore (m-3: "a
/// failure there leaks an undeletable 0500 tempdir into `/tmp`") cannot leave
/// a read-only directory behind for the enclosing `tempfile::TempDir` to fail
/// to delete.
struct ChmodRestoreGuard<'a> {
    dir: &'a std::path::Path,
}

impl<'a> ChmodRestoreGuard<'a> {
    fn lock_down(dir: &'a std::path::Path) -> Self {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o500))
            .expect("chmod dir to read-only");
        Self { dir }
    }
}

impl Drop for ChmodRestoreGuard<'_> {
    fn drop(&mut self) {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(self.dir, std::fs::Permissions::from_mode(0o700));
    }
}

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

use crate::bound_port;
use crate::shared_compile_cache;
use bound_port::wait_for_bound_port;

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
    stderr_reader: Option<std::thread::JoinHandle<()>>,
    data: tempfile::TempDir,
}

impl HostProc {
    fn start(runner: &PathBuf, extra_env: &[(&str, &str)]) -> Self {
        let data = private_tempdir::private_tempdir();
        let bin = env!("CARGO_BIN_EXE_restactd");
        let mut cmd = Command::new(bin);
        cmd.env("RESTACT_BIND", "127.0.0.1:0")
            .env("RESTACT_DATA_DIR", data.path())
            .env("RESTACT_JS_RUNNER_WASM", runner)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        strip_telemetry_env(&mut cmd);
        for (k, v) in extra_env {
            cmd.env(k, v);
        }
        let warm = shared_compile_cache::first_compile_lock(&cmd, &shared_compile_cache::env_runners(&cmd));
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
        let (log, stderr_reader) = drained::spawn_reader(stderr);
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
        warm.warmed(&String::from_utf8_lossy(&stdout_log.lock().expect("log mutex")));
        Self {
            child,
            base,
            log,
            stderr_reader,
            data,
        }
    }

    /// Stop the host and read its stderr to EOF. EOF follows every line the host wrote, which is
    /// the marker a check that a line is absent needs: the reader thread cannot be behind it.
    fn stopped_stderr(&mut self) -> String {
        let _ = self.child.kill();
        let _ = self.child.wait();
        drained::finish(&mut self.stderr_reader, &self.log, "stderr");
        self.stderr_text()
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
        let req = http().post(&url)
            .header("Content-Type", "text/javascript")
            .query("verb", route)
            .query("kind", kind)
            .query("lang", "text/javascript")
            // restact#342: not a timing test; the 2 s default 504s on a loaded runner.
            .query("wall_ms", "30000");
        status_of(req.send(src))
    }

    /// `PUT` a JSON object body to a data-plane path; returns the status.
    fn put_json(&self, path: &str, body: &str) -> u16 {
        let url = format!("{}{path}", self.base);
        status_of(
            http().put(&url)
                .header("Content-Type", "application/json")
                .send(body),
        )
    }

    fn deploy_js_as(&self, tok: &str, route: &str, kind: &str, src: &str) -> u16 {
        let url = format!("{}/v1/modules", self.base);
        let req = http().post(&url)
            .header("Authorization", &format!("Bearer {tok}"))
            .header("Content-Type", "text/javascript")
            .query("verb", route)
            .query("kind", kind)
            .query("lang", "text/javascript")
            // restact#342: not a timing test; the 2 s default 504s on a loaded runner.
            .query("wall_ms", "30000");
        status_of(req.send(src))
    }

    fn put_json_as(&self, tok: &str, path: &str, body: &str) -> u16 {
        let url = format!("{}{path}", self.base);
        status_of(
            http().put(&url)
                .header("Authorization", &format!("Bearer {tok}"))
                .header("Content-Type", "application/json")
                .send(body),
        )
    }

    fn post_route_as(&self, tok: &str, route: &str, body: &str) -> u16 {
        let url = format!("{}/v1/{route}", self.base);
        status_of(
            http().post(&url)
                .header("Authorization", &format!("Bearer {tok}"))
                .send(body),
        )
    }

    fn post_json_as(&self, tok: &str, path: &str, body: &str) -> (u16, Option<String>) {
        let url = format!("{}{path}", self.base);
        let r = http().post(&url)
            .header("Authorization", &format!("Bearer {tok}"))
            .header("Content-Type", "application/json")
            .send(body);
        match r {
            Ok(resp) => (
                resp.status().as_u16(),
                resp.headers().get("Location").and_then(|v| v.to_str().ok()).and_then(|l| l.rsplit('/').next()).map(str::to_string),
            ),
            Err(e) => panic!("request failed to even get a status: {e}"),
        }
    }

    fn post_route(&self, route: &str, body: &str) -> u16 {
        let url = format!("{}/v1/{route}", self.base);
        status_of(http().post(&url).send(body))
    }

    /// `GET` an arbitrary `/v1/...` path and parse the body as JSON — used to
    /// observe a registration record's own state (e.g. `lastFiredAt`) as
    /// positive proof that a tick reached a code path, rather than inferring
    /// it only from stderr's absence (m-4).
    fn get_json(&self, path: &str) -> serde_json::Value {
        let url = format!("{}{path}", self.base);
        let resp = http().get(&url)
            .call()
            .unwrap_or_else(|e| panic!("GET {path} failed: {e}"));
        let body = resp
            .into_body().read_to_string()
            .unwrap_or_else(|e| panic!("GET {path}: response body is not valid UTF-8: {e}"));
        serde_json::from_str(&body)
            .unwrap_or_else(|e| panic!("GET {path}: response body is not valid JSON: {e}\n{body}"))
    }

    /// `POST` a JSON body to an arbitrary `/v1/...` path (schedule/subscription
    /// registration; neither is a verb route). Returns `(status, location)`,
    /// where `location` is the `Location` response header's last path segment
    /// (the registration id) when present.
    fn post_json(&self, path: &str, body: &str) -> (u16, Option<String>) {
        let url = format!("{}{path}", self.base);
        match http().post(&url)
            .header("Content-Type", "application/json")
            .send(body)
        {
            Ok(resp) => {
                let loc = resp
                    .headers().get("Location").and_then(|v| v.to_str().ok()).and_then(|l| l.rsplit('/').next())
                    .map(str::to_string);
                (resp.status().as_u16(), loc)
            }
            Err(e) => panic!("request failed to even get a status: {e}"),
        }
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

/// `registrations.rs:613` — a schedule firing whose target invoke() returns
/// an error. Driven by redeploying the SAME route as `kind=function` AFTER
/// the schedule is created (creation itself validates the target exists and
/// is an action, `validate_target_shape` in `registrations.rs`) — the fire loop
/// calls `exec.invoke(route, Some(VerbKind::Action), ..)` directly, with no
/// re-validation, so it now hits `InvokeError::MethodMismatch(Function)`,
/// Display `"method does not match verb kind Function"`
/// (`host/src/wasm_exec/types.rs`'s `Display for InvokeError`,
/// `host/src/wasm_exec.rs:2821`) — fully deterministic, verified live.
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

/// `registrations.rs:724` — a subscription delivery dropped inside the
/// node-local min-gap window. Driven with `RESTACT_SUB_MIN_GAP_MS=60000` (m-2:
/// the DEFAULT 1000ms gap leaves only an ~850ms-1s margin for the two `POST`s'
/// round trip before the drop mechanism itself stops applying under load — a
/// 60s gap makes the 150ms publish spacing defeat-proof by construction, not
/// by timing luck) — the second delivery finds `sub_last_fired` already set
/// from the first and drops. Verified live: exactly one drop line for two
/// publishes 150ms apart.
fn b6c1_min_gap_drop_stderr_byte_identical() {
    let runner = require_js_runner!();
    let host = HostProc::start(&runner, &[("RESTACT_SUB_MIN_GAP_MS", "60000")]);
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
    // ADR-0110: a subscription binds an EXISTING, readable topic object.
    assert_eq!(host.put_json("/v1/b6c1/gaptopic", r#"{}"#), 201);
    let (status, id) = host.post_json(
        "/v1/subscriptions",
        r#"{"target":"b6c1g:tgt","topic":"b6c1/gaptopic","event":"ev1"}"#,
    );
    assert_eq!(status, 201);
    let id = id.expect("Location header must carry the subscription id");

    assert_eq!(host.post_route("b6c1g:pub", ""), 200);
    std::thread::sleep(Duration::from_millis(150));
    assert_eq!(host.post_route("b6c1g:pub", ""), 200);

    let expected = format!("[subscription {id}] dropped a firing inside the 60000ms min gap");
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
fn b6c1_durable_persist_failure_stderr_byte_identical() {
    if running_as_root() {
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

    let state_dir = host.data.path().join("store").join("state");
    assert!(
        state_dir.is_dir(),
        "FsStore must have created state/ at {}",
        state_dir.display()
    );
    let _guard = ChmodRestoreGuard::lock_down(&state_dir);
    // The second publish's HTTP response is 200 regardless (fire-and-observe:
    // durability is best-effort and never blocks the live publish, events.rs's
    // own `append` doc comment) — the failure surfaces ONLY on stderr.
    assert_eq!(host.post_route("b6c1d:pub", ""), 200);

    let expected_prefix = "warning: durable event log persist failed: ";
    let stderr = host.wait_for(Duration::from_secs(5), |t| t.contains(expected_prefix));
    drop(_guard); // restores state/ to 0700 before the tempdir itself is dropped
    assert!(
        stderr.lines().any(|l| l.starts_with(expected_prefix)),
        "expected a line starting with {expected_prefix:?}; full stderr:\n{stderr}"
    );
}

// ═════════════════════════════════════════════════════════════════════════
// Pin 2 — RESTACT_LOG_FORMAT=json: RED-WHEN-REGRESSED (a plain `eprintln!`
// is not a `tracing` event, so it would neither parse as JSON nor carry
// `target`/`level` — this cluster is already converted at HEAD, so these are
// green today and go red if the conversion is ever reverted or retargeted).
// ═════════════════════════════════════════════════════════════════════════

/// Shared assertion: under `RESTACT_LOG_FORMAT=json`, find the FIRST line
/// whose parsed `message` field equals `expected_message` and assert its
/// `target`/`level`. Goes red if the site reverts to plain-text `eprintln!`
/// (fails to parse as JSON at all) or if its target/level changes.
fn assert_json_line(
    stderr: &str,
    expected_message: &str,
    expected_target: &str,
    expected_level: &str,
) {
    let mut found = None;
    for line in stderr.lines() {
        if line.starts_with("telemetry:") {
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

fn b6c1_json_format_quota_exceeded_is_a_warn_event_on_restact_registrations() {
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

fn b6c1_json_format_firing_failed_is_an_error_event_on_restact_guest_registrations() {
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
    // Rule 8: the message interpolates the invocation's error, which can carry guest text.
    assert_json_line(&stderr, &expected_msg, "restact.guest.registrations", "ERROR");
}

fn b6c1_json_format_min_gap_drop_is_a_warn_event_on_restact_registrations() {
    let runner = require_js_runner!();
    let host = HostProc::start(
        &runner,
        &[
            ("RESTACT_SUB_MIN_GAP_MS", "60000"),
            ("RESTACT_LOG_FORMAT", "json"),
        ],
    );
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
    // ADR-0110: a subscription binds an EXISTING, readable topic object.
    assert_eq!(host.put_json("/v1/b6c1/gaptopicj", r#"{}"#), 201);
    let (status, id) = host.post_json(
        "/v1/subscriptions",
        r#"{"target":"b6c1gj:tgt","topic":"b6c1/gaptopicj","event":"ev1"}"#,
    );
    assert_eq!(status, 201);
    let id = id.expect("Location header must carry the subscription id");
    assert_eq!(host.post_route("b6c1gj:pub", ""), 200);
    std::thread::sleep(Duration::from_millis(150));
    assert_eq!(host.post_route("b6c1gj:pub", ""), 200);
    let expected_msg = format!("[subscription {id}] dropped a firing inside the 60000ms min gap");

    let stderr = host.wait_for(Duration::from_secs(5), |t| t.contains(&expected_msg));
    assert_json_line(&stderr, &expected_msg, "restact.registrations", "WARN");
}

fn b6c1_json_format_durable_persist_failure_is_a_warn_event_on_restact_events() {
    if running_as_root() {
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
    let state_dir = host.data.path().join("store").join("state");
    assert!(state_dir.is_dir());
    let _guard = ChmodRestoreGuard::lock_down(&state_dir);
    assert_eq!(host.post_route("b6c1dj:pub", ""), 200);
    let stderr = host.wait_for(Duration::from_secs(5), |t| {
        t.contains("durable event log persist failed")
    });
    drop(_guard);

    // The persisted error text (`{e}`) is OS-error-text-dependent
    // ("Permission denied (os error 13)" on Linux); this pin only checks the
    // fixed prefix + target/level, not the OS-supplied suffix.
    let mut found = None;
    for line in stderr.lines() {
        if line.starts_with("telemetry:") {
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
// Pin 3 — RESTACT_LOG=error: RED-WHEN-REGRESSED (a plain `eprintln!` ignores
// the filter entirely, so a WARN-level cluster line would NOT be hidden if
// the conversion were ever reverted — the opposite of what this pin requires
// of a real `tracing` event).
// ═════════════════════════════════════════════════════════════════════════

/// The sub-error half: `RESTACT_LOG=error` must hide the quota-exceeded
/// line (WARN, per the 2026-09-22 refinement above) once it is a real
/// `tracing` event.
///
/// The absence alone could pass vacuously if no firing reached the quota
/// check, so the test first waits, with a deadline rather than a fixed sleep,
/// until the schedule records a `quota` skip. `fire` logs the line before
/// that outcome is stored, so by then the line would already be on stderr if
/// the filter let it through.
fn b6c1_restact_log_error_hides_the_warn_level_quota_line() {
    let runner = require_js_runner!();
    let mut host = HostProc::start(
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
    let (status, id) = host.post_json(
        "/v1/schedules",
        r#"{"target":"b6c1qe:t","intervalSeconds":1}"#,
    );
    assert_eq!(status, 201);
    let id = id.expect("Location header must carry the schedule id");

    // The first firing lands up to ~2 s after the create (due at the next whole
    // second, swept once a second), later on a loaded runner.
    let path = format!("/v1/schedules/{id}");
    let end = Instant::now() + Duration::from_secs(15);
    loop {
        let v = host.get_json(&path);
        if v["lastOutcome"] == "skipped" && v["lastError"]["code"] == "quota" {
            break;
        }
        assert!(
            Instant::now() < end,
            "no firing recorded a quota skip within 15 s, so the absence below would prove nothing: {v}"
        );
        std::thread::sleep(Duration::from_millis(100));
    }
    let stderr = host.stopped_stderr();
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
fn b6c1_restact_log_error_hides_the_warn_level_durable_persist_line() {
    if running_as_root() {
        eprintln!("SKIP: chmod-based fault injection is meaningless as root");
        return;
    }
    let runner = require_js_runner!();
    let mut host = HostProc::start(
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
    let state_dir = host.data.path().join("store").join("state");
    let _guard = ChmodRestoreGuard::lock_down(&state_dir);
    // The persist runs inside the publish, before the response, so a line it logged is in the pipe by now.
    assert_eq!(host.post_route("b6c1de:pub", ""), 200);
    drop(_guard);
    let stderr = host.stopped_stderr();
    assert!(
        !stderr.contains("durable event log persist failed"),
        "RESTACT_LOG=error must hide the WARN-level durable-persist line too; full stderr:\n{stderr}"
    );
}

// ═════════════════════════════════════════════════════════════════════════
// Pin 4 — structural: zero `eprintln!` left in this cluster's PRODUCTION
// code (8 sites: 7 in registrations.rs, 1 in events.rs). Green today (the
// cluster is already converted); red if any site reverts to `eprintln!`.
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

    // :618 — a JoinError from the `run_wasm_blocking` spawned task itself
    // failing (panicking/being cancelled), not from the invocation's own
    // Result — forcing this without an artificial panic inside the
    // production code is exactly the "contortion" the brief allows pinning
    // around. Level: ERROR ("firing task failed").
    assert!(
        regs.contains("firing task failed: {e}"),
        "registrations.rs:618's message text ('[{{}} {{}}] firing task failed: {{e}}') must \
         survive the conversion verbatim (a forced JoinError needs an artificial task panic; \
         not independently process-driven by this file)"
    );

    // :683 — `state.coordinator.claim_schedule` returning `Err`; the
    // in-process coordinator (no postgres backend) does not fail this call
    // without a fault-injected store, so this is likewise not independently
    // driven here. Level: ERROR ("claim/persist failed").
    assert!(
        regs.contains("claim/persist failed: {e}"),
        "registrations.rs:683's message text ('[schedule {{}}] claim/persist failed: {{e}}') \
         must survive the conversion verbatim (needs a fault-injected coordinator/store; not \
         independently process-driven by this file)"
    );

    // :799 — a `broadcast::error::RecvError::Lagged` on the subscription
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
        "registrations.rs:799's message text ('subscription delivery lagged; {{n}} events \
         skipped') must survive the conversion verbatim (a genuine broadcast-channel timing \
         race, not independently process-driven by this file)"
    );
}

// ═════════════════════════════════════════════════════════════════════════
// Rule 9 of the conversion brief + the review I-1: EVERY converted
// site in this cluster — not only the four above that cannot be driven
// end-to-end — gets its LEVEL, TARGET and exact trailing ARGS checked via
// the shared `site_pin` helper, structurally, from source. The byte/JSON/
// filter pins above prove message text and (for the four driven sites)
// runtime level/target; NONE of them can see `:683` quietly lowered to
// `debug!`, `:618`'s args swapped, or `:799` retargeted to the wrong
// constant — I-1's own M2b mutation proved exactly that: all three changes
// together left every pre-existing pin in this file green. `SITE_TABLE`
// below is what turns each of those red.
//
// ADR-0100 D4's never-list: `:613` ("firing failed") interpolates an
// `InvokeError`'s Display, which for a verb's own thrown error IS
// guest-authored text — its target must be the literal
// `restact.guest.registrations`, minted as `TARGET_GUEST_REGISTRATIONS`
// (8bd15bb); `export_filter` already excludes the whole `restact.guest.`
// prefix (`TARGET_GUEST_DOT_PREFIX`), so this row is green today.
// `:618` ("firing task failed") is a `JoinError` from the firing task's OWN
// panic — host text, not guest, by the same ruling — and keeps
// `TARGET_REGISTRATIONS`. Every other site in this cluster carries no
// guest-derived value in its args (see the module doc comment's per-site
// breakdown above) and keeps its pre-rule-8 target.
// ═════════════════════════════════════════════════════════════════════════

const SITE_TABLE: &[site_pin::SitePin] = &[
    site_pin::SitePin {
        file: "src/registrations.rs",
        fragment: "{} reload_failed err={e}",
        level: "error",
        target: "TARGET_REGISTRATIONS",
        args: "crate::telemetry::facade::LOG_PG_REGISTRATIONS",
    },
    site_pin::SitePin {
        file: "src/registrations.rs",
        fragment: "[{} {}] not fired: registrant '{}' over quota",
        level: "warn",
        target: "TARGET_REGISTRATIONS",
        // ADR-0100 D10: `rec.owner` is a registrant-
        // chosen principal label -- now escaped inline at the call site
        // (`escape_field`), same shape as `fire_hook`'s over-quota warn.
        args: "rec.kind, rec.id, crate::egress::escape_field(&rec.owner)",
    },
    site_pin::SitePin {
        file: "src/registrations.rs",
        fragment: "[{} {} -> {}] firing failed: {e}{registrant}",
        level: "error",
        // Rule 8: guest-authored text (a verb's own thrown error, via
        // `InvokeError`'s Display) — targets the guest-text literal,
        // minted as `TARGET_GUEST_REGISTRATIONS` (8bd15bb).
        target: "restact.guest.registrations",
        // ADR-0100 D10: `rec.target` is now
        // escaped once into the local `target` binding (`escape_field`);
        // `e` is shadowed in place to its `escape_for_audit`'d form (the
        // guest-error-text residual fix) -- same local name, so the `{e}`
        // fragment text is unchanged.
        args: "rec.kind, rec.id, target",
    },
    site_pin::SitePin {
        file: "src/registrations.rs",
        fragment: "[{} {}] firing task failed: {e}",
        level: "error",
        // Rule 8 ruling: a JoinError from the task's OWN panic is HOST
        // text, not guest — stays on the plain cluster target.
        target: "TARGET_REGISTRATIONS",
        args: "rec.kind, rec.id",
    },
    site_pin::SitePin {
        file: "src/registrations.rs",
        fragment: "[schedule {}] claim/persist failed: {e}",
        level: "error",
        target: "TARGET_REGISTRATIONS",
        args: "rec.id",
    },
    site_pin::SitePin {
        file: "src/registrations.rs",
        fragment: "[subscription {}] dropped a firing inside the {}ms min gap",
        level: "warn",
        target: "TARGET_REGISTRATIONS",
        args: "rec.id, state.regs.sub_min_gap_ms",
    },
    // ADR-0110 D3: the read gate's one content-free skip line. Never carries
    // the event's data/name, the publisher, or the topic path.
    site_pin::SitePin {
        file: "src/registrations.rs",
        fragment: "[subscription {}] delivery skipped by the read gate: registrant '{}', reason={}, seq={}",
        level: "warn",
        target: "TARGET_REGISTRATIONS",
        args: "rec.id, crate::egress::escape_field(&rec.owner), reason, ev.seq",
    },
    site_pin::SitePin {
        file: "src/registrations.rs",
        fragment: "subscription delivery lagged; {n} events skipped",
        level: "warn",
        target: "TARGET_REGISTRATIONS",
        args: "",
    },
    site_pin::SitePin {
        file: "src/events.rs",
        fragment: "warning: durable event log persist failed: {e}",
        level: "warn",
        target: "TARGET_EVENTS",
        args: "",
    },
];

fn b6c1_every_converted_site_has_pinned_level_target_and_args() {
    assert_eq!(SITE_TABLE.len(), 9, "the brief names 8 sites for cluster 1, plus ADR-0110's read-gate skip");
    let failures = site_pin::check_sites(SITE_TABLE);
    assert!(
        failures.is_empty(),
        "ADR-0100 B.6 rule 9 (I-1): every converted site's level, target and \
         args must match — mismatches:\n{failures:#?}"
    );
}

// ═════════════════════════════════════════════════════════════════════════
// ADR-0110 D3: the read-gate skip line.
// ═════════════════════════════════════════════════════════════════════════

/// Drive one read-gate skip on a real host and return `(subscription id, stderr)`.
/// Anonymous host: the owner is `"anonymous"` and the `owner` matcher admits
/// the anonymous principal, so the topic is readable until its policy is
/// rewritten to a matcher nobody holds.
fn drive_read_gate_skip(host: &HostProc) -> (String, String) {
    assert_eq!(
        host.deploy_js("b6c1r:tgt", "action", r#"function invoke(i){ return "ok"; }"#),
        201
    );
    assert_eq!(
        host.deploy_js(
            "b6c1r:pub",
            "action",
            r#"function invoke(i){ publish("b6c1r/topic","rgev","{\"m\":\"B6C1R-CONTENT-MARKER\"}"); return "ok"; }"#
        ),
        201
    );
    assert_eq!(host.put_json("/v1/b6c1r/topic", r#"{"x":"1"}"#), 201);
    let (status, id) = host.post_json(
        "/v1/subscriptions",
        r#"{"topic":"b6c1r/topic","target":"b6c1r:tgt","event":"rgev"}"#,
    );
    assert_eq!(status, 201);
    let id = id.expect("Location header must carry the subscription id");
    // Revoke: the anonymous owner can still write; nobody can read.
    assert_eq!(
        host.put_json(
            "/v1/b6c1r/topic",
            r#"{"x":"2","$policy":{"read":["sub:nobody"]}}"#
        ),
        204
    );
    assert_eq!(host.post_route("b6c1r:pub", ""), 200);
    let prefix = format!(
        "[subscription {id}] delivery skipped by the read gate: registrant 'anonymous', reason=not-readable, seq="
    );
    let stderr = host.wait_for(Duration::from_secs(5), |t| t.contains(&prefix));
    (id, stderr)
}

fn assert_content_free(line: &str) {
    for leaked in ["B6C1R-CONTENT-MARKER", "rgev", "b6c1r/topic", "onChange"] {
        assert!(!line.contains(leaked), "the skip line leaks {leaked:?}: {line}");
    }
}

fn b6c1_read_gate_skip_is_one_content_free_warn_line() {
    let runner = require_js_runner!();
    let host = HostProc::start(&runner, &[("RESTACT_SUB_MIN_GAP_MS", "1")]);
    let (id, stderr) = drive_read_gate_skip(&host);
    let prefix = format!(
        "[subscription {id}] delivery skipped by the read gate: registrant 'anonymous', reason=not-readable, seq="
    );
    let lines: Vec<&str> = stderr
        .lines()
        .filter(|l| l.contains("delivery skipped by the read gate"))
        .collect();
    assert_eq!(lines.len(), 1, "exactly one skip line; full stderr:\n{stderr}");
    let line = lines[0];
    let seq = line.strip_prefix(prefix.as_str()).unwrap_or_else(|| {
        panic!("expected a line starting {prefix:?}; got {line:?}")
    });
    assert!(!seq.is_empty() && seq.chars().all(|c| c.is_ascii_digit()), "seq is digits: {line:?}");
    assert_content_free(line);
    assert!(
        !stderr.contains(&format!("[subscription {id}] dropped a firing inside")),
        "the skip came BEFORE the min-gap check; full stderr:\n{stderr}"
    );
}

fn b6c1_json_format_read_gate_skip_is_warn_on_restact_registrations() {
    let runner = require_js_runner!();
    let host = HostProc::start(
        &runner,
        &[
            ("RESTACT_SUB_MIN_GAP_MS", "1"),
            ("RESTACT_LOG_FORMAT", "json"),
        ],
    );
    let (id, stderr) = drive_read_gate_skip(&host);
    // The seq is host-assigned; recover the message from the first matching line.
    let prefix = format!(
        "[subscription {id}] delivery skipped by the read gate: registrant 'anonymous', reason=not-readable, seq="
    );
    let msg = stderr
        .lines()
        .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
        .filter_map(|v| v.get("message").and_then(|m| m.as_str()).map(String::from))
        .find(|m| m.starts_with(&prefix))
        .unwrap_or_else(|| panic!("no JSON skip line; full stderr:\n{stderr}"));
    assert_content_free(&msg);
    assert_json_line(&stderr, &msg, "restact.registrations", "WARN");
}

/// HS256 bearer for `sub` signed with `secret` (the host's `RESTACT_JWT_SECRET`).
fn mint_hs256(secret: &str, sub: &str) -> String {
    use base64::engine::general_purpose::URL_SAFE_NO_PAD;
    use base64::Engine;
    use hmac::{Hmac, KeyInit, Mac};
    use sha2::Sha256;
    let h = URL_SAFE_NO_PAD.encode(r#"{"alg":"HS256","typ":"JWT"}"#);
    let exp = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs() + 86_400;
    let p = URL_SAFE_NO_PAD.encode(format!(r#"{{"sub":"{sub}","exp":{exp}}}"#));
    let mut mac = <Hmac<Sha256>>::new_from_slice(secret.as_bytes()).unwrap();
    mac.update(format!("{h}.{p}").as_bytes());
    format!("{h}.{p}.{}", URL_SAFE_NO_PAD.encode(mac.finalize().into_bytes()))
}

/// L3: the skip line names the REGISTRANT (bob), never the principal whose
/// write caused the event (alice) -- told apart only on an auth host, where
/// publisher and registrant differ.
fn b6c1_read_gate_skip_line_omits_the_causing_principal() {
    let runner = require_js_runner!();
    let secret = "test-secret-padding-to-32-bytes-or-more";
    let host = HostProc::start(
        &runner,
        &[("RESTACT_SUB_MIN_GAP_MS", "1"), ("RESTACT_JWT_SECRET", secret), ("RESTACT_OBJECT_BINDING", "implicit")],
    );
    let alice = mint_hs256(secret, "alice");
    let bob = mint_hs256(secret, "bob");
    assert_eq!(
        host.put_json_as(
            &alice,
            "/v1/alicetopic/x",
            r#"{"x":"1","$policy":{"read":["owner","sub:bob"]}}"#
        ),
        201
    );
    assert_eq!(
        host.deploy_js_as(
            &alice,
            "alicepub:go",
            "action",
            r#"function invoke(i){ publish("alicetopic/x","rgev","{\"m\":\"L3-MARKER\"}"); return "ok"; }"#
        ),
        201
    );
    assert_eq!(
        host.deploy_js_as(&bob, "bobt:tgt", "action", r#"function invoke(i){ return "ok"; }"#),
        201
    );
    let (status, id) = host.post_json_as(
        &bob,
        "/v1/subscriptions",
        r#"{"topic":"alicetopic/x","target":"bobt:tgt","event":"rgev"}"#,
    );
    assert_eq!(status, 201, "control: bob can read the topic, so registration succeeds");
    let id = id.expect("Location carries the subscription id");
    assert_eq!(
        host.put_json_as(&alice, "/v1/alicetopic/x", r#"{"x":"2","$policy":{"read":["owner"]}}"#),
        204
    );
    assert_eq!(host.post_route_as(&alice, "alicepub:go", ""), 200);
    let prefix = format!(
        "[subscription {id}] delivery skipped by the read gate: registrant 'bob', reason=not-readable, seq="
    );
    let stderr = host.wait_for(Duration::from_secs(8), |t| t.contains(&prefix));
    let lines: Vec<&str> = stderr
        .lines()
        .filter(|l| l.contains("delivery skipped by the read gate"))
        .collect();
    assert_eq!(lines.len(), 1, "exactly one skip line; full stderr:\n{stderr}");
    assert!(lines[0].starts_with(&prefix), "unexpected line: {:?}", lines[0]);
    for leaked in ["alice", "L3-MARKER", "rgev", "alicetopic"] {
        assert!(!lines[0].contains(leaked), "the skip line leaks {leaked:?}: {}", lines[0]);
    }
}

#[test]
fn adr0100_b6_c1_registrations_events_batch_01() {
    batch!(
        b6c1_quota_exceeded_stderr_byte_identical,
        b6c1_firing_failed_stderr_byte_identical,
        b6c1_min_gap_drop_stderr_byte_identical,
        b6c1_durable_persist_failure_stderr_byte_identical,
    );
}

#[test]
fn adr0100_b6_c1_registrations_events_batch_02() {
    batch!(
        b6c1_json_format_quota_exceeded_is_a_warn_event_on_restact_registrations,
        b6c1_json_format_firing_failed_is_an_error_event_on_restact_guest_registrations,
        b6c1_json_format_min_gap_drop_is_a_warn_event_on_restact_registrations,
        b6c1_json_format_durable_persist_failure_is_a_warn_event_on_restact_events,
    );
}

#[test]
fn adr0100_b6_c1_registrations_events_batch_03() {
    batch!(
        b6c1_restact_log_error_hides_the_warn_level_quota_line,
        b6c1_restact_log_error_does_not_hide_the_error_level_firing_failed_line,
        b6c1_restact_log_error_hides_the_warn_level_durable_persist_line,
        b6c1_zero_eprintln_remains_in_registrations_and_events_production_code,
    );
}

#[test]
fn adr0100_b6_c1_registrations_events_batch_04() {
    batch!(
        b6c1_not_independently_driven_sites_keep_their_message_text,
        b6c1_every_converted_site_has_pinned_level_target_and_args,
        b6c1_read_gate_skip_is_one_content_free_warn_line,
        b6c1_json_format_read_gate_skip_is_warn_on_restact_registrations,
    );
}

#[test]
fn adr0100_b6_c1_registrations_events_batch_05() {
    batch!(
        b6c1_read_gate_skip_line_omits_the_causing_principal,
    );
}
