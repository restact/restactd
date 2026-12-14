//! ADR-0100 D6 (guest-log escaping + limiter) and D10 (access-log escaping +
//! verb-invocation scope) — FAILING TESTS, written before either mechanism
//! exists.
//!
//! Per the ADR's "Testing" section, acceptance criterion 3: *"Process-level,
//! not return-value-level, for every stderr grammar. The existing audit tests
//! assert a returned `String` (`host/src/egress.rs`), the new harness spawns
//! the host and reads its stderr, which is the surface about fifty downstream
//! scripts actually depend on."* `access_log` (`host/src/lib.rs`) and the
//! guest `host.log` `eprintln!` (`host/src/wasm_exec.rs:1021`) are both
//! private to their modules, and no existing test spawns the built
//! `restactd` binary and reads its stderr (only `egress.rs`'s in-crate
//! `audit_line()` tests assert a *returned string* — the ADR explicitly says
//! that is the wrong level for this program). So every test below spawns the
//! REAL binary via `env!("CARGO_BIN_EXE_restactd")`, deploys a small guest
//! verb over HTTP, and greps the child's captured stderr — mirroring the
//! `scripts/*-test.sh` house convention, but as a `cargo test`-able harness.
//!
//! Fixture: a JS verb deployed via `POST /v1/modules?...&lang=text/javascript`
//! (the js-runner wasm component, `RESTACT_JS_RUNNER_WASM`). Its ambient
//! global `log(msg)` calls `host.log(Info, msg)`
//! (`examples/js-runner/src/lib.rs:332-334`), giving every test attacker
//! control over the guest-log message. Build the runner once with
//! `scripts/build-js-runner.sh` (needs `cargo-component` + the
//! `wasm32-wasip2` target, see `scripts/bootstrap.sh`) before
//! `cargo test adr0100` — a checkout that hasn't built it SKIPS every test
//! here with an explicit message rather than failing for an unrelated reason,
//! UNLESS `RESTACT_REQUIRE_JS=1` is set (fix round 3, item 10 — the same
//! convention `http_tests.rs`'s `require_js_or_skip` and `process_exec.rs`'s
//! `require_llm_test_artifacts_or_skip` use for the ADR-0095 conformance
//! tests, and CI's `suites-host` job sets it for the whole run), in
//! which case a missing runner is a HARD FAILURE naming the artifact — a
//! broken runner build must never look like a passing (silently-skipped)
//! leg.
//!
//! Run with `cd host && cargo test adr0100 -- --test-threads=4`
//! (each test spawns its own host on its own ephemeral port, so they are
//! parallel-safe).
//!
//! `clippy.toml`'s `allow-*-in-tests` knobs recognize `#[cfg(test)]` unit-test
//! modules, not a `tests/` integration binary (which `cargo test` never
//! compiles with `--cfg test`) — so the workspace's `expect_used`/
//! `unwrap_used`/`panic` denies (`Cargo.toml`'s `[workspace.lints.clippy]`,
//! BP-H1) would otherwise fire on this file's harness helpers even though a
//! failed `.expect()`/`panic!()` here IS the test signal, exactly like the
//! in-crate unit tests those knobs already cover. Same intent, only the
//! mechanism differs for an integration-test crate; no assertion, fixture,
//! expected string or count below is affected by this line.

use crate::private_tempdir;

use std::io::Read;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use hmac::{Hmac, KeyInit, Mac};
use serde_json::json;
use sha2::Sha256;

type HmacSha256 = Hmac<Sha256>;

// ── JS verb fixtures ────────────────────────────────────────────────────────

/// `log(i)` — the plain escaping/byte-cap fixture: whatever the caller sends
/// as the action body becomes the guest-log message, unmodified.
/// The test client: 4xx/5xx come back as ordinary responses (ureq 3 would otherwise turn them
/// into an `Err` that drops the body), and no proxy variable is honoured.
fn http() -> ureq::Agent {
    ureq::Agent::config_builder().http_status_as_error(false).proxy(None).build().into()
}

const LOG_PASSTHROUGH: &str = r#"function invoke(i){ log(i); return "ok"; }"#;

/// `log("line"+k)` for k in 0..n, where n is the (decimal) action body —
/// the rate/ceiling/invoker-key fixture. Each emitted line is individually
/// countable in stderr by its exact text.
const LOG_LOOP: &str = r#"function invoke(i){ var n=parseInt(i,10); for(var k=0;k<n;k++){ log("line"+k); } return String(n); }"#;

/// A trivial `:get` accessor, used only to exercise the accessor-dispatch
/// `access_log` site (D10's table, `host/src/lib.rs:2748`).
const ACCESSOR_GET: &str = r#"function invoke(i){ return "{}"; }"#;

// ── HS256 minting (mirrors host/src/auth.rs's mint_hs256, which is
//    pub(crate) and so invisible from this external integration-test crate) ──

