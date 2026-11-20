//! ADR-0100 B.6 clusters 3+4 (`host/src/management.rs` + `invoke.rs` +
//! `egress.rs` + `llm.rs`) — the `eprintln!` -> `tracing` conversion pins,
//! per the conversion brief's
//! "Per-cluster pins"/"Conversion rules" and
//! the brief's
//! orchestrator rulings. Written BEFORE the implementer converts any of
//! these seven sites — every RED below is "the behavior doesn't exist yet",
//! never an incidental fixture bug (see the per-test doc comments for what
//! makes each one fail today).
//!
//! ## Sites and verdicts (orchestrator rulings applied to each `{e}`/`{msg}`/`{w}`)
//!
//! | Site | Level | Target | Why |
//! |---|---|---|---|
//! | `management.rs:663` "auto-create object '{obj}' failed: {e}" | WARN | `restact.mgmt` | The deploy itself already succeeded (`Ok(info)` regardless) — only the best-effort auto-create side effect failed. `{obj}` is `registry::concrete_ancestor(route)` of the DEPLOYER's own `POST /v1/modules` route (`management.rs:240`,`:279`) — a caller-chosen concrete object path, not guest-authored code output (no guest code runs on this path, rule 8 holds — traced through `write_object_props_pre`), but exactly the kind of concrete decoded path D4's never-list excludes for ATTRIBUTES once this line is exportable in stage C, so `{obj}` must never become a structured field, only ride inside the message text as it does today (m-3, review B6-c34.md). `{e}` is `exec.object_put`'s own store-layer error, host text. Same "already-succeeded, only durability/side-effect degraded" shape as cluster 1's `events.rs:388`, which the brief pins WARN despite also containing "failed". |
//! | `invoke.rs:590` "{} capped route_reads={} (MAX_TRACKED_READS exceeded; header omitted)" | WARN | `restact.invoke` | A fail-safe: the header is omitted, the client's non-targeted fallback still applies (own doc comment) — degraded, not a failure of the request. Args are a fixed facade constant + a count, never guest/caller text. |
//! | `invoke.rs:629` "{} no_common_ancestor paths={} (header omitted)" | WARN | `restact.invoke` | Same fail-safe/degraded shape and target as `:590` (both are `read_set_headers`'s own omitted-header branches); args are the same constant + a count. |
//! | `egress.rs:1196` `eprintln!("{msg}")`, the `EgressBoot::Fatal` arm | ERROR | `restact.egress` | Causes `std::process::exit(1)` — the boot operation did not happen at all, the textbook "operation did not happen because something broke" (rule 2). `msg` is built entirely from `RESTACT_EGRESS_*` env values the OPERATOR configured at boot — host/operator text, never guest or caller. |
//! | `egress.rs:1201` `eprintln!("{w}")`, the `EgressBoot::On{warnings,..}` arm | WARN | `restact.egress` | A degraded-but-accepted posture (loopback egress acknowledged) — the host still boots and serves; `w` is host-built from the SAME env-derived `loopbacks` list as `:1196`, no guest/caller text. |
//! | `egress.rs:1523` `eprintln!("{}", audit_line(..))`, the `egress-audit:` line | INFO (rule 8) | `restact.guest.audit.egress` | Orchestrator ruling: `connector`, `method` and `path_and_query` are CALLER-supplied bytes on EVERY arm, not only a refusal one (`egress.rs`'s own R4 comment: "`connector` is `req.connector` VERBATIM ... exactly what `validate` was about to reject"; n-3, review B6-c34.md — the guarantee holds regardless, because the whole `restact.guest.` target is excluded). An audit record is neither a failure nor lost work (info). The RECORD's own per-field content is pinned by `egress.rs`'s own `#[cfg(test)] mod tests` (`audit_line_for_prepared`/`a_newline_in_the_connector_cannot_forge_a_second_audit_line`) — this cluster does not duplicate that, but DOES pin the enclosing call's level, target AND its exact message-literal-plus-args text (rule 9; `AuditSitePin::rest`, review B6-c34.md B-1(a)). |
//! | `llm.rs` `audit()`'s `tracing::info!("{}", audit_line(..))`, the `llm-audit:` line | INFO (rule 8) | `restact.guest.audit.llm` | Orchestrator ruling: carries the verb-authored `requested_model` (D4 never-list: a guest-chosen model-name string) and the connector's `budget` path (an owner-written record value). Same "audit record, not a failure" INFO reasoning as the egress-audit line. No process-level/unit content pin existed for this line before this task (only a credential-leak-freedom test, `the_credential_never_appears_in_the_audit_line`) — added one below in `src/llm.rs`'s own test module, mirroring `egress.rs`'s shape test, per the brief ("add one for llm if none exists"). |
//!
//! ## Drive-ability (brief: "Where a line cannot be driven without
//! contortion, say so and pin its format string/shape structurally instead")
//!
//! Two of the seven sites are driven end-to-end against the REAL binary
//! (byte-identical / JSON / filter, below) — `egress.rs:1196`/`:1201`, both
//! pure boot-time env-var decisions with NO fault injection needed (unlike
//! every other site here). The other five are pinned STRUCTURALLY (message
//! text for the three non-audit sites, level+target via `SITE_TABLE`/
//! `AUDIT_SITE_TABLE` for all seven) because driving them independently needs
//! contortion this task's scope does not include:
//! - `management.rs:663`: forcing `exec.object_put` to fail WITHOUT also
//!   failing the PRECEDING `exec.deploy(..)` call (which writes to the same
//!   store) needs a fault-injection point this store's public surface
//!   doesn't expose (unlike cluster 1's `events.rs:388`, whose write is the
//!   ONLY write on that request path, so a blanket chmod isolates it).
//! - `invoke.rs:590`: needs 4096+ (`MAX_TRACKED_READS`, hardcoded, no env
//!   override) distinct tracked reads inside ONE invocation.
//! - `invoke.rs:629`/egress-audit/llm-audit: reachable only through
//!   crate-internal test seams (`ctx.get_at`/native-verb registration for
//!   `:629`; a full mediated-egress or mediated-llm round trip — secrets
//!   mount, governed connector, reachable destination — for the two audit
//!   lines) that this EXTERNAL process-level file has no access to; adding
//!   that harness is out of this task's scope (test-engineer, pins only).
//!
//! The two driven sites conveniently supply BOTH halves of the
//! `RESTACT_LOG=error` filter pair the brief asks for: `:1196` is ERROR (not
//! hidden) and `:1201` is WARN (hidden) — the same fixed env-derived
//! messages, no extra fixture needed for the pair.
//!
//! ## Export-filter pin — history: why it was GREEN before any conversion
//!
//! `export_filter()`'s admission rule is a generic `"restact."`-prefix
//! check (with the `"restact.guest."` sub-prefix excluded) — no PER-TARGET
//! code exists for it to gain here, so a behavioral pin exercising it
//! against the FIVE NEW target STRINGS this cluster mints
//! (`restact.mgmt`/`restact.invoke`/`restact.egress`/
//! `restact.guest.audit.egress`/`restact.guest.audit.llm`) was true BEFORE
//! this cluster's implementer ran — exactly like cluster 1's own
//! `export_filter_admits_the_cluster_1_registrations_and_events_targets`
//! ("with NO filter code change needed for this cluster"). That behavioral
//! pin lives in `src/tests/spans_tests.rs` (`export_filter()` is `pub(crate)`,
//! unreachable from this external test binary). At the time this
//! test-engineer dispatch wrote it — BEFORE the implementer — it
//! DELIBERATELY used bare string literals rather than
//! `crate::telemetry::facade::TARGET_*` constant references: those five
//! constants did not exist yet, and `mod spans_tests` compiles under EVERY
//! `cargo test` invocation (`#[cfg(test)]`, not gated per-file), so a
//! compile-time reference to a missing constant there would have failed to
//! build the WHOLE crate's test target — blocking every other test in the
//! tree (including this file's own), not just this cluster's. The genuinely
//! RED piece lived below, in `b6c34_facade_mints_the_five_new_target_constants`
//! — a source-text check (no compile dependency) that `facade.rs` defines
//! all five constants with the exact expected values.
//!
//! **Current state (3e7de5d, the implementation commit; m-3, review
//! B6-c34.md):** the five constants now exist, and `src/tests/spans_tests.rs`'s
//! two tests (`export_filter_admits_the_cluster_34_mgmt_invoke_egress_targets`,
//! `export_filter_rejects_the_guest_audit_targets_but_admits_their_host_sibling`)
//! were swapped to reference the named `TARGET_*` constants directly,
//! matching cluster 1/2's convention and closing the compile-time coupling
//! this section describes — they are no longer on bare string literals.
//!
//! Run with `cd host && RESTACT_REQUIRE_JS=1 cargo test --test
//! adr0100_b6_c34_mgmt_invoke_egress_llm -- --test-threads=4`.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

