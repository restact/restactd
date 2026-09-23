//! ADR-0100 B.6 cluster 5 (`host/src/wasm_exec.rs` + `host/src/guest_log.rs`)
//! — the `eprintln!` -> `tracing` conversion pins, per
//! `.superpowers/sdd/observability-2026-09/brief-B6-conversion.md`'s
//! "Per-cluster pins"/"Conversion rules" and
//! `.superpowers/sdd/observability-2026-09/brief-B6-c5-pins.md`'s
//! orchestrator rulings. Written BEFORE the implementer converts any of
//! these seventeen sites (fifteen in `wasm_exec.rs`, two in
//! `guest_log.rs`) — every RED below is "the behavior doesn't exist yet",
//! never an incidental fixture bug: `locate_and_extract`/`locate_call_by_
//! anchor` (`common/site_pin.rs`) panic with "no `tracing::<level>!(` call
//! precedes fragment …" for every site today, because every one of them is
//! still a plain `eprintln!` — that panic IS the expected RED.
//!
//! ## Sites and verdicts (orchestrator rulings applied to each `{e}`/`{key}`/`{name}`/`{route}`)
//!
//! `TARGET_WASM` (new, `restact.wasm`) is this cluster's "one target per
//! file cluster" default (conversion rule 3) for every site whose
//! interpolated values are host/store-layer text or a concrete
//! object/storage-key PATH — the brief's own worked example: "Paths are not
//! guest-authored text." `TARGET_GUEST_WASM` (new, `restact.guest.wasm`,
//! rule 8) is used ONLY where an interpolated `{e}` can carry a GUEST
//! MESSAGE (a hook verb's own thrown/trapped text via `InvokeError`).
//! `TARGET_GUEST` (already minted, D6) is the guest line itself.
//! `TARGET_TELEMETRY` (new, `restact.telemetry`) is the drop marker's own
//! target — ruled a HOST target, not a guest one (see the marker row below).
//!
//! | Site | Level | Target | Why |
//! |---|---|---|---|
//! | `wasm_exec.rs:436` `"[hook {object_path}:{hook}] not fired: max hook depth {MAX_HOOK_DEPTH} reached"` | WARN | `TARGET_WASM` | The triggering write already succeeded (fired from `on_object_write`/`on_object_delete` AFTER the data write); only the best-effort lifecycle hook's side effect is skipped — lost work, not a failure of the request (rule 2). `object_path` is a concrete object path (not guest-authored text, brief's own example), `hook` is one of the fixed `onCreate`/`onChange`/`onDelete` kind strings, `MAX_HOOK_DEPTH` is a compile-time constant — nothing here is guest- or caller-authored free text. |
//! | `wasm_exec.rs:445` `"[hook {object_path}:{hook}] not fired: registrant '{owner}' over quota"` | WARN | `TARGET_WASM` | Same "hook not fired, triggering write already succeeded" shape as `:436`. `owner` is the verb's registered `$owner` principal label (an identifier the DEPLOYER chose at deploy time, same category as `management.rs:663`'s `{obj}` in review B6-c34.md's m-3 — a caller-chosen identifier, never guest CODE output), not guest-authored text. |
//! | `wasm_exec.rs:479` `"[hook {route}] not fired: {e}"` | WARN | `TARGET_GUEST_WASM` | Same "hook not fired" shape, but `e` is `run_tree`'s own result — literally the brief's own worked example ("`e` may be an `InvokeError` carrying a guest message"): a hook trap/authorization failure can surface the HOOK VERB'S OWN thrown/trapped text (own doc comment: "a hook trap / quota / authorization failure is logged … and swallowed"). `route` is `{object_path}:{hook}`, not guest text on its own, but the whole message-literal's `TARGET_GUEST_WASM` is decided by whether ANY interpolated value can carry guest bytes (rule 8), and `{e}` can. |
//! | `wasm_exec.rs:699-701` `"warning: object-data persist skipped for '{key}' (reload failed: {e})"` (the `merge` closure) | WARN | `TARGET_WASM` | Explicit "warning:" text; own doc comment: "logged (stderr; worker-stdout is sacred) rather than silently dropped" — a best-effort commit's reload step failed, lost work not request failure. `key` is a storage key built from an object/def path (not guest text); `e` is `ctx.store.get_attrs`'s own STORE-LAYER I/O error (host text, e.g. filesystem/Postgres), never guest-thrown. |
//! | `wasm_exec.rs:716` `"warning: object-data persist failed for '{key}': {e}"` (same `merge` closure, the `put_attrs` arm) | WARN | `TARGET_WASM` | Same shape as `:699`, the write half instead of the reload half; `e` is `ctx.store.put_attrs`'s own store-layer error, host text. |
//! | `wasm_exec.rs:741-744` `"warning: dropped bound object.set create of '{}' (governed-tree admission denied: {e})"` | WARN | `TARGET_WASM` | "Drop the whole write if denied (best-effort commit)" (own doc comment) — lost work. `e` is `check_creation_gate`'s own `InvokeError::Forbidden`/`NotFound`, built ENTIRELY from a fixed host message template (`data.rs:2059-2081`) with an interpolated object path / principal label — a host template, never guest CODE output (same "caller-chosen identifier inside a host template" category as `management.rs:663`'s `{obj}`, m-3). `d.object_path` is a path. |
//! | `wasm_exec.rs:760-763` `"warning: dropped a racing write to final property '{name}' on '{}' (already set)"` | WARN | `TARGET_WASM` | A racing write to an already-set `final` property is silently dropped by design ("do NOT overwrite it", own doc comment) — lost work, not a failure. No `{e}` at all; `name` is a property NAME (an identifier the write targets, structurally the same category as a path segment — not free-form guest-chosen prose) and `d.object_path` is a path. |
//! | `wasm_exec.rs:785-788` `"warning: dropped a racing undeclared write to '{name}' on '{}' (object became write-protected mid-invocation)"` | WARN | `TARGET_WASM` | Same "racing write dropped by design" shape as `:760`; same `name`/`d.object_path` categories. |
//! | `wasm_exec.rs:802` `"warning: object-data persist failed for '{}': {e}"` (the bound-instance write path) | WARN | `TARGET_WASM` | Same "best-effort persist failed, logged not silently dropped" shape as `:716`; `e` is the same store-layer `put_attrs` error class, host text; `d.object_path` is a path. |
//! | `wasm_exec.rs:808-811` `"warning: object-data persist skipped for '{}' (reload failed: {e})"` (the bound-instance reload-failure arm) | WARN | `TARGET_WASM` | Same "reload failed, best-effort skip" shape as `:699`; `e` is the same store-layer `get_attrs` error class, host text; `d.object_path` is a path. |
//! | `wasm_exec.rs:904-907` `"warning: atomic-invocation commit DISCARDED (reload of '{}' failed: {e})"` | WARN | `TARGET_WASM` | Called only after the triggering invocation already succeeded from the caller's point of view (`persist_atomic`'s own doc: "called only on a successful invocation") — the WHOLE buffered write set is discarded silently, which is lost work, not a visible request failure. `p.key` is a storage key (path-shaped); `e` is the same store-layer `get_attrs` error class, host text. |
//! | `wasm_exec.rs:946-949` `"warning: atomic-invocation commit DISCARDED ('{}' became inadmissible under the lock: {e})"` | WARN | `TARGET_WASM` | Same "commit discarded, lost work" shape as `:904`. `e` chains `check_creation_gate` and `check_object_write` (`data.rs:2238`), both fixed host message templates (`InvokeError::Forbidden`/`PropertyFinal` built from format strings with an interpolated property name / principal label) — host text, never guest CODE output. `p.key` is a path. |
//! | `wasm_exec.rs:960-963` `"warning: atomic-invocation commit DISCARDED ('{}' over the size caps: {e})"` | WARN | `TARGET_WASM` | Same "commit discarded" shape; `e` is `data::check_object_size`'s own host-templated size-limit error. `p.key` is a path. |
//! | `wasm_exec.rs:998` `"warning: atomic-invocation persist failed: {e}"` (Phase B's `put_attrs_batch` failure) | WARN | `TARGET_WASM` | Same "commit discarded, lost work" shape; `e` is the store's own batch-write error, host text. |
//! | `wasm_exec.rs:1098` `eprintln!("{line}")`, the GUEST LINE | INFO | `TARGET_GUEST` (already minted, reused per the brief) | ADR-0100 D6's own exclusion target: an audit-style record of a guest's own `host.log` call, neither a failure nor lost work (rule 2's "everything else"); `line` is `[guest {escaped_route} log {level:?}] {escaped_message}`, ALREADY escaped by the caller (`escape_for_audit`/`escape_field`) before this call, so the byte-identical rule (rule 1) holds trivially — this call only ever adds `target:`/`level`, never touches the message text. |
//! | `guest_log.rs:360-363` `emit_marker`, `"telemetry: guest log dropped route={} n={count} reason={reason} window={MARKER_WINDOW_SECS}s"` (THE drop marker) | WARN (orchestrator ruling: lost work) | `TARGET_TELEMETRY` (new, `restact.telemetry`) | Ruled a HOST target, not `restact.guest.*`: `route` is the HOST-MINTED DEPLOYED ROUTE PATTERN (never the caller's concrete route — `wasm_exec.rs`'s own extensive doc comment at `:1066-1090`: "is ALSO escaped and, more importantly, is the HOST-MINTED DEPLOYED PATTERN … never the caller-supplied concrete route", reinforced by `guest_log.rs:27-30`'s own module doc), escaped defensively but not because it is guest-authored TEXT — the same "caller-chosen identifier inside a host-built line" category the brief's own precedent (`management.rs:663`'s `{obj}`, m-3) already accepted on a host target; `count` and `reason` (`"rate"`/`"size"`, a closed enum) are host-computed; `window` is a compile-time constant. Matches the ruling's own phrasing exactly: "If it carries only host-computed counts or route, use `restact.telemetry` or an existing host target." |
//! | `guest_log.rs:382-384` `parse_u64_warn`, `"warning: {key}='{raw}' must be a positive whole number; using default {default}"` | WARN | `TARGET_WASM` | A misconfigured `RESTACT_GUEST_LOG_*` knob silently falls back to its default — degraded, not a failure (own doc comment: "only a SET-but-unusable value … warns"). `key` is one of the four fixed env-var names; `raw` is the OPERATOR-supplied env value (own doc comment: "the raw value is operator-controlled, not caller-controlled"), escaped defensively but not guest text; `default` is a constant. Grouped on the SAME `TARGET_WASM` as the rest of the cluster's ordinary diagnostics rather than a bespoke target — this line is not "the drop marker" (it carries no `telemetry:` text and is not keyed on `(tenant, route, reason)`), it is an ordinary boot-time config diagnostic that happens to live in the same file. |
//!
//! ## Drive-ability
//!
//! Three sites are driven end-to-end against the REAL binary, all as PURE,
//! deterministic boot/invocation decisions needing no fault injection:
//! - the GUEST LINE (`:1098`) — GREEN TODAY (the escaping this pin's byte
//!   identity depends on already exists; only `target:`/`level` are new);
//! - the DROP MARKER (`guest_log.rs:360`) — GREEN TODAY, driven past its
//!   byte cap with a single oversized message so the marker's `n=`/`reason=`
//!   fields are DETERMINISTIC (`n=1 reason=size`), avoiding review
//!   B6-c34.md's R2-B1(b) masking trap entirely (this grammar carries no
//!   `ts=`/timestamp field to mask in the first place);
//! - `guest_log.rs:382`'s env-var warning — the "at least one host
//!   `warning:` site that is drivable" pin brief item 2 asks for; a pure env
//!   var decision at boot, exactly like `egress.rs:1196`/`:1201` in cluster
//!   3-4's own file, needing no JS runner at all.
//!
//! The other fourteen sites are pinned STRUCTURALLY (message text +
//! level/target/args via `SITE_TABLE`) because driving them independently
//! needs fault injection or multi-object races this task's scope does not
//! include (store I/O failures via `chmod`-style tricks that would also
//! break the PRECEDING write on the same store, exactly the
//! `management.rs:663` precedent from review B6-c34.md; racing/concurrent
//! writes; `MAX_HOOK_DEPTH`-deep hook chains; quota exhaustion) — test-
//! engineer, pins only, per this cluster's own brief.
//!
//! Review B6-c34.md's B-1/B-2/R2-B1 lessons are applied FROM THE START here
//! (not discovered by a review round): `SITE_TABLE` pins the WHOLE message
//! literal (never a fragment shorter than it — `site_pin::locate_and_extract`
//! already enforces the R2-B1(a) edge assertion) plus the exact trailing
//! `args`, and both process-level byte pins below use FULL LINE equality
//! (never `.contains()`), reusing no digit-masking at all because both
//! fixtures are constructed to be fully deterministic.
//!
//! Run with `cd host && umask 022 && RESTACT_REQUIRE_JS=1 cargo test --test
//! adr0100_b6_c5_wasm_guest -- --test-threads=4`.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

