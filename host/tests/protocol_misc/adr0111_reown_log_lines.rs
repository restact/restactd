//! restact#254 Task C3 (ADR-0111 D3, D4): the operator-visible LINES of `admin-reown`, driven
//! against a real `restactd` process. Tests only; written before the implementation, so
//! every pin fails against a host without `RESTACT_ADMIN_REOWN` (the boot line is absent, the
//! route is `404`, the audit and skip lines never appear).
//!
//! - **Boot lines** (stdout, beside `admin reset:` and `admin checkpoint:`):
//!   `admin reown: on for [sub:op] (POST /admin/reown, ADR-0111)`, or `admin reown: off (…)`
//!   with exactly one boot `warning:` on stderr naming a refused value.
//! - **Audit line** (`restact.mgmt`, stderr): one `warning: admin reown by '<operator>': …`
//!   record per non-dry-run call. A caller-chosen `path` carrying a percent-decoded newline is
//!   escaped by `egress::escape_field`, so it can never forge a second record (the
//!   `FORGED_PATH_WIRE` technique of `adr0100_b6_sec_log_hygiene.rs`, P-1).
//! - **Skip line** (`restact.guest.wasm`, stderr): a hook moved by a reown is paused, and the
//!   data-plane mutation that resolves it logs `not fired: paused by an operator reown` once,
//!   with the same escaping.
//!
//! Run with `cd host && RESTACT_REQUIRE_JS=1 cargo test --test
//! adr0111_reown_log_lines`.

use crate::kill_on_drop::{KillOnDrop, SpawnOwned};
use crate::private_tempdir;

use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use hmac::{Hmac, KeyInit, Mac};
use sha2::Sha256;

/// The bound on every condition wait. A condition that never holds turns the pin RED after
/// this, never hangs it.
/// The test client: 4xx/5xx come back as ordinary responses (ureq 3 would otherwise turn them
/// into an `Err` that drops the body), and no proxy variable is honoured.
fn http() -> ureq::Agent {
    ureq::Agent::config_builder().http_status_as_error(false).proxy(None).build().into()
}

const WAIT: Duration = Duration::from_secs(30);

use crate::bound_port;
use crate::shared_compile_cache;
use bound_port::wait_for_bound_port;

const SECRET: &str = "adr0111-reown-log-secret-padding-to-32-bytes";

/// The marker every forged payload carries (one word, no `:`).
const MARK: &str = "c7sforged";
/// What a forged line would start with, in text mode.
const FORGED_PREFIX: &str = "fatal c7sforged";
/// The object path, percent-encoded as sent on the wire.
const FORGED_PATH_WIRE: &str = "things/x%0Afatal%20c7sforged";
/// The same path, percent-decoded (what the host holds).
const FORGED_PATH_RAW: &str = "things/x\nfatal c7sforged";
/// The same path through `escape_field`.
const FORGED_PATH_ESC: &str = "things/x\\x0afatal\\x20c7sforged";

fn mint_hs256(sub: &str) -> String {
    let header = URL_SAFE_NO_PAD.encode(r#"{"alg":"HS256","typ":"JWT"}"#);
    let payload = URL_SAFE_NO_PAD.encode(serde_json::json!({"sub": sub, "exp": std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs() + 86_400}).to_string());
    let signing_input = format!("{header}.{payload}");
    let mut mac = <Hmac<Sha256>>::new_from_slice(SECRET.as_bytes()).expect("hmac key");
    mac.update(signing_input.as_bytes());
    format!("{signing_input}.{}", URL_SAFE_NO_PAD.encode(mac.finalize().into_bytes()))
}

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
        "RESTACT_SECRETS_URL",
        "RESTACT_SECRETS_MOUNT",
        "RESTACT_JS_RUNNER_WASM",
        "RESTACT_JS_RUNNER_SHA",
        "RESTACT_PY_RUNNER_WASM",
        "RESTACT_SEED_DIRS",
        "RESTACT_DEMO_NATIVE",
        "RESTACT_ADMIN_RESET",
        "RESTACT_ADMIN_CHECKPOINT",
        "RESTACT_ADMIN_REOWN",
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

/// The captured text up to and including its LAST newline: a condition is only ever evaluated
/// over complete lines.
fn complete_lines(buf: &Arc<Mutex<Vec<u8>>>) -> String {
    let b = buf.lock().expect("log mutex");
    let end = b.iter().rposition(|&c| c == b'\n').map_or(0, |i| i + 1);
    String::from_utf8_lossy(&b[..end]).into_owned()
}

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
    data: tempfile::TempDir,
}