#[path = "common/site_pin.rs"]
mod site_pin;

#[path = "common/private_tempdir.rs"]
mod private_tempdir;

use std::io::Read;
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

#[path = "support/bound_port.rs"]
mod bound_port;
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
        .env_remove("RESTACT_EGRESS_ALLOW")
        .env_remove("RESTACT_EGRESS_CONNECTOR_PREFIX")
        .env_remove("RESTACT_EGRESS_ALLOW_LOOPBACK")
        .env_remove("RESTACT_SECRETS_URL")
        .env_remove("RESTACT_SECRETS_MOUNT");
}

struct HostProc {
    child: Child,
    /// M-4 (review B6-c34.md): used by the `RESTACT_LOG=error` absence test
    /// to fetch `/.well-known/restact` as a presence control — an absence
    /// assertion alone would pass vacuously if the host never reached
    /// `EgressBoot::On` at all (e.g. an env var typo landed it on `Absent`
    /// instead).
    base: String,
    log: Arc<Mutex<Vec<u8>>>,
    _data: tempfile::TempDir,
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
            if ureq::get(&format!("{base}/healthz")).call().is_ok() {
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
        Self {
            child,
            base,
            log,
            _data: data,
        }
    }

    /// M-4: `GET /.well-known/restact` and assert `"mediated-egress"` is
    /// advertised — proof the host actually reached `EgressBoot::On` under
    /// whatever env this instance was started with, not merely that it
    /// booted and answered `/healthz`.
    fn assert_mediated_egress_advertised(&self) {
        let disc = ureq::get(&format!("{}/.well-known/restact", self.base))
            .call()
            .unwrap_or_else(|e| panic!("GET /.well-known/restact: {e}"))
            .into_body().read_to_string()
            .expect("discovery body as utf8");
        assert!(
            disc.contains("mediated-egress"),
            "expected discovery to advertise \"mediated-egress\" (proving EgressBoot::On was \
             reached, not e.g. Absent from an env typo); got:\n{disc}"
        );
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

/// Spawn `restactd` and wait for it to EXIT rather than become healthy —
/// `egress.rs:1196`'s `EgressBoot::Fatal` arm prints its message and calls
/// `std::process::exit(1)` before the server ever binds, so there is no
/// `/healthz` to poll. Bounded by `deadline`: a broken interlock would boot
/// and block forever instead of exiting (the same I3 concern
/// `scripts/egress-test.sh`'s own header documents), which this turns into a
/// clear panic instead of a hang.
fn run_to_exit(extra_env: &[(&str, &str)], deadline: Duration) -> (Option<i32>, String) {
    let data = private_tempdir::private_tempdir();
    let bin = env!("CARGO_BIN_EXE_restactd");
    // `:0` is a syntactically valid RESTACT_BIND that is never actually
    // bound on this pre-bind-refusal path (see this function's own doc
    // comment above) — no reserve-and-drop needed (hardening fix round 1, I-4).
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
    let mut stderr_pipe = child.stderr.take().expect("piped stderr");
    let log = Arc::new(Mutex::new(Vec::new()));
    let log2 = log.clone();
    let reader = std::thread::spawn(move || {
        let mut buf = [0u8; 8192];
        loop {
            match stderr_pipe.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => log2.lock().expect("log mutex").extend_from_slice(&buf[..n]),
            }
        }
    });
    let end = Instant::now() + deadline;
    let status = loop {
        if let Some(status) = child.try_wait().expect("try_wait") {
            break status;
        }
        if Instant::now() > end {
            let _ = child.kill();
            let _ = child.wait();
            let _ = reader.join();
            let so_far = String::from_utf8_lossy(&log.lock().expect("log mutex")).into_owned();
            panic!("restactd did not exit within {deadline:?}; stderr so far:\n{so_far}");
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    // M-5 (review B6-c34.md): join the reader thread rather than sleeping a
    // fixed 50ms — the pipe hits EOF (so the thread's `read` loop returns and
    // the thread ends) once the child has exited and nothing else holds the
    // write end, which is true on this pre-bind path; under gate load a fixed
    // sleep can race the reader and truncate the captured stderr, producing a
    // false "expected the byte-identical line" failure.
    reader.join().expect("reader thread panicked");
    let text = String::from_utf8_lossy(&log.lock().expect("log mutex")).into_owned();
    (status.code(), text)
}

/// A minimal, boot-verifiable `file:` secrets mount (ADR-0087 D3) — the same
/// recipe `scripts/egress-test.sh`'s `start_host` uses — needed only so
/// `egress_from_env`'s `mount_in_service` gate passes and the WARNING path
/// (`EgressBoot::On`, not `Fatal`) is what fires for the `:1201` tests.
fn make_secrets_mount() -> (tempfile::TempDir, String) {
    let dir = private_tempdir::private_tempdir();
    let path = dir.path().join("secrets.json");
    std::fs::write(&path, "{}").expect("write secrets.json");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))
            .expect("chmod secrets.json");
    }
    let url = format!("file:{}", path.display());
    (dir, url)
}

