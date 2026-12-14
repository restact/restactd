//! ADR-0100 B.6 cluster 5 (`host/src/wasm_exec.rs` + `host/src/guest_log.rs`)
//! — the `eprintln!` -> `tracing` conversion pins, per
//! the conversion brief's
//! "Per-cluster pins"/"Conversion rules" and
//! the brief's
//! orchestrator rulings, as CORRECTED by fix round 1
//! (Blocking
//! B-1, orchestrator ruling option (a)): ten sites whose interpolated
//! value can carry a byte the CALLER or GUEST chose at runtime — a
//! concrete object path from a composed frame's own `compose()`/`setAt()`
//! argument, or an undeclared property name a guest passed to `obj.set` —
//! moved from `TARGET_WASM` to `TARGET_GUEST_WASM`, proven live by
//! the live probe from review B6-c5 and pinned below as
//! `b6c5_governed_creation_denial_guest_chosen_path_is_refused_at_the_call_and_logs_nothing`.
//! The conversion itself (byte identity, levels, zero remaining
//! `eprintln!`) is no longer RED — 0ca8676 already converted all
//! seventeen sites; this fix round only reclassifies ten of their
//! targets and adds the presence/leak controls B-1's review found
//! missing (m-1, m-2).
//!
//! ## Sites and verdicts (orchestrator rulings applied to each `{e}`/`{key}`/`{name}`/`{route}`)
//!
//! `TARGET_WASM` (`restact.wasm`) is this cluster's "one target per file
//! cluster" default (conversion rule 3) for a site whose interpolated
//! values are host/store-layer text ONLY — never a byte a caller or guest
//! chose at runtime. `TARGET_GUEST_WASM` (`restact.guest.wasm`, rule 8) is
//! used wherever ANY interpolated value can carry a caller- or
//! guest-chosen concrete object path (`d.object_path`/`p.key`, whose
//! guest-composed form is proven live — a caller-chosen path is NOT "host
//! text" either, contra this table's original wording), an undeclared
//! property `name` a guest passed to `obj.set` (an arbitrary string, not a
//! path segment), or a hook verb's own thrown/trapped text via
//! `InvokeError`. `TARGET_GUEST` (already minted, D6) is the guest line
//! itself. `TARGET_TELEMETRY` (`restact.telemetry`) is the drop marker's
//! own target — ruled a HOST target, not a guest one (see the marker row
//! below).
//!
//! | Site | Level | Target | Why |
//! |---|---|---|---|
//! | `wasm_exec.rs:436` `"[hook {object_path}:{hook}] not fired: max hook depth {MAX_HOOK_DEPTH} reached"` | WARN | `TARGET_GUEST_WASM` | Fix round 1 (B-1): the triggering write already succeeded — only the best-effort lifecycle hook's side effect is skipped (lost work, not a request failure, rule 2) — but `object_path` is guest-chosen on a composed frame (whatever the parent verb passed to `compose()` under a declared `*:<verb>` edge, review B6-c5.md's live probe), not merely a caller-chosen path; `hook` is one of the fixed `onCreate`/`onChange`/`onDelete` kind strings, `MAX_HOOK_DEPTH` is a compile-time constant. |
//! | `wasm_exec.rs:448` `"[hook {object_path}:{hook}] not fired: registrant '{owner}' over quota"` | WARN | `TARGET_GUEST_WASM` | Fix round 1 (B-1): same "hook not fired, triggering write already succeeded" shape as `:436`, and the same guest-chosen `object_path`. `owner` is the verb's registered `$owner` — the deployer's own principal label (subject), not an identifier the deployer "chose". |
//! | `wasm_exec.rs:485` `"[hook {route}] not fired: {e}"` | WARN | `TARGET_GUEST_WASM` | Same "hook not fired" shape, but `e` is `run_tree`'s own result — literally the brief's own worked example ("`e` may be an `InvokeError` carrying a guest message"): a hook trap/authorization failure can surface the HOOK VERB'S OWN thrown/trapped text (own doc comment: "a hook trap / quota / authorization failure is logged … and swallowed"). `route` is `{object_path}:{hook}`, not guest text on its own, but the whole message-literal's `TARGET_GUEST_WASM` is decided by whether ANY interpolated value can carry guest bytes (rule 8), and `{e}` can. |
//! | `wasm_exec.rs:708-710` `"warning: object-data persist skipped for '{key}' (reload failed: {e})"` (the `merge` closure) | WARN | `TARGET_WASM` | Explicit "warning:" text; own doc comment: "logged (stderr; worker-stdout is sacred) rather than silently dropped" — a best-effort commit's reload step failed, lost work not request failure. `key` is a storage key built from an object/def path — the `@shared/<def_path>` form only, a DEPLOYER-authored def path, never a caller- or guest-chosen instance path (unlike `d.object_path`/`p.key` below); `e` is `ctx.store.get_attrs`'s own STORE-LAYER I/O error (host text, e.g. filesystem/Postgres), never guest-thrown. |
//! | `wasm_exec.rs:726` `"warning: object-data persist failed for '{key}': {e}"` (same `merge` closure, the `put_attrs` arm) | WARN | `TARGET_WASM` | Same shape as `:708`, the write half instead of the reload half; `key` is the same `@shared/<def_path>` deployer-authored key; `e` is `ctx.store.put_attrs`'s own store-layer error, host text. |
//! | `wasm_exec.rs:754-757` `"warning: dropped bound object.set create of '{}' (governed-tree admission denied: {e})"` | WARN | `TARGET_GUEST_WASM` | Fix round 1 (B-1), PROVEN LIVE (pinned below as the JSON governed-creation test): `d.object_path` is the bound instance's own object path — on a composed frame, guest-chosen via `compose()` — and `{e}` (`check_creation_gate`'s `InvokeError::Forbidden`) interpolates that SAME `object_path` a second time. "Drop the whole write if denied" (own doc comment) is still true — this is lost work, not a request failure — but the bytes it discards are guest-authored, not a host template's own text. |
//! | `wasm_exec.rs:774-777` `"warning: dropped a racing write to final property '{name}' on '{}' (already set)"` | WARN | `TARGET_GUEST_WASM` | Fix round 1 (B-1): a racing write to an already-set `final` property is silently dropped by design ("do NOT overwrite it", own doc comment) — lost work, not a failure. No `{e}`, but `name` is a DECLARED property (this branch only runs when `resolve_property` returns `Some` with `final_`), so it is deployer-authored; `d.object_path` is guest-chosen on a composed frame, same as `:754`. |
//! | `wasm_exec.rs:800-803` `"warning: dropped a racing undeclared write to '{name}' on '{}' (object became write-protected mid-invocation)"` | WARN | `TARGET_GUEST_WASM` | Fix round 1 (B-1): same "racing write dropped by design" shape as `:774`, but `name` here is UNDECLARED — an ARBITRARY string a guest passed to `obj.set(name, …)` (`wasm_exec/props.rs`/`data.rs` refuse only `$`-prefixed names and secrets-mount members; no charset or length check), never a path segment; `d.object_path` is guest-chosen, same as `:754`. |
//! | `wasm_exec.rs:818-822` `"warning: object-data persist failed for '{}': {e}"` (the bound-instance write path) | WARN | `TARGET_GUEST_WASM` | Fix round 1 (B-1): same "best-effort persist failed, logged not silently dropped" shape as `:726`, but `d.object_path` here is the bound INSTANCE path, guest-chosen on a composed frame (unlike `:726`'s deployer-authored `@shared/<def_path>` key); `e` is the same store-layer `put_attrs` error class, host text. |
//! | `wasm_exec.rs:828-832` `"warning: object-data persist skipped for '{}' (reload failed: {e})"` (the bound-instance reload-failure arm) | WARN | `TARGET_GUEST_WASM` | Fix round 1 (B-1): same "reload failed, best-effort skip" shape as `:708`, but `d.object_path` is the guest-chosen instance path, same as `:818`; `e` is the same store-layer `get_attrs` error class, host text. |
//! | `wasm_exec.rs:925-929` `"warning: atomic-invocation commit DISCARDED (reload of '{}' failed: {e})"` | WARN | `TARGET_GUEST_WASM` | Fix round 1 (B-1): called only after the triggering invocation already succeeded (`persist_atomic`'s own doc: "called only on a successful invocation") — the WHOLE buffered write set is discarded silently, lost work not a visible request failure — but `p.key` can be a FOREIGN `obj.setAt(path, …)` target, the guest's own string argument (`buffer_foreign_set`), not only the bound instance's own path; `e` is the same store-layer `get_attrs` error class, host text. |
//! | `wasm_exec.rs:968-972` `"warning: atomic-invocation commit DISCARDED ('{}' became inadmissible under the lock: {e})"` | WARN | `TARGET_GUEST_WASM` | Fix round 1 (B-1): same "commit discarded, lost work" shape as `:925`, and same guest-chosen `p.key`. `e` chains `check_creation_gate` and `check_object_write` (`data.rs:2238`); `check_object_write`'s own `PropertyFinal`/`Forbidden` text interpolates `{name}` — the GUEST's own foreign `setAt` property name (`may not write property '{name}'`), not a fixed host template alone. |
//! | `wasm_exec.rs:983-987` `"warning: atomic-invocation commit DISCARDED ('{}' over the size caps: {e})"` | WARN | `TARGET_GUEST_WASM` | Fix round 1 (B-1): same "commit discarded" shape and same guest-chosen `p.key` as `:925`/`:968`; `e` is `data::check_object_size`'s own host-templated size-limit error (counts only, no guest text), but the whole message's target is decided by `p.key` (rule 8: ANY interpolated value can carry guest bytes). |
//! | `wasm_exec.rs:1022-1025` `"warning: atomic-invocation persist failed: {e}"` (Phase B's `put_attrs_batch` failure) | WARN | `TARGET_WASM` | Same "commit discarded, lost work" shape as the DISCARDED sites above, but this one interpolates ONLY `e` — the store's own batch-write error, host text — never `p.key` or any guest-chosen value, so it stays on the host target. |
//! | `wasm_exec.rs:1126` `eprintln!("{line}")`, the GUEST LINE | INFO | `TARGET_GUEST` (already minted, reused per the brief) | ADR-0100 D6's own exclusion target: an audit-style record of a guest's own `host.log` call, neither a failure nor lost work (rule 2's "everything else"); `line` is `[guest {escaped_route} log {level:?}] {escaped_message}`, ALREADY escaped by the caller (`escape_for_audit`/`escape_field`) before this call, so the byte-identical rule (rule 1) holds trivially — this call only ever adds `target:`/`level`, never touches the message text. |
//! | `guest_log.rs:366-370` `emit_marker`, `"telemetry: guest log dropped route={} n={count} reason={reason} window={MARKER_WINDOW_SECS}s"` (THE drop marker) | WARN (orchestrator ruling: lost work) | `TARGET_TELEMETRY` (`restact.telemetry`) | Ruled a HOST target, not `restact.guest.*`: `route` is the HOST-MINTED DEPLOYED ROUTE PATTERN (never the caller's concrete route — `wasm_exec.rs`'s own extensive doc comment: "is ALSO escaped and, more importantly, is the HOST-MINTED DEPLOYED PATTERN … never the caller-supplied concrete route", reinforced by `guest_log.rs`'s own module doc), escaped defensively but not because it is guest-authored TEXT; `count` and `reason` (`"rate"`/`"size"`, a closed enum) are host-computed; `window` is a compile-time constant. Matches the ruling's own phrasing exactly: "If it carries only host-computed counts or route, use `restact.telemetry` or an existing host target." |
//! | `guest_log.rs:387-390` `parse_u64_warn`, `"warning: {key}='{raw}' must be a positive whole number; using default {default}"` | WARN | `TARGET_WASM` | A misconfigured `RESTACT_GUEST_LOG_*` knob silently falls back to its default — degraded, not a failure (own doc comment: "only a SET-but-unusable value … warns"). `key` is one of the four fixed env-var names; `raw` is the OPERATOR-supplied env value (own doc comment: "the raw value is operator-controlled, not caller-controlled"), escaped defensively but not guest text; `default` is a constant. |
//!
//! ## Drive-ability
//!
//! Four sites are driven end-to-end against the REAL binary — no fault
//! injection or multi-object race needed for any of them, contra this
//! section's original overclaim that the fourteen structurally-pinned
//! sites uniformly need one:
//! - the GUEST LINE (`:1126`) — GREEN, the escaping this pin's byte
//!   identity depends on already exists; only `target:`/`level` are new;
//! - the DROP MARKER (`guest_log.rs:366`) — GREEN, driven past its byte
//!   cap with a single oversized message so the marker's `n=`/`reason=`
//!   fields are DETERMINISTIC (`n=1 reason=size`), avoiding review
//!   B6-c34.md's R2-B1(b) masking trap entirely (this grammar carries no
//!   `ts=`/timestamp field to mask in the first place);
//! - `guest_log.rs:389`'s env-var warning — the "at least one host
//!   `warning:` site that is drivable" pin brief item 2 asks for; a pure env
//!   var decision at boot, exactly like `egress.rs:1196`/`:1201` in cluster
//!   3-4's own file, needing no JS runner at all;
//! - `:754` — fix round 1 adds
//!   `b6c5_governed_creation_denial_guest_chosen_path_is_refused_at_the_call_and_logs_nothing`,
//!   needing only `RESTACT_GOVERNED_CREATION=1` plus a composing relay verb
//!   (review B6-c5's live-probe recipe) — no fault injection.
//!
//! The other thirteen sites are pinned STRUCTURALLY (message text +
//! level/target/args via `SITE_TABLE`) — driving every one of them
//! independently would still need fault injection or a race (store I/O
//! failures via `chmod`-style tricks that would also break the PRECEDING
//! write on the same store, exactly the `management.rs:663` precedent from
//! review B6-c34.md; concurrent writes for the two racing-write sites), but
//! two of them are cheaper than that description implies and are named here
//! rather than left to look uniformly expensive: `:485` needs only a
//! throwing `onChange` hook plus one PUT (a single-object, non-racing
//! setup), and `:448` needs only `RESTACT_QUOTA_CALLS` set low enough to
//! trip on the hook's own registrant. Neither is driven in this file —
//! recorded here as a scope note, not a claim that they are undrivable.
//!
//! Review B6-c34.md's B-1/B-2/R2-B1 lessons are applied FROM THE START here
//! (not discovered by a review round): `SITE_TABLE` pins the WHOLE message
//! literal (never a fragment shorter than it — `site_pin::locate_and_extract`
//! already enforces the R2-B1(a) edge assertion) plus the exact trailing
//! `args`, and both process-level byte pins below use FULL LINE equality
//! (never `.contains()`), reusing no digit-masking at all because both
//! fixtures are constructed to be fully deterministic.
//!
//! Run with `cd host && RESTACT_REQUIRE_JS=1 cargo test --test
//! adr0100_b6_c5_wasm_guest -- --test-threads=4`.


