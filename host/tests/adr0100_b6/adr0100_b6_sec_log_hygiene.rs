//! ADR-0100 B.6 cluster 7b security round -- log-hygiene pins (ADR-0100 D10). Tests
//! only; written BEFORE the fix (TDD), so the pins marked RED below fail
//! against the current binary FOR THE DEFECT, and every presence control is
//! GREEN now and must stay GREEN (ordinary bytes stay identical -- the
//! rule-1 exception ADR-0100 D10 grants covers ONLY the hostile bytes).
//!
//! The four findings:
//! - **P-1 -- log-line forgery.** A caller-, guest- or deployer-chosen path,
//!   route, name or key is interpolated raw, so a percent-decoded `%0A` (or
//!   a guest's own `\n`) starts a second, attacker-authored stderr line in
//!   TEXT mode. Fix: `crate::egress::escape_field` on the value (the D10
//!   `access_log` / c7a `secrets-audit` precedent).
//! - **P-3 -- auth secrets.** `RESTACT_OIDC_JWKS_URL`'s userinfo is echoed
//!   by the boot `error:` line and by every runtime `jwks unavailable:
//!   fetch:` line (ureq's error Display carries the full URL), and a JWKS
//!   `oct` key's `k` is echoed by `pin_algorithm`'s `{other:?}`.
//! - **P-4 -- OpenBao** (`--features openbao`). `RESTACT_SECRETS_URL`'s
//!   userinfo is echoed by the fatal lines AND the stdout boot line
//!   (`secrets.rs:540`), and `map_ureq_err` echoes up to 500 chars of the
//!   server's error body (a reflected `X-Vault-Token` would ride it).
//! - **F-2 -- stored-content echo.** `FsStore::get_attrs` maps a
//!   `serde_json` `Category::Data` error verbatim, which QUOTES the stored
//!   value (`invalid type: string "…"` / ``integer `…` ``); it reaches
//!   `data.rs:839`'s `store_error` line and `wasm_exec.rs`'s two
//!   `reload failed: {e}` lines (`:834` and the atomic `:931`).
//!
//! ## RED / GREEN by design
//!
//! RED now (the defect): every `sec_p1_*_is_one_escaped_record`,
//! `sec_p1_undriven_sites_route_their_value_through_escape_field`, every
//! `sec_p3_*_never_carries_*`, every `sec_p4_*_never_carries_*` (openbao
//! build only), every `sec_f2_*_never_echoes_*`.
//! GREEN now and after (presence controls): every
//! `sec_p1_*_ordinary_*_byte_identical`, `sec_f2_*_http_*` (the HTTP bodies
//! already carry no stored value -- a regression guard).
//!
//! ## P-1 site inventory (production `tracing::` calls in `host/src`)
//!
//! Escaped ALREADY (recorded, not pinned here): `guest_log.rs:366` (the
//! drop marker's `route=`), `guest_log.rs:388` (`{raw}`), `wasm_exec.rs:1127`
//! (the `[guest …]` line's route), `lib.rs:2527-2528` (`access` path and
//! subject), `secrets.rs:699-700` (`secrets-audit` path and principal),
//! `egress.rs:1530`/`llm.rs:757` (the audit lines, `escape_for_audit`), and
//! `data.rs:839`/`:918` (they log `plane=listing|query`, never the prefix,
//! ADR-0028 L6; F-2 is about their `{e}`).
//!
//! Host-only values (operator env, fixed text, counts, server ids -- no
//! caller byte reaches them): `seed.rs` (routes and object paths from
//! the operator's own `RESTACT_SEED_DIRS` manifests), `lib.rs`'s boot
//! lines, `store.rs:1289`/`:1298`/`:1348` (the data dir), `quota.rs`,
//! `policy.rs`, `pg/mod.rs`, `pg/events.rs`, `invoke.rs` (counts),
//! `registrations.rs:618`/`:683`/`:724` (server-minted ids),
//! `pg/coordinator.rs:178` (a server-minted subscription id),
//! `pg/shared.rs:241` (settle: a server-minted op id).
//!
//! NEEDS FIX, driven live below (each proved with a probe, then pinned):
//! | Site | Value | Who chooses it | Payload |
//! |---|---|---|---|
//! | `wasm_exec.rs:760` dropped bound create | `d.object_path` (twice: `'{}'` and inside `{e}`) | caller (`%0A` in the route) AND guest (`compose("things/" + input …)`) | `things/x%0Afatal%20c7sforged:touch`; relay body `g\nfatal c7sforged` |
//! | `wasm_exec.rs:824` persist failed | `d.object_path` | caller | same |
//! | `wasm_exec.rs:834` persist skipped | `d.object_path` | caller | same |
//! | `wasm_exec.rs:931` atomic commit DISCARDED | `p.key` | caller | same |
//! | `wasm_exec.rs:440` hook max depth | `object_path` | caller (the written object) | `PUT /act/things/x%0Afatal%20c7sforged` |
//! | `wasm_exec.rs:452` hook over quota | `object_path`, `owner` | caller; `owner` = the registrant's principal label (a trusted-identity-header value, spaces included) | same, owner `owner c7s` |
//! | `wasm_exec.rs:489` hook not fired | `route` (= `object_path:hook`) | caller | same |
//! | `lifecycle.rs:299`/`:307`/`:314` (F-1) | `rec.route` | deployer (a stored route `c7s\nfatal c7sforged:go`) | restart over a faulted record |
//!
//! NEEDS FIX, not driven (source-scan pin
//! `sec_p1_undriven_sites_route_their_value_through_escape_field`):
//! - `wasm_exec.rs:714`/`:732` -- `key` = `@shared/{def_path}`, the DEPLOYED
//!   route's object pattern (deployer-chosen, F-1 shows it can hold `\n`);
//!   reaching it needs a shared-scope property write plus a store fault.
//! - `wasm_exec.rs:780`/`:806` -- `name` (guest-chosen property name) and
//!   `d.object_path`; reachable only by winning a write race.
//! - `wasm_exec.rs:974`/`:989` -- `p.key` (caller path); needs a policy flip
//!   under the lock or a size-cap fault inside an atomic commit.
//! - `lifecycle.rs:240` -- `route`, a PEER's `pg_notify` payload = a
//!   deployer's route; postgres listener only, after a post-connect failure.
//! - `pg/coordinator.rs:201` -- `route` (deployer); needs a failing NOTIFY.
//! - `pg/shared.rs:210`/`:285` -- `id` is the CALLER's
//!   `/act/operations/{id}` path segment (get/cancel); needs a DB failure.
//! - `pg/shared.rs:385`/`:432` -- `tenant` = the principal label; needs a DB
//!   failure.
//! - `registrations.rs:598` -- `rec.owner` (principal label); `:613` --
//!   `rec.target` (a registrant-chosen route). Need a firing schedule.
//!
//! **ADR-0100 D10 resolved the residual below: FIXED, not merely
//! recorded.** The GUEST'S OWN `{e}` text on `wasm_exec.rs:489`
//! (`[hook …] not fired: {e}`) and `registrations.rs:613`
//! (`firing failed: {e}`) is already multi-line (a QuickJS stack trace), so
//! a guest `throw new Error("x\nfatal: y")` would print a line starting
//! `fatal: y` in TEXT mode -- same class as the review m-5's
//! `restact.guest.boot` echo. Both sites now route `e.to_string()` through
//! `escape_for_audit` (closes the newline vector to one line; leaves spaces
//! alone, since nothing follows this field) before the log line is built --
//! `sec_p1_hook_error_message_newline_is_one_escaped_record` and
//! `sec_p1_schedule_firing_failed_error_message_newline_is_one_escaped_record`
//! below drive both live, plus the `escape_for_audit_*` unit tests in
//! `host/src/egress.rs` for the byte-identical-when-ordinary control. Both
//! ride `restact.guest.*` regardless (JSON mode and exporters were always
//! safe; TEXT-mode stderr was the open vector this ruling closes).
//!
//! ## Pin shape (c7a's m-4 pin: one real record, never two)
//! A forged payload `x\nfatal c7sforged` is driven through each site, then:
//! exactly ONE stderr line carries the marker `c7sforged`; that line starts
//! with the site's head spelled with the ESCAPED value
//! (`x\x0afatal\x20c7sforged`); and no line starts with the forged prefix
//! `fatal c7sforged`. The payload carries no `:` because the router splits a
//! decoded `%3A` as the verb separator (probed: `things/a%0Afatal%3A%20x:touch`
//! answers 501 before any write). Each site also has a same-shape PRESENCE
//! control with an ordinary value, full-line byte equality (os-error digits
//! masked only), GREEN now and after.
//!
//! ## Barriers
//! Every assertion reads stderr only after [`HostProc::stderr_when`] has
//! seen the condition the assertion keys on (the record's own head, or the
//! presence line an absence assertion is paired with), bounded by
//! [`WAIT`]; no fixed sleep. A condition that never holds fails the
//! assertion after the deadline instead of hanging.
//!
//! Run with `cd host && RESTACT_REQUIRE_JS=1 cargo test --test
//! adr0100_b6_sec_log_hygiene -- --test-threads=4` (add `--features openbao`
//! for the P-4 pins).

use crate::kill_on_drop::{KillOnDrop, SpawnOwned};
use crate::private_tempdir;

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

// ═════════════════════════════════════════════════════════════════════════
// Harness
// ═════════════════════════════════════════════════════════════════════════

/// The bound on every condition wait. Generous for a loaded gate box; a
/// condition that never holds turns the pin RED after this, never hangs it.
/// The test client: 4xx/5xx come back as ordinary responses (ureq 3 would otherwise turn them
/// into an `Err` that drops the body), and no proxy variable is honoured.
fn http() -> ureq::Agent {
    ureq::Agent::config_builder().http_status_as_error(false).proxy(None).build().into()
}

const WAIT: Duration = Duration::from_secs(30);

use crate::bound_port;
use crate::shared_compile_cache;
use bound_port::{closed_port, free_port, wait_for_bound_port};

fn strip_env(cmd: &mut Command) {
    for k in [
        "OTEL_EXPORTER_OTLP_ENDPOINT",
        "OTEL_EXPORTER_OTLP_TRACES_ENDPOINT",
        "OTEL_EXPORTER_OTLP_METRICS_ENDPOINT",
        "OTEL_EXPORTER_OTLP_LOGS_ENDPOINT",
        "OTEL_EXPORTER_OTLP_HEADERS",
        "OTEL_SDK_DISABLED",
        "RESTACT_LOG",
        "RESTACT_LOG_FORMAT",
        "RESTACT_ISOLATION",
        "RESTACT_DATABASE_URL",
        "RESTACT_CONSISTENCY",
        "RESTACT_OBJECT_BINDING",
        "RESTACT_GOVERNED_CREATION",
        "RESTACT_POLICY_INHERITANCE",
        "RESTACT_LIFECYCLE_HOOKS",
        "RESTACT_TRUSTED_IDENTITY_HEADER",
        "RESTACT_JWT_SECRET",
        "RESTACT_OIDC_ISSUER",
        "RESTACT_OIDC_JWKS_URL",
        "RESTACT_OIDC_AUDIENCE",
        "RESTACT_OIDC_JWT_HEADER",
        "RESTACT_OIDC_SUBJECT_CLAIM",
        "RESTACT_OIDC_ROLES_CLAIM",
        "RESTACT_OIDC_GROUPS_CLAIM",
        "RESTACT_OIDC_JWKS_TTL_SECS",
        "RESTACT_SECRETS_URL",
        "RESTACT_SECRETS_MOUNT",
        "RESTACT_SECRETS_TOKEN_FILE",
        "RESTACT_QUOTA_FUEL",
        "RESTACT_QUOTA_CALLS",
        "RESTACT_QUOTA_STORAGE_BYTES",
        "RESTACT_QUOTA_OBJECTS",
        "RESTACT_QUOTA_WINDOW_SECS",
        "RESTACT_JS_RUNNER_WASM",
        "RESTACT_JS_RUNNER_SHA",
        "RESTACT_PY_RUNNER_WASM",
        "RESTACT_SEED_DIRS",
        "RESTACT_DEMO_NATIVE",
    ] {
        cmd.env_remove(k);
    }
}

fn spawn_reader<R: Read + Send + 'static>(mut pipe: R) -> Arc<Mutex<Vec<u8>>> {
    let log = Arc::new(Mutex::new(Vec::new()));
    let log2 = log.clone();
    std::thread::spawn(move || {
        let mut buf = [0u8; 8192];
        loop {
            match pipe.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => log2.lock().expect("log mutex").extend_from_slice(&buf[..n]),
            }
        }
    });
    log
}

/// The captured text up to and including its LAST newline -- a condition
/// is only ever evaluated over complete lines, so a half-read event can
/// neither satisfy nor falsify it.
fn complete_lines(buf: &Arc<Mutex<Vec<u8>>>) -> String {
    let b = buf.lock().expect("log mutex");
    let end = b.iter().rposition(|&c| c == b'\n').map_or(0, |i| i + 1);
    String::from_utf8_lossy(&b[..end]).into_owned()
}