// ═════════════════════════════════════════════════════════════════════════
// Pin 1 — byte-identical stderr, GREEN TODAY (today's plain `eprintln!`
// obviously prints this text; the implementer must keep it identical once
// converted to a `tracing` event).
// ═════════════════════════════════════════════════════════════════════════

/// `egress.rs:1196` — `RESTACT_EGRESS_ALLOW` set with no secrets mount in
/// service is the FIRST check `decide_egress_boot` makes (before even
/// looking at `RESTACT_EGRESS_CONNECTOR_PREFIX`), so this needs only one env
/// var. The message is a fixed `.to_string()` (no interpolation), so the
/// byte pin has no runtime-dependent suffix to account for.
#[test]
fn b6c34_egress_fatal_no_secrets_mount_stderr_byte_identical_and_exits_1() {
    let (code, stderr) = run_to_exit(
        &[("RESTACT_EGRESS_ALLOW", "api.example.com:443")],
        Duration::from_secs(15),
    );
    assert_eq!(
        code,
        Some(1),
        "a fatal egress boot config must exit(1); stderr so far:\n{stderr}"
    );
    let expected = "error: RESTACT_EGRESS_ALLOW is set but no secrets mount is in service — a \
                     destination allowlist with nothing to splice is a misconfiguration. \
                         Configure RESTACT_SECRETS_URL + RESTACT_SECRETS_MOUNT, \
                    or unset RESTACT_EGRESS_ALLOW.";
    assert!(
        stderr.lines().any(|l| l == expected),
        "expected the byte-identical line {expected:?}; full stderr:\n{stderr}"
    );
}