impl HostProc {
    fn start(extra_env: &[(&str, &str)]) -> Self {
        let data = private_tempdir::private_tempdir();
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_restactd"));
        cmd.env("RESTACT_BIND", "127.0.0.1:0")
            .env("RESTACT_DATA_DIR", data.path())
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
            if http().get(&format!("{base}/healthz")).call().is_ok() {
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
        Self { child, base, err, out, data }
    }

    /// Puts an object straight into the store, at a path no request may create (ADR-0234).
    fn store_object(&self, path: &str, attrs: &str) {
        use sha2::Digest;
        let name: String = Sha256::digest(path.as_bytes()).iter().map(|b| format!("{b:02x}")).collect();
        let state = self.data.path().join("store").join("state");
        std::fs::create_dir_all(&state).expect("mkdir state");
        std::fs::write(state.join(format!("{name}.json")), attrs).expect("write state file");
    }

    fn stderr_when(&self, ready: impl Fn(&str) -> bool) -> String {
        wait_for(&self.err, &ready)
    }

    fn stdout_when(&self, ready: impl Fn(&str) -> bool) -> String {
        wait_for(&self.out, &ready)
    }

    /// `POST /act/modules` of a JS action as `tok`; returns the status.
    fn deploy_js(&self, tok: &str, route: &str, src: &str) -> u16 {
        status_of(
            http()
                .post(&format!("{}/act/modules", self.base))
                .header("Authorization", &format!("Bearer {tok}"))
                .header("Content-Type", "text/javascript")
                .query("verb", route)
                .query("kind", "action")
                .query("lang", "text/javascript")
                .query("object", "allow")
                .query("wall_ms", "20000")
                .send(src),
        )
    }

    /// `PUT /act/{raw_path}` as `tok`; `raw_path` is sent AS WRITTEN (a `%0A` reaches the host
    /// percent-encoded).
    fn put_json(&self, tok: &str, raw_path: &str, body: &str) -> u16 {
        status_of(
            http()
                .put(&format!("{}/act/{raw_path}", self.base))
                .header("Authorization", &format!("Bearer {tok}"))
                .header("Content-Type", "application/json")
                .send(body),
        )
    }

    /// `POST /admin/reown` as `tok`; returns `(status, body)`.
    fn reown(&self, tok: &str, body: &serde_json::Value) -> (u16, String) {
        body_of(
            http()
                .post(&format!("{}/admin/reown", self.base))
                .header("Authorization", &format!("Bearer {tok}"))
                .header("Content-Type", "application/json")
                .send(&body.to_string()),
        )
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

fn has_line(text: &str, expected: &str) -> bool {
    text.lines().any(|l| l == expected)
}

/// c7a m-4's shape: exactly ONE line carries the forged marker, that line equals `head`
/// (the value escaped), and no line starts with the forged prefix.
fn assert_one_escaped_record(stderr: &str, head: &str) {
    let carrying: Vec<&str> = stderr.lines().filter(|l| l.contains(MARK)).collect();
    assert!(
        !stderr.lines().any(|l| l.starts_with(FORGED_PREFIX)),
        "P-1: a caller-chosen value forged a stderr line starting {FORGED_PREFIX:?}; full stderr:\n{stderr}"
    );
    assert_eq!(
        carrying.len(),
        1,
        "P-1: exactly ONE stderr line may carry the forged value ({MARK:?}); carrying lines: {carrying:#?}\nfull stderr:\n{stderr}"
    );
    assert_eq!(carrying[0], head, "P-1: the record must carry the value escaped; full stderr:\n{stderr}");
}

fn auth_env<'a>(runner: Option<&'a Path>, reown: &'a str) -> Vec<(&'static str, &'a str)> {
    let mut v =
        vec![("RESTACT_OBJECT_BINDING", "implicit"), ("RESTACT_JWT_SECRET", SECRET), ("RESTACT_ADMIN_REOWN", reown)];
    if let Some(r) = runner {
        v.push(("RESTACT_JS_RUNNER_WASM", r.to_str().expect("utf8")));
    }
    v
}

// 31
fn reown_boot_line_on() {
    let host = HostProc::start(&auth_env(None, "sub:op"));
    let expected = "admin reown: on for [sub:op] (POST /admin/reown; X-Restact-Operator-Exempt for direct creates and accessor writes)";
    let stdout = host.stdout_when(|s| has_line(s, expected) || s.contains("admin reown: off"));
    assert!(has_line(&stdout, expected), "expected the boot line {expected:?}; stdout:\n{stdout}");
    // And the route is real: a dry run by the operator is served.
    let body = serde_json::json!({"from": "bob", "to": "alice", "path": "things", "dryRun": true});
    let (status, text) = host.reown(&mint_hs256("op"), &body);
    assert_eq!(status, 200, "{text}");
}

// 32
fn reown_boot_line_off_for_public() {
    let host = HostProc::start(&auth_env(None, "public"));
    let stdout = host.stdout_when(|s| s.lines().any(|l| l.starts_with("admin reown: ")));
    assert!(
        stdout.lines().any(|l| l.starts_with("admin reown: off (")),
        "expected an `admin reown: off (…)` line; stdout:\n{stdout}"
    );
    assert!(!stdout.contains("admin reown: on"), "a refused value never turns the route on; stdout:\n{stdout}");
    // Exactly one boot `warning:` naming the refused value.
    let stderr =
        host.stderr_when(|s| s.lines().any(|l| l.starts_with("warning:") && l.contains("RESTACT_ADMIN_REOWN")));
    let warnings: Vec<&str> =
        stderr.lines().filter(|l| l.starts_with("warning:") && l.contains("RESTACT_ADMIN_REOWN")).collect();
    assert_eq!(warnings.len(), 1, "exactly one boot warning about RESTACT_ADMIN_REOWN; stderr:\n{stderr}");
    assert!(warnings[0].contains("public"), "and it names the refused value: {:?}", warnings[0]);
    // The route is off.
    let body = serde_json::json!({"from": "bob", "to": "alice", "path": "things", "dryRun": true});
    let (status, _) = host.reown(&mint_hs256("op"), &body);
    assert_eq!(status, 404);
}

// 33
fn reown_audit_line_is_one_escaped_record() {
    let host = HostProc::start(&auth_env(None, "sub:op"));
    // A path carrying a newline, as the JSON body spells it: the host holds the raw newline.
    let body = serde_json::json!({
        "from": "bob", "to": "alice", "path": "things/x\nfatal c7sforged", "subtree": false
    });
    let (status, text) = host.reown(&mint_hs256("op"), &body);
    assert_eq!(status, 200, "{text}");
    let stderr = host.stderr_when(|s| s.contains(MARK));
    assert_one_escaped_record(
        &stderr,
        &format!(
            "warning: admin reown by 'op': 'bob' -> 'alice' at '{FORGED_PATH_ESC}' (subtree=false): 0 verbs, 0 objects, 0 secrets skipped"
        ),
    );
}

// 34
fn paused_skip_line_is_one_escaped_record() {
    let Some(runner) = js_runner() else { return };
    let host = HostProc::start(&auth_env(Some(&runner), "sub:op"));
    let (bob, alice, op) = (mint_hs256("bob"), mint_hs256("alice"), mint_hs256("op"));
    let hook = r#"function invoke(i){ return "ok"; }"#;
    assert_eq!(host.deploy_js(&bob, "things/{id}:onChange", hook), 201);
    let body = serde_json::json!({"from": "bob", "to": "alice", "path": "things", "subtree": true});
    let (status, text) = host.reown(&op, &body);
    assert_eq!(status, 200, "{text}");
    assert!(text.contains("\"paused\":true"), "precondition: the hook was moved and paused: {text}");
    // A data-plane change under the pattern resolves the paused hook.
    host.store_object(FORGED_PATH_RAW, r#"{"$owner":"alice","a":"a"}"#);
    assert_eq!(host.put_json(&alice, FORGED_PATH_WIRE, r#"{"a":"b"}"#), 204);
    let stderr = host.stderr_when(|s| s.contains("not fired: paused by an operator reown") && s.contains(MARK));
    assert_one_escaped_record(
        &stderr,
        &format!(
            "[hook {FORGED_PATH_ESC}:onChange] not fired: paused by an operator reown; its owner resumes it by redeploying its code"
        ),
    );
}

#[test]
fn adr0111_reown_log_lines_batch_01() {
    batch!(reown_boot_line_on, reown_boot_line_off_for_public, reown_audit_line_is_one_escaped_record,);
}

#[test]
fn adr0111_reown_log_lines_batch_02() {
    batch!(paused_skip_line_is_one_escaped_record,);
}