/// Poll `buf` until `ready` holds over its complete lines, or [`WAIT`]
/// passes. Returns the text either way: the caller's own assertion then
/// reports the failure, with the full capture.
fn wait_for(buf: &Arc<Mutex<Vec<u8>>>, ready: &dyn Fn(&str) -> bool) -> String {
    let deadline = Instant::now() + WAIT;
    loop {
        let text = complete_lines(buf);
        if ready(&text) || Instant::now() > deadline {
            return text;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
}

struct HostProc {
    child: KillOnDrop,
    base: String,
    err: Arc<Mutex<Vec<u8>>>,
    out: Arc<Mutex<Vec<u8>>>,
    _owned: Option<tempfile::TempDir>,
    data_dir: PathBuf,
}

impl HostProc {
    fn start(extra_env: &[(&str, &str)]) -> Self {
        let data = private_tempdir::private_tempdir();
        let path = data.path().to_path_buf();
        let mut h = Self::start_at(&path, extra_env);
        h._owned = Some(data);
        h
    }

    /// F-PORT (ADR-0100 C.10, the review N-1): hands the child a literal
    /// `RESTACT_BIND=127.0.0.1:0` -- no port is reserved-and-dropped by this
    /// harness -- and reads the REAL port the OS chose off the child's own
    /// post-bind boot line (`bound_port::wait_for_bound_port`), the same
    /// mechanism `support/c7a_host.rs::start_in` uses. `free_port()` itself
    /// stays imported, for the deliberately-closed-port controls elsewhere
    /// in this file.
    fn start_at(data_dir: &Path, extra_env: &[(&str, &str)]) -> Self {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_restactd"));
        cmd.env("RESTACT_BIND", "127.0.0.1:0")
            .env("RESTACT_DATA_DIR", data_dir)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        strip_env(&mut cmd);
        for (k, v) in extra_env {
            cmd.env(k, v);
        }
        let warm = shared_compile_cache::first_compile_lock(&cmd, &shared_compile_cache::env_runners(&cmd));
        let mut child = cmd.spawn_owned().expect("spawn restactd");
        let err = spawn_reader(child.stderr.take().expect("piped stderr"));
        let out = spawn_reader(child.stdout.take().expect("piped stdout"));
        let port = wait_for_bound_port(&mut child, &out, &err, Duration::from_secs(45));
        let base = format!("http://127.0.0.1:{port}");
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            if http().get(&format!("{base}/healthz")).call().is_ok_and(|r| r.status().is_success()) {
                break;
            }
            if let Ok(Some(status)) = child.try_wait() {
                let so_far = String::from_utf8_lossy(&err.lock().expect("log mutex")).into_owned();
                panic!("restactd exited ({status}) before becoming healthy; stderr:\n{so_far}");
            }
            if Instant::now() > deadline {
                // Kill and reap this child by its own pid before panicking, so a boot that
                // never turns healthy leaves no orphan behind (restact#544).
                let _ = child.kill();
                let _ = child.wait();
                let so_far = String::from_utf8_lossy(&err.lock().expect("log mutex")).into_owned();
                panic!("restactd did not become healthy in time; stderr so far:\n{so_far}");
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        warm.warmed(&String::from_utf8_lossy(&out.lock().expect("log mutex")));
        Self { child, base, err, out, _owned: None, data_dir: data_dir.to_path_buf() }
    }

    /// Stderr, read once `ready` holds over its complete lines (or [`WAIT`]).
    fn stderr_when(&self, ready: impl Fn(&str) -> bool) -> String {
        wait_for(&self.err, &ready)
    }

    /// Stdout, read once `ready` holds over its complete lines (or [`WAIT`]).
    fn stdout_when(&self, ready: impl Fn(&str) -> bool) -> String {
        wait_for(&self.out, &ready)
    }

    fn deploy_js_with(
        &self,
        route: &str,
        src: &str,
        extra_query: &[(&str, &str)],
        header: Option<(&str, &str)>,
    ) -> u16 {
        let mut req = http()
            .post(&format!("{}/act/modules", self.base))
            .header("Content-Type", "text/javascript")
            .query("verb", route)
            .query("kind", "action")
            .query("lang", "text/javascript")
            .query("wall_ms", "20000");
        for (k, v) in extra_query {
            req = req.query(k, v);
        }
        if let Some((h, v)) = header {
            req = req.header(h, v);
        }
        status_of(req.send(src))
    }

    fn deploy_js(&self, route: &str, src: &str) -> u16 {
        self.deploy_js_with(route, src, &[], None)
    }

    /// `POST /act/{raw_route}` -- `raw_route` is sent AS WRITTEN, so a `%0A`
    /// in it reaches the host percent-encoded.
    fn post(&self, raw_route: &str, body: &str) -> (u16, String) {
        body_of(http().post(&format!("{}/act/{raw_route}", self.base)).send(body))
    }

    /// Like `post`, but with one extra request header -- needed for B-2's
    /// two-principal governed-tree scenario (`sec_b2_*`), the `hook_over_
    /// quota` precedent's `put_with_header` shape, ported to POST.
    fn post_with(&self, raw_route: &str, body: &str, header: Option<(&str, &str)>) -> (u16, String) {
        let mut req = http().post(&format!("{}/act/{raw_route}", self.base));
        if let Some((h, v)) = header {
            req = req.header(h, v);
        }
        body_of(req.send(body))
    }

    fn put_json(&self, raw_path: &str, body: &str, header: Option<(&str, &str)>) -> u16 {
        let mut req = http().put(&format!("{}/act/{raw_path}", self.base)).header("Content-Type", "application/json");
        if let Some((h, v)) = header {
            req = req.header(h, v);
        }
        status_of(req.send(body))
    }

    fn get_with(&self, path_and_query: &str, header: Option<(&str, &str)>) -> (u16, String) {
        let mut req = http().get(&format!("{}{path_and_query}", self.base));
        if let Some((h, v)) = header {
            req = req.header(h, v);
        }
        body_of(req.call())
    }

    /// `POST /act/schedules` -- returns `(status, id)`, `id` being the
    /// `Location` response header's last path segment (the schedule id).
    /// ADR-0100 D10: the schedule-driving
    /// mechanism from `adr0100_b6_c1_registrations_events.rs`'s
    /// `HostProc::post_json`, ported here for the guest-error-through-a-
    /// schedule pin.
    fn post_schedule(&self, body: &str) -> (u16, Option<String>) {
        match http().post(&format!("{}/act/schedules", self.base)).header("Content-Type", "application/json").send(body)
        {
            Ok(resp) => {
                let loc = resp
                    .headers()
                    .get("Location")
                    .and_then(|v| v.to_str().ok())
                    .and_then(|l| l.rsplit('/').next())
                    .map(str::to_string);
                (resp.status().as_u16(), loc)
            }
            Err(e) => panic!("POST /act/schedules failed to even get a status: {e}"),
        }
    }
}

impl Drop for HostProc {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn status_of(r: Result<ureq::http::Response<ureq::Body>, ureq::Error>) -> u16 {
    match r {
        Ok(resp) => resp.status().as_u16(),
        Err(e) => panic!("request failed to even get a status: {e}"),
    }
}

fn body_of(r: Result<ureq::http::Response<ureq::Body>, ureq::Error>) -> (u16, String) {
    match r {
        Ok(resp) => {
            let status = resp.status().as_u16();
            (status, resp.into_body().read_to_string().unwrap_or_default())
        }
        Err(e) => panic!("request failed to even get a status: {e}"),
    }
}

/// Spawn the binary, wait for it to EXIT (a fatal boot refusal), and return
/// `(exit code, stderr, stdout)`. The reader threads are joined, so both
/// captures are complete when the assertion reads them.
fn run_to_exit(extra_env: &[(&str, &str)]) -> (Option<i32>, String, String) {
    let data = private_tempdir::private_tempdir();
    let port = free_port();
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_restactd"));
    cmd.env("RESTACT_BIND", format!("127.0.0.1:{port}"))
        .env("RESTACT_DATA_DIR", data.path())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    strip_env(&mut cmd);
    for (k, v) in extra_env {
        cmd.env(k, v);
    }
    let _first_compile = shared_compile_cache::first_compile_lock(&cmd, &shared_compile_cache::env_runners(&cmd));
    let mut child = cmd.spawn_owned().expect("spawn restactd");
    let mut err_pipe = child.stderr.take().expect("piped stderr");
    let mut out_pipe = child.stdout.take().expect("piped stdout");
    let err_t = std::thread::spawn(move || {
        let mut s = Vec::new();
        let _ = err_pipe.read_to_end(&mut s);
        s
    });
    let out_t = std::thread::spawn(move || {
        let mut s = Vec::new();
        let _ = out_pipe.read_to_end(&mut s);
        s
    });
    let end = Instant::now() + Duration::from_secs(60);
    let status = loop {
        if let Some(status) = child.try_wait().expect("try_wait") {
            break status;
        }
        if Instant::now() > end {
            let _ = child.kill();
            let _ = child.wait();
            let e = String::from_utf8_lossy(&err_t.join().expect("stderr reader")).into_owned();
            panic!("restactd did not exit within 60s; stderr:\n{e}");
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    let e = String::from_utf8_lossy(&err_t.join().expect("stderr reader")).into_owned();
    let o = String::from_utf8_lossy(&out_t.join().expect("stdout reader")).into_owned();
    (status.code(), e, o)
}

/// Mask ONLY the digit run inside `(os error N)`.
fn mask_os_error(s: &str) -> String {
    const NEEDLE: &str = "(os error ";
    if let Some(i) = s.find(NEEDLE) {
        let after = &s[i + NEEDLE.len()..];
        if let Some(j) = after.find(')') {
            if after[..j].bytes().all(|b| b.is_ascii_digit()) {
                return format!("{}#{}", &s[..i + NEEDLE.len()], &after[j..]);
            }
        }
    }
    s.to_string()
}

fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hasher.finalize().iter().map(|b| format!("{b:02x}")).collect()
}

fn js_runner() -> Option<PathBuf> {
    let manifest = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let default = manifest.join("../examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm");
    let runner =
        std::env::var("RESTACT_JS_RUNNER_WASM").ok().map(PathBuf::from).filter(|p| p.exists()).unwrap_or(default);
    if runner.exists() {
        return Some(runner);
    }
    let msg = "examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm is missing -- set \
               RESTACT_JS_RUNNER_WASM or run `scripts/build-js-runner.sh` before this test.";
    if std::env::var("RESTACT_REQUIRE_JS").as_deref() == Ok("1") {
        panic!("RESTACT_REQUIRE_JS=1 but {msg}");
    }
    eprintln!("SKIP: {msg}");
    None
}

/// A verb whose commit-time store access fails answers 503 `unavailable` (restact#947); the
/// failure is still logged, and these cells assert the log lines.
fn assert_unavailable((status, body): (u16, String)) {
    assert_eq!(status, 503, "a store fault fails the call closed: {body}");
    assert!(body.contains("unavailable"), "the problem code is `unavailable`: {body}");
}

fn has_line(stderr: &str, expected: &str) -> bool {
    stderr.lines().any(|l| l == expected)
}

fn has_masked_line(stderr: &str, expected: &str) -> bool {
    stderr.lines().any(|l| mask_os_error(l) == expected)
}

fn json_lines(stderr: &str) -> Vec<serde_json::Value> {
    stderr.lines().filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok()).collect()
}

fn json_message_starting(stderr: &str, prefix: &str) -> Option<serde_json::Value> {
    json_lines(stderr)
        .into_iter()
        .find(|v| v.get("message").and_then(|m| m.as_str()).is_some_and(|m| m.starts_with(prefix)))
}

/// A tiny loopback HTTP/1.1 server: `respond(method, path)` picks the
/// `(status, body)` of every request. One connection per request
/// (`Connection: close`). Lives until the test process exits.
struct Stub {
    port: u16,
}

impl Stub {
    fn start(respond: impl Fn(&str, &str) -> (u16, String) + Send + Sync + 'static) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind stub");
        let port = listener.local_addr().expect("stub addr").port();
        let respond = Arc::new(respond);
        std::thread::spawn(move || {
            for conn in listener.incoming() {
                let Ok(conn) = conn else { continue };
                let respond = respond.clone();
                std::thread::spawn(move || serve_one(conn, &*respond));
            }
        });
        Self { port }
    }
}

fn serve_one(mut conn: TcpStream, respond: &dyn Fn(&str, &str) -> (u16, String)) {
    let _ = conn.set_read_timeout(Some(Duration::from_secs(10)));
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    let head_end = loop {
        if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break i + 4;
        }
        match conn.read(&mut chunk) {
            Ok(0) | Err(_) => return,
            Ok(n) => buf.extend_from_slice(&chunk[..n]),
        }
    };
    let head = String::from_utf8_lossy(&buf[..head_end]).into_owned();
    let content_length = head
        .lines()
        .find_map(|l| {
            let (k, v) = l.split_once(':')?;
            k.eq_ignore_ascii_case("content-length").then(|| v.trim().parse::<usize>().ok()).flatten()
        })
        .unwrap_or(0);
    while buf.len() < head_end + content_length {
        match conn.read(&mut chunk) {
            Ok(0) | Err(_) => break,
            Ok(n) => buf.extend_from_slice(&chunk[..n]),
        }
    }
    let mut first = head.lines().next().unwrap_or("").split(' ');
    let method = first.next().unwrap_or("").to_string();
    let path = first.next().unwrap_or("").to_string();
    let (code, body) = respond(&method, &path);
    let resp = format!(
        "HTTP/1.1 {code} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = conn.write_all(resp.as_bytes());
}

// ═════════════════════════════════════════════════════════════════════════
// P-1 -- log-line forgery
// ═════════════════════════════════════════════════════════════════════════

/// The marker every forged payload carries (one word, no `:`).
const MARK: &str = "c7sforged";
/// What a forged line would start with, in text mode.
const FORGED_PREFIX: &str = "fatal c7sforged";
/// The caller's object path, percent-encoded as sent on the wire.
const FORGED_PATH_WIRE: &str = "things/x%0Afatal%20c7sforged";
/// The same path, percent-decoded (what the host holds).
const FORGED_PATH_RAW: &str = "things/x\nfatal c7sforged";
/// The same path through `escape_field`.
const FORGED_PATH_ESC: &str = "things/x\\x0afatal\\x20c7sforged";

/// c7a m-4's shape. `head` is what the ONE real record must start with,
/// spelled with the escaped value; `exact` demands full-line equality
/// (sites whose line carries no `{e}`). Masks os-error digits only.
fn assert_one_escaped_record(stderr: &str, head: &str, exact: bool) {
    assert_escaped_records(stderr, head, exact, false);
}

/// The same property for a site that can legitimately fire more than once while
/// the test waits (a 1 s schedule; restact#437): at least one record, and EVERY
/// line carrying the marker is a whole escaped record. A forged line or a record
/// split across two lines still fails, because the split half starts with
/// neither `head` nor the stem.
fn assert_escaped_records_repeating(stderr: &str, head: &str, exact: bool) {
    assert_escaped_records(stderr, head, exact, true);
}

fn assert_escaped_records(stderr: &str, head: &str, exact: bool, repeats_ok: bool) {
    let carrying: Vec<String> = stderr.lines().filter(|l| l.contains(MARK)).map(mask_os_error).collect();
    assert!(
        !stderr.lines().any(|l| l.starts_with(FORGED_PREFIX)),
        "P-1: a caller/guest/deployer-chosen value forged a stderr line starting {FORGED_PREFIX:?}; \
         full stderr:\n{stderr}"
    );
    if repeats_ok {
        assert!(
            !carrying.is_empty(),
            "P-1: at least one record must carry the value ({MARK:?}); full stderr:\n{stderr}"
        );
    } else {
        assert_eq!(
            carrying.len(),
            1,
            "P-1: exactly ONE stderr line may carry the forged value ({MARK:?}) -- one real record, \
             never split into two; carrying lines: {carrying:#?}\nfull stderr:\n{stderr}"
        );
    }
    for line in &carrying {
        if exact {
            assert_eq!(
                line, head,
                "P-1: the record must carry the value escaped (\\x0a, \\x20); full stderr:\n{stderr}"
            );
        } else {
            assert!(
                line.starts_with(head),
                "P-1: the record must start with {head:?} (the value escaped: \\x0a, \\x20); got \
                 {line:?}\nfull stderr:\n{stderr}"
            );
        }
    }
}

/// The wait condition every forgery pin shares: some complete line carries
/// the marker AND starts with the site's value-free stem -- true both
/// before the fix (the truncated first half of a split record) and after
/// (the escaped record), so the barrier never decides the verdict.
fn record_seen(stem: &str) -> impl Fn(&str) -> bool + '_ {
    move |s: &str| s.lines().any(|l| l.starts_with(stem)) && s.contains(MARK)
}

const TOUCH_JS: &str = r#"function invoke(i){ obj.set("x","y"); return "ok"; }"#;

fn governed_env(runner: &Path) -> Vec<(&'static str, String)> {
    vec![
        ("RESTACT_JS_RUNNER_WASM", runner.to_str().expect("utf8").to_string()),
        ("RESTACT_GOVERNED_CREATION", "1".to_string()),
        ("RESTACT_POLICY_INHERITANCE", "1".to_string()),
    ]
}

fn as_refs<'a>(v: &'a [(&'static str, String)]) -> Vec<(&'static str, &'a str)> {
    v.iter().map(|(k, s)| (*k, s.as_str())).collect()
}

/// A bound `object.set` whose creation the governed-creation / anchor rules refuse fails AT THE
/// CALL: the invocation answers 403 and nothing is created or dropped at commit. The problem body
/// is JSON, so a hostile path rides it escaped (never a raw newline), and the refusal writes no
/// log record at all, so no path byte reaches stderr. `barrier` is a request made after the
/// refusal that logs a line of its own, so the absence is judged over everything the refusal
/// could have written.
fn assert_refused_at_the_call_and_unlogged(
    host: &HostProc,
    status: u16,
    body: &str,
    barrier: &str,
    header: Option<(&str, &str)>,
) {
    assert_eq!(status, 403, "the refused create fails the invocation at the call: {body}");
    assert!(!body.contains('\n'), "the problem body is JSON: no raw newline: {body:?}");
    assert!(body.contains(MARK) || body.contains("things/plain"), "the refusal names the path: {body:?}");
    assert_eq!(
        host.deploy_js_with(
            "ctl:go",
            r#"function invoke(i){ log("c7sbarrier-done"); return "ok"; }"#,
            &[("exec", "public")],
            header
        ),
        201
    );
    assert_eq!(host.post_with(barrier, "", header), (200, "ok".to_string()));
    let stderr = host.stderr_when(|s| s.contains("c7sbarrier-done"));
    assert!(stderr.contains("c7sbarrier-done"), "the barrier line never arrived; full stderr:\n{stderr}");
    let forged = stderr.lines().any(|l| l.starts_with(FORGED_PREFIX));
    assert!(!forged, "a hostile path forged a stderr line; full stderr:\n{stderr}");
    assert!(
        !stderr.contains("dropped bound object.set")
            && !stderr.contains("things/x")
            && !stderr.contains("things/plain"),
        "a refusal at the call writes no record naming the path; full stderr:\n{stderr}"
    );
}

// A new path may hold no control character (ADR-0234), so a pin that needs one stored puts it into the
// store directly. Every rule but creation still applies to it. The store keeps a `$policy` as JSON text,
// so the files written here do too.

/// A stored object with neither `$owner` nor `$policy`: a write to it meets the creation gate.
const UNOWNED: &[u8] = br#"{"a":"b"}"#;
/// `FORGED_PATH_RAW` as a JSON problem body spells it.
const FORGED_PATH_JSON: &str = r"things/x\nfatal c7sforged";

/// CALLER-chosen: a `%0A` in the invoked route's object path.
fn sec_p1_governed_create_refusal_caller_path_is_refused_at_the_call_and_unlogged() {
    let Some(runner) = js_runner() else { return };
    let env = governed_env(&runner);
    let host = HostProc::start(&as_refs(&env));
    assert_eq!(host.deploy_js("things/{id}:touch", TOUCH_JS), 201);
    write_state_file(&host.data_dir, FORGED_PATH_RAW, UNOWNED);
    let (status, body) = host.post(&format!("{FORGED_PATH_WIRE}:touch"), "");
    assert!(body.contains(&format!("may not write '{FORGED_PATH_JSON}'")), "the gate names the path, escaped: {body}");
    assert_refused_at_the_call_and_unlogged(&host, status, &body, "ctl:go", None);
}

/// GUEST-chosen: the relay verb composes `"things/" + input`, and the input carries a RAW
/// newline (no URL decoding involved -- the guest's own bytes).
fn sec_p1_governed_create_refusal_guest_composed_path_is_refused_at_the_call_and_unlogged() {
    let Some(runner) = js_runner() else { return };
    let env = governed_env(&runner);
    let host = HostProc::start(&as_refs(&env));
    assert_eq!(host.deploy_js("things/{id}:touch", TOUCH_JS), 201);
    assert_eq!(
        host.deploy_js_with(
            "relay:go",
            r#"function invoke(i){ return compose("things/" + i + ":touch", ""); }"#,
            &[("calls", "*:touch")],
            None
        ),
        201
    );
    write_state_file(&host.data_dir, "things/g\nfatal c7sforged", UNOWNED);
    let (status, body) = host.post("relay:go", "g\nfatal c7sforged");
    assert!(body.contains(r"may not write 'things/g\nfatal c7sforged'"), "the gate names the path, escaped: {body}");
    assert_refused_at_the_call_and_unlogged(&host, status, &body, "ctl:go", None);
}

/// Presence control for both pins above: an ordinary path is refused the same way, and the
/// problem body carries the refusal text byte for byte.
fn sec_p1_governed_create_refusal_ordinary_path_is_refused_at_the_call_with_the_exact_text() {
    let Some(runner) = js_runner() else { return };
    let env = governed_env(&runner);
    let host = HostProc::start(&as_refs(&env));
    assert_eq!(host.deploy_js("things/{id}:touch", TOUCH_JS), 201);
    let (status, body) = host.post("things/plain:touch", "");
    assert!(
        body.contains("creating 'things/plain' requires a governing anchor or a '$policy' in the creating write"),
        "{body}"
    );
    assert_refused_at_the_call_and_unlogged(&host, status, &body, "ctl:go", None);
    // The same gate over a stored object, as the two pins above meet it.
    write_state_file(&host.data_dir, "things/plain", UNOWNED);
    let (status, body) = host.post("things/plain:touch", "");
    assert_eq!(status, 403, "{body}");
    assert!(body.contains("may not write 'things/plain'"), "{body}");
}

// ═════════════════════════════════════════════════════════════════════════
// Review -- B-2 (ADR-0100 D10):
// the P-1 fix at `wasm_exec.rs:807-808`/`:1048-1049` scrubs only a NAMED value
// via a targeted `.replace(known_value, esc)` -- but `{e}`'s own `Display` can
// carry a DIFFERENT raw value the targeted replace never named: the targeted
// replace only matches the CALLER's own (longer) path, never the ANCESTOR
// anchor path `check_creation_gate`'s anchor branch prints. The whole rendered
// `{e}` must be escaped once.
// ═════════════════════════════════════════════════════════════════════════

/// B-2(b): the ANCHOR branch of `check_creation_gate` -- a real marked
/// anchor exists (alice's own `$policy`), and a DIFFERENT principal (bob) is
/// denied under it. The denial's text names the ANCESTOR anchor path, never
/// bob. The creation is refused at the call, so the text reaches bob only in
/// the JSON problem body and no record carries it.
fn sec_b2_governed_tree_admission_denied_anchor_branch_is_refused_at_the_call_and_unlogged() {
    let Some(runner) = js_runner() else { return };
    let host = HostProc::start(&[
        ("RESTACT_JS_RUNNER_WASM", runner.to_str().expect("utf8")),
        ("RESTACT_POLICY_INHERITANCE", "1"),
        ("RESTACT_TRUSTED_IDENTITY_HEADER", ID_HEADER),
        ("RESTACT_OBJECT_BINDING", "implicit"),
    ]);
    // alice's governing anchor at a path carrying a raw newline, and a stored object under it.
    write_state_file(
        &host.data_dir,
        FORGED_PATH_RAW,
        br#"{"$owner":"alice","$policy":"{\"inherit\":true,\"read\":[\"public\"],\"write\":[\"owner\"],\"delete\":[\"owner\"]}"}"#,
    );
    write_state_file(&host.data_dir, &format!("{FORGED_PATH_RAW}/c"), UNOWNED);
    assert_eq!(
        host.deploy_js_with(
            "things/{a}/{b}:touch",
            TOUCH_JS,
            // born private (ADR-0108): bob must be able to execute it
            &[("exec", "public")],
            Some((ID_HEADER, "alice"))
        ),
        201
    );
    // bob (not the anchor's owner, but admitted to READ it) is refused both ways: by the gate's
    // own text on the data plane, and at a verb's bound write. The barrier follows both.
    let (status, body) = body_of(
        http()
            .put(&format!("{}/act/{FORGED_PATH_WIRE}/c", host.base))
            .header(ID_HEADER, "bob")
            .header("Content-Type", "application/json")
            .send(r#"{"a":"c"}"#),
    );
    assert_eq!(status, 403, "{body}");
    assert!(!body.contains('\n'), "the problem body is JSON: no raw newline: {body:?}");
    assert!(
        body.contains(&format!("may not create objects under governed prefix '{FORGED_PATH_JSON}'")),
        "presence control missing; the refusal names the anchor to a reader: {body}"
    );
    let (status, body) = host.post_with(&format!("{FORGED_PATH_WIRE}/c:touch"), "", Some((ID_HEADER, "bob")));
    assert!(body.contains(&format!("may not write '{FORGED_PATH_JSON}/c'")), "{body}");
    assert_refused_at_the_call_and_unlogged(&host, status, &body, "ctl:go", Some((ID_HEADER, "bob")));
}

/// Replace `objects.log` with a non-empty DIRECTORY: `put_attrs` reads the
/// index before it writes anything, and that read fails (EISDIR) -- as root
/// too (a `chmod` fixture would not) -- so the write is refused and nothing
/// lands.
fn block_the_object_index(data_dir: &Path) {
    let oj = data_dir.join("store").join("objects.log");
    if oj.exists() {
        std::fs::remove_file(&oj).expect("remove objects.log");
    }
    std::fs::create_dir_all(oj.join("blocker")).expect("objects.log as a non-empty dir");
}

/// The index fault a blocked `objects.log` raises, os-error masked: the store
/// refuses to read a damaged index and names the file (an operator-visible host
/// path, the same one the boot refusal names), never the caller's path.
fn blocked_index_fault(data_dir: &Path) -> String {
    format!(
        "{} cannot be read (Is a directory (os error #)); the file was left untouched",
        data_dir.join("store").join("objects.log").display()
    )
}

/// `wasm_exec.rs:824` -- `put_attrs` failed for the caller's path.
fn sec_p1_persist_failed_is_one_escaped_record() {
    let Some(runner) = js_runner() else { return };
    let host = HostProc::start(&[("RESTACT_JS_RUNNER_WASM", runner.to_str().expect("utf8"))]);
    assert_eq!(host.deploy_js("things/{id}:touch", TOUCH_JS), 201);
    write_state_file(&host.data_dir, FORGED_PATH_RAW, UNOWNED);
    block_the_object_index(&host.data_dir);
    assert_unavailable(host.post(&format!("{FORGED_PATH_WIRE}:touch"), ""));
    let stderr = host.stderr_when(record_seen("warning: object-data persist failed for 'things/x"));
    assert_one_escaped_record(
        &stderr,
        &format!(
            "warning: object-data persist failed for '{FORGED_PATH_ESC}': {}",
            blocked_index_fault(&host.data_dir)
        ),
        true,
    );
}

fn sec_p1_persist_failed_ordinary_path_byte_identical() {
    let Some(runner) = js_runner() else { return };
    let host = HostProc::start(&[("RESTACT_JS_RUNNER_WASM", runner.to_str().expect("utf8"))]);
    assert_eq!(host.deploy_js("things/{id}:touch", TOUCH_JS), 201);
    block_the_object_index(&host.data_dir);
    assert_unavailable(host.post("things/plain:touch", ""));
    let expected =
        format!("warning: object-data persist failed for 'things/plain': {}", blocked_index_fault(&host.data_dir));
    let stderr = host.stderr_when(|s| has_masked_line(s, &expected));
    assert!(has_masked_line(&stderr, &expected), "expected {expected:?} (os-error masked); full stderr:\n{stderr}");
}

/// A state file for `path` holding `content` (the host names state files by
/// the path's sha256).
fn write_state_file(data_dir: &Path, path: &str, content: &[u8]) {
    let state = data_dir.join("store").join("state");
    std::fs::create_dir_all(&state).expect("mkdir state");
    std::fs::write(state.join(format!("{}.json", sha256_hex(path.as_bytes()))), content).expect("write state file");
}

const NOT_JSON: &[u8] = b"c7s-not-json";

/// The snapshot load of the caller's path failed (a non-JSON state file: `{e}` is serde's
/// position-only text here), so the invocation fails closed with one store-fault record.
fn sec_p1_snapshot_read_fault_is_one_escaped_record() {
    let Some(runner) = js_runner() else { return };
    let host = HostProc::start(&[("RESTACT_JS_RUNNER_WASM", runner.to_str().expect("utf8"))]);
    assert_eq!(host.deploy_js("things/{id}:touch", TOUCH_JS), 201);
    write_state_file(&host.data_dir, FORGED_PATH_RAW, NOT_JSON);
    assert_unavailable(host.post(&format!("{FORGED_PATH_WIRE}:touch"), ""));
    let stderr = host.stderr_when(record_seen("object store read failed for 'things/x"));
    assert_one_escaped_record(
        &stderr,
        &format!("object store read failed for '{FORGED_PATH_ESC}': expected value at line 1 column 1"),
        true,
    );
}

fn sec_p1_snapshot_read_fault_ordinary_path_byte_identical() {
    let Some(runner) = js_runner() else { return };
    let host = HostProc::start(&[("RESTACT_JS_RUNNER_WASM", runner.to_str().expect("utf8"))]);
    assert_eq!(host.deploy_js("things/{id}:touch", TOUCH_JS), 201);
    write_state_file(&host.data_dir, "things/plain", NOT_JSON);
    assert_unavailable(host.post("things/plain:touch", ""));
    let expected = "object store read failed for 'things/plain': expected value at line 1 column 1";
    let stderr = host.stderr_when(|s| has_line(s, expected));
    assert!(has_line(&stderr, expected), "expected {expected:?}; full stderr:\n{stderr}");
}

/// The same snapshot fault under `RESTACT_CONSISTENCY=atomic-invocation`; the commit never
/// runs. The commit-path lines' targets are pinned by a lib test.
fn sec_p1_snapshot_read_fault_atomic_is_one_escaped_record() {
    let Some(runner) = js_runner() else { return };
    let host = HostProc::start(&[
        ("RESTACT_JS_RUNNER_WASM", runner.to_str().expect("utf8")),
        ("RESTACT_CONSISTENCY", "atomic-invocation"),
    ]);
    assert_eq!(host.deploy_js("things/{id}:touch", TOUCH_JS), 201);
    write_state_file(&host.data_dir, FORGED_PATH_RAW, NOT_JSON);
    assert_unavailable(host.post(&format!("{FORGED_PATH_WIRE}:touch"), ""));
    let stderr = host.stderr_when(record_seen("object store read failed for 'things/x"));
    assert_one_escaped_record(
        &stderr,
        &format!("object store read failed for '{FORGED_PATH_ESC}': expected value at line 1 column 1"),
        true,
    );
}

fn sec_p1_snapshot_read_fault_atomic_ordinary_path_byte_identical() {
    let Some(runner) = js_runner() else { return };
    let host = HostProc::start(&[
        ("RESTACT_JS_RUNNER_WASM", runner.to_str().expect("utf8")),
        ("RESTACT_CONSISTENCY", "atomic-invocation"),
    ]);
    assert_eq!(host.deploy_js("things/{id}:touch", TOUCH_JS), 201);
    write_state_file(&host.data_dir, "things/plain", NOT_JSON);
    assert_unavailable(host.post("things/plain:touch", ""));
    let expected = "object store read failed for 'things/plain': expected value at line 1 column 1";
    let stderr = host.stderr_when(|s| has_line(s, expected));
    assert!(has_line(&stderr, expected), "expected {expected:?}; full stderr:\n{stderr}");
}

/// A hook that writes its own object recurses until `MAX_HOOK_DEPTH`.
const SELF_WRITING_HOOK: &str = r#"function invoke(i){ obj.set("n", String(Date.now())); return "ok"; }"#;

/// `wasm_exec.rs:440` -- the hook depth skip names the CALLER's written path.
fn sec_p1_hook_max_depth_is_one_escaped_record() {
    let Some(runner) = js_runner() else { return };
    let host = HostProc::start(&[("RESTACT_JS_RUNNER_WASM", runner.to_str().expect("utf8"))]);
    assert_eq!(host.deploy_js("things/{id}:onChange", SELF_WRITING_HOOK), 201);
    write_state_file(&host.data_dir, FORGED_PATH_RAW, UNOWNED);
    assert_eq!(host.put_json(FORGED_PATH_WIRE, r#"{"a":"c"}"#, None), 204, "change (onChange recurses)");
    let stderr = host.stderr_when(record_seen("[hook things/x"));
    assert_one_escaped_record(
        &stderr,
        &format!("[hook {FORGED_PATH_ESC}:onChange] not fired: max hook depth 4 reached"),
        true,
    );
}

fn sec_p1_hook_max_depth_ordinary_path_byte_identical() {
    let Some(runner) = js_runner() else { return };
    let host = HostProc::start(&[("RESTACT_JS_RUNNER_WASM", runner.to_str().expect("utf8"))]);
    assert_eq!(host.deploy_js("things/{id}:onChange", SELF_WRITING_HOOK), 201);
    assert_eq!(host.put_json("things/plain", r#"{"a":"b"}"#, None), 201);
    assert_eq!(host.put_json("things/plain", r#"{"a":"c"}"#, None), 204);
    let expected = "[hook things/plain:onChange] not fired: max hook depth 4 reached";
    let stderr = host.stderr_when(|s| has_line(s, expected));
    assert!(has_line(&stderr, expected), "expected {expected:?}; full stderr:\n{stderr}");
}

const ID_HEADER: &str = "x-c7s-user";

/// Registrant `owner` deploys a lifecycle hook (its one allowed call, `RESTACT_QUOTA_CALLS=1`, is
/// the deploy), then a DIFFERENT principal's write fires it: the registrant is over quota. With
/// `stored`, the object is put into the store first and the write changes it (`onChange`);
/// without, the write creates it (`onCreate`).
fn hook_over_quota(owner: &str, raw_path: &str, stored: Option<&str>) -> String {
    let Some(runner) = js_runner() else {
        return String::new();
    };
    let host = HostProc::start(&[
        ("RESTACT_JS_RUNNER_WASM", runner.to_str().expect("utf8")),
        ("RESTACT_QUOTA_CALLS", "1"),
        ("RESTACT_TRUSTED_IDENTITY_HEADER", ID_HEADER),
        ("RESTACT_OBJECT_BINDING", "implicit"),
        // The space in the registrant's header value is the point of this test; an
        // external subject with whitespace is refused by default (restact#325).
        ("RESTACT_EXTERNAL_SUBJECT_ALLOW", "whitespace"),
    ]);
    let (hook, answer) = if stored.is_some() { ("onChange", 204) } else { ("onCreate", 201) };
    assert_eq!(
        host.deploy_js_with(
            &format!("things/{{id}}:{hook}"),
            r#"function invoke(i){ return "ok"; }"#,
            &[],
            Some((ID_HEADER, owner))
        ),
        201
    );
    if let Some(path) = stored {
        write_state_file(&host.data_dir, path, br#"{"$owner":"writer","$policy":"{\"read\":[\"public\"]}","a":"a"}"#);
    }
    // The hook runs as its registrant, who must be able to read the object.
    let body = r#"{"a":"b","$policy":{"read":["public"]}}"#;
    assert_eq!(host.put_json(raw_path, body, Some((ID_HEADER, "writer"))), answer);
    // True before the fix (the split record's second half) and after (the
    // one escaped record) alike.
    host.stderr_when(|s| s.contains("[hook things/") && s.lines().any(|l| l.ends_with("over quota")))
}

/// `wasm_exec.rs:452` -- names the caller's path AND the registrant's
/// principal label (a trusted-header value; a space in it is a field
/// boundary to a naive reader, the c7a principal precedent). A fix that
/// escapes only one of the two stays RED here.
fn sec_p1_hook_over_quota_path_and_owner_are_one_escaped_record() {
    if js_runner().is_none() {
        return;
    }
    let stderr = hook_over_quota("owner c7s", FORGED_PATH_WIRE, Some(FORGED_PATH_RAW));
    assert_one_escaped_record(
        &stderr,
        &format!("[hook {FORGED_PATH_ESC}:onChange] not fired: registrant 'owner\\x20c7s' over quota"),
        true,
    );
}

fn sec_p1_hook_over_quota_ordinary_path_and_owner_byte_identical() {
    if js_runner().is_none() {
        return;
    }
    let stderr = hook_over_quota("ownerc7s", "things/plain", None);
    let expected = "[hook things/plain:onCreate] not fired: registrant 'ownerc7s' over quota";
    assert!(has_line(&stderr, expected), "expected {expected:?}; full stderr:\n{stderr}");
}

const THROWING_HOOK: &str = r#"function invoke(i){ throw new Error("hookboom"); }"#;

/// `wasm_exec.rs:489` -- `[hook {route}] not fired: {e}`; `route` is the
/// caller's path plus the hook name. The guest error itself is a
/// multi-line QuickJS trace (see the header's unpinned residual), so this
/// pin keys on the record's HEAD line.
/// ADR-0100 D10: the
/// guest's thrown error text -- a multi-line QuickJS stack trace -- is
/// escaped to ONE line via `escape_for_audit` (closes the newline vector;
/// leaves spaces alone, since nothing follows this field), the same
/// treatment the `[guest …]` audit line already gets. This test now pins the
/// FULL escaped record (the stack-trace suffix included), not just its head.
fn sec_p1_hook_not_fired_route_is_one_escaped_record() {
    let Some(runner) = js_runner() else { return };
    let host = HostProc::start(&[("RESTACT_JS_RUNNER_WASM", runner.to_str().expect("utf8"))]);
    assert_eq!(host.deploy_js("things/{id}:onChange", THROWING_HOOK), 201);
    write_state_file(&host.data_dir, FORGED_PATH_RAW, UNOWNED);
    assert_eq!(host.put_json(FORGED_PATH_WIRE, r#"{"a":"c"}"#, None), 204);
    let stderr = host.stderr_when(|s| record_seen("[hook things/x")(s) && s.contains("at invoke ("));
    assert_one_escaped_record(
        &stderr,
        &format!(
            "[hook {FORGED_PATH_ESC}:onChange] not fired: script-error: Error: hookboom\\x0a    at invoke (eval_script:1:31)\\x0a"
        ),
        true,
    );
}

/// The ordinary-route control: an UNFORGED route's guest error text still
/// gets the SAME escape treatment (the real `\n` stack-trace newline becomes
/// `\x0a`, so this is now a single stderr line, not the three-line block a
/// raw guest error would print) -- proving the escape fix applies uniformly,
/// not only when a forged marker is present.
fn sec_p1_hook_not_fired_ordinary_route_single_escaped_record() {
    let Some(runner) = js_runner() else { return };
    let host = HostProc::start(&[("RESTACT_JS_RUNNER_WASM", runner.to_str().expect("utf8"))]);
    assert_eq!(host.deploy_js("things/{id}:onCreate", THROWING_HOOK), 201);
    assert_eq!(host.put_json("things/plain", r#"{"a":"b"}"#, None), 201);
    let expected = "[hook things/plain:onCreate] not fired: script-error: Error: hookboom\\x0a    at invoke (eval_script:1:31)\\x0a";
    let stderr = host.stderr_when(|s| has_line(s, expected));
    assert!(
        has_line(&stderr, expected),
        "expected the byte-identical (now single-line, escaped) record {expected:?}; full stderr:\n{stderr}"
    );
    // The unescaped multi-line form must never appear -- the fix is not a
    // no-op that leaves the raw newline in place alongside an escaped copy.
    assert!(
        !stderr.contains("hookboom\n    at invoke"),
        "the guest's raw multi-line error text must never reach stderr unescaped; full stderr:\n{stderr}"
    );
}

// ─────────────────────────────────────────────────────────────────────────
// ADR-0100 D10 (guest-error-text residual): a GUEST can put its own
// raw newline directly in the THROWN error text (not merely in a route/
// object-path the host echoes) -- e.g. `throw new Error("x\nfatal ...")`.
// Two independent live pins below drive this through the two production
// call sites that print a guest-invocation error's `{e}` verbatim: a
// lifecycle HOOK (`wasm_exec.rs::fire_hook`) and a SCHEDULE firing
// (`registrations.rs::fire`). Both were RED before the `escape_for_audit`
// fix (the forged marker would have opened a second, attacker-authored
// stderr line starting `FORGED_PREFIX`); both are GREEN now.
// ─────────────────────────────────────────────────────────────────────────

/// A hook whose thrown Error's MESSAGE (not the caller's path) carries the
/// forged marker behind a raw newline.
const THROWING_HOOK_FORGED_MESSAGE: &str = r#"function invoke(i){ throw new Error("x\nfatal c7sforged"); }"#;

/// `wasm_exec.rs::fire_hook`'s `"not fired: {e}"` line: the guest's own
/// thrown Error MESSAGE (not merely its object path) carries a raw newline
/// plus the forged marker. Before the escape fix this newline would have
/// opened a second, attacker-authored stderr line starting `FORGED_PREFIX`.
fn sec_p1_hook_error_message_newline_is_one_escaped_record() {
    let Some(runner) = js_runner() else { return };
    let host = HostProc::start(&[("RESTACT_JS_RUNNER_WASM", runner.to_str().expect("utf8"))]);
    assert_eq!(host.deploy_js("c7shookmsg/{id}:onCreate", THROWING_HOOK_FORGED_MESSAGE), 201);
    assert_eq!(host.put_json("c7shookmsg/plain", r#"{"a":"b"}"#, None), 201);
    let stderr = host.stderr_when(|s| s.contains(MARK));
    assert_one_escaped_record(
        &stderr,
        "[hook c7shookmsg/plain:onCreate] not fired: script-error: Error: x\\x0afatal c7sforged",
        false,
    );
}

/// A schedule target whose thrown Error's MESSAGE carries the forged marker
/// behind a raw newline. Driven the same way as
/// `adr0100_b6_c1_registrations_events.rs`'s `b6c1_firing_failed_stderr_
/// byte_identical` -- `RESTACT_SCHEDULE_MIN_INTERVAL_SECS=1` +
/// `POST /act/schedules` -- but this time the target THROWS instead of
/// mismatching kinds, so `registrations.rs::fire`'s `Ok(Err(e))` arm
/// carries the guest's own multi-line message.
fn sec_p1_schedule_firing_failed_error_message_newline_is_one_escaped_record() {
    let Some(runner) = js_runner() else { return };
    let host = HostProc::start(&[
        ("RESTACT_JS_RUNNER_WASM", runner.to_str().expect("utf8")),
        ("RESTACT_SCHEDULE_MIN_INTERVAL_SECS", "1"),
    ]);
    assert_eq!(host.deploy_js("c7ssched:go", THROWING_HOOK_FORGED_MESSAGE), 201);
    let (status, id) = host.post_schedule(r#"{"target":"c7ssched:go","intervalSeconds":1}"#);
    assert_eq!(status, 201);
    let id = id.expect("Location header must carry the schedule id");
    let stderr = host.stderr_when(|s| s.contains(MARK));
    // intervalSeconds=1 can fire again before the snapshot lands on a slow runner
    // (restact#437): every marker line must be a whole escaped record, at least one.
    assert_escaped_records_repeating(
        &stderr,
        &format!("[schedule {id} -> c7ssched:go] firing failed: script-error: Error: x\\x0afatal c7sforged"),
        false,
    );
}

// The ruling-6 CONTROL ("single-line guest error text stays byte-identical")
// lives as a DIRECT unit test on `escape_for_audit` itself --
// `escape_for_audit_is_a_byte_identical_no_op_with_no_control_bytes` in
// `host/src/egress.rs`'s `mod tests` -- not here. `escape_for_audit` is
// `pub(crate)`, unreachable from this external test binary, and a real guest
// `Error`'s `Display` always appends `\n<stack>` once quickjs captures one
// (the `hookboom` precedent above), so no LIVE drive through this harness can
// produce a stack-free guest error text to assert byte-identity against --
// only a direct call on the function reached by both fixes above can.

// ── F-1: lifecycle.rs's rehydration lines, a DEPLOYER-chosen route ────────
// Presence controls for ordinary routes (byte-identical today) are
// `adr0100_b6_c7b_final_sites.rs`'s `b6c7b_blob_missing_warning_byte_identical`,
// `b6c7b_blob_read_failed_warning_byte_identical` and
// `b6c7b_index_record_skip_warning_byte_identical` -- not duplicated here.

const FORGED_ROUTE: &str = "c7s\nfatal c7sforged:go";
const FORGED_ROUTE_ESC: &str = "c7s\\x0afatal\\x20c7sforged:go";

/// First boot: deploy one JS verb and stop, then rename its record to `FORGED_ROUTE` (a deploy
/// there is refused, ADR-0234; a stored verb still loads). Returns the store dir and the record's `sha256`.
fn store_with_forged_route(runner: &Path) -> (tempfile::TempDir, String) {
    const PLAIN_ROUTE: &str = "c7splain:go";
    let dir = private_tempdir::private_tempdir();
    {
        let host = HostProc::start_at(dir.path(), &[("RESTACT_JS_RUNNER_WASM", runner.to_str().expect("utf8"))]);
        assert_eq!(host.deploy_js(PLAIN_ROUTE, r#"function invoke(i){ return "ok"; }"#), 201, "F-1: the deploy lands");
    }
    let man_path = dir.path().join("store").join("deployments.json");
    let mut man: serde_json::Value = serde_json::from_slice(&std::fs::read(&man_path).expect("read deployments.json"))
        .expect("deployments.json is JSON");
    let rec = man
        .as_array_mut()
        .expect("array")
        .iter_mut()
        .find(|r| r["route"] == PLAIN_ROUTE)
        .expect("a record for the deployed route");
    rec["route"] = serde_json::Value::String(FORGED_ROUTE.to_string());
    let sha = rec["sha256"].as_str().expect("sha256").to_string();
    std::fs::write(&man_path, serde_json::to_vec(&man).expect("serialize")).expect("write deployments.json");
    (dir, sha)
}

fn restart_over(dir: &Path, runner: &Path, stem: &str) -> String {
    let host = HostProc::start_at(dir, &[("RESTACT_JS_RUNNER_WASM", runner.to_str().expect("utf8"))]);
    host.stderr_when(record_seen(stem))
}

/// `lifecycle.rs:307` -- `warning: blob {sha} missing for '{route}'`.
fn sec_p1_f1_blob_missing_route_is_one_escaped_record() {
    let Some(runner) = js_runner() else { return };
    let (dir, sha) = store_with_forged_route(&runner);
    std::fs::remove_file(dir.path().join("store").join("blobs").join(format!("{sha}.wasm"))).expect("delete the blob");
    let stderr = restart_over(dir.path(), &runner, &format!("warning: blob {sha} missing for 'c7s"));
    assert_one_escaped_record(&stderr, &format!("warning: blob {sha} missing for '{FORGED_ROUTE_ESC}'"), true);
}

/// `lifecycle.rs:314` -- `warning: blob read failed for '{route}': {e}`.
fn sec_p1_f1_blob_read_failed_route_is_one_escaped_record() {
    let Some(runner) = js_runner() else { return };
    let (dir, sha) = store_with_forged_route(&runner);
    const CORRUPT: &[u8] = b"c7s-corrupt";
    std::fs::write(dir.path().join("store").join("blobs").join(format!("{sha}.wasm")), CORRUPT)
        .expect("corrupt the blob");
    let stderr = restart_over(dir.path(), &runner, "warning: blob read failed for 'c7s");
    assert_one_escaped_record(
        &stderr,
        &format!(
            "warning: blob read failed for '{FORGED_ROUTE_ESC}': blob {sha} failed content-address verification (on-disk hash {})",
            sha256_hex(CORRUPT)
        ),
        true,
    );
}

/// `lifecycle.rs:299` -- `warning: skip '{route}': {e:?}` (the retired
/// core-module refusal, `adr0100_b6_c7b_final_sites.rs`'s fixture).
fn sec_p1_f1_index_record_skip_route_is_one_escaped_record() {
    let Some(runner) = js_runner() else { return };
    let (dir, _) = store_with_forged_route(&runner);
    const NOT_A_COMPONENT: &[u8] = b"c7s-not-a-component";
    let h = sha256_hex(NOT_A_COMPONENT);
    std::fs::write(dir.path().join("store").join("blobs").join(format!("{h}.wasm")), NOT_A_COMPONENT)
        .expect("write blob");
    let man_path = dir.path().join("store").join("deployments.json");
    let mut man: serde_json::Value = serde_json::from_slice(&std::fs::read(&man_path).expect("read")).expect("json");
    let rec = man.as_array_mut().expect("array").iter_mut().find(|r| r["route"] == FORGED_ROUTE).expect("record");
    rec["sha256"] = serde_json::Value::String(h);
    rec["source_sha256"] = serde_json::Value::Null;
    std::fs::write(&man_path, serde_json::to_vec(&man).expect("serialize")).expect("write deployments.json");
    let stderr = restart_over(dir.path(), &runner, "warning: skip 'c7s");
    assert_one_escaped_record(
        &stderr,
        &format!(
            "warning: skip '{FORGED_ROUTE_ESC}': InvalidComponent(\"uses the retired core-module execution path; re-deploy as wasm or text/javascript\")"
        ),
        true,
    );
}

// ── P-1, undriven sites: a source scan ────────────────────────────────────

/// Each undriven needs-fix site: `(file under host/src, a unique fragment of
/// its message literal, the value expression that must be escaped)`.
const UNDRIVEN: &[(&str, &str, &str)] = &[
    ("http_verb/request.rs", "warning: the stored verb '", "v.route"),
    ("wasm_exec/data.rs", "blob pin release failed for", "path"),
    ("wasm_exec/data.rs", "store refused to remove verb", "route"),
    ("wasm_exec/data.rs", "object-binding: refused delete of '", "first"),
    ("wasm_exec.rs", "object-data persist skipped for '{key}' (reload failed", "key"),
    ("wasm_exec.rs", "object-data persist failed for '{key}'", "key"),
    ("wasm_exec.rs", "dropped a racing undeclared write to", "name"),
    ("wasm_exec.rs", "dropped a racing undeclared write to", "object_path"),
    ("wasm_exec.rs", "became inadmissible under the lock", "key"),
    ("wasm_exec.rs", "over the size caps", "key"),
    ("wasm_exec/lifecycle.rs", "registry reload of '{route}'", "route"),
    ("pg/coordinator.rs", "deployment NOTIFY for '{route}'", "route"),
    ("pg/shared.rs", "async-op get failed for '{id}'", "id"),
    ("pg/shared.rs", "async-op cancel failed for '{id}'", "id"),
    ("pg/shared.rs", "read_failed fail_open=true tenant={tenant}", "tenant"),
    ("pg/shared.rs", "quota debit failed for '{tenant}'", "tenant"),
    ("registrations.rs", "not fired: registrant '{}' over quota", "owner"),
    ("registrations.rs", "firing failed: {e}", "target"),
];

/// The site's enclosing `tracing::<lvl>!(…)` call text plus the 40 source
/// lines before it (where a `let x = escape_field(x);` rebinding lives).
fn call_and_prelude(src: &str, fragment: &str) -> (String, String) {
    let hits: Vec<usize> = src.match_indices(fragment).map(|(i, _)| i).collect();
    assert_eq!(hits.len(), 1, "fragment {fragment:?} must occur exactly once (moved or reworded?)");
    let at = hits[0];
    let start = src[..at].rfind("tracing::").unwrap_or_else(|| panic!("no tracing:: call before {fragment:?}"));
    let mut depth = 0i32;
    let mut end = start;
    for (i, c) in src[start..].char_indices() {
        match c {
            '(' => depth += 1,
            ')' => {
                depth -= 1;
                if depth == 0 {
                    end = start + i + 1;
                    break;
                }
            }
            _ => {}
        }
    }
    let call = src[start..end].to_string();
    let line_start = src[..start].rfind('\n').unwrap_or(0);
    let prelude_start = src[..line_start].match_indices('\n').rev().nth(39).map_or(0, |(i, _)| i);
    (call, src[prelude_start..start].to_string())
}

/// True iff some `escape_field(…)` argument list in `text` mentions `value`.
fn escapes(text: &str, value: &str) -> bool {
    text.match_indices("escape_field(").any(|(i, m)| {
        let args = &text[i + m.len()..];
        let mut depth = 1i32;
        let mut end = args.len();
        for (j, c) in args.char_indices() {
            match c {
                '(' => depth += 1,
                ')' => {
                    depth -= 1;
                    if depth == 0 {
                        end = j;
                        break;
                    }
                }
                _ => {}
            }
        }
        args[..end].contains(value)
    })
}

/// These sites cannot be driven cheaply (see the header). The structural
/// requirement: the named value reaches the message through
/// `escape_field`, either inside the call, or rebound through a `let` in
/// the SAME statement-scope as the call -- not merely somewhere in the
/// 40-line prelude window. RED now: no such site escapes anything.
///
/// Review m-3: a plain "any `let` in the window" scan is
/// maskable -- a SIBLING branch's own escaping `let` (for the SAME value
/// name, e.g. `wasm_exec.rs`'s "final property" and "racing undeclared
/// write" arms both rebind `name`/`object_path_esc`) sits inside the same
/// 40-line window and falsely satisfies this site even after ITS OWN `let`
/// is deleted and the call is fed the raw value (the reviewer's MUT-D/
/// MUT-E). The fix: scan the prelude NEAREST-LINE-FIRST (reverse order) and
/// stop the instant a bare scope-closing `}` line is crossed -- a sibling
/// branch is only reachable by crossing the `}` that closes ITS enclosing
/// block, so this correctly excludes it while every real site's own `let`
/// (always in the same block, at most a few comment lines above its call)
/// is still found before any such boundary.
/// Review Round 2, R2-m1: a plain "some escaping `let` for
/// `value` exists somewhere in the nearest scope" check (round 1's
/// `escaping_let_in_same_scope`, since removed) never checks that the CALL
/// actually interpolates THAT let's own binding. A call can still be fed
/// the raw, un-escaped value while an
/// unrelated (or even shadowed-away) escaping `let` for the same source
/// value sits above it (the reviewer's MUT-J: the escaping `let` for
/// `object_path_esc` stays, but the call is fed raw `d.object_path`
/// instead). This returns the escaping `let`'s LHS binding name (e.g.
/// `"object_path_esc"`, or `"name"` for a shadowing rebind) so the caller
/// can additionally require that name appear in the call text itself.
fn escaping_let_binding_in_same_scope(prelude: &str, value: &str) -> Option<String> {
    prelude.lines().rev().take_while(|l| l.trim() != "}").find(|l| l.contains("let ") && escapes(l, value)).and_then(
        |l| {
            let after_let = l.trim_start().strip_prefix("let ")?;
            let name = after_let.split(|c: char| c == '=' || c == ':' || c.is_whitespace()).find(|s| !s.is_empty())?;
            Some(name.to_string())
        },
    )
}

/// True iff `name` occurs in `text` as a whole, STANDALONE identifier (not
/// as a substring of a longer one, and not as a field-access suffix) -- so
/// a binding `object_path_esc` is never satisfied by a call that only
/// mentions `object_path` (the shorter, UNESCAPED source value MUT-J feeds
/// raw), AND a binding `target` is never satisfied by `rec.target` (the
/// shorter, UNESCAPED raw field access MUT-M feeds instead of the escaped
/// local variable of the same name -- the review R3-m3: a `.` is
/// not an identifier character, so the OLD boundary check alone treated
/// `.target` as a standalone match for `target`, and `contains_identifier`
/// accepted a raw field read as if it were the escaped binding).
fn contains_identifier(text: &str, name: &str) -> bool {
    fn is_ident_char(c: char) -> bool {
        c.is_alphanumeric() || c == '_'
    }
    text.match_indices(name).any(|(i, _)| {
        let before_ok = text[..i].chars().next_back().is_none_or(|c| !is_ident_char(c) && c != '.');
        let after_ok = text[i + name.len()..].chars().next().is_none_or(|c| !is_ident_char(c));
        before_ok && after_ok
    })
}

/// The part of a `tracing::LEVEL!(…)` call's text AFTER its format-string
/// literal's closing quote -- i.e. the trailing, comma-separated argument
/// list. the review R3-m3 (second half): every one of these calls
/// opens with `target: …` (and sometimes other keyword parameters) BEFORE
/// the format string, so a plain [`contains_identifier`] scan over the
/// WHOLE call text matches the macro's OWN `target:` keyword itself for
/// `name == "target"`, independent of whatever the trailing arguments
/// actually interpolate -- a second, unrelated way MUT-M's `rec.target`
/// substitution stayed masked (the dot-adjacency fix on `contains_identifier`
/// alone reaches only the FIRST way). Restricting the search to strictly
/// after the message literal removes every keyword-parameter false
/// positive, because a keyword parameter is syntactically ALWAYS emitted
/// before the format string in every call this crate writes.
fn args_after_message(call: &str) -> &str {
    let Some(start) = call.find('"') else { return "" };
    let bytes = call.as_bytes();
    let mut i = start + 1;
    while i < bytes.len() {
        if bytes[i] == b'\\' {
            i += 2;
            continue;
        }
        if bytes[i] == b'"' {
            i += 1;
            break;
        }
        i += 1;
    }
    &call[i.min(call.len())..]
}

/// Review R3-m3, reproduced synthetically (no real source
/// file needed) -- MUT-M's exact shape: a `target: …` keyword parameter
/// BEFORE the format string, and a raw `rec.target` field read AFTER it,
/// standing in for the escaped local `target` binding the mutation deletes.
fn r3_m3_mut_m_shape_is_masked_by_a_whole_call_scan_but_caught_by_the_fix() {
    let call = r#"tracing::error!(
            target: crate::telemetry::facade::TARGET_GUEST_REGISTRATIONS,
            "[{} {} -> {}] firing failed: {e}",
            rec.kind, rec.id, rec.target
        )"#;
    let name = "target";
    assert!(
        contains_identifier(call, name),
        "documents the OLD masking mechanism: a whole-call scan matches the macro's own \
         `target:` keyword, independent of the raw `rec.target` substitution downstream"
    );
    let fixed = contains_identifier(args_after_message(call), name) || call.contains(&format!("{{{name}}}"));
    assert!(!fixed, "the fix must reject this call: `target` is never a standalone argument or a `{{target}}` capture");
}

/// The fix's two accepted shapes both still work: a bare trailing argument,
/// and a `{name}` inline capture inside the format string (the shape ten of
/// the eleven other UNDRIVEN sites use, e.g. `"…'{key}'…"`).
fn rebound_check_accepts_both_a_bare_trailing_argument_and_a_name_inline_capture() {
    let bare = "tracing::warn!(target: crate::telemetry::facade::TARGET_WASM, \"posture\", rec.kind, target)";
    assert!(contains_identifier(args_after_message(bare), "target") || bare.contains("{target}"));
    let capture = r#"tracing::warn!(target: crate::telemetry::facade::TARGET_WASM, "persist failed for '{key}'")"#;
    assert!(contains_identifier(args_after_message(capture), "key") || capture.contains("{key}"));
}

fn sec_p1_undriven_sites_route_their_value_through_escape_field() {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut missing = Vec::new();
    for (file, fragment, value) in UNDRIVEN {
        let src = std::fs::read_to_string(root.join(file)).unwrap_or_else(|e| panic!("read {file}: {e}"));
        let (call, prelude) = call_and_prelude(&src, fragment);
        let in_call = escapes(&call, value);
        // R2-m1: a rebound `let` only counts if the CALL itself interpolates
        // that let's own escaped binding -- not merely if such a `let`
        // exists somewhere in scope (see `escaping_let_binding_in_same_scope`).
        // R3-m3: the binding must appear either as a trailing POSITIONAL
        // argument (searched AFTER the format string only, so a `target: …`
        // -style keyword parameter before it can never be mistaken for one)
        // or as a `{name}` INLINE capture inside the format string itself
        // (`escapes_field`'s own captured-identifier callers, e.g.
        // `"…'{key}'…"`, never appear in the trailing argument list at all).
        let rebound = escaping_let_binding_in_same_scope(&prelude, value).is_some_and(|name| {
            contains_identifier(args_after_message(&call), &name) || call.contains(&format!("{{{name}}}"))
        });
        if !(in_call || rebound) {
            missing.push(format!("{file}: {fragment:?} -- `{value}` is interpolated unescaped"));
        }
    }
    assert!(missing.is_empty(), "P-1: {} undriven site value(s) not escaped:\n{}", missing.len(), missing.join("\n"));
}

// ═════════════════════════════════════════════════════════════════════════
// P-3 -- OIDC: JWKS URL userinfo and JWK key material
// ═════════════════════════════════════════════════════════════════════════

fn b64url(bytes: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out = String::new();
    for chunk in bytes.chunks(3) {
        let b = [chunk[0], *chunk.get(1).unwrap_or(&0), *chunk.get(2).unwrap_or(&0)];
        let n = (u32::from(b[0]) << 16) | (u32::from(b[1]) << 8) | u32::from(b[2]);
        for k in 0..=chunk.len() {
            out.push(T[((n >> (18 - 6 * k)) & 63) as usize] as char);
        }
    }
    out
}

/// A syntactically valid RS256 JWT carrying `kid: "k1"` -- enough to make
/// the verifier look the key up in the JWKS (the signature is never
/// reached on the paths below).
fn token_with_kid() -> String {
    let h = b64url(br#"{"alg":"RS256","kid":"k1","typ":"JWT"}"#);
    let p = b64url(br#"{"sub":"s","iss":"c7s-iss","aud":"c7s-aud","exp":9999999999}"#);
    format!("{h}.{p}.AAAA")
}

const OIDC_REJECT: &str = "auth: OIDC rejected token: ";

/// Boot with OIDC on `jwks_url`, present one token, and return stderr once
/// the rejection line is there.
fn oidc_reject(jwks_url: &str, json: bool) -> String {
    let mut env = vec![
        ("RESTACT_OIDC_ISSUER", "c7s-iss"),
        ("RESTACT_OIDC_AUDIENCE", "c7s-aud"),
        ("RESTACT_OIDC_JWKS_URL", jwks_url),
    ];
    if json {
        env.push(("RESTACT_LOG_FORMAT", "json"));
    }
    let host = HostProc::start(&env);
    let auth = format!("Bearer {}", token_with_kid());
    assert_eq!(host.get_with("/act", Some(("Authorization", &auth))).0, 401, "the token is refused");
    host.stderr_when(|s| s.contains(OIDC_REJECT))
}

/// `sentinel` is nowhere in `stderr` (text or JSON), while the line keyed
/// by `prefix` IS there (the same-payload presence control).
fn assert_absent_with_presence(stderr: &str, sentinel: &str, prefix: &str, json: bool) -> String {
    // ADR-0100 hardening fix round 1 (I-2, 2026-09-28):
    // the LEAK check runs BEFORE the presence check now, not after. Every
    // caller's `assert!`/`panic!` stops at the FIRST failure, so under the
    // old ordering a compound break (the presence line missing AND a
    // redaction dropped) always reported as a presence failure, masking
    // whether the leak check would independently have caught the same
    // break — several OpenBao pins that rely on this helper would show
    // "RED on the presence control only" no matter how badly a redaction
    // fix regressed. Checking the leak first means a genuine leak is what a
    // mutation run reports, not an artifact of assertion order.
    assert!(!stderr.contains(sentinel), "{sentinel:?} must never reach stderr; full stderr:\n{stderr}");
    if json {
        json_message_starting(stderr, prefix).unwrap_or_else(|| {
            panic!("presence control: no JSON event's message starts {prefix:?}; full stderr:\n{stderr}")
        })["message"]
            .as_str()
            .expect("message")
            .to_string()
    } else {
        stderr
            .lines()
            .find(|l| l.starts_with(prefix))
            .unwrap_or_else(|| panic!("presence control: no line starts {prefix:?}; full stderr:\n{stderr}"))
            .to_string()
    }
}

// (a) the boot `error:` for an insecure JWKS URL (`lib.rs:2000`).

const INSECURE_JWKS_ERROR: &str = "fatal: OIDC configuration: RESTACT_OIDC_JWKS_URL must be https://";

fn insecure_jwks_boot(url: &str, json: bool) -> String {
    let mut env =
        vec![("RESTACT_OIDC_ISSUER", "c7s-iss"), ("RESTACT_OIDC_AUDIENCE", "c7s-aud"), ("RESTACT_OIDC_JWKS_URL", url)];
    if json {
        env.push(("RESTACT_LOG_FORMAT", "json"));
    }
    // restact#415: the insecure URL now refuses boot, so run to the exit.
    let (code, stderr, _) = run_to_exit(&env);
    assert_eq!(code, Some(1), "an insecure JWKS URL must refuse boot; stderr:\n{stderr}");
    stderr
}

fn sec_p3_insecure_jwks_url_boot_error_never_carries_the_userinfo_password() {
    let stderr = insecure_jwks_boot("http://c7suser:SENTINELPW@jwks.c7s.example:8443/keys/jwks", false);
    let line = assert_absent_with_presence(&stderr, "SENTINELPW", INSECURE_JWKS_ERROR, false);
    assert!(line.contains("jwks.c7s.example:8443/keys/jwks"), "(c) the line still names host and path: {line:?}");
    assert!(!line.contains("c7suser"), "the whole userinfo is stripped, the user too: {line:?}");
}

fn sec_p3_json_format_insecure_jwks_url_boot_error_never_carries_the_userinfo_password() {
    let stderr = insecure_jwks_boot("http://c7suser:SENTINELPW@jwks.c7s.example:8443/keys/jwks", true);
    let msg = assert_absent_with_presence(&stderr, "SENTINELPW", INSECURE_JWKS_ERROR, true);
    assert!(msg.contains("jwks.c7s.example:8443/keys/jwks"), "(c) the event still names host and path: {msg:?}");
}

/// Narrower-fix variant: a USER-only userinfo (a token spelled as the
/// username is a credential too). A fix that strips only `:password`
/// stays RED here.
fn sec_p3_insecure_jwks_url_boot_error_never_carries_a_user_only_userinfo() {
    let stderr = insecure_jwks_boot("http://SENTINELUSER@jwks.c7s.example/keys/jwks", false);
    let line = assert_absent_with_presence(&stderr, "SENTINELUSER", INSECURE_JWKS_ERROR, false);
    assert!(line.contains("jwks.c7s.example/keys/jwks"), "(c) the line still names host and path: {line:?}");
}

/// Review m-2, RE-PINNED for Round 2's R2-B1 ruling (2026-09-24):
/// the round-1 wording here claimed "(c) host and path stay", which is the
/// OPPOSITE of the ruling -- a scheme-less URL has no real host at all
/// (`url::Url` parses "c7ru:SENTINEL@…" as cannot-be-a-base, no host), so
/// its lone `@` is unaccounted for and the whole thing must become the
/// fixed placeholder, never any of the input (this is the pin the round-2
/// review found had steered the round-1 implementer away from B-1(a)).
/// A SCHEME-LESS `RESTACT_OIDC_JWKS_URL` fails `jwks_url_is_secure` (not
/// `https://`, not loopback `http://`) and reaches this same fatal line.
fn sec_m2_insecure_jwks_url_boot_error_never_carries_a_scheme_less_urls_userinfo() {
    let stderr = insecure_jwks_boot("c7ru:SENTINEL@jwks.c7s.example/keys/jwks", false);
    let line = assert_absent_with_presence(&stderr, "SENTINEL", INSECURE_JWKS_ERROR, false);
    assert!(
        line.contains("<unparseable url>"),
        "an unparseable JWKS URL must print the fixed placeholder, never any of the input: {line:?}"
    );
}

/// Review Round 2, R2-B1: live proof at the stderr error-line
/// surface for a missing scheme colon (`url::Url::parse` fails outright --
/// `RelativeUrlWithoutBase`).
fn sec_r2b1_insecure_jwks_url_boot_error_returns_the_placeholder_for_a_missing_scheme_colon() {
    let stderr = insecure_jwks_boot("https//u:SENTPW@host.example/jwks", false);
    let line = assert_absent_with_presence(&stderr, "SENTPW", INSECURE_JWKS_ERROR, false);
    assert!(
        line.contains("<unparseable url>"),
        "an unparseable JWKS URL must print the fixed placeholder, never any of the input: {line:?}"
    );
}

/// Presence control, GREEN now: a URL with no userinfo prints today's
/// line byte for byte.
fn sec_p3_insecure_jwks_url_boot_error_without_userinfo_byte_identical() {
    let stderr = insecure_jwks_boot("http://jwks.c7s.example:8443/keys/jwks", false);
    let expected = "fatal: OIDC configuration: RESTACT_OIDC_JWKS_URL must be https:// (or http://localhost for dev/test): a plaintext \
                    JWKS fetch is MITM-able and would substitute the crypto trust root \
                    (got 'http://jwks.c7s.example:8443/keys/jwks')";
    assert!(has_line(&stderr, expected), "expected {expected:?}; full stderr:\n{stderr}");
}

// (a) the runtime `jwks unavailable: fetch:` line (ureq's error Display
// carries the whole URL). Loopback http is allowed, userinfo included.

const JWKS_FETCH: &str = "auth: OIDC rejected token: jwks unavailable: fetch: ";

fn sec_p3_jwks_fetch_error_never_carries_the_userinfo_password() {
    let closed = closed_port();
    let stderr = oidc_reject(&format!("http://c7suser:SENTINELPW@127.0.0.1:{closed}/keys/jwks"), false);
    let line = assert_absent_with_presence(&stderr, "SENTINELPW", JWKS_FETCH, false);
    assert!(line.contains(&format!("127.0.0.1:{closed}/keys/jwks")), "(c) host and path stay: {line:?}");
    assert!(!line.contains("c7suser"), "the whole userinfo is stripped: {line:?}");
}

fn sec_p3_json_format_jwks_fetch_error_never_carries_the_userinfo_password() {
    let closed = closed_port();
    let stderr = oidc_reject(&format!("http://c7suser:SENTINELPW@127.0.0.1:{closed}/keys/jwks"), true);
    let msg = assert_absent_with_presence(&stderr, "SENTINELPW", JWKS_FETCH, true);
    assert!(msg.contains(&format!("127.0.0.1:{closed}/keys/jwks")), "(c) host and path stay: {msg:?}");
}

// ═════════════════════════════════════════════════════════════════════════
// Review -- B-1 (ADR-0100 D10):
// `redact_url_in`'s raw-string replace only matches the userinfo's
// UNENCODED spelling. `ureq`'s `Transport` error `Display` always
// reproduces `url::Url`'s serialization of the request URL, which
// percent-encodes the WHATWG userinfo-percent-encode set
// (`: ; = @ [ \ ] ^ | / ?`, space, `"`, `< >`, backtick, `{ }`) -- so a
// password containing any of those bytes never matches the raw-prefix
// replace and rides through unredacted (only its special byte is
// re-spelled). Absence is keyed on the stem "SENTINEL" alone, never the
// full password: percent-encoding changes only the special byte, never the
// leading ASCII letters, so the stem survives under every encoding a
// (still-broken) fix could produce.
// ═════════════════════════════════════════════════════════════════════════

fn sec_b1_jwks_fetch_error_never_carries_a_percent_normalized_equals_sign_password() {
    let closed = closed_port();
    let stderr = oidc_reject(&format!("http://c7ru:SENTINEL=PW@127.0.0.1:{closed}/jwks"), false);
    let line = assert_absent_with_presence(&stderr, "SENTINEL", JWKS_FETCH, false);
    assert!(line.contains(&format!("127.0.0.1:{closed}/jwks")), "host and path stay: {line:?}");
}

fn sec_b1_jwks_fetch_error_never_carries_a_percent_normalized_colon_password() {
    let closed = closed_port();
    let stderr = oidc_reject(&format!("http://c7ru:SENTINEL:PW@127.0.0.1:{closed}/jwks"), false);
    let line = assert_absent_with_presence(&stderr, "SENTINEL", JWKS_FETCH, false);
    assert!(line.contains(&format!("127.0.0.1:{closed}/jwks")), "host and path stay: {line:?}");
}

fn sec_b1_jwks_fetch_error_never_carries_a_percent_normalized_at_sign_password() {
    let closed = closed_port();
    let stderr = oidc_reject(&format!("http://c7ru:SENTINEL@PW@127.0.0.1:{closed}/jwks"), false);
    let line = assert_absent_with_presence(&stderr, "SENTINEL", JWKS_FETCH, false);
    assert!(line.contains(&format!("127.0.0.1:{closed}/jwks")), "host and path stay: {line:?}");
}

fn sec_b1_json_format_jwks_fetch_error_never_carries_a_percent_normalized_equals_sign_password() {
    let closed = closed_port();
    let stderr = oidc_reject(&format!("http://c7ru:SENTINEL=PW@127.0.0.1:{closed}/jwks"), true);
    let msg = assert_absent_with_presence(&stderr, "SENTINEL", JWKS_FETCH, true);
    assert!(msg.contains(&format!("127.0.0.1:{closed}/jwks")), "host and path stay: {msg:?}");
}

/// The status-error branch (a loopback stub answering 404), user-only
/// userinfo: the narrower-fix variant on the runtime path.
fn sec_p3_jwks_status_error_never_carries_a_user_only_userinfo() {
    let stub = Stub::start(|_, _| (404, "{}".to_string()));
    let stderr = oidc_reject(&format!("http://SENTINELUSER@127.0.0.1:{}/keys/jwks", stub.port), false);
    let line = assert_absent_with_presence(&stderr, "SENTINELUSER", JWKS_FETCH, false);
    assert!(line.contains("404"), "(c) the status stays: {line:?}");
}

/// Presence control, GREEN now: no userinfo -> today's bytes.
fn sec_p3_jwks_status_error_without_userinfo_byte_identical() {
    let stub = Stub::start(|_, _| (404, "{}".to_string()));
    let stderr = oidc_reject(&format!("http://127.0.0.1:{}/keys/jwks", stub.port), false);
    let expected = format!("{JWKS_FETCH}http://127.0.0.1:{}/keys/jwks: status code 404", stub.port);
    assert!(has_line(&stderr, &expected), "expected {expected:?}; full stderr:\n{stderr}");
}

// (b) JWK key material: an `oct` key's `k` (`pin_algorithm`'s `{other:?}`),
// a numeric `k` (the `Other` variant's field dump), and a quoted JWKS body
// value (`parse: {e}`, serde's `Category::Data` quoting).

fn jwks_stub(body: &'static str) -> Stub {
    Stub::start(move |_, _| (200, body.to_string()))
}

const UNSUPPORTED_KEY: &str = "auth: OIDC rejected token: unsupported signing key: ";

fn sec_p3_oct_jwk_k_never_reaches_stderr() {
    let stub = jwks_stub(r#"{"keys":[{"kty":"oct","kid":"k1","k":"SENTINELKEYMATERIAL"}]}"#);
    let stderr = oidc_reject(&format!("http://127.0.0.1:{}/jwks", stub.port), false);
    assert_absent_with_presence(&stderr, "SENTINELKEYMATERIAL", UNSUPPORTED_KEY, false);
}

fn sec_p3_json_format_oct_jwk_k_never_reaches_stderr() {
    let stub = jwks_stub(r#"{"keys":[{"kty":"oct","kid":"k1","k":"SENTINELKEYMATERIAL"}]}"#);
    let stderr = oidc_reject(&format!("http://127.0.0.1:{}/jwks", stub.port), true);
    assert_absent_with_presence(&stderr, "SENTINELKEYMATERIAL", UNSUPPORTED_KEY, true);
}

/// Narrower-fix variant: a NUMERIC `k` parses as the `Other` variant, whose
/// Debug dumps every field. A fix that special-cases `OctetKey` stays RED.
fn sec_p3_numeric_jwk_k_never_reaches_stderr() {
    let stub = jwks_stub(r#"{"keys":[{"kty":"oct","kid":"k1","k":8675309424242}]}"#);
    let stderr = oidc_reject(&format!("http://127.0.0.1:{}/jwks", stub.port), false);
    assert_absent_with_presence(&stderr, "8675309424242", UNSUPPORTED_KEY, false);
}

/// A JWKS body value quoted by serde's `Category::Data` error.
fn sec_p3_jwks_parse_error_never_quotes_a_body_value() {
    let stub = jwks_stub(r#"{"keys":"SENTINELKEYMATERIAL"}"#);
    let stderr = oidc_reject(&format!("http://127.0.0.1:{}/jwks", stub.port), false);
    assert_absent_with_presence(
        &stderr,
        "SENTINELKEYMATERIAL",
        "auth: OIDC rejected token: jwks unavailable: parse: ",
        false,
    );
}

// ═════════════════════════════════════════════════════════════════════════
// B-1 -- the OIDC/JWKS success banner (B-1, `lib.rs:1110-
// 1114`, stdout): printed the configured issuer and JWKS URL VERBATIM,
// userinfo included, on every successful OIDC boot -- no request, no
// rejection needed; the banner fires as soon as config validation passes.
// Live proof: `RESTACT_OIDC_JWKS_URL=http://c7buser:
// C7BREV-SENTINEL-PW@127.0.0.1:1/jwks` printed the password on stdout.
// ═════════════════════════════════════════════════════════════════════════

const OIDC_BANNER: &str = "auth: OIDC/JWKS verification enabled (issuer '";

fn oidc_boot_stdout(issuer: &str, jwks_url: &str) -> String {
    let host = HostProc::start(&[
        ("RESTACT_OIDC_ISSUER", issuer),
        ("RESTACT_OIDC_AUDIENCE", "c7s-aud"),
        ("RESTACT_OIDC_JWKS_URL", jwks_url),
    ]);
    host.stdout_when(|s| s.contains(OIDC_BANNER))
}

fn sec_b1_oidc_banner_jwks_url_never_carries_the_userinfo_password() {
    let stdout = oidc_boot_stdout("https://issuer.c7s.example", "http://c7suser:SENTINELPW@127.0.0.1:1/jwks");
    let line = assert_absent_with_presence(&stdout, "SENTINELPW", OIDC_BANNER, false);
    assert!(line.contains("127.0.0.1:1/jwks"), "(c) host and path stay: {line:?}");
    assert!(!line.contains("c7suser"), "the whole userinfo is stripped, the user too: {line:?}");
}

fn sec_b1_oidc_banner_issuer_never_carries_the_userinfo_password() {
    let stdout = oidc_boot_stdout("https://c7suser:SENTINELPW@issuer.c7s.example", "http://127.0.0.1:1/jwks");
    let line = assert_absent_with_presence(&stdout, "SENTINELPW", OIDC_BANNER, false);
    assert!(line.contains("issuer.c7s.example"), "(c) the issuer host stays: {line:?}");
    assert!(!line.contains("c7suser"), "the whole userinfo is stripped, the user too: {line:?}");
}

/// The narrower-fix variant: a user-only userinfo (no `:password`) on the
/// JWKS URL -- a fix that only strips after a `:` stays RED.
fn sec_b1_oidc_banner_jwks_url_user_only_userinfo_never_reaches_stdout() {
    let stdout = oidc_boot_stdout("https://issuer.c7s.example", "http://SENTINELUSER@127.0.0.1:1/jwks");
    assert_absent_with_presence(&stdout, "SENTINELUSER", OIDC_BANNER, false);
}

/// Presence control, GREEN both before and after: no userinfo anywhere ->
/// today's bytes, byte for byte (the default header, `authorization`,
/// included).
/// Review m-2: `redact_url`'s authority scan ends at the
/// first `/`/`?`/`#` -- an UNENCODED one of those bytes inside the
/// userinfo itself (legal in a raw, not-yet-percent-encoded env value)
/// shortens `userinfo_prefix`'s authority slice before the closing `@`,
/// so the whole userinfo -- including this special byte and everything
/// before it -- is never recognized as userinfo at all and prints raw.
/// Rewritten for Round 2's R2-B1 ruling (2026-09-24): the round-1 pin here
/// asserted "(c) host and path stay" at this exact spot, which is the
/// OPPOSITE of ruling B-1(a)'s fixed `<unparseable url>` text -- the review
/// found this was the pin that steered the round-1 implementer into
/// building a lenient hand-scan fallback instead. `url::Url::parse` rejects
/// a raw, unencoded `#` inside the userinfo outright (`InvalidPort`, since
/// the authority is cut at the byte before it).
///
/// RE-TARGETED for F1 (ADR-0100 observability program, 2026-09-24):
/// `jwks_url_is_secure` now decides via `url::Url::parse` itself (the
/// hand-rolled string scan it replaced only ever checked the `https://`
/// prefix, so ANY string starting with it -- however malformed after that
/// -- was accepted as "secure"). This URL fails `url::Url::parse` outright
/// (the same `InvalidPort` this test's own doc comment already names), so
/// `jwks_url_is_secure` now correctly refuses it at BOOT instead of
/// accepting a URL that could never actually be dialed -- OIDC never
/// enables, so the success banner this test used to key on is never
/// printed at all. The security property this test exists to pin (the
/// secret userinfo never reaches ANY output, redacted to the fixed
/// `<unparseable url>` placeholder) is unchanged and, if anything, is now
/// enforced earlier and more strongly (no live JWKS-fetch path even
/// exists for this input); only the codepath moved, from the success
/// banner (`oidc_boot_stdout`/`OIDC_BANNER`) to the boot refusal
/// (`insecure_jwks_boot`/`INSECURE_JWKS_ERROR`) already covered by
/// `sec_m2_insecure_jwks_url_boot_error_never_carries_a_scheme_less_urls_userinfo`.
fn sec_m2_insecure_jwks_url_boot_error_never_carries_a_raw_hash_in_the_userinfo() {
    let stderr = insecure_jwks_boot("https://u:SENTINEL#PW@jwks.c7s.example/keys/jwks", false);
    let line = assert_absent_with_presence(&stderr, "SENTINEL", INSECURE_JWKS_ERROR, false);
    assert!(
        line.contains("<unparseable url>"),
        "an unparseable JWKS URL must print the fixed placeholder, never any of the input: {line:?}"
    );
}

/// RE-TARGETED for F1, same mechanism as the `#`-in-userinfo test above:
/// `url::Url::parse` fails this URL outright, so `jwks_url_is_secure`
/// refuses it at boot (never reaching the success banner) instead of the
/// old hand-scan's blind `https://`-prefix accept.
fn sec_m2_insecure_jwks_url_boot_error_never_carries_a_raw_question_mark_in_the_userinfo() {
    let stderr = insecure_jwks_boot("https://u:SENTINEL?PW@jwks.c7s.example/keys/jwks", false);
    let line = assert_absent_with_presence(&stderr, "SENTINEL", INSECURE_JWKS_ERROR, false);
    assert!(
        line.contains("<unparseable url>"),
        "an unparseable JWKS URL must print the fixed placeholder, never any of the input: {line:?}"
    );
}

/// Review Round 2, R2-B1: originally live proof at the stdout
/// banner surface for an unencoded slash inside the password
/// (`InvalidPort`). RE-TARGETED for F1, same mechanism as the two tests
/// above: this URL also fails `url::Url::parse` outright, so
/// `jwks_url_is_secure` now refuses it at BOOT (the success banner is never
/// printed) rather than accepting it on the old hand-scan's blind
/// `https://`-prefix match.
fn sec_r2b1_insecure_jwks_url_boot_error_never_carries_an_unencoded_slash_in_the_password() {
    let stderr = insecure_jwks_boot("https://u:SENT/PW@host.example/jwks", false);
    let line = assert_absent_with_presence(&stderr, "SENT", INSECURE_JWKS_ERROR, false);
    assert!(
        line.contains("<unparseable url>"),
        "an unparseable JWKS URL must print the fixed placeholder, never any of the input: {line:?}"
    );
}

/// Review Round 2, R2-B1: live proof at the stdout banner
/// surface for the ruling's own "@ unaccounted for" example -- a JWKS URL
/// that parses fine (host "u") but never recognizes any userinfo, even
/// though it carries a raw '@'.
fn sec_r2b1_oidc_banner_returns_the_placeholder_when_the_at_sign_is_unaccounted_for() {
    let stdout = oidc_boot_stdout("https://issuer.c7s.example", "https://u/SENTPW@host");
    let line = assert_absent_with_presence(&stdout, "SENTPW", OIDC_BANNER, false);
    assert!(
        line.contains("<unparseable url>"),
        "an unparseable JWKS URL must print the fixed placeholder, never any of the input: {line:?}"
    );
}

/// F1 review m-2 (Minor): the banner's parse-failure redaction branch was
/// reachable only through the JWKS URL argument -- no live pin fed an
/// UNPARSEABLE ISSUER into `oidc_boot_stdout`, even though the banner
/// (`lib.rs:1118`) redacts `cfg.issuer` through the exact same
/// `redact_url` call as `cfg.jwks_url` (`lib.rs:1116-1121`), and
/// `build_oidc_config` never validates or parses the issuer at all (it is
/// an opaque string compared against the token's `iss` claim, so a
/// syntactically-broken "URL" is a perfectly legal issuer value). Uses a
/// VALID, ACCEPTED loopback JWKS URL so OIDC actually enables and the
/// banner prints, with an issuer string that fails `url::Url::parse`
/// (a raw, unencoded '#' inside userinfo) to drive the SAME
/// `<unparseable url>` placeholder through the issuer field instead.
fn sec_m2_oidc_banner_issuer_never_carries_a_raw_hash_in_the_userinfo() {
    let stdout = oidc_boot_stdout("https://u:SENTINEL#PW@issuer.c7s.example", "http://127.0.0.1:1/jwks");
    let line = assert_absent_with_presence(&stdout, "SENTINEL", OIDC_BANNER, false);
    assert!(
        line.contains("<unparseable url>"),
        "an unparseable issuer must print the fixed placeholder, never any of the input: {line:?}"
    );
}

fn sec_b1_oidc_banner_without_userinfo_byte_identical() {
    let stdout = oidc_boot_stdout("https://issuer.c7s.example", "http://127.0.0.1:1/jwks");
    let expected = "auth: OIDC/JWKS verification enabled (issuer 'https://issuer.c7s.example', \
                     aud 'c7s-aud', header 'authorization', jwks 'http://127.0.0.1:1/jwks', roles claim 'roles', groups claim 'groups')";
    assert!(has_line(&stdout, expected), "expected {expected:?}; full stdout:\n{stdout}");
}

// ═════════════════════════════════════════════════════════════════════════
// P-4 -- OpenBao (`--features openbao`): URL userinfo and error bodies
// ═════════════════════════════════════════════════════════════════════════

#[cfg(feature = "openbao")]
mod openbao {
    use super::*;

    fn make_token_file() -> (tempfile::TempDir, String) {
        let dir = private_tempdir::private_tempdir();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).expect("chmod 0700");
        }
        let path = dir.path().join("token");
        std::fs::write(&path, b"s.c7s-dummy-token\n").expect("write token file");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).expect("chmod 0600");
        }
        let path_str = path.display().to_string();
        (dir, path_str)
    }

    fn boot_to_exit(url: &str, json: bool) -> (Option<i32>, String, String) {
        let (_dir, token) = make_token_file();
        let mut env = vec![("RESTACT_SECRETS_URL", url), ("RESTACT_SECRETS_TOKEN_FILE", token.as_str())];
        if json {
            env.push(("RESTACT_LOG_FORMAT", "json"));
        }
        run_to_exit(&env)
    }

    const BOOT_CHECK: &str = "fatal: RESTACT_SECRETS_URL OpenBao backend failed its boot check: ";
    /// ADR-0100 D2:
    /// the fatal line userinfo now gets refused with, before
    /// `parse_openbao_url`/any network call below can ever run.
    const USERINFO_REFUSED: &str = "fatal: RESTACT_SECRETS_URL carries userinfo";

    /// `secrets.rs:526` -- the URL (no mount path, so `parse_openbao_url`
    /// refuses it and ITS error quotes the URL a second time).
    ///
    /// ADR-0100 D2 SUPERSEDES this test's original path:
    /// userinfo now refuses at boot BEFORE `parse_openbao_url` is ever
    /// called (so the missing-mount-path error this test originally
    /// targeted can no longer fire for a userinfo-carrying URL at all). The
    /// original intent -- a userinfo password never reaches stderr -- is
    /// preserved via the stronger, earlier guarantee: the fatal message is
    /// entirely generic and never touches the configured URL's text.
    fn sec_p4_cannot_open_fatal_never_carries_the_userinfo_password() {
        let (code, stderr, _) = boot_to_exit("http://c7suser:SENTINELPW@127.0.0.1:1", false);
        assert_eq!(code, Some(1), "stderr:\n{stderr}");
        let line = assert_absent_with_presence(&stderr, "SENTINELPW", USERINFO_REFUSED, false);
        assert!(line.contains("RESTACT_SECRETS_URL"), "the fatal line names the variable: {line:?}");
        assert!(!line.contains("c7suser"), "the whole userinfo is stripped (never even echoed): {line:?}");
    }

    fn sec_p4_json_format_cannot_open_fatal_never_carries_the_userinfo_password() {
        let (code, stderr, _) = boot_to_exit("http://c7suser:SENTINELPW@127.0.0.1:1", true);
        assert_eq!(code, Some(1), "stderr:\n{stderr}");
        assert_absent_with_presence(&stderr, "SENTINELPW", USERINFO_REFUSED, true);
    }

    /// Narrower-fix variant: user-only userinfo. Also superseded by A2 --
    /// see the sibling test above for the full rationale.
    fn sec_p4_cannot_open_fatal_never_carries_a_user_only_userinfo() {
        let (code, stderr, _) = boot_to_exit("http://SENTINELUSER@127.0.0.1:1", false);
        assert_eq!(code, Some(1), "stderr:\n{stderr}");
        assert_absent_with_presence(&stderr, "SENTINELUSER", USERINFO_REFUSED, false);
    }

    /// Review Round 2, R2-B1: live proof at the secrets fatal
    /// line -- NOT `CANNOT_OPEN` (that path never fires for these: `vault+
    /// https`/`s3` are neither `file:` nor `http(s)://`, so `secrets.rs`'s
    /// scheme dispatcher takes the `FatalUnknownScheme` arm first, which
    /// already calls `redact_url` -- for a single slash after a non-special
    /// scheme (`vault+https` is not a WHATWG special scheme, so this parses
    /// with no host and an unaccounted-for '@').
    const UNKNOWN_SCHEME_FATAL: &str = "fatal: RESTACT_SECRETS_URL='";

    fn sec_r2b1_unknown_scheme_fatal_returns_the_placeholder_for_a_single_slash_scheme() {
        let (code, stderr, _) = boot_to_exit("vault+https:/c7ru:SENTPW@bao/x", false);
        assert_eq!(code, Some(1), "stderr:\n{stderr}");
        let line = assert_absent_with_presence(&stderr, "SENTPW", UNKNOWN_SCHEME_FATAL, false);
        assert!(
            line.contains("<unparseable url>"),
            "an unparseable secrets URL must print the fixed placeholder, never any of the input: {line:?}"
        );
    }

    /// Review Round 2, R2-B1: live proof at the secrets
    /// unknown-scheme fatal for an unencoded slash inside an s3-scheme
    /// password (`InvalidPort`).
    fn sec_r2b1_unknown_scheme_fatal_returns_the_placeholder_for_an_unencoded_slash_in_an_s3_password() {
        let (code, stderr, _) = boot_to_exit("s3://c7ru:SENT/PW@bucket/key", false);
        assert_eq!(code, Some(1), "stderr:\n{stderr}");
        let line = assert_absent_with_presence(&stderr, "SENT", UNKNOWN_SCHEME_FATAL, false);
        assert!(
            line.contains("<unparseable url>"),
            "an unparseable secrets URL must print the fixed placeholder, never any of the input: {line:?}"
        );
    }

    /// `secrets.rs:534` via `map_ureq_err`'s Transport arm (a closed port):
    /// ureq's transport error carries the request URL.
    ///
    /// ADR-0100 D2 SUPERSEDES this test's original path:
    /// userinfo now refuses at boot before `OpenBaoSecretsBackend::open`
    /// attempts any network call, so the ping-failure transport error this
    /// test originally targeted can never fire for a userinfo-carrying URL.
    /// The original intent is preserved via the earlier, stronger refusal.
    fn sec_p4_boot_check_transport_error_never_carries_the_userinfo_password() {
        let closed = closed_port();
        let (code, stderr, _) = boot_to_exit(&format!("http://c7suser:SENTINELPW@127.0.0.1:{closed}/secret"), false);
        assert_eq!(code, Some(1), "stderr:\n{stderr}");
        let line = assert_absent_with_presence(&stderr, "SENTINELPW", USERINFO_REFUSED, false);
        assert!(!line.contains("c7suser"), "the whole userinfo is stripped (never even echoed): {line:?}");
    }

    fn sec_p4_json_format_boot_check_transport_error_never_carries_the_userinfo_password() {
        let closed = closed_port();
        let (code, stderr, _) = boot_to_exit(&format!("http://c7suser:SENTINELPW@127.0.0.1:{closed}/secret"), true);
        assert_eq!(code, Some(1), "stderr:\n{stderr}");
        assert_absent_with_presence(&stderr, "SENTINELPW", USERINFO_REFUSED, true);
    }

    /// True iff `line` carries `code` as a whole number (not inside a longer
    /// digit run) -- the SHAPE of "the line names the status", whatever
    /// wording the implementer picks around it.
    fn names_status(line: &str, code: &str) -> bool {
        line.split(|c: char| !c.is_ascii_digit()).any(|t| t == code)
    }

    fn boot_check_status_error(body: &'static str, json: bool) -> String {
        let stub = Stub::start(move |_, _| (403, body.to_string()));
        let (code, stderr, _) = boot_to_exit(&format!("http://127.0.0.1:{}/secret", stub.port), json);
        assert_eq!(code, Some(1), "stderr:\n{stderr}");
        stderr
    }

    /// `map_ureq_err`'s Status arm: a JSON error body. The line keeps the
    /// status code and drops the body.
    fn sec_p4_boot_check_status_error_never_carries_a_json_error_body() {
        let stderr = boot_check_status_error(r#"{"errors":["SENTINEL-BODY permission denied"]}"#, false);
        let line = assert_absent_with_presence(&stderr, "SENTINEL-BODY", BOOT_CHECK, false);
        assert!(names_status(&line, "403"), "the line still names the status (403): {line:?}");
    }

    fn sec_p4_json_format_boot_check_status_error_never_carries_a_json_error_body() {
        let stderr = boot_check_status_error(r#"{"errors":["SENTINEL-BODY permission denied"]}"#, true);
        let msg = assert_absent_with_presence(&stderr, "SENTINEL-BODY", BOOT_CHECK, true);
        assert!(names_status(&msg, "403"), "the event still names the status (403): {msg:?}");
    }

    /// Narrower-fix variant: a PLAIN-TEXT body (a fix that only strips a
    /// parsed JSON `errors` array stays RED here).
    fn sec_p4_boot_check_status_error_never_carries_a_plain_text_body() {
        let stderr = boot_check_status_error("SENTINEL-BODY upstream proxy says no", false);
        let line = assert_absent_with_presence(&stderr, "SENTINEL-BODY", BOOT_CHECK, false);
        assert!(names_status(&line, "403"), "the line still names the status (403): {line:?}");
    }

    /// A stub that passes the boot ping (`lookup-self` -> 200) and answers
    /// every other request with `(status, body)`.
    fn healthy_then(status: u16, body: &'static str) -> Stub {
        Stub::start(move |_, path| {
            if path.ends_with("/v1/auth/token/lookup-self") {
                (200, r#"{"data":{}}"#.to_string())
            } else {
                (status, body.to_string())
            }
        })
    }

    fn boot_healthy(url: &str) -> (HostProc, tempfile::TempDir) {
        let (dir, token) = make_token_file();
        let host = HostProc::start(&[("RESTACT_SECRETS_URL", url), ("RESTACT_SECRETS_TOKEN_FILE", token.as_str())]);
        (host, dir)
    }

    const BOOT_STDOUT: &str = "secrets: openbao backend at ";

    /// `secrets.rs:540` -- the STDOUT boot line on every successful boot.
    ///
    /// ADR-0100 D2 SUPERSEDES this test's original path:
    /// userinfo now refuses at boot, so the host never reaches "up and
    /// serving" for a userinfo-carrying URL -- there is no longer a
    /// successful stdout boot line to assert about for this shape at all.
    /// Reworked to `boot_to_exit` (not `boot_healthy`/`HostProc::start`,
    /// which waits for a SUCCESSFUL boot and would run out its own deadline
    /// against a URL that now always refuses): the presence control is A2's
    /// fatal line on stderr, and stdout must carry no `secrets: openbao
    /// backend at` line and no trace of the sentinel either. The stub stays
    /// live and reachable throughout, proving the refusal is unconditional.
    fn sec_p4_stdout_boot_line_never_carries_the_userinfo_password() {
        let stub = healthy_then(404, "{}");
        let (code, stderr, stdout) =
            boot_to_exit(&format!("http://c7suser:SENTINELPW@127.0.0.1:{}/secret", stub.port), false);
        assert_eq!(code, Some(1), "stderr:\n{stderr}");
        assert_absent_with_presence(&stderr, "SENTINELPW", USERINFO_REFUSED, false);
        assert!(
            !stdout.contains(BOOT_STDOUT),
            "boot must never reach the success banner for a userinfo-carrying URL; \
             stdout:\n{stdout}"
        );
        assert!(
            !stdout.contains("SENTINELPW") && !stdout.contains("c7suser"),
            "the userinfo must never reach stdout either; stdout:\n{stdout}"
        );
    }

    /// Narrower-fix variant on stdout: user-only userinfo. Also superseded
    /// by A2 -- see the sibling test above for the full rationale.
    fn sec_p4_stdout_boot_line_never_carries_a_user_only_userinfo() {
        let stub = healthy_then(404, "{}");
        let (code, stderr, stdout) =
            boot_to_exit(&format!("http://SENTINELUSER@127.0.0.1:{}/secret", stub.port), false);
        assert_eq!(code, Some(1), "stderr:\n{stderr}");
        assert_absent_with_presence(&stderr, "SENTINELUSER", USERINFO_REFUSED, false);
        assert!(
            !stdout.contains(BOOT_STDOUT),
            "boot must never reach the success banner for a userinfo-carrying URL; \
             stdout:\n{stdout}"
        );
        assert!(!stdout.contains("SENTINELUSER"), "the userinfo must never reach stdout either; stdout:\n{stdout}");
    }

    /// Presence control, GREEN now: no userinfo -> today's stdout bytes.
    fn sec_p4_stdout_boot_line_without_userinfo_byte_identical() {
        let stub = healthy_then(404, "{}");
        let url = format!("http://127.0.0.1:{}/secret", stub.port);
        let (host, _t) = boot_healthy(&url);
        let expected = format!("secrets: openbao backend at {url}");
        let stdout = host.stdout_when(|s| has_line(s, &expected));
        assert!(has_line(&stdout, &expected), "expected {expected:?}; stdout:\n{stdout}");
    }

    /// Runtime: a caller's secret write reaches the stub, which answers 403 with a body. The caller gets a fixed 503,
    /// and the log names only the kind of the failure (ADR-0100 D10).
    fn sec_p4_runtime_status_error_body_never_reaches_the_caller_or_a_log() {
        let stub = healthy_then(403, r#"{"errors":["SENTINEL-BODY permission denied"]}"#);
        let (host, _t) = boot_healthy(&format!("http://127.0.0.1:{}/secret", stub.port));
        let (status, body) = crate::secret::put_secret(&host.base, "ws/w1/secrets/k1", "v", &[]);
        assert_eq!(status, 503, "the write must fail");
        assert!(body.contains("the secrets backend did not store the value"), "not the backend's 503");
        assert!(!body.contains("SENTINEL-BODY"), "the upstream body must never reach the caller");
        let stderr = host.stderr_when(|s| s.contains("secrets backend: storing a value failed"));
        assert!(stderr.contains("secrets backend: storing a value failed"), "the failure is not logged:\n{stderr}");
        assert!(!stderr.contains("SENTINEL-BODY"), "the upstream body reached a log:\n{stderr}");
    }

    #[test]
    fn openbao_sec_batch_01() {
        batch!(
            sec_p4_cannot_open_fatal_never_carries_the_userinfo_password,
            sec_p4_json_format_cannot_open_fatal_never_carries_the_userinfo_password,
            sec_p4_cannot_open_fatal_never_carries_a_user_only_userinfo,
            sec_r2b1_unknown_scheme_fatal_returns_the_placeholder_for_a_single_slash_scheme,
        );
    }

    #[test]
    fn openbao_sec_batch_02() {
        batch!(
            sec_r2b1_unknown_scheme_fatal_returns_the_placeholder_for_an_unencoded_slash_in_an_s3_password,
            sec_p4_boot_check_transport_error_never_carries_the_userinfo_password,
            sec_p4_json_format_boot_check_transport_error_never_carries_the_userinfo_password,
            sec_p4_boot_check_status_error_never_carries_a_json_error_body,
        );
    }

    #[test]
    fn openbao_sec_batch_03() {
        batch!(
            sec_p4_json_format_boot_check_status_error_never_carries_a_json_error_body,
            sec_p4_boot_check_status_error_never_carries_a_plain_text_body,
            sec_p4_stdout_boot_line_never_carries_the_userinfo_password,
            sec_p4_stdout_boot_line_never_carries_a_user_only_userinfo,
        );
    }

    #[test]
    fn openbao_sec_batch_04() {
        batch!(
            sec_p4_stdout_boot_line_without_userinfo_byte_identical,
            sec_p4_runtime_status_error_body_never_reaches_the_caller_or_a_log,
        );
    }
}

// ═════════════════════════════════════════════════════════════════════════
// F-2 -- a corrupt state file's STORED value is never echoed
// ═════════════════════════════════════════════════════════════════════════

/// A wrong-typed STRING where the map belongs: serde quotes it
/// (`invalid type: string "…", expected a map`).
const STORED_STRING: &[u8] = br#""SENTINEL-STORED""#;
const STORED_STRING_SENTINEL: &str = "SENTINEL-STORED";
/// A wrong-typed NUMBER where the map belongs: serde quotes it too
/// (``invalid type: integer `…`, expected a map``). The c7a lesson: a
/// string-only fix passed every pin until a numeric fixture was added.
/// (`{"k":<number>}` is no longer corrupt: a number is a valid property
/// value under ADR-0136, so the fixture is a bare top-level number.)
const STORED_NUMBER: &[u8] = br#"8675309424242"#;
const STORED_NUMBER_SENTINEL: &str = "8675309424242";

/// A store dir whose `objects.log` lists `path`, with `path`'s state file
/// holding `content` (the `adr0100_b6_c7b_final_sites.rs` seeded-store
/// shape).
fn seeded_store(path: &str, content: &[u8]) -> tempfile::TempDir {
    let dir = private_tempdir::private_tempdir();
    std::fs::create_dir_all(dir.path().join("store").join("blobs")).expect("mkdir blobs");
    std::fs::write(dir.path().join("store").join("format.json"), br#"{"format":"restact-fsstore/3"}"#)
        .expect("format.json");
    std::fs::write(dir.path().join("store").join("objects.log"), crate::seed_log::object_log(&[path]))
        .expect("objects.log");
    write_state_file(dir.path(), path, content);
    // A store with data needs its identity key to boot (ADR-0173 D3); a store from before the key has none.
    {
        use std::os::unix::fs::OpenOptionsExt;
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(dir.path().join("identity.key"))
            .expect("identity.key");
        std::io::Write::write_all(&mut f, &[0x42u8; 32]).expect("write identity.key");
    }
    dir
}

const STORE_ERROR_LISTING: &str = r#"restact.query store_error plane=listing err="#;

/// `data.rs:839` on the `GET /act` listing: absent from stderr and from the
/// HTTP body; the `store_error` line itself is the presence control.
fn listing_store_error(content: &[u8], sentinel: &str, json: bool) {
    let dir = seeded_store("f2/obj", content);
    let env: &[(&str, &str)] = if json { &[("RESTACT_LOG_FORMAT", "json")] } else { &[] };
    let host = HostProc::start_at(dir.path(), env);
    let (status, body) = host.get_with("/act", None);
    assert_eq!(status, 503, "a store error fails the listing as 503, not a short page: {body}");
    assert!(body.contains("unavailable"), "the problem document names the `unavailable` type: {body}");
    assert!(!body.contains(sentinel), "the HTTP body never carries the stored value: {body}");
    let stderr = host.stderr_when(|s| s.contains("store_error"));
    assert_absent_with_presence(&stderr, sentinel, STORE_ERROR_LISTING, json);
}

fn sec_f2_listing_store_error_never_echoes_a_stored_string() {
    listing_store_error(STORED_STRING, STORED_STRING_SENTINEL, false);
}

fn sec_f2_json_format_listing_store_error_never_echoes_a_stored_string() {
    listing_store_error(STORED_STRING, STORED_STRING_SENTINEL, true);
}

fn sec_f2_listing_store_error_never_echoes_a_stored_number() {
    listing_store_error(STORED_NUMBER, STORED_NUMBER_SENTINEL, false);
}

fn sec_f2_json_format_listing_store_error_never_echoes_a_stored_number() {
    listing_store_error(STORED_NUMBER, STORED_NUMBER_SENTINEL, true);
}

/// The VERB read: a JS verb's `obj.query` over the same store hits the same
/// line; the verb's HTTP response carries no stored value either.
fn verb_query_store_error(content: &[u8], sentinel: &str) {
    let Some(runner) = js_runner() else { return };
    let dir = seeded_store("f2/obj", content);
    let host = HostProc::start_at(dir.path(), &[("RESTACT_JS_RUNNER_WASM", runner.to_str().expect("utf8"))]);
    assert_eq!(
        host.deploy_js(
            "f2q:go",
            r#"function invoke(i){ const p = obj.query({prefix: "f2/"}); return "n=" + p.objects.length; }"#
        ),
        201
    );
    let (status, body) = host.post("f2q:go", "");
    assert_eq!(status, 503, "a store error fails the verb's query as 503 `unavailable`: {body}");
    assert!(body.contains("unavailable"), "the problem document names the `unavailable` type: {body}");
    assert!(!body.contains(sentinel), "the verb's HTTP response never carries the stored value: {body}");
    let stderr = host.stderr_when(|s| s.contains("store_error"));
    assert_absent_with_presence(&stderr, sentinel, r#"restact.query store_error plane=query err="#, false);
}

fn sec_f2_verb_query_store_error_never_echoes_a_stored_string() {
    verb_query_store_error(STORED_STRING, STORED_STRING_SENTINEL);
}

fn sec_f2_verb_query_store_error_never_echoes_a_stored_number() {
    verb_query_store_error(STORED_NUMBER, STORED_NUMBER_SENTINEL);
}

/// A verb bound to an unreadable object fails closed at the snapshot load (also under
/// atomic-invocation); the store-fault record prints position-only `{e}`.
fn verb_snapshot_read_fault(content: &[u8], sentinel: &str, atomic: bool, json: bool) {
    let Some(runner) = js_runner() else { return };
    let mut env = vec![("RESTACT_JS_RUNNER_WASM", runner.to_str().expect("utf8"))];
    if atomic {
        env.push(("RESTACT_CONSISTENCY", "atomic-invocation"));
    }
    if json {
        env.push(("RESTACT_LOG_FORMAT", "json"));
    }
    let host = HostProc::start(&env);
    assert_eq!(host.deploy_js("things/{id}:touch", TOUCH_JS), 201);
    write_state_file(&host.data_dir, "things/f2", content);
    let (status, body) = host.post("things/f2:touch", "");
    assert_eq!(status, 503, "an unreadable bound object fails the call closed: {body}");
    assert!(!body.contains(sentinel), "the HTTP body never carries the stored value: {body}");
    // The unreadable bound instance fails the invocation closed at the snapshot load, so
    // the store-fault record is the line that carries the path.
    let prefix = "object store read failed for 'things/f2': ";
    let stderr = host.stderr_when(|s| s.contains(prefix));
    assert_absent_with_presence(&stderr, sentinel, prefix, json);
}

fn sec_f2_verb_snapshot_read_fault_never_echoes_a_stored_string() {
    verb_snapshot_read_fault(STORED_STRING, STORED_STRING_SENTINEL, false, false);
}

fn sec_f2_json_format_verb_snapshot_read_fault_never_echoes_a_stored_string() {
    verb_snapshot_read_fault(STORED_STRING, STORED_STRING_SENTINEL, false, true);
}

fn sec_f2_verb_snapshot_read_fault_never_echoes_a_stored_number() {
    verb_snapshot_read_fault(STORED_NUMBER, STORED_NUMBER_SENTINEL, false, false);
}

fn sec_f2_atomic_commit_snapshot_read_fault_never_echoes_a_stored_string() {
    verb_snapshot_read_fault(STORED_STRING, STORED_STRING_SENTINEL, true, false);
}

fn sec_f2_atomic_commit_snapshot_read_fault_never_echoes_a_stored_number() {
    verb_snapshot_read_fault(STORED_NUMBER, STORED_NUMBER_SENTINEL, true, false);
}

/// GREEN now and after (a regression guard): a direct `GET` of the corrupt
/// object answers without echoing the stored value.
fn sec_f2_http_object_read_never_echoes_a_stored_value() {
    for (content, sentinel) in [(STORED_STRING, STORED_STRING_SENTINEL), (STORED_NUMBER, STORED_NUMBER_SENTINEL)] {
        let dir = seeded_store("f2/obj", content);
        let host = HostProc::start_at(dir.path(), &[]);
        let (status, body) = host.get_with("/act/f2/obj", None);
        assert!(status >= 400, "a corrupt object is not served as data ({status}): {body}");
        assert!(!body.contains(sentinel), "the HTTP body never carries the stored value: {body}");
    }
}

/// restact#205: a data-plane create whose `onCreate` hook hits a store fault on a foreign object
/// must still log that fault, once. `vault/1`'s state file is a directory, so the hook's
/// `setAt` fails in the store, not in the guest.
fn oncreate_hook_store_fault_on_a_data_plane_create_is_logged_once() {
    let Some(runner) = js_runner() else { return };
    let host = HostProc::start(&[
        ("RESTACT_JS_RUNNER_WASM", runner.to_str().expect("utf8")),
        ("RESTACT_OBJECT_BINDING", "implicit"),
    ]);
    let state = host.data_dir.join("store").join("state");
    std::fs::create_dir_all(state.join(format!("{}.json", sha256_hex(b"vault/1")))).expect("blocker dir");
    assert_eq!(
        host.deploy_js(
            "things/{id}:onCreate",
            r#"function invoke(i){ try { obj.setAt("vault/1","k","v"); } catch(e) {} return "ok"; }"#
        ),
        201
    );
    assert_eq!(host.put_json("things/a", r#"{"k":"v"}"#, None), 201, "the create that fires the hook");
    // The hook's own store fault names its path.
    let stderr = host.stderr_when(|s| s.contains("object store") && s.contains("'vault/1'"));
    let n = stderr.lines().filter(|l| l.contains("object store ") && l.contains(" failed for 'vault/1'")).count();
    assert_eq!(n, 1, "exactly one store-fault record for the hook's write; full stderr:\n{stderr}");
}

/// Control for the test above: the same blocked `vault/1` and the same hook body, invoked
/// by a direct POST, logs the store fault. This proves the fixture really faults, so a red above
/// is a swallowed record and not a dead fixture.
fn hook_body_store_fault_fixture_logs_for_a_direct_post() {
    let Some(runner) = js_runner() else { return };
    let host = HostProc::start(&[
        ("RESTACT_JS_RUNNER_WASM", runner.to_str().expect("utf8")),
        ("RESTACT_OBJECT_BINDING", "implicit"),
    ]);
    let state = host.data_dir.join("store").join("state");
    std::fs::create_dir_all(state.join(format!("{}.json", sha256_hex(b"vault/1")))).expect("blocker dir");
    assert_eq!(
        host.deploy_js(
            "things/a:poke",
            r#"function invoke(i){ try { obj.setAt("vault/1","k","v"); } catch(e) {} return "ok"; }"#
        ),
        201
    );
    assert_eq!(host.post("things/a:poke", "").0, 200);
    let stderr = host.stderr_when(|s| s.contains(" failed for 'vault/1'"));
    let n = stderr.lines().filter(|l| l.contains("object store ") && l.contains(" failed for 'vault/1'")).count();
    assert_eq!(n, 1, "fixture must produce one store-fault record; full stderr:\n{stderr}");
}

/// restact#947 under process isolation: the worker's commit-time store failure reaches the caller
/// as 503 `unavailable` across the worker reply, for a write the store refuses and for a record
/// it cannot parse.
fn sec_947_isolation_commit_store_failure_answers_unavailable() {
    let Some(runner) = js_runner() else { return };
    let host = HostProc::start(&[
        ("RESTACT_JS_RUNNER_WASM", runner.to_str().expect("utf8")),
        ("RESTACT_ISOLATION", "process"),
    ]);
    assert_eq!(host.deploy_js("things/{id}:touch", TOUCH_JS), 201);
    write_state_file(&host.data_dir, "things/plain", NOT_JSON);
    assert_unavailable(host.post("things/plain:touch", ""));
    block_the_object_index(&host.data_dir);
    assert_unavailable(host.post("things/other:touch", ""));
}

fn sec_947_isolation_atomic_commit_store_failure_answers_unavailable() {
    let Some(runner) = js_runner() else { return };
    let host = HostProc::start(&[
        ("RESTACT_JS_RUNNER_WASM", runner.to_str().expect("utf8")),
        ("RESTACT_ISOLATION", "process"),
        ("RESTACT_CONSISTENCY", "atomic-invocation"),
    ]);
    assert_eq!(host.deploy_js("things/{id}:touch", TOUCH_JS), 201);
    write_state_file(&host.data_dir, "things/plain", NOT_JSON);
    assert_unavailable(host.post("things/plain:touch", ""));
}

// ADR-0173 D3: no boot line prints the identity key, in any encoding, in either log format.

/// Every spelling of `key` a log line could carry.
fn key_spellings(key: &[u8]) -> Vec<String> {
    use base64::Engine;
    let hex: String = key.iter().map(|b| format!("{b:02x}")).collect();
    vec![
        hex,
        base64::engine::general_purpose::STANDARD.encode(key),
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(key),
        format!("{key:?}"),
    ]
}

/// Boot over `data_dir` (a key seeded first when `seed` is set), then check the host held a 32-octet key
/// and that neither stream carries it.
fn boot_never_prints_the_identity_key(seed: Option<[u8; 32]>, env: &[(&str, &str)], json: bool) {
    use std::os::unix::fs::PermissionsExt;
    let data = private_tempdir::private_tempdir();
    let key_path = data.path().join("identity.key");
    if let Some(k) = seed {
        std::fs::create_dir_all(data.path().join("store")).unwrap();
        std::fs::write(&key_path, k).unwrap();
        std::fs::set_permissions(&key_path, std::fs::Permissions::from_mode(0o600)).unwrap();
    }
    let mut vars: Vec<(&str, &str)> = env.to_vec();
    if json {
        vars.push(("RESTACT_LOG_FORMAT", "json"));
    }
    let host = HostProc::start_at(data.path(), &vars);
    let err = host.stderr_when(|_| true);
    let out = host.stdout_when(|_| true);
    let key = std::fs::read(&key_path).expect("the host holds an identity key after boot");
    assert_eq!(key.len(), 32);
    if let Some(k) = seed {
        assert_eq!(key, k.to_vec(), "a seeded key is kept, not replaced");
    }
    for s in key_spellings(&key) {
        assert!(
            !err.contains(&s) && !out.contains(&s),
            "a boot stream carries the identity key ({s})\nstderr: {err}\nstdout: {out}"
        );
    }
}

fn sec_identity_key_fresh_boot_never_prints_the_key() {
    boot_never_prints_the_identity_key(None, &[], false);
}

fn sec_identity_key_fresh_boot_never_prints_the_key_in_json_logs() {
    boot_never_prints_the_identity_key(None, &[], true);
}

fn sec_identity_key_seeded_boot_never_prints_the_key() {
    let seed: [u8; 32] = core::array::from_fn(|i| (i as u8).wrapping_mul(7).wrapping_add(3));
    boot_never_prints_the_identity_key(Some(seed), &[], false);
}

fn sec_identity_key_disclosing_boot_never_prints_the_key() {
    boot_never_prints_the_identity_key(None, &[("RESTACT_IDENTITY_DISCLOSE_REAL", "1")], false);
}

#[test]
fn adr0100_b6_sec_log_hygiene_batch_01() {
    batch!(
        sec_p1_governed_create_refusal_caller_path_is_refused_at_the_call_and_unlogged,
        sec_p1_governed_create_refusal_guest_composed_path_is_refused_at_the_call_and_unlogged,
        sec_p1_governed_create_refusal_ordinary_path_is_refused_at_the_call_with_the_exact_text,
        sec_b2_governed_tree_admission_denied_anchor_branch_is_refused_at_the_call_and_unlogged,
    );
}

#[test]
fn adr0100_b6_sec_log_hygiene_batch_02() {
    batch!(
        sec_p1_persist_failed_is_one_escaped_record,
        sec_p1_persist_failed_ordinary_path_byte_identical,
        sec_p1_snapshot_read_fault_is_one_escaped_record,
        sec_p1_snapshot_read_fault_ordinary_path_byte_identical,
    );
}

#[test]
fn adr0100_b6_sec_log_hygiene_batch_03() {
    batch!(
        sec_p1_snapshot_read_fault_atomic_is_one_escaped_record,
        sec_p1_snapshot_read_fault_atomic_ordinary_path_byte_identical,
        sec_p1_hook_max_depth_is_one_escaped_record,
        sec_p1_hook_max_depth_ordinary_path_byte_identical,
    );
}

#[test]
fn adr0100_b6_sec_log_hygiene_batch_04() {
    batch!(
        sec_p1_hook_over_quota_path_and_owner_are_one_escaped_record,
        sec_p1_hook_over_quota_ordinary_path_and_owner_byte_identical,
        sec_p1_hook_not_fired_route_is_one_escaped_record,
        sec_p1_hook_not_fired_ordinary_route_single_escaped_record,
    );
}

#[test]
fn adr0100_b6_sec_log_hygiene_batch_05() {
    batch!(
        sec_p1_hook_error_message_newline_is_one_escaped_record,
        sec_p1_schedule_firing_failed_error_message_newline_is_one_escaped_record,
        sec_p1_f1_blob_missing_route_is_one_escaped_record,
        sec_p1_f1_blob_read_failed_route_is_one_escaped_record,
    );
}

#[test]
fn adr0100_b6_sec_log_hygiene_batch_06() {
    batch!(
        sec_p1_f1_index_record_skip_route_is_one_escaped_record,
        r3_m3_mut_m_shape_is_masked_by_a_whole_call_scan_but_caught_by_the_fix,
        rebound_check_accepts_both_a_bare_trailing_argument_and_a_name_inline_capture,
        sec_p1_undriven_sites_route_their_value_through_escape_field,
    );
}

#[test]
fn adr0100_b6_sec_log_hygiene_batch_07() {
    batch!(
        sec_p3_insecure_jwks_url_boot_error_never_carries_the_userinfo_password,
        sec_p3_json_format_insecure_jwks_url_boot_error_never_carries_the_userinfo_password,
        sec_p3_insecure_jwks_url_boot_error_never_carries_a_user_only_userinfo,
        sec_m2_insecure_jwks_url_boot_error_never_carries_a_scheme_less_urls_userinfo,
    );
}

#[test]
fn adr0100_b6_sec_log_hygiene_batch_08() {
    batch!(
        sec_r2b1_insecure_jwks_url_boot_error_returns_the_placeholder_for_a_missing_scheme_colon,
        sec_p3_insecure_jwks_url_boot_error_without_userinfo_byte_identical,
        sec_p3_jwks_fetch_error_never_carries_the_userinfo_password,
        sec_p3_json_format_jwks_fetch_error_never_carries_the_userinfo_password,
    );
}

#[test]
fn adr0100_b6_sec_log_hygiene_batch_09() {
    batch!(
        sec_b1_jwks_fetch_error_never_carries_a_percent_normalized_equals_sign_password,
        sec_b1_jwks_fetch_error_never_carries_a_percent_normalized_colon_password,
        sec_b1_jwks_fetch_error_never_carries_a_percent_normalized_at_sign_password,
        sec_b1_json_format_jwks_fetch_error_never_carries_a_percent_normalized_equals_sign_password,
    );
}

#[test]
fn adr0100_b6_sec_log_hygiene_batch_10() {
    batch!(
        sec_p3_jwks_status_error_never_carries_a_user_only_userinfo,
        sec_p3_jwks_status_error_without_userinfo_byte_identical,
        sec_p3_oct_jwk_k_never_reaches_stderr,
        sec_p3_json_format_oct_jwk_k_never_reaches_stderr,
    );
}

#[test]
fn adr0100_b6_sec_log_hygiene_batch_11() {
    batch!(
        sec_p3_numeric_jwk_k_never_reaches_stderr,
        sec_p3_jwks_parse_error_never_quotes_a_body_value,
        sec_b1_oidc_banner_jwks_url_never_carries_the_userinfo_password,
        sec_b1_oidc_banner_issuer_never_carries_the_userinfo_password,
    );
}

#[test]
fn adr0100_b6_sec_log_hygiene_batch_12() {
    batch!(
        sec_b1_oidc_banner_jwks_url_user_only_userinfo_never_reaches_stdout,
        sec_m2_insecure_jwks_url_boot_error_never_carries_a_raw_hash_in_the_userinfo,
        sec_m2_insecure_jwks_url_boot_error_never_carries_a_raw_question_mark_in_the_userinfo,
        sec_r2b1_insecure_jwks_url_boot_error_never_carries_an_unencoded_slash_in_the_password,
    );
}

#[test]
fn adr0100_b6_sec_log_hygiene_batch_13() {
    batch!(
        sec_r2b1_oidc_banner_returns_the_placeholder_when_the_at_sign_is_unaccounted_for,
        sec_m2_oidc_banner_issuer_never_carries_a_raw_hash_in_the_userinfo,
        sec_b1_oidc_banner_without_userinfo_byte_identical,
        sec_f2_listing_store_error_never_echoes_a_stored_string,
    );
}

#[test]
fn adr0100_b6_sec_log_hygiene_batch_14() {
    batch!(
        sec_f2_json_format_listing_store_error_never_echoes_a_stored_string,
        sec_f2_listing_store_error_never_echoes_a_stored_number,
        sec_f2_json_format_listing_store_error_never_echoes_a_stored_number,
        sec_f2_verb_query_store_error_never_echoes_a_stored_string,
    );
}

#[test]
fn adr0100_b6_sec_log_hygiene_batch_15() {
    batch!(
        sec_f2_verb_query_store_error_never_echoes_a_stored_number,
        sec_f2_verb_snapshot_read_fault_never_echoes_a_stored_string,
        sec_f2_json_format_verb_snapshot_read_fault_never_echoes_a_stored_string,
        sec_f2_verb_snapshot_read_fault_never_echoes_a_stored_number,
    );
}

#[test]
fn adr0100_b6_sec_log_hygiene_batch_16() {
    batch!(
        sec_f2_atomic_commit_snapshot_read_fault_never_echoes_a_stored_string,
        sec_f2_atomic_commit_snapshot_read_fault_never_echoes_a_stored_number,
        sec_f2_http_object_read_never_echoes_a_stored_value,
        oncreate_hook_store_fault_on_a_data_plane_create_is_logged_once,
    );
}

#[test]
fn adr0100_b6_sec_log_hygiene_batch_17() {
    batch!(
        hook_body_store_fault_fixture_logs_for_a_direct_post,
        sec_947_isolation_commit_store_failure_answers_unavailable,
        sec_947_isolation_atomic_commit_store_failure_answers_unavailable,
        sec_identity_key_fresh_boot_never_prints_the_key,
    );
}

#[test]
fn adr0100_b6_sec_log_hygiene_batch_18() {
    batch!(
        sec_identity_key_fresh_boot_never_prints_the_key_in_json_logs,
        sec_identity_key_seeded_boot_never_prints_the_key,
        sec_identity_key_disclosing_boot_never_prints_the_key,
    );
}

/// Sends one `PUT` of a secret with this body and returns the status.
fn raw_put(host: &HostProc, body: &str, if_match: Option<&str>) -> u16 {
    let request = http()
        .put(&format!("{}/secrets/ws/w1/stripe-key", host.base))
        .header("Content-Type", "application/json")
        .header(ID_HEADER, "alice");
    let request = if_match.into_iter().fold(request, |r, tag| r.header("If-Match", tag));
    status_of(request.send(body))
}

/// What a line that quotes a part of `value`, or its base64 form as a backend keeps it, would hold.
fn traces_of(value: &str) -> [String; 3] {
    use base64::Engine;
    let coded = base64::engine::general_purpose::STANDARD.encode(value);
    let middle = coded.len() / 2;
    [value[..10].into(), value[value.len() - 10..].into(), coded[middle - 6..middle + 6].into()]
}

#[test]
fn sec_secret_value_never_reaches_a_log() {
    secret_value_never_reaches_a_log(&[]);
}

#[test]
fn sec_secret_value_never_reaches_a_log_under_isolation() {
    secret_value_never_reaches_a_log(&[("RESTACT_ISOLATION", "process")]);
}

/// No accepted or refused write of a secret puts the value in a log, at the most verbose level (ADR-0087).
fn secret_value_never_reaches_a_log(mode: &[(&str, &str)]) {
    const PLANT: &str = "c7secretplant9x";
    const CANARY: &str = "c7secretcanary4f27b3e6";
    let secrets = private_tempdir::private_tempdir();
    let url = format!("file:{}", secrets.path().join("secrets.json").display());
    let mut env = vec![
        ("RESTACT_SECRETS_URL", url.as_str()),
        ("RESTACT_TRUSTED_IDENTITY_HEADER", ID_HEADER),
        ("RESTACT_LOG", "trace"),
        ("RESTACT_ACCESS_LOG", "1"),
        ("RESTACT_ACCESS_LOG_INVOCATIONS", "1"),
    ];
    env.extend_from_slice(mode);
    let host = HostProc::start(&env);
    // The capture sees what a request carries, before its silence about the value means anything.
    host.get_with(&format!("/secrets/ws/{PLANT}/x"), Some((ID_HEADER, "alice")));
    let planted = host.stderr_when(|s| s.contains(PLANT));
    assert!(planted.contains(PLANT), "the planted marker never reached stderr:\n{planted}");

    let cells = [
        ("accepted", format!(r#"{{"value":"{CANARY}"}}"#), None, 201),
        ("refused on If-Match", format!(r#"{{"value":"{CANARY}"}}"#), Some("\"stale\""), 412),
        ("malformed", format!(r#"{{"value":"{CANARY}""#), None, 400),
        ("a member named as the value", format!(r#"{{"value":"v","{CANARY}":1}}"#), None, 400),
    ];
    for (what, body, if_match, want) in &cells {
        assert_eq!(raw_put(&host, body, *if_match), *want, "{what}");
    }
    // A last marked request, so every earlier line has been written by the time it is read.
    host.get_with(&format!("/secrets/ws/{PLANT}-end/x"), Some((ID_HEADER, "alice")));
    let stderr = host.stderr_when(|s| s.contains(&format!("{PLANT}-end")));
    assert!(stderr.contains(&format!("{PLANT}-end")), "the closing marker is missing");
    let stdout = host.stdout_when(|_| true);
    let traces = traces_of(CANARY);
    // The file backend holds the base64 form, so that trace is one a leak would leave.
    let kept = std::fs::read_to_string(secrets.path().join("secrets.json")).expect("the secrets file");
    assert!(kept.contains(&traces[2]), "the backend keeps the value in another form");
    for (name, text) in [("stderr", &stderr), ("stdout", &stdout)] {
        let hit: Vec<&str> = text.lines().filter(|l| traces.iter().any(|t| l.contains(t))).take(3).collect();
        assert!(hit.is_empty(), "a part of the value reached {name}: {hit:?}");
    }
}