/// `egress.rs:1201` — the `RESTACT_EGRESS_ALLOW_LOOPBACK` acknowledgement
/// warning, driven with a working (if inert) secrets mount so the host
/// reaches `EgressBoot::On` instead of an earlier `Fatal`. `127.0.0.1` is
/// classified loopback by `std::net::IpAddr::is_loopback`, and
/// `AllowEntry.host` stores the BARE host (no port), so `loopbacks.join(",
/// ")` renders as exactly `127.0.0.1`.
#[test]
fn b6c34_egress_loopback_warning_stderr_byte_identical() {
    let runner = require_js_runner!();
    let (_secrets_dir, secrets_url) = make_secrets_mount();
    let host = HostProc::start(
        &runner,
        &[
            ("RESTACT_EGRESS_ALLOW", "127.0.0.1:1"),
            ("RESTACT_EGRESS_CONNECTOR_PREFIX", "ws/1/connectors"),
            ("RESTACT_EGRESS_ALLOW_LOOPBACK", "1"),
            ("RESTACT_SECRETS_URL", secrets_url.as_str()),
            ("RESTACT_SECRETS_MOUNT", "ws/{ws}/secrets/{name}"),
        ],
    );
    let expected = "warning: RESTACT_EGRESS_ALLOW_LOOPBACK is set — the host will reach the \
                     loopback destination(s) [127.0.0.1] in plain http, with the blocked-range \
                     exemption covering exactly those addresses. Deterministic \
                     test harnesses only.";
    let stderr = host.stderr_text();
    assert!(
        stderr.lines().any(|l| l == expected),
        "expected the byte-identical line {expected:?}; full stderr:\n{stderr}"
    );
}