fn mint_hs256(secret: &str, sub: &str) -> String {
    let exp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("clock")
        .as_secs()
        + 3600;
    let header = URL_SAFE_NO_PAD.encode(r#"{"alg":"HS256","typ":"JWT"}"#);
    // serde_json properly escapes any control byte (including a literal `\n`)
    // in `sub` when serializing — this is how test 6 drives a newline into
    // Principal.subject without ever putting a raw newline on the wire.
    let payload = URL_SAFE_NO_PAD.encode(json!({"sub": sub, "exp": exp}).to_string());
    let signing_input = format!("{header}.{payload}");
    let mut mac = HmacSha256::new_from_slice(secret.as_bytes()).expect("hmac key");
    mac.update(signing_input.as_bytes());
    let sig = URL_SAFE_NO_PAD.encode(mac.finalize().into_bytes());
    format!("{signing_input}.{sig}")
}

// ── Harness: spawn the real restactd binary, capture its stderr ────────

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

/// `None` short-circuits every test in this file with a clear skip message
/// instead of an unrelated panic on a checkout that hasn't run
/// `scripts/build-js-runner.sh` yet — UNLESS `RESTACT_REQUIRE_JS=1` is set
/// (fix round 3, item 10: the same convention `http_tests.rs`'s
/// `require_js_or_skip` and `process_exec.rs`'s
/// `require_llm_test_artifacts_or_skip` use), in which case the missing
/// artifact is a HARD FAILURE naming it, never a silent skip.
macro_rules! require_js_runner {
    () => {
        match js_runner_path() {
            Some(p) => p,
            None => {
                let msg = "examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm is \
                     missing — run `scripts/build-js-runner.sh` once (needs cargo-component + \
                     the wasm32-wasip2 target) before `cargo test adr0100`.";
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

struct HostProc {
    child: Child,
    base: String,
    log: Arc<Mutex<Vec<u8>>>,
    _data: tempfile::TempDir,
}

impl HostProc {
    /// Start the real `restactd` binary with a fresh data dir on its own
    /// ephemeral port. `extra_env` is layered over a baseline that explicitly
    /// UNSETS every ADR-0100 knob this file exercises, so one test's env
    /// never leaks into another's expectations by inheritance from the shell.
    fn start(runner: &PathBuf, extra_env: &[(&str, &str)]) -> Self {
        let data = private_tempdir::private_tempdir();
        let bin = env!("CARGO_BIN_EXE_restactd");
        let mut cmd = Command::new(bin);
        cmd.env("RESTACT_BIND", "127.0.0.1:0")
            .env("RESTACT_DATA_DIR", data.path())
            .env("RESTACT_JS_RUNNER_WASM", runner)
            .env_remove("RESTACT_GUEST_LOG_CEILING_PER_SEC")
            .env_remove("RESTACT_GUEST_LOG_RATE_PER_SEC")
            .env_remove("RESTACT_GUEST_LOG_BURST")
            .env_remove("RESTACT_GUEST_LOG_MAX_BYTES")
            .env_remove("RESTACT_ACCESS_LOG")
            .env_remove("RESTACT_ACCESS_LOG_INVOCATIONS")
            .env_remove("RESTACT_JWT_SECRET")
            .env_remove("RESTACT_TRUSTED_IDENTITY_HEADER")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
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
            if http().get(&format!("{base}/healthz")).call().is_ok_and(|r| r.status().is_success()) {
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
        Self { child, base, log, _data: data }
    }

    fn stderr_text(&self) -> String {
        String::from_utf8_lossy(&self.log.lock().expect("log mutex")).into_owned()
    }

    fn stderr_len(&self) -> usize {
        self.log.lock().expect("log mutex").len()
    }

    /// `host.log`/`access_log` writes land on the pipe asynchronously
    /// relative to the HTTP response reaching this process (the write
    /// happens in-process before the response is built, but OUR reader
    /// thread still has to be scheduled to drain the pipe) — so every test
    /// polls until the captured buffer stops growing, instead of guessing a
    /// fixed sleep.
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

    fn deploy_js(
        &self,
        route: &str,
        kind: &str,
        src: &str,
        extra_qs: &[(&str, &str)],
        bearer: Option<&str>,
    ) -> u16 {
        let url = format!("{}/v1/modules", self.base);
        let mut req = http().post(&url)
            .header("Content-Type", "text/javascript")
            .query("verb", route)
            .query("kind", kind)
            .query("lang", "text/javascript")
            // restact#342: not a timing test; the 2 s default 504s on a loaded runner.
            .query("wall_ms", "30000");
        for (k, v) in extra_qs {
            req = req.query(k, v);
        }
        if let Some(b) = bearer {
            req = req.header("Authorization", &format!("Bearer {b}"));
        }
        status_of(req.send(src))
    }

    fn put_policy(&self, route: &str, json_body: &str, bearer: Option<&str>) -> u16 {
        let url = format!("{}/v1/{route}/policy", self.base);
        let mut req = http().put(&url).header("Content-Type", "application/json");
        if let Some(b) = bearer {
            req = req.header("Authorization", &format!("Bearer {b}"));
        }
        status_of(req.send(json_body))
    }

    fn post_route(&self, route: &str, body: &str, bearer: Option<&str>) -> u16 {
        let url = format!("{}/v1/{route}", self.base);
        let mut req = http().post(&url);
        if let Some(b) = bearer {
            req = req.header("Authorization", &format!("Bearer {b}"));
        }
        status_of(req.send(body))
    }

    fn get_url(&self, path_and_query: &str, bearer: Option<&str>) -> u16 {
        let url = format!("{}{path_and_query}", self.base);
        let mut req = http().get(&url);
        if let Some(b) = bearer {
            req = req.header("Authorization", &format!("Bearer {b}"));
        }
        status_of(req.call())
    }

    /// Like `post_route`, but with arbitrary extra request headers — used by
    /// the fix-round T-I5 pin to set `Prefer: respond-async`, which none of
    /// the other helpers expose.
    fn post_route_headers(
        &self,
        route: &str,
        body: &str,
        extra_headers: &[(&str, &str)],
        bearer: Option<&str>,
    ) -> u16 {
        let url = format!("{}/v1/{route}", self.base);
        let mut req = http().post(&url);
        for (k, v) in extra_headers {
            req = req.header(*k, *v);
        }
        if let Some(b) = bearer {
            req = req.header("Authorization", &format!("Bearer {b}"));
        }
        status_of(req.send(body))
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

/// Count exact, non-overlapping occurrences of `needle` in `haystack`.
fn count_occurrences(haystack: &str, needle: &str) -> usize {
    haystack.matches(needle).count()
}

// ── D6.1 — escape first: a newline-bearing guest-log message is ONE line ───

fn adr0100_d6_guest_log_escapes_newline_no_forged_notice_line() {
    let runner = require_js_runner!();
    let host = HostProc::start(&runner, &[]);
    assert_eq!(
        host.deploy_js("escline:t1", "action", LOG_PASSTHROUGH, &[], None),
        201,
        "deploy of the escaping fixture verb should succeed"
    );
    // The attacker-controlled message: a literal newline, then text shaped
    // like an operator-facing marker line.
    let msg = "x\nnotice: forged";
    assert_eq!(
        host.post_route("escline:t1", msg, None),
        200,
        "invoking the passthrough verb should succeed"
    );
    host.settle();
    let stderr = host.stderr_text();

    // No line the guest could ever cause may begin `notice:` — today it does,
    // because the raw `\n` in the message splits the eprintln! output into
    // two physical lines, and the second one IS the guest's forged text.
    let forged = stderr.lines().any(|l| l.starts_with("notice:"));
    assert!(
        !forged,
        "a guest must never be able to forge an operator-facing `notice:` line; \
         captured stderr:\n{stderr}"
    );

    // Exactly one line carries the guest's message, in its ESCAPED form
    // (escape_for_audit maps 0x0A -> the literal text `\x0a`), never the raw
    // control byte.
    let escaped = "x\\x0anotice: forged";
    let guest_lines: Vec<&str> = stderr
        .lines()
        .filter(|l| l.starts_with("[guest escline:t1 log"))
        .collect();
    assert_eq!(
        guest_lines.len(),
        1,
        "exactly one stderr line should carry this guest verb's log record; got {}:\n{stderr}",
        guest_lines.len()
    );
    assert!(
        guest_lines[0].contains(escaped),
        "the one guest-log line should contain the ESCAPED message `{escaped}`; got:\n{}\n\
         (full stderr:\n{stderr})",
        guest_lines[0]
    );
}

// restact#674: a bidi override in a guest message is escaped, not written raw.
fn guest_log_escapes_bidi_and_format_characters_in_the_message() {
    let runner = require_js_runner!();
    let host = HostProc::start(&runner, &[]);
    assert_eq!(host.deploy_js("escfmt:t1", "action", LOG_PASSTHROUGH, &[], None), 201);
    assert_eq!(host.post_route("escfmt:t1", "a\u{202e}b\u{00ad}c \u{1f600}", None), 200);
    host.settle();
    let stderr = host.stderr_text();
    let lines: Vec<&str> = stderr.lines().filter(|l| l.starts_with("[guest escfmt:t1 log")).collect();
    assert_eq!(lines.len(), 1, "one guest-log line expected:\n{stderr}");
    assert!(!lines[0].contains('\u{202e}') && !lines[0].contains('\u{00ad}'), "raw Cf char in: {}", lines[0]);
    assert!(lines[0].contains("a\\u{202e}b\\xadc \u{1f600}"), "escaped form missing in: {}", lines[0]);
}

// ── D6.2 — the byte cap is measured on the escaped form and drops whole ────

fn adr0100_d6_guest_log_over_byte_cap_is_dropped_whole_with_marker() {
    let runner = require_js_runner!();
    let host = HostProc::start(&runner, &[("RESTACT_GUEST_LOG_MAX_BYTES", "64")]);
    assert_eq!(
        host.deploy_js("bytecap:t2", "action", LOG_PASSTHROUGH, &[], None),
        201
    );
    let msg = "A".repeat(100); // > 64 bytes, no control bytes (escaping is a no-op here)
    assert_eq!(host.post_route("bytecap:t2", &msg, None), 200);
    host.settle();
    let stderr = host.stderr_text();

    assert!(
        !stderr.contains(&msg),
        "an over-cap message must be dropped WHOLE, never truncated onto stderr; \
         captured stderr:\n{stderr}"
    );
    assert!(
        stderr.contains("telemetry: guest log dropped")
            && stderr.contains("route=bytecap:t2")
            && stderr.contains("n=1")
            && stderr.contains("reason=size"),
        "expected exactly one drop marker \
         `telemetry: guest log dropped route=bytecap:t2 n=1 reason=size window=<n>s`; \
         captured stderr:\n{stderr}"
    );
}

// ── D6.3 — the per-tenant token bucket: burst admits N, the rest are ───────
// dropped, and the drop marker is itself rate-limited to one per window.

fn adr0100_d6_guest_log_rate_bucket_caps_burst_and_rate_limits_its_own_marker() {
    let runner = require_js_runner!();
    // The slowest refill the knob allows (1/s; 0 is invalid), so the bound below stays tight.
    let host = HostProc::start(
        &runner,
        &[
            ("RESTACT_GUEST_LOG_RATE_PER_SEC", "1"),
            ("RESTACT_GUEST_LOG_BURST", "50"),
            ("RESTACT_GUEST_LOG_CEILING_PER_SEC", "1000"), // keep the ceiling out of the way
        ],
    );
    assert_eq!(host.deploy_js("ratelog:t3", "action", LOG_LOOP, &[], None), 201);

    // First burst: 100 lines in one invocation, burst=50 -> 50 land, plus every whole token the
    // bucket refilled during this invocation's own measured wall time (restact#564: under load
    // one invocation can outlast a refill). `floor`, as in the defaults test below, so a fast
    // box still proves the exact 50.
    let invocation_start = Instant::now();
    assert_eq!(host.post_route("ratelog:t3", "100", None), 200);
    let elapsed = invocation_start.elapsed();
    host.settle();
    let after_first = host.stderr_text();
    let landed_first = count_occurrences(&after_first, "[guest ratelog:t3 log");
    let ceiling = 50 + elapsed.as_secs_f64().floor() as usize;
    assert!(
        (50..=ceiling).contains(&landed_first) && landed_first < 100,
        "burst=50 should admit 50 of 100 logged lines in one invocation, plus at most one per \
         whole second it took ({elapsed:?}): expected 50 <= landed <= {ceiling}; \
         got {landed_first}.\n\
         (full stderr so far:\n{after_first})"
    );
    let dropped_first = 100 - landed_first;

    // Second burst, same window: the tenant bucket is drained (bar the odd
    // token refilled since), so nearly all of these are ALSO dropped, but the
    // marker itself is rate-limited — still exactly one marker total across
    // both bursts.
    assert_eq!(host.post_route("ratelog:t3", "10", None), 200);
    host.settle();
    let after_second = host.stderr_text();
    let marker_count = count_occurrences(&after_second, "reason=rate");
    assert_eq!(
        marker_count, 1,
        "the drop marker is itself rate-limited to one per (tenant, route) window, even \
         though both bursts overran the bucket; got {marker_count} `reason=rate` marker(s).\n\
         (full stderr:\n{after_second})"
    );
    let marker = format!("route=ratelog:t3 n={dropped_first} reason=rate");
    assert!(
        after_second.contains(&marker),
        "the marker should name the first burst's drops (n={dropped_first}: 100 - {landed_first} \
         landed) for route=ratelog:t3: `{marker}`; full stderr:\n{after_second}"
    );

    // Negative control (ADR-0100 D6 pin (ii): "a negative control just below
    // the bucket still reaches stderr"). It runs in a FRESH host process: on an
    // anonymous-open host every caller is ONE tenant (D6 residual (a)), and the
    // bucket is per tenant, never per route (D6 step 5) — so a second route in
    // the drained host above would share the drained bucket, and a control
    // there would be testing a per-route allowance the ADR rejects.
    drop(host);
    let ctrl_host = HostProc::start(
        &runner,
        &[
            ("RESTACT_GUEST_LOG_RATE_PER_SEC", "1"),
            ("RESTACT_GUEST_LOG_BURST", "50"),
            ("RESTACT_GUEST_LOG_CEILING_PER_SEC", "1000"),
        ],
    );
    assert_eq!(ctrl_host.deploy_js("ratelog:t3ctrl", "action", LOG_LOOP, &[], None), 201);
    assert_eq!(ctrl_host.post_route("ratelog:t3ctrl", "10", None), 200);
    ctrl_host.settle();
    let ctrl = ctrl_host.stderr_text();
    let ctrl_landed = count_occurrences(&ctrl, "[guest ratelog:t3ctrl log");
    assert_eq!(
        ctrl_landed, 10,
        "a burst well under the bucket must reach stderr in full; got {ctrl_landed}"
    );
    assert!(
        !ctrl.contains("route=ratelog:t3ctrl"),
        "the negative control must trigger no drop marker at all; full stderr:\n{ctrl}"
    );
}

// ── D6.3b — the process-wide ceiling binds first when it is the smaller ────
// bound. The ADR names the per-tenant reasons as exactly `rate`/`size`; it
// does NOT spell the ceiling case's `reason=` value, so this test pins the
// COUNT behaviour precisely and leaves `reason=` unpinned (documented in the
// handoff report as an ADR ambiguity this suite had to resolve).

fn adr0100_d6_guest_log_process_ceiling_binds_before_the_tenant_bucket() {
    let runner = require_js_runner!();
    let host = HostProc::start(
        &runner,
        &[
            ("RESTACT_GUEST_LOG_CEILING_PER_SEC", "5"),
            ("RESTACT_GUEST_LOG_RATE_PER_SEC", "20"),
            ("RESTACT_GUEST_LOG_BURST", "50"),
        ],
    );
    assert_eq!(host.deploy_js("ceiling:t4", "action", LOG_LOOP, &[], None), 201);
    assert_eq!(host.post_route("ceiling:t4", "20", None), 200);
    host.settle();
    let stderr = host.stderr_text();
    let landed = count_occurrences(&stderr, "[guest ceiling:t4 log");
    assert_eq!(
        landed, 5,
        "the process ceiling (5/s) is smaller than the per-tenant allowance (burst 50) and \
         must bind first, admitting exactly 5 of 20 lines; got {landed}.\n(full stderr:\n{stderr})"
    );
    assert!(
        stderr.contains("telemetry: guest log dropped") && stderr.contains("route=ceiling:t4"),
        "a drop marker naming route=ceiling:t4 should appear; full stderr:\n{stderr}"
    );
}

// ── D6.4 — RED, the one that matters: the limiter key is `invoker`,   ──────
// never `principal`. An elevated (runs_as=owner) verb owned by alice,
// invoked by bob, charges its drops to BOB.

fn adr0100_d6_elevated_verb_drops_charge_the_invoker_not_the_owner() {
    let runner = require_js_runner!();
    let secret = "test-secret-padding-to-32-bytes-or-more";
    let host = HostProc::start(
        &runner,
        &[
            ("RESTACT_JWT_SECRET", secret),
            ("RESTACT_OBJECT_BINDING", "implicit"),
            // The slowest refill the knob allows (1/s; 0 is invalid), and a burst of 10, so a
            // mis-keyed bucket stays visible below unless the checks take 10 s or more.
            ("RESTACT_GUEST_LOG_RATE_PER_SEC", "1"),
            ("RESTACT_GUEST_LOG_BURST", "10"),
            ("RESTACT_GUEST_LOG_CEILING_PER_SEC", "1000"),
        ],
    );
    let alice = mint_hs256(secret, "alice");
    let bob = mint_hs256(secret, "bob");

    // alice's own plain verb, alice-owned.
    assert_eq!(
        host.deploy_js("aliceplain:t5", "action", LOG_LOOP, &[], Some(&alice)),
        201
    );
    // bob's own plain verb, bob-owned.
    assert_eq!(
        host.deploy_js("bobplain:t5", "action", LOG_LOOP, &[], Some(&bob)),
        201
    );
    // alice's ELEVATED verb (runs_as=owner), opened for bob to invoke.
    assert_eq!(
        host.deploy_js(
            "elevated:t5",
            "action",
            LOG_LOOP,
            &[("runs_as", "owner")],
            Some(&alice)
        ),
        201
    );
    assert_eq!(
        host.put_policy("elevated:t5", r#"{"execute":"public"}"#, Some(&alice)),
        204
    );

    // bob invokes alice's elevated verb, logging enough lines (12) to exceed
    // his own burst=10 bucket — IF the limiter keys on `invoker` (bob), not
    // `principal` (alice, after the runs_as=owner switch).
    let bob_start = Instant::now();
    assert_eq!(host.post_route("elevated:t5", "12", Some(&bob)), 200);
    host.settle();

    // bob's bucket should now be exhausted: a SUBSEQUENT invocation of bob's OWN plain verb
    // gets only what the bucket refilled since (restact#564: under load that can be a token or
    // two, so the check is a bound over both of bob's invocations, not "nothing lands"). Every
    // line charged to bob, across both, comes out of ONE burst=10 bucket plus at most one token
    // per whole second measured; keyed on principal instead, bob's own bucket would still be
    // full here and his total would be the elevated verb's 10 plus 10 more.
    assert_eq!(host.post_route("bobplain:t5", "10", Some(&bob)), 200);
    let bob_elapsed = bob_start.elapsed();
    host.settle();
    let stderr = host.stderr_text();
    let bob_landed = count_occurrences(&stderr, "[guest elevated:t5 log")
        + count_occurrences(&stderr, "[guest bobplain:t5 log");
    let bob_ceiling = 10 + bob_elapsed.as_secs_f64().floor() as usize;
    assert!(
        (10..=bob_ceiling).contains(&bob_landed),
        "the elevated verb's lines must be charged to bob (the key is invoker, never principal): \
         bob's two invocations share one burst=10 bucket that starts full and refills 1/s, so \
         10 to {bob_ceiling} lines (10 + floor({:.3}s)) land across both; got {bob_landed}. \
         Full stderr:\n{stderr}",
        bob_elapsed.as_secs_f64()
    );

    // alice's bucket is untouched: her own plain verb logs a full burst. Exact whatever the
    // timing (her bucket starts full and never holds more than 10); charged to alice instead,
    // the elevated call would have drained it and these lines would be dropped.
    assert_eq!(host.post_route("aliceplain:t5", "10", Some(&alice)), 200);
    host.settle();
    let stderr2 = host.stderr_text();
    let alice_landed = count_occurrences(&stderr2, "[guest aliceplain:t5 log");
    assert_eq!(
        alice_landed, 10,
        "alice's own bucket must be untouched by bob's activity on her elevated verb, so all 10 \
         of her lines land; got {alice_landed}. Full stderr:\n{stderr2}"
    );
}

// ── D6.5 — with no RESTACT_GUEST_LOG_* set, the effective defaults are ─────
// 200/20/50/4096 (asserted through behaviour, per the ADR's own defaults).

fn adr0100_d6_guest_log_defaults_are_200_20_50_4096() {
    let runner = require_js_runner!();
    let host = HostProc::start(&runner, &[]); // nothing set — defaults apply
    assert_eq!(host.deploy_js("defaults:t9a", "action", LOG_LOOP, &[], None), 201);
    // Review B-1: a 51-line loop cannot pin an upper bound, because
    // the loop itself supplies the only ceiling (`landed <= 51` always holds
    // once 51 lines are emitted, whatever the burst default actually is) —
    // a default burst of 51, 5000, or an unlimited bucket all pass. Emit
    // WELL above the burst (150, still under the 200/s process ceiling, so
    // that bucket never interferes) so a burst default that stopped limiting
    // shows up as `landed` far past what any plausible refill during one
    // invocation could explain. Default burst is 50 -> the 51st..150th lines
    // in one invocation must be dropped — UNLESS the token bucket's default
    // 20/s refill earns fresh tokens while this one invocation's loop is
    // still running (a load flake, not a defaults regression: mechanism
    // recorded in progress.md's 2026-09-22 ~23:55 entry). Bound `landed` by
    // the invocation's OWN measured wall time, using `floor` (not `ceil`) so
    // a fast box still gets the exact `== 50` a hard equality check would
    // have proved, rather than always granting one extra token of slack.
    let invocation_start = Instant::now();
    assert_eq!(host.post_route("defaults:t9a", "150", None), 200);
    let elapsed = invocation_start.elapsed();
    host.settle();
    let stderr = host.stderr_text();
    let landed = count_occurrences(&stderr, "[guest defaults:t9a log");
    // Default refill rate is 20/s (RESTACT_GUEST_LOG_RATE's default) — the
    // ceiling is the burst (50) plus every WHOLE token the bucket could have
    // refilled during this one invocation's own measured duration (`floor`,
    // not `ceil`: a fractional token cannot yet admit a line).
    let max_extra_refill = (20.0 * elapsed.as_secs_f64()).floor() as usize;
    let ceiling = 50 + max_extra_refill;
    assert!(
        (50..=ceiling).contains(&landed),
        "default RESTACT_GUEST_LOG_BURST is 50 — of a 150-line burst, only 50 (plus whatever \
         the default 20/s bucket refilled during this invocation's own {elapsed:?}) may land; \
         expected 50 <= landed <= {ceiling} (50 + floor(20 * {:.3}s)), \
         got {landed} lines landed.\n(full stderr:\n{stderr})",
        elapsed.as_secs_f64()
    );
    // Hard upper sanity that CAN actually fail (unlike the old `< 51 + 20`,
    // which was always true because the loop itself only ever emitted 51
    // lines): a default burst of 51 or more, or a limiter that stopped
    // limiting entirely, lands most or all of the 150 lines. `< 150` is the
    // loop's own line count, so this can only pass if the limiter dropped
    // at least one line.
    assert!(
        landed < 150,
        "default RESTACT_GUEST_LOG_BURST/RATE must still bound a 150-line invocation's landed \
         lines below the full loop, regardless of load ({elapsed:?} elapsed); \
         got {landed} lines landed.\n(full stderr:\n{stderr})"
    );

    // Default max bytes is 4096 -> a 4097-byte message must be dropped whole.
    assert_eq!(
        host.deploy_js("defaults:t9b", "action", LOG_PASSTHROUGH, &[], None),
        201
    );
    let big = "B".repeat(4097);
    assert_eq!(host.post_route("defaults:t9b", &big, None), 200);
    host.settle();
    let stderr2 = host.stderr_text();
    assert!(
        !stderr2.contains(&big),
        "default RESTACT_GUEST_LOG_MAX_BYTES is 4096 — a 4097-byte message must never reach \
         stderr; full stderr:\n{stderr2}"
    );
}

// ── D10.1 — escape first: a newline in the object path produces ONE line ───

fn adr0100_d10_access_log_escapes_newline_in_object_path() {
    let runner = require_js_runner!();
    let host = HostProc::start(&runner, &[("RESTACT_ACCESS_LOG", "1")]);
    // A colon in the decoded path would re-route this request into the
    // `obj:verb` dispatch arm (`path.rsplit_once(':')` at
    // `host/src/lib.rs:2591`), which is a DIFFERENT handler than the bare
    // data-plane exit this test targets — so the forged suffix here is
    // colon-free (`forged-line`, not `notice: forged`) to isolate the
    // escaping assertion from that routing ambiguity. See the report for
    // this decision.
    let status = host.get_url("/v1/a%0Aforged-line", None);
    assert!(
        status == 404 || status == 200,
        "expected a bare-object GET to resolve (404 absent or 200 present), got {status}"
    );
    host.settle();
    let stderr = host.stderr_text();

    let forged = stderr.lines().any(|l| l.starts_with("forged-line"));
    assert!(
        !forged,
        "a raw %0A in the object path must never split the access log into a second, \
         attacker-authored physical line; full stderr:\n{stderr}"
    );
    let access_lines: Vec<&str> = stderr.lines().filter(|l| l.starts_with("access ")).collect();
    assert_eq!(
        access_lines.len(),
        1,
        "exactly one `access ` line should be produced for this request; got {}:\n{stderr}",
        access_lines.len()
    );
    assert!(
        access_lines[0].contains("a\\x0aforged-line"),
        "the one access line should contain the ESCAPED path `a\\x0aforged-line`; got:\n{}",
        access_lines[0]
    );
}

// ── D10.1b — escape first: a newline in `subject` (driven via a JWT `sub` ──
// claim — a raw newline cannot be placed in an HTTP header value through any
// standard client, so this is the auth mechanism the test CAN drive; see the
// report for this decision) produces ONE line, not two.

fn adr0100_d10_access_log_escapes_newline_in_subject() {
    let runner = require_js_runner!();
    let secret = "test-secret-padding-to-32-bytes-or-more";
    let host = HostProc::start(
        &runner,
        &[("RESTACT_ACCESS_LOG", "1"), ("RESTACT_JWT_SECRET", secret)],
    );
    let token = mint_hs256(secret, "bob\nforged-subject-line");
    let status = host.get_url("/v1/probe-subject/1", Some(&token));
    // A control character in an HS256 subject is refused on every ordinary path
    // (restact#325), so no authentication path admits a newline subject; subject
    // escaping stays covered by the `egress::escape_field` unit tests.
    assert_eq!(status, 401, "an HS256 subject with a newline must be refused");
    host.settle();
    let stderr = host.stderr_text();

    let forged = stderr.lines().any(|l| l.starts_with("forged-subject-line"));
    assert!(
        !forged,
        "a raw newline in the JWT `sub` claim (Principal.subject) must never split the access \
         log into a second physical line; full stderr:\n{stderr}"
    );
}

// ── D10.2 — the eight named call sites: a count-based regression pin. ──────
// This is NOT expected to fail today — it pins the CURRENT scope so a later
// change to D10's escaping/extension can never silently change how many
// lines a given request produces. It is included per the brief's full list;
// see the report for why it is a green control rather than a red one.

fn adr0100_d10_eight_sites_still_emit_exactly_one_line_each() {
    let runner = require_js_runner!();
    let secret = "test-secret-padding-to-32-bytes-or-more";
    let host = HostProc::start(
        &runner,
        &[("RESTACT_ACCESS_LOG", "1"), ("RESTACT_JWT_SECRET", secret), ("RESTACT_OBJECT_BINDING", "implicit")],
    );
    let alice = mint_hs256(secret, "alice");

    // Site 1: GET /v1 (collection listing) — lib.rs:2237.
    assert_eq!(host.get_url("/v1", None), 200);
    host.settle();
    let s1 = host.stderr_text();
    assert_eq!(
        count_occurrences(&s1, "access method=GET path=/v1 subject="),
        1,
        "GET /v1 should log exactly one access line; stderr:\n{s1}"
    );

    // Site 4/5: bare-object data plane exit — a PUT then a GET, lib.rs:2783.
    assert_eq!(
        host.get_url("/v1/sitepin/obj", None).min(999),
        404 // absent-then-created below; first read is a miss, still logs
    );
    let before = host.stderr_len();
    let put_status = {
        let url = format!("{}/v1/sitepin/obj", host.base);
        status_of(
            http().put(&url)
                .header("Content-Type", "application/json")
                .header("Authorization", &format!("Bearer {alice}"))
                .send(r#"{"v":"1"}"#),
        )
    };
    // This host has RESTACT_JWT_SECRET set (needed below for the schedule +
    // sub-token sites), so auth IS configured and an anonymous mutation would
    // be refused (401) — the PUT is authenticated as alice.
    assert_eq!(put_status, 201, "alice's authenticated PUT should succeed");
    host.settle();
    let after = host.stderr_text();
    let new_slice = &after[before.min(after.len())..];
    assert_eq!(
        count_occurrences(new_slice, "access method=PUT path=/v1/sitepin/obj subject="),
        1,
        "bare-object PUT should log exactly one access line; new stderr:\n{new_slice}"
    );

    // Site 3: accessor dispatch — deploy a `:get` accessor, then GET it (lib.rs:2748).
    assert_eq!(
        host.deploy_js(
            "acc/1:get",
            "function",
            ACCESSOR_GET,
            // born private (ADR-0108): the anonymous GET below must reach it
            &[("exec", "public")],
            Some(&alice)
        ),
        201
    );
    let before2 = host.stderr_len();
    assert_eq!(host.get_url("/v1/acc/1", None), 200);
    host.settle();
    let after2 = host.stderr_text();
    let slice2 = &after2[before2.min(after2.len())..];
    assert_eq!(
        count_occurrences(slice2, "access method=GET path=/v1/acc/1 subject="),
        1,
        "accessor-dispatched GET should log exactly one access line; new stderr:\n{slice2}"
    );

    // Site 2: `?meta=` facet read (lib.rs:2698) — policy facet on sitepin/obj.
    let before3 = host.stderr_len();
    let meta_status = host.get_url("/v1/sitepin/obj?meta=policy", Some(&alice));
    assert!(
        meta_status == 200 || meta_status == 401 || meta_status == 403,
        "unexpected ?meta=policy status {meta_status}"
    );
    host.settle();
    let after3 = host.stderr_text();
    let slice3 = &after3[before3.min(after3.len())..];
    assert_eq!(
        count_occurrences(slice3, "access "),
        1,
        "the ?meta= facet read should log exactly one access line; new stderr:\n{slice3}"
    );

    // Site 6: POST /v1/schedules registration create (registrations.rs:423).
    assert_eq!(
        host.deploy_js("schedtgt:t7", "action", LOG_PASSTHROUGH, &[], Some(&alice)),
        201
    );
    let before4 = host.stderr_len();
    let sched_body = r#"{"target":"schedtgt:t7","intervalSeconds":10}"#;
    let sched_status = {
        let url = format!("{}/v1/schedules", host.base);
        status_of(
            http().post(&url)
                .header("Content-Type", "application/json")
                .header("Authorization", &format!("Bearer {alice}"))
                .send(sched_body),
        )
    };
    assert_eq!(sched_status, 201, "creating a schedule with a valid target should succeed");
    host.settle();
    let after4 = host.stderr_text();
    let slice4 = &after4[before4.min(after4.len())..];
    assert_eq!(
        count_occurrences(slice4, "access method=POST path=/v1/schedules subject="),
        1,
        "schedule creation should log exactly one access line; new stderr:\n{slice4}"
    );
    // Extract the created id for the delete site below.
    let sched_id = {
        let list_url = format!("{}/v1/schedules", host.base);
        let body = http().get(&list_url)
            .header("Authorization", &format!("Bearer {alice}"))
            .call()
            .expect("list schedules")
            .into_body().read_to_string()
            .expect("utf8 body");
        let v: serde_json::Value = serde_json::from_str(&body).expect("json");
        v.get("items")
            .and_then(|i| i.as_array())
            .and_then(|a| a.first())
            .and_then(|o| o.get("id"))
            .and_then(|i| i.as_str())
            .map(String::from)
            .unwrap_or_default()
    };

    // Site 7: DELETE /v1/schedules/{id} (registrations.rs:527).
    if !sched_id.is_empty() {
        let before5 = host.stderr_len();
        let del_url = format!("{}/v1/schedules/{sched_id}", host.base);
        let del_status = status_of(
            http().delete(&del_url)
                .header("Authorization", &format!("Bearer {alice}"))
                .call(),
        );
        assert_eq!(del_status, 204, "alice deleting her own schedule should succeed");
        host.settle();
        let after5 = host.stderr_text();
        let slice5 = &after5[before5.min(after5.len())..];
        assert_eq!(
            count_occurrences(slice5, &format!("access method=DELETE path=/v1/schedules/{sched_id} subject=")),
            1,
            "schedule deletion should log exactly one access line; new stderr:\n{slice5}"
        );
    }

    // Site 8: POST /tokens/sub mint (sub_tokens.rs:328) — pinned BYTE-FOR-
    // BYTE per the brief: it keeps its current `/tokens/sub` form (no `/v1`
    // prefix, unlike every other site).
    let before6 = host.stderr_len();
    let sub_url = format!("{}/tokens/sub", host.base);
    let sub_status = status_of(
        http().post(&sub_url)
            .header("Content-Type", "application/json")
            .header("Authorization", &format!("Bearer {alice}"))
            .send(r#"{"prefix":"sitepin","ttlSeconds":60}"#),
    );
    host.settle();
    let after6 = host.stderr_text();
    let slice6 = &after6[before6.min(after6.len())..];
    if sub_status == 200 {
        assert_eq!(
            count_occurrences(slice6, "access method=POST path=/tokens/sub subject="),
            1,
            "sub-token mint should log exactly one access line at the byte-for-byte \
             `/tokens/sub` (no /v1 prefix) form; new stderr:\n{slice6}"
        );
    }
}

// ── D10.3 — RESTACT_ACCESS_LOG_INVOCATIONS: a scope widener on an ─────────
// already-opt-in line, inert unless RESTACT_ACCESS_LOG is ALSO on.

fn adr0100_d10_access_log_invocations_switch_gates_the_invocation_branch() {
    let runner = require_js_runner!();

    // (a) RED — both switches on: exactly one `access ` line for the invocation.
    {
        let host = HostProc::start(
            &runner,
            &[("RESTACT_ACCESS_LOG", "1"), ("RESTACT_ACCESS_LOG_INVOCATIONS", "1")],
        );
        assert_eq!(host.deploy_js("invlog:t8a", "action", LOG_PASSTHROUGH, &[], None), 201);
        let before = host.stderr_len();
        assert_eq!(host.post_route("invlog:t8a", "hi", None), 200);
        host.settle();
        let after = host.stderr_text();
        let slice = &after[before.min(after.len())..];
        assert_eq!(
            count_occurrences(slice, "access method=POST path=/v1/invlog:t8a subject="),
            1,
            "with RESTACT_ACCESS_LOG=1 and RESTACT_ACCESS_LOG_INVOCATIONS=1, a verb invocation \
             must log exactly one access line naming the matched concrete route \
             (path=/v1/invlog:t8a); new stderr:\n{slice}"
        );
    }

    // (b) negative control — RESTACT_ACCESS_LOG alone (today's shipped scope):
    // an invocation logs NO access line. This should already pass today —
    // it pins the count-preserving invariant D10 promises not to break.
    {
        let host = HostProc::start(&runner, &[("RESTACT_ACCESS_LOG", "1")]);
        assert_eq!(host.deploy_js("invlog:t8b", "action", LOG_PASSTHROUGH, &[], None), 201);
        let before = host.stderr_len();
        assert_eq!(host.post_route("invlog:t8b", "hi", None), 200);
        host.settle();
        let after = host.stderr_text();
        let slice = &after[before.min(after.len())..];
        assert!(
            !slice.contains("path=/v1/invlog:t8b"),
            "RESTACT_ACCESS_LOG alone must not log verb invocations (the count-preserving \
             control); new stderr:\n{slice}"
        );
    }

    // (c) negative control — RESTACT_ACCESS_LOG_INVOCATIONS alone (RESTACT_ACCESS_LOG unset):
    // nothing is logged at all — the widener is inert without the base switch.
    {
        let host = HostProc::start(&runner, &[("RESTACT_ACCESS_LOG_INVOCATIONS", "1")]);
        assert_eq!(host.deploy_js("invlog:t8c", "action", LOG_PASSTHROUGH, &[], None), 201);
        let before = host.stderr_len();
        assert_eq!(host.post_route("invlog:t8c", "hi", None), 200);
        host.settle();
        let after = host.stderr_text();
        let slice = &after[before.min(after.len())..];
        assert!(
            !slice.contains("access "),
            "RESTACT_ACCESS_LOG_INVOCATIONS alone (base switch unset) must log nothing at all; \
             new stderr:\n{slice}"
        );
    }
}

// ─────────────────────────────────────────────────────────────────────────
// ADR-0100 fix round 1 — pins for the review's Blocking/Important/Minor
// findings, per the orchestrator's R1-R7 rulings. Each
// test below is a PROCESS-level pin against the REAL binary, matching this
// file's house convention. Every one of these is expected to be RED at
// d36a1fe for the review's stated reason — see the handoff report for which
// ones actually reproduce red (verified live before this commit) and which
// (if any) already hold at head, per the test-engineer's mandate not to
// force a red where the underlying behaviour is already correct.
// ─────────────────────────────────────────────────────────────────────────

/// `log(i)` that also logs 9 short, individually-countable lines — the T-M1
/// fixture: one oversized `log` call (a `reason=size` drop under a tight byte
/// cap) followed by 9 small ones (each a `reason=rate` drop under a
/// zero-capacity/zero-refill bucket), all inside ONE invocation so both
/// drop kinds are recorded under the SAME (tenant, route) key before the
/// single flush that follows this invocation's completion.
const LOG_SIZE_THEN_RATE: &str =
    r#"function invoke(i){ log("S".repeat(200)); for(var k=0;k<9;k++){ log("r"+k); } return "ok"; }"#;

// ── T-B1 (Blocking B1) — the deployed ROUTE PATTERN, not the caller's ──────
// concrete route, must reach the `[guest … log …]` line, and a newline
// smuggled into the concrete `{id}` segment must never forge a second,
// operator-facing `access …` line. Review probe 1, reproduced live before
// this commit (see report): the raw route splits the one `eprintln!` call
// into two physical stderr lines, and the second IS the guest's forged text,
// verbatim `access method=DELETE path=/v1/victim subject=alice status=204:noisy log info] hi`.

fn adr0100_fix_t_b1_guest_log_names_the_deployed_pattern_and_cannot_forge_an_access_line() {
    let runner = require_js_runner!();
    let host = HostProc::start(&runner, &[]);
    assert_eq!(
        host.deploy_js("ws/{id}:noisy", "action", LOG_PASSTHROUGH, &[], None),
        201,
        "deploy of the wildcard-pattern fixture verb should succeed"
    );
    // The concrete `{id}` segment decodes to a string shaped like a forged
    // `access` audit line (colon-free, per this file's D10.1 rule about
    // `obj.contains(':')` re-routing into the property/`:verb` arm — the
    // forged content below has no literal `:`). No `:` appears anywhere in
    // the forged segment; the RAW `/`s inside it are deliberate too — they
    // are what let `Registry::resolve`'s ancestor walk still match the
    // 2-segment `ws/{id}` pattern using only the first two path segments,
    // exactly as the review's probe 1 demonstrated live.
    let forged = "x%0Aaccess%20method=DELETE%20path=/v1/victim%20subject=alice%20status=204";
    let route = format!("ws/{forged}:noisy");
    assert_eq!(
        host.post_route(&route, "hi", None),
        200,
        "invoking through the forged concrete route should still succeed"
    );
    host.settle();
    let stderr = host.stderr_text();

    // No physical line may ever begin `access ` from a guest-log call alone
    // (RESTACT_ACCESS_LOG is not even set on this host) — that would be a
    // fabricated audit record in the "record of record" line.
    let forged_access_lines: Vec<&str> =
        stderr.lines().filter(|l| l.starts_with("access ")).collect();
    assert!(
        forged_access_lines.is_empty(),
        "a guest must never be able to forge an `access …` line via a newline in the \
         concrete route/id; captured stderr:\n{stderr}"
    );

    // Exactly one line carries this guest verb's log record, and it names
    // the HOST-MINTED DEPLOYED PATTERN (`ws/{id}:noisy`), never the raw
    // concrete route the caller invented.
    let guest_lines: Vec<&str> = stderr.lines().filter(|l| l.starts_with("[guest ")).collect();
    assert_eq!(
        guest_lines.len(),
        1,
        "exactly one stderr line should carry this guest verb's log record; got {}:\n{stderr}",
        guest_lines.len()
    );
    assert!(
        guest_lines[0].contains("ws/{id}:noisy"),
        "the one guest-log line should name the deployed PATTERN `ws/{{id}}:noisy`, not the \
         caller's concrete route; got:\n{}\n(full stderr:\n{stderr})",
        guest_lines[0]
    );
}

// ── T-B2 (Blocking B2) — the drop marker is keyed on the PATTERN, so it is ─
// itself rate-limited across every concrete id a caller can invent, not
// bypassable by minting a fresh object id per request. Review probe 2,
// reproduced live before this commit: 8 distinct ids under ONE deployed
// pattern produced 8 markers, not 1.

fn adr0100_fix_t_b2_marker_is_keyed_on_the_pattern_not_the_concrete_id() {
    let runner = require_js_runner!();
    let host = HostProc::start(&runner, &[("RESTACT_GUEST_LOG_MAX_BYTES", "8")]);
    assert_eq!(
        host.deploy_js("ws2/{id}:noisy", "action", LOG_PASSTHROUGH, &[], None),
        201
    );
    // 8 distinct concrete ids, each individually over the byte cap (one
    // size-drop each) — one anonymous tenant, one deployed pattern.
    for i in 1..=8 {
        let route = format!("ws2/id{i}:noisy");
        assert_eq!(host.post_route(&route, "AAAAAAAAAAAAAAAAAAAA", None), 200);
    }
    host.settle();
    let stderr = host.stderr_text();
    let marker_count = count_occurrences(&stderr, "telemetry: guest log dropped");
    assert_eq!(
        marker_count, 1,
        "the marker is keyed on (tenant, PATTERN), so 8 distinct concrete ids under one \
         deployed pattern must still produce exactly ONE marker; got {marker_count}.\n\
         (full stderr:\n{stderr})"
    );
    assert!(
        stderr.contains("route=ws2/{id}:noisy"),
        "the marker should name the deployed PATTERN `route=ws2/{{id}}:noisy`, never a \
         concrete id; full stderr:\n{stderr}"
    );
}

// ── T-I3 (Important I3) — the byte cap is measured on the ESCAPED form, ────
// never the raw message, so a control-byte-heavy message can be dropped
// whole even though its raw length is well under the cap. This is a genuine
// TEST GAP per the review (no existing test discriminates escaped-vs-raw
// cap measurement — mutating the cap to measure the raw form left all 10
// existing tests green) — but the underlying mechanism at d36a1fe is
// ALREADY correct (verified live before writing this test, see report), so
// this pin is a regression control, not a red one. It stays in the suite
// because the fix round's ADR edit + carry-forward changes (R3) touch this
// same code path and must not silently break it.

fn adr0100_fix_t_i3_byte_cap_is_measured_on_the_escaped_form() {
    let runner = require_js_runner!();
    // The cap covers the WHOLE escaped line (R6), whose prefix here is
    // `[guest i3fix:t log info] ` = 25 bytes. Raw message 30 bytes
    // (all newlines) -> raw line 55; escaped message 120 bytes (`\x0a` per
    // byte) -> escaped line 145. Cap 100 sits between them, so the line is
    // over the cap ONLY when measured on the escaped form.
    let host = HostProc::start(&runner, &[("RESTACT_GUEST_LOG_MAX_BYTES", "100")]);
    assert_eq!(
        host.deploy_js("i3fix:t", "action", LOG_PASSTHROUGH, &[], None),
        201
    );
    let msg = "\n".repeat(30);
    assert_eq!(host.post_route("i3fix:t", &msg, None), 200);
    host.settle();
    let stderr = host.stderr_text();
    assert!(
        !stderr.contains("[guest i3fix:t log"),
        "a line whose ESCAPED form (145 bytes) exceeds the 100-byte cap must be dropped whole, \
         even though its raw form (55 bytes) does not; full stderr:\n{stderr}"
    );
    assert!(
        stderr.contains("telemetry: guest log dropped")
            && stderr.contains("route=i3fix:t")
            && stderr.contains("reason=size"),
        "expected a size drop marker for the over-(escaped-)cap message; full stderr:\n{stderr}"
    );

    // Control: a message whose whole escaped line is under the cap lands
    // (prefix 29 bytes + 50 = 79 < 100).
    let ctrl_host = HostProc::start(&runner, &[("RESTACT_GUEST_LOG_MAX_BYTES", "100")]);
    assert_eq!(
        ctrl_host.deploy_js("i3fixctrl:t", "action", LOG_PASSTHROUGH, &[], None),
        201
    );
    let ctrl_msg = "A".repeat(50);
    assert_eq!(ctrl_host.post_route("i3fixctrl:t", &ctrl_msg, None), 200);
    ctrl_host.settle();
    let ctrl_stderr = ctrl_host.stderr_text();
    assert!(
        ctrl_stderr.contains("[guest i3fixctrl:t log") && ctrl_stderr.contains(&ctrl_msg),
        "a control-free line of 89 bytes under the 100-byte cap must land; full stderr:\n{ctrl_stderr}"
    );
}

// ── T-I4 (Important I4) — D6 pin (iii)'s missing direction: two DIFFERENT ──
// deployed patterns dropping in one window under ONE tenant produce TWO
// markers, each naming its OWN pattern. Live before this commit (see
// report): the marker count is already 2 (concrete ids differ), but each
// marker names the CONCRETE route, not the pattern — so the "each naming
// its own route" half of D6 pin (iii), reread in light of R1's pattern-name
// requirement, does not hold.

fn adr0100_fix_t_i4_two_patterns_one_tenant_produce_two_markers_naming_their_own_pattern() {
    let runner = require_js_runner!();
    let host = HostProc::start(&runner, &[("RESTACT_GUEST_LOG_MAX_BYTES", "8")]);
    assert_eq!(host.deploy_js("iv4a/{id}:t", "action", LOG_PASSTHROUGH, &[], None), 201);
    assert_eq!(host.deploy_js("iv4b/{id}:t", "action", LOG_PASSTHROUGH, &[], None), 201);
    assert_eq!(host.post_route("iv4a/x1:t", "AAAAAAAAAAAAAAAA", None), 200);
    assert_eq!(host.post_route("iv4b/x1:t", "AAAAAAAAAAAAAAAA", None), 200);
    host.settle();
    let stderr = host.stderr_text();
    let marker_count = count_occurrences(&stderr, "telemetry: guest log dropped");
    assert_eq!(
        marker_count, 2,
        "two DIFFERENT deployed patterns dropping under one tenant must produce exactly two \
         markers; got {marker_count}.\n(full stderr:\n{stderr})"
    );
    assert!(
        stderr.contains("route=iv4a/{id}:t"),
        "one marker should name the PATTERN `route=iv4a/{{id}}:t`, not a concrete id; \
         full stderr:\n{stderr}"
    );
    assert!(
        stderr.contains("route=iv4b/{id}:t"),
        "the other marker should name the PATTERN `route=iv4b/{{id}}:t`, not a concrete id; \
         full stderr:\n{stderr}"
    );
}

// ── T-I5 (Important I5) — the D10 scope gap inside the branch it widened: ──
// a `Prefer: respond-async` invocation must still log exactly one `access `
// line (naming the accepted 202 status), matching the identical synchronous
// call. `start_async` returns before `log_invocation_access` runs.

fn adr0100_fix_t_i5_respond_async_invocation_still_logs_one_access_line() {
    let runner = require_js_runner!();
    let host = HostProc::start(
        &runner,
        &[("RESTACT_ACCESS_LOG", "1"), ("RESTACT_ACCESS_LOG_INVOCATIONS", "1")],
    );
    assert_eq!(
        host.deploy_js("i5test:t", "action", LOG_PASSTHROUGH, &[], None),
        201
    );
    let status = host.post_route_headers("i5test:t", "hi", &[("Prefer", "respond-async")], None);
    assert_eq!(status, 202, "a Prefer: respond-async POST should be accepted");
    host.settle();
    let stderr = host.stderr_text();
    let access_lines: Vec<&str> = stderr.lines().filter(|l| l.starts_with("access ")).collect();
    assert_eq!(
        access_lines.len(),
        1,
        "an async-accepted invocation must log exactly ONE `access ` line, same as a \
         synchronous call; got {}:\n{stderr}",
        access_lines.len()
    );
    assert!(
        access_lines.first().is_some_and(|l| l.contains("status=202")),
        "the one access line for an async-accepted invocation should carry the RESPONSE the \
         caller received, status=202; full stderr:\n{stderr}"
    );
}

// An over-long Idempotency-Key is refused 400 before any run, and each refusal still emits exactly
// one `access ` line carrying that 400 (POST arm and accessor arm).
fn an_over_long_idempotency_key_refusal_logs_one_access_line_on_both_arms() {
    let runner = require_js_runner!();
    let host = HostProc::start(
        &runner,
        &[("RESTACT_ACCESS_LOG", "1"), ("RESTACT_ACCESS_LOG_INVOCATIONS", "1")],
    );
    let key256 = "k".repeat(256);
    assert_eq!(host.deploy_js("idemcap:t", "action", LOG_PASSTHROUGH, &[], None), 201);
    assert_eq!(host.deploy_js("idemacc/1:update", "action", LOG_PASSTHROUGH, &[], None), 201);

    // POST arm.
    let before = host.stderr_len();
    let status = host.post_route_headers("idemcap:t", "hi", &[("Idempotency-Key", &key256)], None);
    assert_eq!(status, 400, "an over-long key is refused");
    host.settle();
    let after = host.stderr_text();
    let slice = &after[before.min(after.len())..];
    let lines: Vec<&str> = slice.lines().filter(|l| l.starts_with("access ")).collect();
    assert_eq!(lines.len(), 1, "the POST-arm refusal must log exactly one access line:\n{slice}");
    assert!(lines[0].contains("status=400"), "the line carries the 400: {}", lines[0]);

    // Accessor arm.
    let before = host.stderr_len();
    let url = format!("{}/v1/idemacc/1", host.base);
    let st = status_of(
        http().put(&url).header("Content-Type", "application/json").header("Idempotency-Key", &key256).send(r#"{"v":"1"}"#),
    );
    assert_eq!(st, 400, "an over-long key is refused on the accessor arm");
    host.settle();
    let after = host.stderr_text();
    let slice = &after[before.min(after.len())..];
    let lines: Vec<&str> = slice.lines().filter(|l| l.starts_with("access ")).collect();
    assert_eq!(lines.len(), 1, "the accessor-arm refusal must log exactly one access line:\n{slice}");
    assert!(lines[0].contains("status=400") && lines[0].contains("path=/v1/idemacc/1"), "the line carries the 400: {}", lines[0]);
}

// ── T-M1 (Minor 1) — the conflated reason: a size-drop and several ─────────
// rate-drops recorded under the SAME (tenant, route) key inside one
// invocation must be reported as TWO markers, one per reason, not merged
// into one with the LAST-written reason covering the WHOLE count. Live
// before this commit (see report): one marker, `n=10 reason=rate` (1
// size-drop + 9 rate-drops conflated, and the size drop's own count is
// silently attributed to "rate").

fn adr0100_fix_t_m1_size_and_rate_drops_under_one_key_report_as_two_markers() {
    let runner = require_js_runner!();
    let host = HostProc::start(
        &runner,
        &[
            ("RESTACT_GUEST_LOG_MAX_BYTES", "50"),
            // 0 is not a valid value (R5: warn + default), so the smallest
            // real bucket: one token, refilling at 1/s — far slower than the
            // sub-millisecond loop below.
            ("RESTACT_GUEST_LOG_BURST", "1"),
            ("RESTACT_GUEST_LOG_RATE_PER_SEC", "1"),
            ("RESTACT_GUEST_LOG_CEILING_PER_SEC", "1000"),
        ],
    );
    assert_eq!(
        host.deploy_js("m1test:t", "action", LOG_SIZE_THEN_RATE, &[], None),
        201
    );
    // One invocation: first `log` call is 200 bytes (over the 50-byte cap ->
    // one `reason=size` drop, which spends no bucket token because the cap
    // is checked before the bucket); of the following 9 short calls the
    // first takes the bucket's single token and lands, the other eight ->
    // `reason=rate` drops. All recorded under the SAME (tenant, pattern)
    // before the single flush that follows this invocation's completion.
    assert_eq!(host.post_route("m1test:t", "go", None), 200);
    host.settle();
    let stderr = host.stderr_text();
    let landed = count_occurrences(&stderr, "[guest m1test:t log");
    assert_eq!(landed, 1, "exactly one short line takes the single token; got {landed}.\n{stderr}");
    let marker_count = count_occurrences(&stderr, "telemetry: guest log dropped");
    assert_eq!(
        marker_count, 2,
        "a size-drop and rate-drops under one key must report as TWO markers, one per reason; \
         got {marker_count}.\n(full stderr:\n{stderr})"
    );
    assert!(
        stderr.contains("n=1 reason=size"),
        "expected a `n=1 reason=size` marker for the one oversized log call; full stderr:\n{stderr}"
    );
    assert!(
        stderr.contains("n=8 reason=rate"),
        "expected a `n=8 reason=rate` marker for the eight rate-limited log calls; \
         full stderr:\n{stderr}"
    );
}

// ── T-R5 (Minor 2) — unparseable or zero `RESTACT_GUEST_LOG_*` env values ──
// must `warning:` on stderr naming the variable and fall back to the
// default, matching `quota.rs`'s `parse_window` convention. Live before this
// commit (see report): NEITHER case prints a warning; `=abc` silently falls
// back to 50 (no diagnostic) but `=0` is silently ACCEPTED as a real value
// (burst becomes 0, not the default 50).

fn adr0100_fix_t_r5_unparseable_or_zero_burst_warns_and_falls_back_to_default() {
    let runner = require_js_runner!();

    // "0" is not a valid value for any of the four knobs.
    let host_zero = HostProc::start(&runner, &[("RESTACT_GUEST_LOG_BURST", "0")]);
    assert_eq!(
        host_zero.deploy_js("r5zero:t", "action", LOG_LOOP, &[], None),
        201
    );
    assert_eq!(host_zero.post_route("r5zero:t", "51", None), 200);
    host_zero.settle();
    let stderr_zero = host_zero.stderr_text();
    assert!(
        stderr_zero
            .lines()
            .any(|l| l.starts_with("warning:") && l.contains("RESTACT_GUEST_LOG_BURST")),
        "RESTACT_GUEST_LOG_BURST=0 should warn on stderr, naming the variable; \
         full stderr:\n{stderr_zero}"
    );
    let landed_zero = count_occurrences(&stderr_zero, "[guest r5zero:t log");
    assert_eq!(
        landed_zero, 50,
        "RESTACT_GUEST_LOG_BURST=0 is invalid and must fall back to the default (50), so the \
         51st of 51 logged lines should be dropped; got {landed_zero} landed.\n\
         (full stderr:\n{stderr_zero})"
    );

    // An unparseable value.
    let host_abc = HostProc::start(&runner, &[("RESTACT_GUEST_LOG_BURST", "abc")]);
    assert_eq!(
        host_abc.deploy_js("r5abc:t", "action", LOG_LOOP, &[], None),
        201
    );
    assert_eq!(host_abc.post_route("r5abc:t", "51", None), 200);
    host_abc.settle();
    let stderr_abc = host_abc.stderr_text();
    assert!(
        stderr_abc
            .lines()
            .any(|l| l.starts_with("warning:") && l.contains("RESTACT_GUEST_LOG_BURST")),
        "RESTACT_GUEST_LOG_BURST=abc should warn on stderr, naming the variable; \
         full stderr:\n{stderr_abc}"
    );
    let landed_abc = count_occurrences(&stderr_abc, "[guest r5abc:t log");
    assert_eq!(
        landed_abc, 50,
        "RESTACT_GUEST_LOG_BURST=abc is unparseable and must fall back to the default (50); \
         got {landed_abc} landed.\n(full stderr:\n{stderr_abc})"
    );
}

// ── T-R6 (Minor 6) — the byte cap is measured on the WHOLE escaped line, ───
// the `[guest <route> log <level>] ` prefix included, not just the message —
// the docs row says "per-line cap" and the fix round makes it mean that.
// Live before this commit (see report): a 60-byte message under a 64-byte
// cap LANDS even though the full line (prefix + message) is ~86 bytes.

fn adr0100_fix_t_r6_byte_cap_covers_the_whole_line_prefix_included() {
    let runner = require_js_runner!();
    let host = HostProc::start(&runner, &[("RESTACT_GUEST_LOG_MAX_BYTES", "64")]);
    assert_eq!(
        host.deploy_js("r6test:t", "action", LOG_PASSTHROUGH, &[], None),
        201
    );
    // 60-byte, control-byte-free message: under the 64-byte cap by itself,
    // but `[guest r6test:t log info] ` (the prefix) pushes the
    // WHOLE line past 64 bytes.
    let msg = "A".repeat(60);
    assert_eq!(host.post_route("r6test:t", &msg, None), 200);
    host.settle();
    let stderr = host.stderr_text();
    assert!(
        !stderr.contains("[guest r6test:t log"),
        "a message whose MESSAGE is under the cap but whose FULL LINE (prefix included) \
         exceeds it must be dropped whole; full stderr:\n{stderr}"
    );
    assert!(
        stderr.contains("telemetry: guest log dropped")
            && stderr.contains("route=r6test:t")
            && stderr.contains("reason=size"),
        "expected a size drop marker for the over-(whole-line-)cap message; full stderr:\n{stderr}"
    );

    // Control: the same 60-byte message under a 200-byte cap (line height
    // ~86 bytes) lands, on a fresh host.
    let ctrl_host = HostProc::start(&runner, &[("RESTACT_GUEST_LOG_MAX_BYTES", "200")]);
    assert_eq!(
        ctrl_host.deploy_js("r6ctrl:t", "action", LOG_PASSTHROUGH, &[], None),
        201
    );
    assert_eq!(ctrl_host.post_route("r6ctrl:t", &msg, None), 200);
    ctrl_host.settle();
    let ctrl_stderr = ctrl_host.stderr_text();
    assert!(
        ctrl_stderr.contains("[guest r6ctrl:t log") && ctrl_stderr.contains(&msg),
        "the same message under a 200-byte cap (whole line ~86 bytes) must land; \
         full stderr:\n{ctrl_stderr}"
    );
}

// ── T-B4a (Blocking B4, fix round 2, R8) — "one field is one token": an ────
// object path whose decoded bytes contain a space and `subject=`/`status=`
// text must not let a first-occurrence parser read the ATTACKER's
// `subject=`/`status=` before the host's own real ones. Review B4(a),
// reproduced live at d26982d (unauthenticated, no deploy needed):
//   GET /v1/axx/y2%20subject=root%20status=200%20z  (404, no verb needed)
//   -> access method=GET path=/v1/axx/y2 subject=root status=200 z \
//        subject=anonymous status=404
// A first-occurrence parser reads `subject=root status=204` as the record —
// R8 fixes this by escaping the SPACE (0x20) in `path=`/`subject=`, so the
// path becomes one token and the REAL `subject=anonymous` is the first
// `subject=` token in the line.

fn adr0100_fix_t_b4a_access_line_path_field_with_embedded_kv_pairs_stays_one_token_r8() {
    let runner = require_js_runner!();
    let host = HostProc::start(&runner, &[("RESTACT_ACCESS_LOG", "1")]);
    let status = host.get_url("/v1/axx/y2%20subject=root%20status=200%20z", None);
    assert!(
        status == 404 || status == 200,
        "expected a bare-object GET to resolve (404 absent or 200 present), got {status}"
    );
    host.settle();
    let stderr = host.stderr_text();
    let access_lines: Vec<&str> = stderr.lines().filter(|l| l.starts_with("access ")).collect();
    assert_eq!(
        access_lines.len(),
        1,
        "expected exactly one access line; got {}:\n{stderr}",
        access_lines.len()
    );
    let line = access_lines[0];

    // First-occurrence parsing: split on real spaces (the grammar's own
    // delimiter) and find the first token that starts with `subject=`.
    let tokens: Vec<&str> = line.split(' ').collect();
    let first_subject = tokens
        .iter()
        .find(|t| t.starts_with("subject="))
        .unwrap_or_else(|| panic!("no subject= token found in access line:\n{line}"));
    assert_eq!(
        *first_subject, "subject=anonymous",
        "R8: the FIRST `subject=` token a first-occurrence parser reads must be the host's \
         real one (`subject=anonymous`), never an attacker-embedded `subject=root` hiding \
         inside an unescaped `path=` field; full line:\n{line}"
    );

    assert!(
        line.contains(r"path=/v1/axx/y2\x20subject=root\x20status=200\x20z"),
        "R8: the decoded path's embedded spaces must each escape to `\\x20`, making `path=` \
         ONE token (`path=/v1/axx/y2\\x20subject=root\\x20status=200\\x20z`) instead of \
         splitting into `path=/v1/axx/y2 subject=root status=200 z`; full line:\n{line}"
    );
}

// ── T-B4b (Blocking B4, fix round 2, R8) — same primitive, driven through ──
// the JWT `sub` claim (Principal.subject), which is where round 1's D10.1b
// newline test already established the technique for injecting characters
// no HTTP header can carry raw. A subject of `root status=200` must escape
// to the single token `subject=root\x20status=200`, with the REAL response
// status appearing afterward as its own, final token — never readable as a
// forged `status=200` sitting between the (split) subject and the real
// status.

fn adr0100_fix_t_b4b_jwt_subject_with_embedded_status_stays_one_token_r8() {
    let runner = require_js_runner!();
    let secret = "test-secret-padding-to-32-bytes-or-more";
    let host = HostProc::start(
        &runner,
        &[("RESTACT_ACCESS_LOG", "1"), ("RESTACT_JWT_SECRET", secret)],
    );
    let token = mint_hs256(secret, "root status=200");
    let status = host.get_url("/v1/b4bprobe/1", Some(&token));
    assert!(
        status == 404 || status == 200,
        "unexpected status {status} probing the data plane"
    );
    host.settle();
    let stderr = host.stderr_text();
    let access_lines: Vec<&str> = stderr.lines().filter(|l| l.starts_with("access ")).collect();
    assert_eq!(
        access_lines.len(),
        1,
        "expected exactly one access line; got {}:\n{stderr}",
        access_lines.len()
    );
    let line = access_lines[0];
    let tokens: Vec<&str> = line.split(' ').collect();
    let subject_idx = tokens
        .iter()
        .position(|t| t.starts_with("subject="))
        .unwrap_or_else(|| panic!("no subject= token found in access line:\n{line}"));
    assert_eq!(
        tokens[subject_idx], r"subject=root\x20status=200",
        "R8: the JWT subject `root status=200` must escape to ONE token \
         `subject=root\\x20status=200`, not split into `subject=root` followed by a \
         forged-looking `status=200` token; full line:\n{line}"
    );
    let real_status_token = tokens
        .last()
        .unwrap_or_else(|| panic!("access line has no tokens at all:\n{line}"));
    assert!(
        real_status_token.starts_with("status="),
        "the line's LAST token must be the real status=<code>, following the one-token \
         subject; full line:\n{line}"
    );
    assert_eq!(
        *real_status_token,
        format!("status={status}"),
        "the real trailing status token must report the ACTUAL response status ({status}), \
         not the attacker-embedded `status=200` text; full line:\n{line}"
    );
}

// ── T-B4c (Blocking B4, fix round 2, R8) — a DEPLOYED PATTERN containing ───
// embedded fake `n=`/`reason=` text (deploy validates only the verb name,
// never the object path — review Question 3, `201` measured live) must not
// let the marker's `route=` field forge the very abuse signal D6's marker
// exists to carry. Review B4(b), reproduced live at d26982d:
//   deploy ?verb=inj n=0 reason=none window=99999s/{id}:noisy -> 201
//   POST /v1/inj%20n=0%20reason=none%20window=99999s/x:noisy  -> 200
//   -> telemetry: guest log dropped route=inj n=0 reason=none \
//        window=99999s/{id}:noisy n=1 reason=size window=60s
// A first-occurrence parser reads `n=0 reason=none window=99999s` —
// D6's own abuse signal, blinded by the verb author. R8 also requires the
// SAME escaped pattern on a landed `[guest <pattern> ...]` line.
//
// R12(1): this test pins the route escape with a SPACE-bearing pattern,
// never a control-byte-bearing one — a pattern containing a raw control
// byte (e.g. `\x01`) deploys fine (`201`, deploy validates only the verb
// name) but is not INVOCABLE (the route matcher 404s on it), so there is
// no live path to reach a marker or a guest line carrying a control byte
// in the route field to assert against. The space/`=`-bearing pattern
// above is both deployable and invocable, so it is what pins the escape.

fn adr0100_fix_t_b4c_marker_and_guest_line_route_field_stays_one_token_r8() {
    let runner = require_js_runner!();
    let pattern = "inj n=0 reason=none window=99999s/{id}:noisy";
    let escaped_pattern = r"inj\x20n=0\x20reason=none\x20window=99999s/{id}:noisy";
    // Percent-encoded on the wire (what ureq 2 sent for the literal spaces); ureq 3's `http::Uri`
    // refuses a raw space. The host decodes it back to the spaced pattern above.
    let route = "inj%20n=0%20reason=none%20window=99999s/x:noisy";

    // (a) The drop marker: a tiny byte cap forces one `reason=size` drop.
    let host = HostProc::start(&runner, &[("RESTACT_GUEST_LOG_MAX_BYTES", "8")]);
    assert_eq!(
        host.deploy_js(pattern, "action", LOG_PASSTHROUGH, &[], None),
        201,
        "deploy of a pattern with embedded space/`=` text should still succeed (deploy \
         validates only the verb name, per review Question 3)"
    );
    assert_eq!(host.post_route(route, "AAAAAAAAAAAAAAAAAAAA", None), 200);
    host.settle();
    let stderr = host.stderr_text();
    let marker_lines: Vec<&str> =
        stderr.lines().filter(|l| l.starts_with("telemetry: guest log dropped")).collect();
    assert_eq!(
        marker_lines.len(),
        1,
        "expected exactly one drop marker; got {}:\n{stderr}",
        marker_lines.len()
    );
    assert!(
        marker_lines[0].contains(&format!("route={escaped_pattern} n=1 reason=size")),
        "R8: the marker's `route=` must be the ONE escaped token \
         `route={escaped_pattern}`, immediately followed by the REAL `n=1 reason=size` — \
         not readable as `route=inj n=0 reason=none …` with a forged n/reason before the \
         real fields; full marker line:\n{}",
        marker_lines[0]
    );

    // (b) A landed guest line, on a fresh host with no tiny cap, carries the
    // SAME escaped pattern in its `[guest <pattern> ...]` prefix.
    let landing_host = HostProc::start(&runner, &[]);
    assert_eq!(
        landing_host.deploy_js(pattern, "action", LOG_PASSTHROUGH, &[], None),
        201
    );
    assert_eq!(landing_host.post_route(route, "hi", None), 200);
    landing_host.settle();
    let landing_stderr = landing_host.stderr_text();
    let guest_lines: Vec<&str> =
        landing_stderr.lines().filter(|l| l.starts_with("[guest ")).collect();
    assert_eq!(
        guest_lines.len(),
        1,
        "expected exactly one guest line; got {}:\n{landing_stderr}",
        guest_lines.len()
    );
    assert!(
        guest_lines[0].starts_with(&format!("[guest {escaped_pattern} log")),
        "R8: the guest-log line's `[guest <pattern> ...]` prefix must carry the SAME \
         escaped pattern as the marker; full line:\n{}",
        guest_lines[0]
    );
}

// ── T-B4d (Blocking B4, fix round 2, R8) — a tab must escape too. ──────────
// `escape_for_audit` deliberately passes `\t` through (D10's residual text,
// `host/src/egress.rs`) because tab was judged harmless when the only field
// boundary was a real space; R8 changes the field boundary rule to "escape
// the space too", so a raw tab byte sitting inside `path=` is now ALSO a
// forgery vector for any parser that treats whitespace generically (tab
// included) as a delimiter, and the new shared `escape_field` must not
// inherit `escape_for_audit`'s tab pass-through.

fn adr0100_fix_t_b4d_tab_in_object_path_is_escaped_not_passed_through_r8() {
    let runner = require_js_runner!();
    let host = HostProc::start(&runner, &[("RESTACT_ACCESS_LOG", "1")]);
    let status = host.get_url("/v1/a%09tabbed", None);
    assert!(
        status == 404 || status == 200,
        "expected a bare-object GET to resolve (404 absent or 200 present), got {status}"
    );
    host.settle();
    let stderr = host.stderr_text();
    let access_lines: Vec<&str> = stderr.lines().filter(|l| l.starts_with("access ")).collect();
    assert_eq!(
        access_lines.len(),
        1,
        "expected exactly one access line; got {}:\n{stderr}",
        access_lines.len()
    );
    let line = access_lines[0];
    assert!(
        line.contains(r"path=/v1/a\x09tabbed"),
        "R8: a tab in the object path must be escaped to `\\x09`, forming ONE unsplittable \
         `path=` token; `escape_for_audit`'s deliberate pass-through of `\\t` must not carry \
         into the new shared `escape_field` helper; full line:\n{line}"
    );
    assert!(
        !line.contains("a\tp") && !line.contains("a\ttabbed"),
        "a raw literal tab byte must never survive into the path= token; full line:\n{line}"
    );
}

#[test]
fn adr0100_guestlog_accesslog_batch_01() {
    batch!(
        adr0100_d6_guest_log_escapes_newline_no_forged_notice_line,
        guest_log_escapes_bidi_and_format_characters_in_the_message,
        adr0100_d6_guest_log_over_byte_cap_is_dropped_whole_with_marker,
    );
}

#[test]
fn adr0100_guestlog_accesslog_batch_02() {
    batch!(
        adr0100_d6_guest_log_rate_bucket_caps_burst_and_rate_limits_its_own_marker,
        adr0100_d6_guest_log_process_ceiling_binds_before_the_tenant_bucket,
        adr0100_d6_elevated_verb_drops_charge_the_invoker_not_the_owner,
    );
}

#[test]
fn adr0100_guestlog_accesslog_batch_03() {
    batch!(
        adr0100_d6_guest_log_defaults_are_200_20_50_4096,
        adr0100_d10_access_log_escapes_newline_in_object_path,
        adr0100_d10_access_log_escapes_newline_in_subject,
    );
}

#[test]
fn adr0100_guestlog_accesslog_batch_04() {
    batch!(
        adr0100_d10_eight_sites_still_emit_exactly_one_line_each,
        adr0100_d10_access_log_invocations_switch_gates_the_invocation_branch,
        adr0100_fix_t_b1_guest_log_names_the_deployed_pattern_and_cannot_forge_an_access_line,
    );
}

#[test]
fn adr0100_guestlog_accesslog_batch_05() {
    batch!(
        adr0100_fix_t_b2_marker_is_keyed_on_the_pattern_not_the_concrete_id,
        adr0100_fix_t_i3_byte_cap_is_measured_on_the_escaped_form,
        adr0100_fix_t_i4_two_patterns_one_tenant_produce_two_markers_naming_their_own_pattern,
    );
}

#[test]
fn adr0100_guestlog_accesslog_batch_06() {
    batch!(
        adr0100_fix_t_i5_respond_async_invocation_still_logs_one_access_line,
        an_over_long_idempotency_key_refusal_logs_one_access_line_on_both_arms,
        adr0100_fix_t_m1_size_and_rate_drops_under_one_key_report_as_two_markers,
    );
}

#[test]
fn adr0100_guestlog_accesslog_batch_07() {
    batch!(
        adr0100_fix_t_r5_unparseable_or_zero_burst_warns_and_falls_back_to_default,
        adr0100_fix_t_r6_byte_cap_covers_the_whole_line_prefix_included,
        adr0100_fix_t_b4a_access_line_path_field_with_embedded_kv_pairs_stays_one_token_r8,
    );
}

#[test]
fn adr0100_guestlog_accesslog_batch_08() {
    batch!(
        adr0100_fix_t_b4b_jwt_subject_with_embedded_status_stays_one_token_r8,
        adr0100_fix_t_b4c_marker_and_guest_line_route_field_stays_one_token_r8,
        adr0100_fix_t_b4d_tab_in_object_path_is_escaped_not_passed_through_r8,
    );
}