/// The test client: 4xx/5xx come back as ordinary responses (ureq 3 would otherwise turn them
/// into an `Err` that drops the body), and no proxy variable is honoured.
fn http() -> ureq::Agent {
    ureq::Agent::config_builder().http_status_as_error(false).proxy(None).build().into()
}

use crate::site_pin;

use crate::private_tempdir;

use std::io::Read;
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

use crate::bound_port;
use crate::shared_compile_cache;
use bound_port::wait_for_bound_port;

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

// ── Harness: spawn the real restactd binary, capture its stderr ────────

struct HostProc {
    child: Child,
    base: String,
    log: Arc<Mutex<Vec<u8>>>,
    _data: tempfile::TempDir,
}

impl HostProc {
    /// Start the real `restactd` binary with a fresh data dir on its own
    /// ephemeral port, and wait for `/healthz` — mirrors
    /// `adr0100_telemetry_boot.rs`'s `HostProc::start`, including the
    /// `Option<&PathBuf>` runner (every site this file drives independently
    /// is a pure boot/config/byte-cap decision — none of them need the
    /// js-runner artifact to boot the host itself; only `deploy_js`/
    /// `post_route` below need it, gated by `require_js_runner!` at each
    /// call site).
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

    /// Like `post_route`, but also returns the response BODY — used as a
    /// "presence control on the same config" (review B6-c34.md m-4's
    /// pattern): `LOG_PASSTHROUGH`'s only statement before `return "ok"` is
    /// the `log()` call, so a 200 body of exactly `"ok"` is live proof the
    /// invocation actually reached `HostState::log`, not merely that the
    /// HTTP layer answered.
    fn post_routebody(&self, route: &str, body: &str) -> (u16, String) {
        let url = format!("{}/v1/{route}", self.base);
        match http().post(&url).send(body) {
            Ok(resp) => {
                let status = resp.status().as_u16();
                let text = resp.into_body().read_to_string().unwrap_or_default();
                (status, text)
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

fn count_occurrences(haystack: &str, needle: &str) -> usize {
    haystack.matches(needle).count()
}

// ═════════════════════════════════════════════════════════════════════════
// Pin 1 — byte-identical stderr, GREEN TODAY, FULL-LINE equality (never
// `.contains()` — review B6-c34.md B-2's own lesson applied from the start).
// ═════════════════════════════════════════════════════════════════════════

/// The guest line (`wasm_exec.rs:1098`), driven with a control byte to prove
/// the escaping this byte-identical pin depends on still holds through the
/// conversion. The level renders lowercase (`info`), as the WIT enum names it,
/// not in Rust's `{:?}` form.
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

    let expected = "[guest c5gline:t1 log info] x\\x0actrl";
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
        if line.starts_with("telemetry: off") {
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

fn b6c5_json_format_guest_line_is_an_info_event_on_restact_guest() {
    let runner = require_js_runner!();
    let host = HostProc::start(Some(&runner), &[("RESTACT_LOG_FORMAT", "json")]);
    assert_eq!(host.deploy_js("c5gjson:t3", "action", LOG_PASSTHROUGH), 201);
    assert_eq!(host.post_route("c5gjson:t3", "hi"), 200);
    host.settle();
    let stderr = host.stderr_text();
    assert_json_line(
        &stderr,
        "[guest c5gjson:t3 log info] hi",
        "restact.guest",
        "INFO",
    );
}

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

/// Fix round 1 (B-1), the process-level pin for `:754`, driven exactly the
/// way the `b6c5_governed_creation_denial_guest_chosen_path_is_refused_at_the_call_and_logs_nothing` pin does: a `things/{id}:touch`
/// action that writes an object, and a `relay:go` action (deployed with
/// `&calls=*:touch`) that composes into `"things/" + i + ":touch"` — the
/// GUEST'S OWN `compose()` argument names the concrete object path this
/// site's `d.object_path`/`{e}` interpolate, not the HTTP caller or the
/// deployer. Under `RESTACT_GOVERNED_CREATION=1` (which requires
/// `RESTACT_POLICY_INHERITANCE=1`, ADR-0085 — the host refuses to boot
/// otherwise) with no anchor and no `$policy` in the creating write,
/// `check_creation_gate` refuses the create and `:754` fires with the
/// message the old test pinned byte-for-byte. That drop is gone: the bound `set` is refused at
/// the call now, so this test pins the refusal (403 at the call, the path JSON-escaped in the
/// body, no log record). The commit-time site stays as the race backstop (its `SitePin` below).
/// Cheap and deterministic — no fault injection, unlike the other twelve
/// `TARGET_GUEST_WASM`/`TARGET_WASM` sites this file pins only structurally.
fn b6c5_governed_creation_denial_guest_chosen_path_is_refused_at_the_call_and_logs_nothing() {
    let runner = require_js_runner!();
    let host = HostProc::start(
        Some(&runner),
        &[
            ("RESTACT_GOVERNED_CREATION", "1"),
            ("RESTACT_POLICY_INHERITANCE", "1"),
            ("RESTACT_LOG_FORMAT", "json"),
        ],
    );
    assert_eq!(
        host.deploy_js(
            "things/{id}:touch",
            "action",
            r#"function invoke(i){ obj.set("x","y"); return "ok"; }"#,
        ),
        201,
        "deploy of the bound-write fixture verb should succeed"
    );
    // `relay:go` needs the `calls=*:touch` grant to compose into `:touch` —
    // `HostProc::deploy_js` has no extra-query-param hook, so this one
    // deploy is inlined rather than adding a fourth harness parameter for
    // a single call site.
    let modules_url = format!("{}/v1/modules", host.base);
    let status = status_of(
        http().post(&modules_url)
            .header("Content-Type", "text/javascript")
            .query("verb", "relay:go")
            .query("kind", "action")
            .query("lang", "text/javascript")
            .query("calls", "*:touch")
            // restact#342: not a timing test; the 2 s default 504s on a loaded runner.
            .query("wall_ms", "30000")
            .send(r#"function invoke(i){ return compose("things/" + i + ":touch", ""); }"#),
    );
    assert_eq!(
        status, 201,
        "deploy of the composing relay verb should succeed"
    );

    // The GUEST chooses this id (via `relay:go`'s own request body, which
    // becomes the `compose()` argument) — a control byte plus recognizable
    // text proves the path landing in the pinned message is the GUEST'S,
    // not a fixed host template's own words.
    let guest_id = "b\nguest-chose-this-754";
    let (status, body) = host.post_routebody("relay:go", guest_id);
    host.settle();
    let stderr = host.stderr_text();

    // The creation is refused AT THE CALL: the guest's own `obj.set` fails with
    // `forbidden`, so the relay answers 403 and the host has nothing to drop at commit.
    assert_eq!(status, 403, "the refused create fails the invocation at the call: {body}");
    // The refusal text carries the guest-chosen path. It reaches the caller only as a
    // JSON string (the control byte is the two characters `\n`, never a raw newline),
    // and no log record is written for it: the path never reaches stderr.
    assert!(
        body.contains(r"things/b\nguest-chose-this-754") && !body.contains('\n'),
        "the path rides the problem body JSON-escaped: {body:?}"
    );
    assert!(
        !stderr.contains("guest-chose-this-754") && !stderr.contains("dropped bound object.set"),
        "a refusal at the call writes no log record naming the guest-chosen path; stderr:\n{stderr}"
    );
}

// ═════════════════════════════════════════════════════════════════════════
// Pin 3 — filter: default RESTACT_LOG prints both; RESTACT_LOG=error hides
// the INFO guest line (and, incidentally, the WARN env-parse line). Each
// absence test carries TWO presence controls (fix round 1, m-1, review
// B6-c5.md's G5/G6): the invocation's own response body (this cluster has
// no ERROR-level site to use as review B6-c34.md m-4's own suggested
// control instead) proves the call site was reached AT ALL under this
// config, and a SECOND host differing ONLY in the filter (RESTACT_LOG
// unset) proves the SAME byte-identical line prints when nothing else
// changed — without the second control, a mutation that stops the line
// being emitted for an unrelated reason (the env knob never read; the
// guest line never emitted) leaves the absence assertion vacuously green.
// ═════════════════════════════════════════════════════════════════════════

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
        stderr2.contains("[guest c5default:t5b log info] hi"),
        "with RESTACT_LOG unset, the guest line must still print; full stderr:\n{stderr2}"
    );
}

fn b6c5_restact_log_error_hides_the_info_guest_line() {
    let runner = require_js_runner!();
    let host = HostProc::start(Some(&runner), &[("RESTACT_LOG", "error")]);
    assert_eq!(host.deploy_js("c5filter:t6", "action", LOG_PASSTHROUGH), 201);
    let (status, body) = host.post_routebody("c5filter:t6", "hi");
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
    // Fix round 1 (m-1): a SAME-PAYLOAD presence control — a second host
    // differing from the one above ONLY in the filter (`RESTACT_LOG`
    // unset) must print the byte-identical line. Without this, the
    // absence assertion above is vacuously green for a reason that has
    // nothing to do with `RESTACT_LOG` at all (review B6-c5.md's G6: the
    // line could simply never be emitted, and this test would still pass).
    let host2 = HostProc::start(Some(&runner), &[]);
    assert_eq!(host2.deploy_js("c5filter:t6", "action", LOG_PASSTHROUGH), 201);
    assert_eq!(host2.post_route("c5filter:t6", "hi"), 200);
    host2.settle();
    let stderr2 = host2.stderr_text();
    assert!(
        stderr2.contains("[guest c5filter:t6 log info] hi"),
        "presence control: with RESTACT_LOG unset (the ONLY difference from the host above), \
         the byte-identical guest line MUST print — proving the absence above is the filter's \
         doing, not a fixture that never emits the line; full stderr:\n{stderr2}"
    );
}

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
    let expected =
        "warning: RESTACT_GUEST_LOG_MAX_BYTES='notanumber' must be a positive whole number; \
         using default 4096";
    // Fix round 1 (m-1): a SAME-PAYLOAD presence control — a second host
    // differing from the one above ONLY in the filter (`RESTACT_LOG`
    // unset, dropped here — the PRIOR form of this control also set
    // `RESTACT_LOG=error`, so it could never observe the line either;
    // review B6-c5.md's G5) must print the byte-identical line, proving
    // the absence above is the filter's doing and not, say, the env knob
    // silently never being read at all.
    let host2 = HostProc::start(None, &[("RESTACT_GUEST_LOG_MAX_BYTES", "notanumber")]);
    let stderr2 = host2.stderr_text();
    assert!(
        stderr2.lines().any(|l| l == expected),
        "presence control: with RESTACT_LOG unset (the ONLY difference from the host above), \
         the byte-identical env-parse warning MUST print; full stderr:\n{stderr2}"
    );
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
// Rule 9 of the conversion brief: EVERY converted site gets its LEVEL,
// TARGET and exact trailing ARGS checked structurally, via `site_pin`.
// GREEN since 0ca8676's conversion; fix round 1 (m-3, this comment
// previously said "RED today" — written BEFORE the implementer ran and
// stale now that it has) reclassified ten of these seventeen entries'
// TARGET per B-1 (review B6-c5.md).
// ═════════════════════════════════════════════════════════════════════════

const SITE_TABLE: &[site_pin::SitePin] = &[
    site_pin::SitePin {
        file: "src/wasm_exec.rs",
        // Fix round 1 (B-1): `object_path` is guest-chosen on a composed
        // frame (proven live, review B6-c5), not merely a caller path.
        fragment: "[hook {object_path}:{hook}] not fired: max hook depth {MAX_HOOK_DEPTH} reached",
        level: "warn",
        target: "TARGET_GUEST_WASM",
        args: "",
    },
    site_pin::SitePin {
        file: "src/wasm_exec.rs",
        // Fix round 1 (B-1): same guest-chosen `object_path` as `:436`.
        fragment: "[hook {object_path}:{hook}] not fired: registrant '{owner}' over quota",
        level: "warn",
        target: "TARGET_GUEST_WASM",
        args: "",
    },
    site_pin::SitePin {
        file: "src/wasm_exec.rs",
        // Rule 8: `e` may be an `InvokeError` carrying a guest message (the
        // brief's own worked example) — this site's target differs from its
        // two `[hook …] not fired` siblings immediately above.
        fragment: "[hook {route}] not fired: {e}{registrant_field}",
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
        // Fix round 1 (B-1), PROVEN LIVE: `d.object_path` is guest-chosen
        // on a composed frame (review B6-c5). ADR-0100 D10 (2026-09-24,
        // P-1): now passed escaped, as `object_path_esc` (`escape_field`);
        // `e` is shadowed in place to its scrubbed text so the `{e}`
        // fragment itself is unchanged.
        fragment: "warning: dropped bound object.set create of '{}' (governed-tree admission denied: {e}) principal='{who}'",
        level: "warn",
        target: "TARGET_GUEST_WASM",
        args: "object_path_esc",
    },
    site_pin::SitePin {
        file: "src/wasm_exec.rs",
        // Fix round 1 (B-1): `d.object_path` is guest-chosen, same as `:754`.
        // ADR-0100 D10: `name` is now shadowed to its
        // escaped form in place (fragment's `{name}` unchanged); `d.object_path`
        // is passed escaped as `object_path_esc`.
        fragment: "warning: dropped a racing write to final property '{name}' on '{}' (already set)",
        level: "warn",
        target: "TARGET_GUEST_WASM",
        args: "object_path_esc",
    },
    site_pin::SitePin {
        file: "src/wasm_exec.rs",
        // Fix round 1 (B-1): `name` here is UNDECLARED — an arbitrary
        // string a guest passed to `obj.set`, not a path segment; plus the
        // same guest-chosen `d.object_path`. ADR-0100 D10 (2026-09-24,
        // P-1): same shadow/escape treatment as the sibling site above.
        fragment: "warning: dropped a racing undeclared write to '{name}' on '{}' (object became write-protected mid-invocation)",
        level: "warn",
        target: "TARGET_GUEST_WASM",
        args: "object_path_esc",
    },
    site_pin::SitePin {
        file: "src/wasm_exec.rs",
        // Fix round 1 (B-1): `d.object_path` is the guest-chosen instance
        // path (unlike the merge closure's deployer-authored `@shared/…`).
        // ADR-0100 D10: now `object_path_esc`.
        fragment: "warning: object-data persist failed for '{}': {e}",
        level: "warn",
        target: "TARGET_GUEST_WASM",
        args: "object_path_esc",
    },
    site_pin::SitePin {
        file: "src/wasm_exec.rs",
        // Fix round 1 (B-1): same guest-chosen `d.object_path`. ADR-0100
        // ADR-0100 D10: now `object_path_esc`.
        fragment: "warning: object-data persist skipped for '{}' (reload failed: {e})",
        level: "warn",
        target: "TARGET_GUEST_WASM",
        args: "object_path_esc",
    },
    site_pin::SitePin {
        file: "src/wasm_exec.rs",
        // Fix round 1 (B-1): `p.key` can be a FOREIGN `obj.setAt(path, …)`
        // target — the guest's own string argument. ADR-0100 D10
        // (2026-09-24, P-1): now `key_esc` (`escape_field`).
        fragment: "warning: atomic-invocation commit DISCARDED (reload of '{}' failed: {e})",
        level: "warn",
        target: "TARGET_GUEST_WASM",
        args: "key_esc",
    },
    site_pin::SitePin {
        file: "src/wasm_exec.rs",
        // Fix round 1 (B-1): same guest-chosen `p.key`; `{e}` can also
        // carry a guest's own foreign `setAt` property name
        // (`check_object_write`'s `PropertyFinal`/`Forbidden` text).
        // ADR-0100 D10: `p.key` now `key_esc`; `e`
        // shadowed in place to its scrubbed text (the same double-echo
        // pattern as the governed-create-drop site above), so `{e}` itself
        // is unchanged.
        fragment: "warning: atomic-invocation commit DISCARDED ('{}' became inadmissible under the lock: {e}) principal='{who}'",
        level: "warn",
        target: "TARGET_GUEST_WASM",
        args: "key_esc",
    },
    site_pin::SitePin {
        file: "src/wasm_exec.rs",
        // Fix round 1 (B-1): same guest-chosen `p.key`. ADR-0100 D10
        // (2026-09-24, P-1): now `key_esc`.
        fragment: "warning: atomic-invocation commit DISCARDED ('{}' over the size caps: {e})",
        level: "warn",
        target: "TARGET_GUEST_WASM",
        args: "key_esc",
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
// Facade constants — a source-text check, no compile dependency. GREEN
// since 0ca8676 minted the three constants alongside converting this
// cluster's seventeen sites (fix round 1, m-3: this comment previously said
// "RED today" and that `src/tests/spans_tests.rs`'s BEHAVIORAL export-filter half
// "uses bare string literals instead" — both were written BEFORE the
// implementer ran and are stale now; `spans_tests.rs`'s cluster-5 probes
// reference the real `facade::TARGET_WASM`/`TARGET_GUEST_WASM`/
// `TARGET_TELEMETRY`/`TARGET_GUEST` constants directly, not bare literals —
// see that file's own header comment for the one bare-literal probe that
// remains, and why it is kept alongside the constant-based ones rather than
// replaced by them).
// ═════════════════════════════════════════════════════════════════════════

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
// writes application content to at all. Fix round 1 (m-2, review B6-c5.md's
// G4b): the `RESTACT_ISOLATION=process` test below drives the ONLY posture
// this rule is actually ABOUT, but under that isolation mode the worker's
// stdout is a pipe the parent decodes as `WireResponse` JSON and never
// touches its OWN stdout — so that test's own stdout assertion cannot fail
// no matter what the guest-line call site does. The second test below
// drives the SAME call site with NO isolation env set (in-process), the one
// posture where a leak onto the harness's own captured stdout would
// actually be observable.
// ═════════════════════════════════════════════════════════════════════════

struct PipedHostProc {
    child: Child,
    base: String,
    stdout_buf: Arc<Mutex<Vec<u8>>>,
    stderr_buf: Arc<Mutex<Vec<u8>>>,
    _data: tempfile::TempDir,
}

impl PipedHostProc {
    /// Start the real `restactd` binary with a fresh data dir on its own
    /// ephemeral port, and wait for `/healthz` — mirrors
    /// `adr0100_telemetry_boot.rs`'s `HostProc::start`, including the
    /// `Option<&PathBuf>` runner (every site this file drives independently
    /// is a pure boot/config/byte-cap decision — none of them need the
    /// js-runner artifact to boot the host itself; only `deploy_js`/
    /// `post_route` below need it, gated by `require_js_runner!` at each
    /// call site).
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
        // I-4: read the OS-chosen port off the boot line instead of
        // reserve-and-dropping one before spawn.
        let port = wait_for_bound_port(&mut child, &stdout_buf, &stderr_buf, Duration::from_secs(30));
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
                let so_far = String::from_utf8_lossy(&stderr_buf.lock().expect("log mutex")).into_owned();
                panic!("restactd did not become healthy in time; stderr so far:\n{so_far}");
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        warm.warmed(&String::from_utf8_lossy(&stdout_buf.lock().expect("log mutex")));
        Self { child, base, stdout_buf, stderr_buf, _data: data }
    }

    fn stdout_text(&self) -> String {
        String::from_utf8_lossy(&self.stdout_buf.lock().expect("log mutex")).into_owned()
    }

    fn stderr_text(&self) -> String {
        String::from_utf8_lossy(&self.stderr_buf.lock().expect("log mutex")).into_owned()
    }

    /// Poll until the captured buffer stops growing, instead of guessing a
    /// fixed sleep (identical rationale to every sibling suite's `settle`).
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
        let req = http().post(&url)
            .header("Content-Type", "text/javascript")
            .query("verb", route)
            .query("kind", kind)
            .query("lang", "text/javascript")
            // restact#342: not a timing test; the 2 s default 504s on a loaded runner.
            .query("wall_ms", "30000");
        status_of(req.send(src))
    }

    /// Like `post_route`, but also returns the response BODY — used as a
    /// "presence control on the same config" (review B6-c34.md m-4's
    /// pattern): `LOG_PASSTHROUGH`'s only statement before `return "ok"` is
    /// the `log()` call, so a 200 body of exactly `"ok"` is live proof the
    /// invocation actually reached `HostState::log`, not merely that the
    /// HTTP layer answered.
    fn post_routebody(&self, route: &str, body: &str) -> (u16, String) {
        let url = format!("{}/v1/{route}", self.base);
        match http().post(&url).send(body) {
            Ok(resp) => {
                let status = resp.status().as_u16();
                let text = resp.into_body().read_to_string().unwrap_or_default();
                (status, text)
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

fn b6c5_guest_line_under_process_isolation_never_reaches_parent_stdout() {
    let runner = require_js_runner!();
    let host = PipedHostProc::start(&runner, &[("RESTACT_ISOLATION", "process")]);
    assert_eq!(
        host.deploy_js("c5worker:t8", "action", LOG_PASSTHROUGH),
        201,
        "deploy of the passthrough fixture verb should succeed"
    );
    let msg = "worker-isolated guest message";
    let (status, body) = host.post_routebody("c5worker:t8", msg);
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
    let expected = format!("[guest c5worker:t8 log info] {msg}");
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

/// Fix round 1 (m-2): the ONLY posture in which a guest line could EVER
/// reach the parent's own stdout is IN-PROCESS (`RESTACT_ISOLATION` unset
/// — the default). Under `RESTACT_ISOLATION=process` (the sibling test
/// above), the worker's stdout is a PIPE the parent reads and discards as
/// `WireResponse` JSON — it structurally never touches the parent's own
/// stdout fd, so that test's stdout assertion, while correct, has no
/// reachable failure mode (review B6-c5.md's G4b: a parent-only stdout
/// leak reached every one of that file's 12 tests and none caught
/// it). This test drives the same guest-log call site with NO isolation
/// env set at all, so `HostState::log` runs in the SAME process that owns
/// the harness's own captured stdout — the one posture where a stray
/// `println!`/stdout write in the guest-line call site would actually
/// show up here.
fn b6c5_guest_line_under_in_process_isolation_never_reaches_parent_stdout() {
    let runner = require_js_runner!();
    let host = PipedHostProc::start(&runner, &[]);
    assert_eq!(
        host.deploy_js("c5worker:t9", "action", LOG_PASSTHROUGH),
        201,
        "deploy of the passthrough fixture verb should succeed"
    );
    let msg = "in-process guest message";
    let (status, body) = host.post_routebody("c5worker:t9", msg);
    assert_eq!(status, 200, "the invocation itself should succeed");
    assert_eq!(body, "ok", "the invocation's response must be intact, not corrupted");
    host.settle();

    let stdout = host.stdout_text();
    assert!(
        !stdout.contains(msg) && !stdout.contains("[guest "),
        "worker stdout is sacred (rule 6): no guest bytes may EVER reach the parent's own \
         stdout, in-process or otherwise; captured stdout:\n{stdout:?}"
    );

    let stderr = host.stderr_text();
    let expected = format!("[guest c5worker:t9 log info] {msg}");
    let guest_lines: Vec<&str> = stderr.lines().filter(|l| l.starts_with("[guest ")).collect();
    assert_eq!(
        guest_lines.len(),
        1,
        "the guest line must still print exactly once, on stderr; got {}:\n{stderr}",
        guest_lines.len()
    );
    assert_eq!(
        guest_lines[0], expected,
        "byte-identical in-process too; full stderr:\n{stderr}"
    );
}

#[test]
fn adr0100_b6_c5_wasm_guest_batch_01() {
    batch!(
        b6c5_guest_line_byte_identical_with_control_byte_escaped,
        b6c5_drop_marker_byte_identical_single_size_drop,
        b6c5_env_parse_warning_stderr_byte_identical_at_boot,
        b6c5_json_format_guest_line_is_an_info_event_on_restact_guest,
    );
}

#[test]
fn adr0100_b6_c5_wasm_guest_batch_02() {
    batch!(
        b6c5_json_format_drop_marker_is_a_warn_event_on_restact_telemetry,
        b6c5_governed_creation_denial_guest_chosen_path_is_refused_at_the_call_and_logs_nothing,
        b6c5_default_filter_prints_both_the_guest_line_and_the_drop_marker,
        b6c5_restact_log_error_hides_the_info_guest_line,
    );
}

#[test]
fn adr0100_b6_c5_wasm_guest_batch_03() {
    batch!(
        b6c5_restact_log_error_hides_the_warn_env_parse_line,
        b6c5_zero_eprintln_remains_in_wasm_exec_and_guest_log_production_code,
        b6c5_every_site_has_pinned_level_target_and_args,
        b6c5_facade_mints_the_new_target_constants,
    );
}

#[test]
fn adr0100_b6_c5_wasm_guest_batch_04() {
    batch!(
        b6c5_guest_line_under_process_isolation_never_reaches_parent_stdout,
        b6c5_guest_line_under_in_process_isolation_never_reaches_parent_stdout,
    );
}