// ═════════════════════════════════════════════════════════════════════════
// Pin 2 — RESTACT_LOG_FORMAT=json: RED-WHEN-REGRESSED (a plain `eprintln!`
// is not a `tracing` event, so it neither parses as JSON nor carries
// `target`/`level` today — RED until converted).
// ═════════════════════════════════════════════════════════════════════════

/// Shared assertion, copied from cluster 1's own harness: under
/// `RESTACT_LOG_FORMAT=json`, find the FIRST line whose parsed `message`
/// equals `expected_message` and assert its `target`/`level`.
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

const FATAL_MSG: &str = "error: RESTACT_EGRESS_ALLOW is set but no secrets mount is in service — \
                          a destination allowlist with nothing to splice is a misconfiguration. \
                         Configure RESTACT_SECRETS_URL + RESTACT_SECRETS_MOUNT, \
                         or unset RESTACT_EGRESS_ALLOW.";
const WARN_MSG: &str = "warning: RESTACT_EGRESS_ALLOW_LOOPBACK is set — the host will reach the \
                         loopback destination(s) [127.0.0.1] in plain http, with the \
                         blocked-range exemption covering exactly those addresses. \
                         Deterministic test harnesses only.";

#[test]
fn b6c34_json_format_egress_fatal_is_an_error_event_on_restact_egress() {
    let (code, stderr) = run_to_exit(
        &[
            ("RESTACT_EGRESS_ALLOW", "api.example.com:443"),
            ("RESTACT_LOG_FORMAT", "json"),
        ],
        Duration::from_secs(15),
    );
    assert_eq!(code, Some(1), "stderr so far:\n{stderr}");
    assert_json_line(&stderr, FATAL_MSG, "restact.egress", "ERROR");
}

#[test]
fn b6c34_json_format_egress_loopback_warning_is_a_warn_event_on_restact_egress() {
    let runner = require_js_runner!();
    let (_secrets_dir, secrets_url) = make_secrets_mount();
    let host = HostProc::start(
        &runner,
        &[
            ("RESTACT_EGRESS_ALLOW", "127.0.0.1:1"),
            ("RESTACT_EGRESS_CONNECTOR_PREFIX", "ws/1/connectors"),
            ("RESTACT_EGRESS_ALLOW_LOOPBACK", "1"),
            ("RESTACT_SECRETS_URL", secrets_url.as_str()),
            ("RESTACT_SECRETS_MOUNT", "ws/{ws}/secrets/{name}"),
            ("RESTACT_LOG_FORMAT", "json"),
        ],
    );
    let stderr = host.stderr_text();
    assert_json_line(&stderr, WARN_MSG, "restact.egress", "WARN");
}

// ═════════════════════════════════════════════════════════════════════════
// Pin 3 — RESTACT_LOG=error: RED-WHEN-REGRESSED. The one filter PAIR the
// brief asks for: the WARN line (`:1201`) is hidden, the ERROR line
// (`:1196`) is not — same env-derived messages, no extra fixture needed.
// ═════════════════════════════════════════════════════════════════════════