#[path = "common/site_pin.rs"]
mod site_pin;

use std::io::Read;
use std::net::TcpListener;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

// ── JS verb fixtures ────────────────────────────────────────────────────────

/// `log(i)` — whatever the caller sends as the action body becomes the
/// guest-log message, unmodified. Identical to the sibling suites'
/// `LOG_PASSTHROUGH`.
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

/// Every ADR-0100/guest-log knob this file exercises, explicitly unset on
/// the baseline `Command` so one test's env never leaks into another's
/// expectations by inheritance from the shell (same rationale as every
/// sibling suite's `strip_telemetry_env`).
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
        .env_remove("RESTACT_GUEST_LOG_CEILING_PER_SEC")
        .env_remove("RESTACT_GUEST_LOG_RATE_PER_SEC")
        .env_remove("RESTACT_GUEST_LOG_BURST")
        .env_remove("RESTACT_GUEST_LOG_MAX_BYTES");
}

// ── Harness: spawn the real restact-host binary, capture its stderr ────────

struct HostProc {
    child: Child,
    base: String,
    log: Arc<Mutex<Vec<u8>>>,
    _data: tempfile::TempDir,
}

impl HostProc {
    /// Start the real `restact-host` binary with a fresh data dir on its own
    /// ephemeral port, and wait for `/healthz` — mirrors
    /// `adr0100_telemetry_boot.rs`'s `HostProc::start`, including the
    /// `Option<&PathBuf>` runner (every site this file drives independently
    /// is a pure boot/config/byte-cap decision — none of them need the
    /// js-runner artifact to boot the host itself; only `deploy_js`/
    /// `post_route` below need it, gated by `require_js_runner!` at each
    /// call site).
    fn start(runner: Option<&PathBuf>, extra_env: &[(&str, &str)]) -> Self {
        let data = tempfile::tempdir().expect("tempdir");
        let port = free_port();
        let bin = env!("CARGO_BIN_EXE_restact-host");
        let mut cmd = Command::new(bin);
        cmd.env("RESTACT_BIND", format!("127.0.0.1:{port}"))
            .env("RESTACT_DATA_DIR", data.path())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped());
        strip_telemetry_env(&mut cmd);
        if let Some(r) = runner {
            cmd.env("RESTACT_JS_RUNNER_WASM", r);
        }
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
        Self { child, base, log, _data: data }
    }

    fn stderr_text(&self) -> String {
        String::from_utf8_lossy(&self.log.lock().expect("log mutex")).into_owned()
    }

    fn stderr_len(&self) -> usize {
        self.log.lock().expect("log mutex").len()
    }

    /// Poll until the captured buffer stops growing, instead of guessing a
    /// fixed sleep (identical rationale to every sibling suite's `settle`).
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

    /// Like `post_route`, but also returns the response BODY — used as a
    /// "presence control on the same config" (review B6-c34.md m-4's
    /// pattern): `LOG_PASSTHROUGH`'s only statement before `return "ok"` is
    /// the `log()` call, so a 200 body of exactly `"ok"` is live proof the
    /// invocation actually reached `HostState::log`, not merely that the
    /// HTTP layer answered.
    fn post_route_body(&self, route: &str, body: &str) -> (u16, String) {
        let url = format!("{}/v1/{route}", self.base);
        match ureq::post(&url).send_string(body) {
            Ok(resp) => {
                let status = resp.status();
                let text = resp.into_string().unwrap_or_default();
                (status, text)
            }
            Err(ureq::Error::Status(code, resp)) => {
                (code, resp.into_string().unwrap_or_default())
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

fn count_occurrences(haystack: &str, needle: &str) -> usize {
    haystack.matches(needle).count()
}

// ═════════════════════════════════════════════════════════════════════════
// Pin 1 — byte-identical stderr, GREEN TODAY, FULL-LINE equality (never
// `.contains()` — review B6-c34.md B-2's own lesson applied from the start).
// ═════════════════════════════════════════════════════════════════════════

/// The guest line (`wasm_exec.rs:1098`), driven with a control byte to prove
/// the escaping this byte-identical pin depends on still holds through the
/// conversion. `LogLevel::Info`'s `{:?}` form is `"LogLevel::Info"` (D6
/// fixture convention, matching `adr0100_guestlog_accesslog.rs`'s own
/// evidence).
#[test]
fn b6c5_guest_line_byte_identical_with_control_byte_escaped() {
    let runner = require_js_runner!();
    let host = HostProc::start(Some(&runner), &[]);
    assert_eq!(
        host.deploy_js("c5gline:t1", "action", LOG_PASSTHROUGH),
        201,
        "deploy of the passthrough fixture verb should succeed"
    );
    // A literal newline plus text shaped like a forged marker — proves the
    // escaping this byte pin depends on (0x0A -> the literal text `\x0a`) is
    // unaffected by the conversion, not merely that SOME line appears.
    let msg = "x\nctrl";
    assert_eq!(host.post_route("c5gline:t1", msg), 200);
    host.settle();
    let stderr = host.stderr_text();

    let expected = "[guest c5gline:t1 log LogLevel::Info] x\\x0actrl";
    let guest_lines: Vec<&str> = stderr.lines().filter(|l| l.starts_with("[guest ")).collect();
    assert_eq!(
        guest_lines.len(),
        1,
        "exactly one stderr line should carry this guest verb's log record; got {}:\n{stderr}",
        guest_lines.len()
    );
    assert_eq!(
        guest_lines[0], expected,
        "the guest line must be BYTE-IDENTICAL (full-line equality, not `.contains()` — \
         review B6-c34.md B-2's lesson), including the escaped control byte; full stderr:\n{stderr}"
    );
}

/// The drop marker (`guest_log.rs:360`, `emit_marker`), driven with a SINGLE
/// oversized message so `n=`/`reason=` are fully deterministic (`n=1
/// reason=size`) — this grammar carries no `ts=`/timestamp field at all
/// (`MARKER_WINDOW_SECS` is a fixed constant, not wall-clock-derived), so
/// the byte pin needs NO digit masking whatsoever, sidestepping review
/// B6-c34.md's R2-B1(b) masking trap by construction rather than by a
/// careful mask.
#[test]
fn b6c5_drop_marker_byte_identical_single_size_drop() {
    let runner = require_js_runner!();
    let host = HostProc::start(Some(&runner), &[("RESTACT_GUEST_LOG_MAX_BYTES", "64")]);
    assert_eq!(host.deploy_js("c5gmarker:t2", "action", LOG_PASSTHROUGH), 201);
    let msg = "A".repeat(100); // > 64 bytes, no control bytes (escaping is a no-op here)
    assert_eq!(host.post_route("c5gmarker:t2", &msg), 200);
    host.settle();
    let stderr = host.stderr_text();

    let expected = "telemetry: guest log dropped route=c5gmarker:t2 n=1 reason=size window=60s";
    let marker_lines: Vec<&str> = stderr
        .lines()
        .filter(|l| l.starts_with("telemetry: guest log dropped"))
        .collect();
    assert_eq!(
        marker_lines.len(),
        1,
        "exactly one drop marker should be printed for a single over-cap message; got {}:\n{stderr}",
        marker_lines.len()
    );
    assert_eq!(
        marker_lines[0], expected,
        "the drop marker must be BYTE-IDENTICAL (full-line equality); full stderr:\n{stderr}"
    );
}

/// Pin brief item 2's "at least one host `warning:` site that is drivable"
/// (`guest_log.rs:382`, `parse_u64_warn`) — a pure boot-time env-var
/// decision, exactly like cluster 3-4's own `egress.rs:1196`/`:1201`, no JS
/// runner needed at all.
#[test]
fn b6c5_env_parse_warning_stderr_byte_identical_at_boot() {
    let host = HostProc::start(None, &[("RESTACT_GUEST_LOG_MAX_BYTES", "notanumber")]);
    let stderr = host.stderr_text();
    let expected =
        "warning: RESTACT_GUEST_LOG_MAX_BYTES='notanumber' must be a positive whole number; \
         using default 4096";
    assert!(
        stderr.lines().any(|l| l == expected),
        "expected the byte-identical line {expected:?}; full stderr:\n{stderr}"
    );
}

// ═════════════════════════════════════════════════════════════════════════
// Pin 2 — RESTACT_LOG_FORMAT=json: RED-WHEN-REGRESSED (a plain `eprintln!`
// is not a `tracing` event, so it neither parses as JSON nor carries
// `target`/`level` today).
// ═════════════════════════════════════════════════════════════════════════

/// Shared assertion, copied from the c34 suite's own harness: under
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
        if line.starts_with("telemetry: off") || line.starts_with("warning: could not bootstrap demo") {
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
fn b6c5_json_format_guest_line_is_an_info_event_on_restact_guest() {
    let runner = require_js_runner!();
    let host = HostProc::start(Some(&runner), &[("RESTACT_LOG_FORMAT", "json")]);
    assert_eq!(host.deploy_js("c5gjson:t3", "action", LOG_PASSTHROUGH), 201);
    assert_eq!(host.post_route("c5gjson:t3", "hi"), 200);
    host.settle();
    let stderr = host.stderr_text();
    assert_json_line(
        &stderr,
        "[guest c5gjson:t3 log LogLevel::Info] hi",
        "restact.guest",
        "INFO",
    );
}

#[test]
fn b6c5_json_format_drop_marker_is_a_warn_event_on_restact_telemetry() {
    let runner = require_js_runner!();
    let host = HostProc::start(
        Some(&runner),
        &[
            ("RESTACT_GUEST_LOG_MAX_BYTES", "64"),
            ("RESTACT_LOG_FORMAT", "json"),
        ],
    );
    assert_eq!(host.deploy_js("c5mjson:t4", "action", LOG_PASSTHROUGH), 201);
    let msg = "A".repeat(100);
    assert_eq!(host.post_route("c5mjson:t4", &msg), 200);
    host.settle();
    let stderr = host.stderr_text();
    assert_json_line(
        &stderr,
        "telemetry: guest log dropped route=c5mjson:t4 n=1 reason=size window=60s",
        "restact.telemetry",
        "WARN",
    );
}

// ═════════════════════════════════════════════════════════════════════════
// Pin 3 — filter: default RESTACT_LOG prints both; RESTACT_LOG=error hides
// the INFO guest line (and, incidentally, the WARN env-parse line), each
// absence assertion paired with a presence control on the SAME config
// (review B6-c34.md m-4's pattern — this cluster has no ERROR-level site to
// use as the brief's own suggested control, so the control here is the
// invocation's own response body).
// ═════════════════════════════════════════════════════════════════════════

#[test]
fn b6c5_default_filter_prints_both_the_guest_line_and_the_drop_marker() {
    let runner = require_js_runner!();
    let host = HostProc::start(Some(&runner), &[("RESTACT_GUEST_LOG_MAX_BYTES", "64")]);
    assert_eq!(host.deploy_js("c5default:t5", "action", LOG_PASSTHROUGH), 201);
    let msg = "A".repeat(100);
    assert_eq!(host.post_route("c5default:t5", &msg), 200);
    host.settle();
    let stderr = host.stderr_text();
    assert!(
        count_occurrences(&stderr, "telemetry: guest log dropped route=c5default:t5") == 1,
        "with RESTACT_LOG unset, the drop marker must still print; full stderr:\n{stderr}"
    );
    // A second, UNDER-cap message on a fresh verb so the guest line itself
    // (not just the marker) is proven printed under the default filter too.
    assert_eq!(host.deploy_js("c5default:t5b", "action", LOG_PASSTHROUGH), 201);
    assert_eq!(host.post_route("c5default:t5b", "hi"), 200);
    host.settle();
    let stderr2 = host.stderr_text();
    assert!(
        stderr2.contains("[guest c5default:t5b log LogLevel::Info] hi"),
        "with RESTACT_LOG unset, the guest line must still print; full stderr:\n{stderr2}"
    );
}

#[test]
fn b6c5_restact_log_error_hides_the_info_guest_line() {
    let runner = require_js_runner!();
    let host = HostProc::start(Some(&runner), &[("RESTACT_LOG", "error")]);
    assert_eq!(host.deploy_js("c5filter:t6", "action", LOG_PASSTHROUGH), 201);
    let (status, body) = host.post_route_body("c5filter:t6", "hi");
    host.settle();
    let stderr = host.stderr_text();
    assert!(
        !stderr.contains("[guest c5filter:t6 log"),
        "RESTACT_LOG=error must hide the INFO-level guest line via a live EnvFilter; \
         full stderr:\n{stderr}"
    );
    // Presence control (review B6-c34.md m-4's pattern, no ERROR-level site
    // exists in this cluster to use instead): the invocation's own response
    // proves `HostState::log` (and therefore the guest-line call site) was
    // genuinely reached under this exact config, not that the request never
    // got there for an unrelated reason.
    assert_eq!(status, 200, "the invocation itself must still succeed; body: {body:?}");
    assert_eq!(
        body, "ok",
        "LOG_PASSTHROUGH's response proves `log()` (and therefore the guest-line call site) ran"
    );
}

#[test]
fn b6c5_restact_log_error_hides_the_warn_env_parse_line() {
    let host = HostProc::start(
        None,
        &[
            ("RESTACT_GUEST_LOG_MAX_BYTES", "notanumber"),
            ("RESTACT_LOG", "error"),
        ],
    );
    let stderr = host.stderr_text();
    assert!(
        !stderr.contains("RESTACT_GUEST_LOG_MAX_BYTES='notanumber'"),
        "RESTACT_LOG=error must hide the WARN-level env-parse line via a live EnvFilter; \
         full stderr:\n{stderr}"
    );
    // Presence control: the host still boots healthy with the (defaulted)
    // limiter functioning normally, proving this is a live filter decision
    // and not a boot failure that happens to also produce no output.
    let runner = require_js_runner!();
    let host2 = HostProc::start(
        Some(&runner),
        &[
            ("RESTACT_GUEST_LOG_MAX_BYTES", "notanumber"),
            ("RESTACT_LOG", "error"),
        ],
    );
    assert_eq!(host2.deploy_js("c5envctrl:t7", "action", LOG_PASSTHROUGH), 201);
    let (status, body) = host2.post_route_body("c5envctrl:t7", "hi");
    assert_eq!(status, 200, "body: {body:?}");
    assert_eq!(body, "ok");
}

// ═════════════════════════════════════════════════════════════════════════
// Pin 4 — structural: zero `eprintln!` left in these two files' PRODUCTION
// code — excludes the `#[cfg(test)] mod tests { … }` block AND any line
// that is itself a COMMENT merely mentioning the word `eprintln!` (e.g.
// `guest_log.rs:142`'s doc comment "… `eprintln!` — this module never
// prints a guest line itself)"), per the brief's own instruction
// ("Re-inventory … and exclude `#[cfg(test)]` code and comments").
// ═════════════════════════════════════════════════════════════════════════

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
        // A line that is ITSELF a comment (doc or ordinary) merely
        // mentioning the literal text `eprintln!` is not production code
        // that still needs converting.
        if line.trim_start().starts_with("//") {
            continue;
        }
        if line.contains("eprintln!") {
            offenders.push(format!("{rel}:{}: {}", lineno + 1, line.trim()));
        }
    }
    offenders
}

#[test]
fn b6c5_zero_eprintln_remains_in_wasm_exec_and_guest_log_production_code() {
    let mut offenders = Vec::new();
    for f in ["src/wasm_exec.rs", "src/guest_log.rs"] {
        offenders.extend(count_production_eprintln(f));
    }
    assert!(
        offenders.is_empty(),
        "ADR-0100 B.6 cluster 5: every `eprintln!` in wasm_exec.rs/guest_log.rs production code \
         must convert to a `tracing` event (brief's conversion rule 7); remaining: {offenders:?}"
    );
}

// ═════════════════════════════════════════════════════════════════════════
// Rule 9 (brief-B6-conversion.md): EVERY converted site gets its LEVEL,
// TARGET and exact trailing ARGS checked structurally, via `site_pin`. RED
// today: every site is still `eprintln!`, so no enclosing
// `tracing::<level>!(` exists yet for `locate_and_extract` to find.
// ═════════════════════════════════════════════════════════════════════════

const SITE_TABLE: &[site_pin::SitePin] = &[
    site_pin::SitePin {
        file: "src/wasm_exec.rs",
        fragment: "[hook {object_path}:{hook}] not fired: max hook depth {MAX_HOOK_DEPTH} reached",
        level: "warn",
        target: "TARGET_WASM",
        args: "",
    },
    site_pin::SitePin {
        file: "src/wasm_exec.rs",
        fragment: "[hook {object_path}:{hook}] not fired: registrant '{owner}' over quota",
        level: "warn",
        target: "TARGET_WASM",
        args: "",
    },
    site_pin::SitePin {
        file: "src/wasm_exec.rs",
        // Rule 8: `e` may be an `InvokeError` carrying a guest message (the
        // brief's own worked example) — this site's target differs from its
        // two `[hook …] not fired` siblings immediately above.
        fragment: "[hook {route}] not fired: {e}",
        level: "warn",
        target: "TARGET_GUEST_WASM",
        args: "",
    },
    site_pin::SitePin {
        file: "src/wasm_exec.rs",
        fragment: "warning: object-data persist skipped for '{key}' (reload failed: {e})",
        level: "warn",
        target: "TARGET_WASM",
        args: "",
    },
    site_pin::SitePin {
        file: "src/wasm_exec.rs",
        fragment: "warning: object-data persist failed for '{key}': {e}",
        level: "warn",
        target: "TARGET_WASM",
        args: "",
    },
    site_pin::SitePin {
        file: "src/wasm_exec.rs",
        fragment: "warning: dropped bound object.set create of '{}' (governed-tree admission denied: {e})",
        level: "warn",
        target: "TARGET_WASM",
        args: "d.object_path",
    },
    site_pin::SitePin {
        file: "src/wasm_exec.rs",
        fragment: "warning: dropped a racing write to final property '{name}' on '{}' (already set)",
        level: "warn",
        target: "TARGET_WASM",
        args: "d.object_path",
    },
    site_pin::SitePin {
        file: "src/wasm_exec.rs",
        fragment: "warning: dropped a racing undeclared write to '{name}' on '{}' (object became write-protected mid-invocation)",
        level: "warn",
        target: "TARGET_WASM",
        args: "d.object_path",
    },
    site_pin::SitePin {
        file: "src/wasm_exec.rs",
        fragment: "warning: object-data persist failed for '{}': {e}",
        level: "warn",
        target: "TARGET_WASM",
        args: "d.object_path",
    },
    site_pin::SitePin {
        file: "src/wasm_exec.rs",
        fragment: "warning: object-data persist skipped for '{}' (reload failed: {e})",
        level: "warn",
        target: "TARGET_WASM",
        args: "d.object_path",
    },
    site_pin::SitePin {
        file: "src/wasm_exec.rs",
        fragment: "warning: atomic-invocation commit DISCARDED (reload of '{}' failed: {e})",
        level: "warn",
        target: "TARGET_WASM",
        args: "p.key",
    },
    site_pin::SitePin {
        file: "src/wasm_exec.rs",
        fragment: "warning: atomic-invocation commit DISCARDED ('{}' became inadmissible under the lock: {e})",
        level: "warn",
        target: "TARGET_WASM",
        args: "p.key",
    },
    site_pin::SitePin {
        file: "src/wasm_exec.rs",
        fragment: "warning: atomic-invocation commit DISCARDED ('{}' over the size caps: {e})",
        level: "warn",
        target: "TARGET_WASM",
        args: "p.key",
    },
    site_pin::SitePin {
        file: "src/wasm_exec.rs",
        fragment: "warning: atomic-invocation persist failed: {e}",
        level: "warn",
        target: "TARGET_WASM",
        args: "",
    },
    site_pin::SitePin {
        file: "src/wasm_exec.rs",
        // The guest line: message is the already-escaped `line` verbatim
        // (D6, rule 5/8's exclusion target) — this call adds only
        // `target:`/`level`, never touches the text (byte-identical rule 1
        // holds trivially here).
        fragment: "{line}",
        level: "info",
        target: "TARGET_GUEST",
        args: "",
    },
    site_pin::SitePin {
        file: "src/guest_log.rs",
        // The drop marker — ruled a HOST target (see the module doc's
        // verdict table): `route` rides as the sole trailing arg, escaped.
        fragment: "telemetry: guest log dropped route={} n={count} reason={reason} window={MARKER_WINDOW_SECS}s",
        level: "warn",
        target: "TARGET_TELEMETRY",
        args: "crate::egress::escape_field(route)",
    },
    site_pin::SitePin {
        file: "src/guest_log.rs",
        fragment: "warning: {key}='{raw}' must be a positive whole number; using default {default}",
        level: "warn",
        target: "TARGET_WASM",
        args: "",
    },
];

#[test]
fn b6c5_every_site_has_pinned_level_target_and_args() {
    assert_eq!(
        SITE_TABLE.len(),
        17,
        "the brief names 17 sites for cluster 5 (15 in wasm_exec.rs, 2 in guest_log.rs)"
    );
    let failures = site_pin::check_sites(SITE_TABLE);
    assert!(
        failures.is_empty(),
        "ADR-0100 B.6 rule 9: every converted site's level, target and args must match — \
         mismatches:\n{failures:#?}"
    );
}

// ═════════════════════════════════════════════════════════════════════════
// Facade constants — RED today (source-text check, no compile dependency;
// see `src/spans_tests.rs`'s cluster-5 additions for why the BEHAVIORAL
// export-filter half uses bare string literals instead, matching cluster
// 3-4's own convention/history note).
// ═════════════════════════════════════════════════════════════════════════

#[test]
fn b6c5_facade_mints_the_new_target_constants() {
    let facade = std::fs::read_to_string(
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("src/telemetry/facade.rs"),
    )
    .expect("read src/telemetry/facade.rs");
    let expected = [
        ("TARGET_WASM", "restact.wasm"),
        ("TARGET_GUEST_WASM", "restact.guest.wasm"),
        ("TARGET_TELEMETRY", "restact.telemetry"),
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
        "ADR-0100 B.6 cluster 5: src/telemetry/facade.rs must mint every one of these \
         `pub(crate) const` target definitions (SITE_TABLE above resolves target names against \
         exactly this file); missing:\n{missing:#?}"
    );
}

// ═════════════════════════════════════════════════════════════════════════
// Pin 5 — worker stdout is sacred (rule 6/7): the guest line runs inside
// the worker child under `RESTACT_ISOLATION=process` (the worker inherits
// the parent's stderr fd — `adr0100_telemetry_boot.rs`'s own T2 pin already
// establishes this sharing for the `telemetry:` boot line), and must NEVER
// leak onto the PARENT's own stdout, which normal server operation never
// writes application content to at all.
// ═════════════════════════════════════════════════════════════════════════

struct PipedHostProc {
    child: Child,
    base: String,
    stdout_buf: Arc<Mutex<Vec<u8>>>,
    stderr_buf: Arc<Mutex<Vec<u8>>>,
    _data: tempfile::TempDir,
}

impl PipedHostProc {
    fn start(runner: &PathBuf, extra_env: &[(&str, &str)]) -> Self {
        let data = tempfile::tempdir().expect("tempdir");
        let port = free_port();
        let bin = env!("CARGO_BIN_EXE_restact-host");
        let mut cmd = Command::new(bin);
        cmd.env("RESTACT_BIND", format!("127.0.0.1:{port}"))
            .env("RESTACT_DATA_DIR", data.path())
            .env("RESTACT_JS_RUNNER_WASM", runner)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        strip_telemetry_env(&mut cmd);
        for (k, v) in extra_env {
            cmd.env(k, v);
        }
        let mut child = cmd.spawn().expect("spawn restact-host");
        let stdout = child.stdout.take().expect("piped stdout");
        let stderr = child.stderr.take().expect("piped stderr");
        let stdout_buf = Arc::new(Mutex::new(Vec::new()));
        let stderr_buf = Arc::new(Mutex::new(Vec::new()));
        for (mut pipe, buf) in [
            (Box::new(stdout) as Box<dyn Read + Send>, stdout_buf.clone()),
            (Box::new(stderr) as Box<dyn Read + Send>, stderr_buf.clone()),
        ] {
            std::thread::spawn(move || {
                let mut b = [0u8; 8192];
                loop {
                    match pipe.read(&mut b) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => buf.lock().expect("log mutex").extend_from_slice(&b[..n]),
                    }
                }
            });
        }
        let base = format!("http://127.0.0.1:{port}");
        let deadline = Instant::now() + Duration::from_secs(45);
        loop {
            if ureq::get(&format!("{base}/healthz")).call().is_ok() {
                break;
            }
            if Instant::now() > deadline {
                let so_far = String::from_utf8_lossy(&stderr_buf.lock().expect("log mutex")).into_owned();
                panic!("restact-host did not become healthy in time; stderr so far:\n{so_far}");
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        Self { child, base, stdout_buf, stderr_buf, _data: data }
    }

    fn stdout_text(&self) -> String {
        String::from_utf8_lossy(&self.stdout_buf.lock().expect("log mutex")).into_owned()
    }

    fn stderr_text(&self) -> String {
        String::from_utf8_lossy(&self.stderr_buf.lock().expect("log mutex")).into_owned()
    }

    fn settle(&self) {
        let mut last = self.stderr_buf.lock().expect("log mutex").len();
        let mut stable = 0;
        let deadline = Instant::now() + Duration::from_secs(5);
        while stable < 3 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(40));
            let now = self.stderr_buf.lock().expect("log mutex").len();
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

    fn post_route_body(&self, route: &str, body: &str) -> (u16, String) {
        let url = format!("{}/v1/{route}", self.base);
        match ureq::post(&url).send_string(body) {
            Ok(resp) => {
                let status = resp.status();
                let text = resp.into_string().unwrap_or_default();
                (status, text)
            }
            Err(ureq::Error::Status(code, resp)) => {
                (code, resp.into_string().unwrap_or_default())
            }
            Err(e) => panic!("request failed to even get a status: {e}"),
        }
    }
}

impl Drop for PipedHostProc {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[test]
fn b6c5_guest_line_under_process_isolation_never_reaches_parent_stdout() {
    let runner = require_js_runner!();
    let host = PipedHostProc::start(&runner, &[("RESTACT_ISOLATION", "process")]);
    assert_eq!(
        host.deploy_js("c5worker:t8", "action", LOG_PASSTHROUGH),
        201,
        "deploy of the passthrough fixture verb should succeed"
    );
    let msg = "worker-isolated guest message";
    let (status, body) = host.post_route_body("c5worker:t8", msg);
    assert_eq!(
        status, 200,
        "invoking the verb (which spawns a RESTACT_ISOLATION=process worker child) should succeed"
    );
    assert_eq!(body, "ok", "the invocation's response must be intact, not corrupted");
    host.settle();

    let stdout = host.stdout_text();
    assert!(
        !stdout.contains(msg) && !stdout.contains("[guest "),
        "worker stdout is sacred (rule 6): no guest bytes may EVER reach the parent's own \
         stdout, under process isolation or otherwise; captured stdout:\n{stdout:?}"
    );

    let stderr = host.stderr_text();
    let expected = format!("[guest c5worker:t8 log LogLevel::Info] {msg}");
    let guest_lines: Vec<&str> = stderr.lines().filter(|l| l.starts_with("[guest ")).collect();
    assert_eq!(
        guest_lines.len(),
        1,
        "the parent's stderr must carry the guest line exactly once (the worker inherits the \
         parent's stderr fd — adr0100_telemetry_boot.rs's own T2 pin establishes this sharing); \
         got {}:\n{stderr}",
        guest_lines.len()
    );
    assert_eq!(
        guest_lines[0], expected,
        "byte-identical even under process isolation; full stderr:\n{stderr}"
    );
}