#[test]
fn b6c34_restact_log_error_hides_the_warn_level_loopback_warning() {
    let runner = require_js_runner!();
    let (_secrets_dir, secrets_url) = make_secrets_mount();
    let host = HostProc::start(
        &runner,
        &[
            ("RESTACT_EGRESS_ALLOW", "127.0.0.1:1"),
            ("RESTACT_EGRESS_CONNECTOR_PREFIX", "ws/1/connectors"),
            ("RESTACT_EGRESS_ALLOW_LOOPBACK", "1"),
            ("RESTACT_SECRETS_URL", secrets_url.as_str()),
            ("RESTACT_SECRETS_MOUNT", "ws/{ws}/secrets/{name}"),
            ("RESTACT_LOG", "error"),
        ],
    );
    let stderr = host.stderr_text();
    assert!(
        !stderr.contains("RESTACT_EGRESS_ALLOW_LOOPBACK is set"),
        "RESTACT_LOG=error must hide the WARN-level loopback-warning line via a live EnvFilter; \
         full stderr:\n{stderr}"
    );
    // M-4 (review B6-c34.md): a presence control on the SAME running
    // instance/config, so this absence assertion cannot pass vacuously
    // (e.g. if the env drifted and the host landed on `EgressBoot::Absent`,
    // which would also print no loopback-warning line, for an unrelated
    // reason).
    host.assert_mediated_egress_advertised();
}

/// Positive control: `RESTACT_LOG=error` must NOT hide the ERROR-level fatal
/// line — proving the filter test above is not vacuously true because
/// `RESTACT_LOG=error` silences everything (or because the host never even
/// reached the code path).
#[test]
fn b6c34_restact_log_error_does_not_hide_the_error_level_egress_fatal_line() {
    let (code, stderr) = run_to_exit(
        &[
            ("RESTACT_EGRESS_ALLOW", "api.example.com:443"),
            ("RESTACT_LOG", "error"),
        ],
        Duration::from_secs(15),
    );
    assert_eq!(code, Some(1), "stderr so far:\n{stderr}");
    assert!(
        stderr.lines().any(|l| l == FATAL_MSG),
        "RESTACT_LOG=error must NOT hide an ERROR-level line; full stderr:\n{stderr}"
    );
}

// ═════════════════════════════════════════════════════════════════════════
// Pin 4 — structural: zero `eprintln!` left in these four files' PRODUCTION
// code (the seven sites the brief names). RED today (every site is still
// `eprintln!`); green once every site converts.
// ═════════════════════════════════════════════════════════════════════════

/// Copied from cluster 1's own harness (each `tests/*.rs` file is an
/// independently compiled binary crate, so this is duplicated rather than
/// shared — matching that file's own convention).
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
fn b6c34_zero_eprintln_remains_in_mgmt_invoke_egress_llm_production_code() {
    let mut offenders = Vec::new();
    for f in [
        "src/management.rs",
        "src/invoke.rs",
        "src/egress.rs",
        "src/llm.rs",
    ] {
        offenders.extend(count_production_eprintln(f));
    }
    assert!(
        offenders.is_empty(),
        "ADR-0100 B.6 clusters 3-4: every `eprintln!` in management.rs/invoke.rs/egress.rs/\
         llm.rs production code must convert to a `tracing` event (brief's conversion rule 7); \
         remaining: {offenders:?}"
    );
}

// ═════════════════════════════════════════════════════════════════════════
// The three non-audit sites NOT independently process-driven above (see the
// module doc comment's drive-ability section for why) — pinned
// structurally: their message text must stay verbatim wherever the
// implementer's `tracing` call ends up (conversion rule 1).
// ═════════════════════════════════════════════════════════════════════════

#[test]
fn b6c34_not_independently_driven_sites_keep_their_message_text() {
    let mgmt = std::fs::read_to_string(
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("src/management.rs"),
    )
    .expect("read management.rs");
    // Review B6-c34.md B-1(b): the WHOLE literal, not a fragment shorter than
    // it — a fragment missing the `warning: `/leading `{} ` opening would
    // still `.contains()` after G3/G4's mutations moved exactly that part.
    assert!(
        mgmt.contains("warning: auto-create object '{obj}' failed: {e}"),
        "management.rs:663's message text must survive the conversion verbatim (forcing \
         `object_put` to fail without also failing the preceding `deploy()` call on the same \
         store needs a fault-injection point this store's public surface doesn't expose; not \
         independently process-driven by this file)"
    );

    let invoke =
        std::fs::read_to_string(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("src/invoke.rs"))
            .expect("read invoke.rs");
    assert!(
        invoke.contains("{} capped route_reads={} (MAX_TRACKED_READS exceeded; header omitted)"),
        "invoke.rs:590's message text must survive the conversion verbatim (needs 4096+ \
         distinct tracked reads inside one invocation, MAX_TRACKED_READS is hardcoded with no \
         env override; not independently process-driven by this file)"
    );
    assert!(
        invoke.contains("{} no_common_ancestor paths={} (header omitted)"),
        "invoke.rs:629's message text must survive the conversion verbatim (reachable only \
         through the crate-internal native-verb/`ctx.get_at` test seam this external \
         process-level file has no access to; not independently process-driven by this file)"
    );
}

// ═════════════════════════════════════════════════════════════════════════
// Rule 9 of the conversion brief: EVERY converted site in this cluster —
// not only the two driven above — gets its LEVEL, TARGET and exact
// trailing ARGS checked structurally, via `site_pin`/`AuditSitePin`. RED
// today: every site is still `eprintln!`, so no enclosing
// `tracing::<level>!(` exists yet for `locate_and_extract`/
// `locate_call_by_anchor` to find.
// ═════════════════════════════════════════════════════════════════════════

const SITE_TABLE: &[site_pin::SitePin] = &[
    site_pin::SitePin {
        file: "src/management.rs",
        // Review B6-c34.md B-1(b): the WHOLE message literal, including the
        // `warning: ` opening — a fragment shorter than the literal (e.g.
        // dropping that opening) would still locate this call and pass every
        // other column, so `"warning: …"` -> `"notice: …"` (G3) would go
        // undetected.
        fragment: "warning: auto-create object '{obj}' failed: {e}{principal_field}",
        level: "warn",
        target: "TARGET_MGMT",
        args: "",
    },
    site_pin::SitePin {
        file: "src/invoke.rs",
        // Review B6-c34.md B-1(b): the WHOLE message literal, including the
        // leading `{} ` — without it, inserting a byte right after `{}`
        // (e.g. `"{} capped …"` -> `"{}: capped …"`, G4) leaves this
        // fragment untouched and the mutation invisible.
        fragment: "{} capped route_reads={} (MAX_TRACKED_READS exceeded; header omitted)",
        level: "warn",
        target: "TARGET_INVOKE",
        args: "crate::telemetry::facade::LOG_READ_SET, raw_paths.len()",
    },
    site_pin::SitePin {
        file: "src/invoke.rs",
        // Same B-1(b) fix as the sibling site immediately above.
        fragment: "{} no_common_ancestor paths={} (header omitted)",
        level: "warn",
        target: "TARGET_INVOKE",
        args: "crate::telemetry::facade::LOG_READ_SET, filtered.len()",
    },
    site_pin::SitePin {
        file: "src/egress.rs",
        fragment: "{msg}",
        level: "error",
        target: "TARGET_EGRESS",
        args: "",
    },
    site_pin::SitePin {
        file: "src/egress.rs",
        fragment: "{w}",
        level: "warn",
        target: "TARGET_EGRESS",
        args: "",
    },
];

#[test]
fn b6c34_every_non_audit_site_has_pinned_level_target_and_args() {
    assert_eq!(
        SITE_TABLE.len(),
        5,
        "the brief names 5 non-audit sites for clusters 3-4"
    );
    let failures = site_pin::check_sites(SITE_TABLE);
    assert!(
        failures.is_empty(),
        "ADR-0100 B.6 rule 9: every converted site's level, target and args must match — \
         mismatches:\n{failures:#?}"
    );
}

/// ADR-0100 D4's never-list: the two audit lines' targets —
/// `restact.guest.audit.egress`/`restact.guest.audit.llm` — carry
/// caller/guest-authored text (a caller's raw `connector` string; a verb's
/// chosen `requested_model`) and so must live under the `restact.guest.`
/// prefix `export_filter()` excludes wholesale. Level INFO per the
/// orchestrator ruling ("an audit record is neither a failure nor lost
/// work"). The audit RECORD's own per-field content (that `secrets=` names
/// the reference path, that the credential never appears, …) is pinned
/// elsewhere by a dedicated unit test — but review B6-c34.md B-1(a) found
/// that level+target alone let FOUR mutations through the whole suite
/// undetected (wrapping the line in `Debug` quotes; splicing in a
/// structured field ahead of the message literal, which would carry raw
/// caller bytes into a JSON `fields.*` attribute D4's never-list forbids),
/// so `rest` below pins the enclosing call's message literal AND argument
/// list exactly, the same way `SITE_TABLE`'s `args`/fields check does for a
/// message-anchored site.
const AUDIT_SITE_TABLE: &[site_pin::AuditSitePin] = &[
    site_pin::AuditSitePin {
        file: "src/egress.rs",
        anchor: "audit_line(connector, principal, req, secret_refs, destination, outcome)",
        level: "info",
        target: "restact.guest.audit.egress",
        rest: "\"{}\", audit_line(connector, principal, req, secret_refs, destination, outcome)",
    },
    site_pin::AuditSitePin {
        file: "src/llm.rs",
        anchor: "audit_line(connector, principal, billed, requested_model, reservation, outcome)",
        level: "info",
        target: "restact.guest.audit.llm",
        rest: "\"{}\", audit_line(connector, principal, billed, requested_model, reservation, outcome)",
    },
];

#[test]
fn b6c34_audit_sites_are_info_level_on_their_guest_audit_targets() {
    assert_eq!(
        AUDIT_SITE_TABLE.len(),
        2,
        "the brief names 2 audit sites for cluster 4"
    );
    let failures = site_pin::check_audit_sites(AUDIT_SITE_TABLE);
    assert!(
        failures.is_empty(),
        "ADR-0100 B.6 rule 8/9: both audit sites' level, target, message literal and args must \
         match — mismatches:\n{failures:#?}"
    );
}

// ═════════════════════════════════════════════════════════════════════════
// Export-filter pin, part 1 (RED today; see the module doc comment's
// "Export-filter pin" section for why the BEHAVIORAL half lives in
// `src/tests/spans_tests.rs` instead, using string literals rather than these
// constant names, and why that split is deliberate).
// ═════════════════════════════════════════════════════════════════════════

#[test]
fn b6c34_facade_mints_the_five_new_target_constants() {
    let facade = std::fs::read_to_string(
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("src/telemetry/facade.rs"),
    )
    .expect("read src/telemetry/facade.rs");
    let expected = [
        ("TARGET_MGMT", "restact.mgmt"),
        ("TARGET_INVOKE", "restact.invoke"),
        ("TARGET_EGRESS", "restact.egress"),
        ("TARGET_GUEST_AUDIT_EGRESS", "restact.guest.audit.egress"),
        ("TARGET_GUEST_AUDIT_LLM", "restact.guest.audit.llm"),
    ];
    let mut missing = Vec::new();
    for (name, value) in expected {
        let needle = format!("pub(crate) const {name}: &str = \"{value}\";");
        if !facade.contains(&needle) {
            missing.push(needle);
        }
    }
    assert!(
        missing.is_empty(),
        "ADR-0100 B.6 clusters 3-4: src/telemetry/facade.rs must mint every one of these \
         `pub(crate) const` target definitions (site_pin's SITE_TABLE/AUDIT_SITE_TABLE above \
         resolve target names against exactly this file); missing:\n{missing:#?}"
    );
}
