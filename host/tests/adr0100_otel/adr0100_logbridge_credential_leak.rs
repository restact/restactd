//! ADR-0100 amendment (2026-09-22) — `tracing-subscriber`'s default features
//! pull in `tracing-log`, whose `LogTracer` (installed by `try_init()`,
//! `tracing-subscriber-0.3.23` `src/util.rs:68-74`) bridges every `log::`
//! record into the stderr formatter D3 built. `ureq` 2.12.1 logs the full
//! outbound request prelude — method, path, and every header — at `debug`
//! (`ureq/src/unit.rs:480-489`), redacting only `Authorization` and `Cookie`.
//! The mediated-egress path (`host/src/egress.rs`) sends a connector's
//! spliced headers — which may carry a resolved secret, e.g. an `x-api-key`
//! (ADR-0095's `llm` connector) — through exactly that `ureq` call. Before
//! ADR-0100's B.4 landed `tracing-subscriber` as an unconditional dependency,
//! there was no `log` backend at all, so this could not happen: `RESTACT_LOG`
//! is a NEW knob, and turning it to `debug` must never turn on a channel that
//! prints a resolved credential to stderr.
//!
//! This is a **process-level, black-box** reproduction — it spawns the real
//! `restactd` binary (`env!("CARGO_BIN_EXE_restactd")`) exactly as
//! `adr0100_telemetry_boot.rs` does, drives the full production path a real
//! deployment would use (an HS256 bearer JWT, a governed connector + a
//! governed secret reference bound to it, the file secrets backend, the
//! `POST /demo/egress` mediated-call shim `RESTACT_DEMO_NATIVE=1` mounts —
//! ADR-0094), and asserts against the captured stderr and a real loopback
//! stub "upstream" the outbound call actually reaches. It is RED on current
//! main: the resolved secret appears verbatim on stderr under
//! `RESTACT_LOG=debug`. The fix (dropping `tracing-log` — see the same-change
//! ADR-0100 amendment) makes it GREEN by removing the `log` bridge entirely,
//! so `ureq`'s `log::debug!` record is never turned into a `tracing` event in
//! the first place, and the (positive control) requirement — the header still
//! reaches the real upstream unmodified — proves the fix did not also break
//! the feature it is protecting.
//!
//! Run with `cd host && cargo test --test
//! adr0100_logbridge_credential_leak`.

use crate::kill_on_drop::{KillOnDrop, SpawnOwned};
use crate::private_tempdir;

use std::io::{Read, Write};
use std::net::TcpListener;
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// The test client: 4xx/5xx come back as ordinary responses (ureq 3 would otherwise turn them
/// into an `Err` that drops the body), and no proxy variable is honoured.
fn http() -> ureq::Agent {
    ureq::Agent::config_builder().http_status_as_error(false).proxy(None).build().into()
}

use crate::bound_port;
use bound_port::wait_for_bound_port;

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use hmac::{Hmac, KeyInit, Mac};
use sha2::Sha256;

type HmacSha256 = Hmac<Sha256>;

// ── HS256 bearer minting (mirrors host/src/auth.rs's own `mint`/`hs256` test
// helpers — this is a separate `tests/*.rs` binary crate, so it is copied,
// not imported, exactly like adr0100_telemetry_boot.rs's header comment
// explains for its own harness) ─────────────────────────────────────────────

fn b64(bytes: &[u8]) -> String {
    URL_SAFE_NO_PAD.encode(bytes)
}

fn mint_hs256(header_json: &str, payload_json: &str, secret: &[u8]) -> String {
    let h = b64(header_json.as_bytes());
    let p = b64(payload_json.as_bytes());
    let mut mac = HmacSha256::new_from_slice(secret).expect("hmac key");
    mac.update(format!("{h}.{p}").as_bytes());
    let sig = b64(&mac.finalize().into_bytes());
    format!("{h}.{p}.{sig}")
}

// ── A minimal loopback "upstream" the mediated call reaches for real. The
// connector's `destination.host` must be a DNS name (ADR-0094 D1 — an address
// literal is refused), and `RESTACT_EGRESS_ALLOW`'s loopback recognition
// (D5.5) is keyed on the literal spelling `localhost`, which this box's
// resolver returns as `::1` first — so the stub binds `[::1]`, not
// `127.0.0.1`, or the mediated call never reaches it at all. ──────────────────

fn free_ipv6_loopback_port() -> u16 {
    let l = TcpListener::bind("[::1]:0").expect("bind an ephemeral ::1 port for the stub upstream");
    l.local_addr().expect("local_addr").port()
}

/// Accepts exactly one connection, captures the raw request text (headers
/// included) into `seen`, and answers `200 ok`. The mediated call this test
/// drives is synchronous end-to-end (the test's own request to `/demo/egress`
/// blocks until the host's outbound call to this stub has completed), so the
/// caller can read `seen` immediately after that response comes back.
fn spawn_stub_upstream(port: u16, seen: Arc<Mutex<Option<String>>>) {
    std::thread::spawn(move || {
        let listener = TcpListener::bind(("::1", port)).expect("rebind the reserved stub port");
        if let Ok((mut conn, _)) = listener.accept() {
            let mut data = Vec::new();
            let mut buf = [0u8; 8192];
            loop {
                match conn.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        data.extend_from_slice(&buf[..n]);
                        if data.windows(4).any(|w| w == b"\r\n\r\n") {
                            break;
                        }
                    }
                }
            }
            *seen.lock().expect("seen mutex") = Some(String::from_utf8_lossy(&data).into_owned());
            let body = b"ok";
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            let _ = conn.write_all(resp.as_bytes());
            let _ = conn.write_all(body);
        }
    });
}

// ── Spawn the real restactd binary, capture its stderr (mirrors
// adr0100_telemetry_boot.rs's `HostProc`, copied rather than shared) ────────

struct HostProc {
    child: KillOnDrop,
    base: String,
    log: Arc<Mutex<Vec<u8>>>,
    _data: tempfile::TempDir,
    _secrets_dir: tempfile::TempDir,
}

impl HostProc {
    /// F-PORT (ADR-0100 C.10, the review N-1): hands the child a literal
    /// `RESTACT_BIND=127.0.0.1:0` -- no port is reserved-and-dropped by this
    /// harness -- and reads the REAL port the OS chose off the child's own
    /// post-bind boot line (`bound_port::wait_for_bound_port`), the same
    /// mechanism `support/c7a_host.rs::start_in` uses.
    fn start(extra_env: &[(&str, &str)]) -> Self {
        let data = private_tempdir::private_tempdir();
        let secrets_dir = private_tempdir::private_tempdir();
        let bin = env!("CARGO_BIN_EXE_restactd");
        let mut cmd = Command::new(bin);
        cmd.env("RESTACT_BIND", "127.0.0.1:0")
            .env("RESTACT_DATA_DIR", data.path())
            .env("RESTACT_SECRETS_URL", format!("file:{}", secrets_dir.path().join("secrets.json").display()))
            .env("RESTACT_SECRETS_MOUNT", "ws/{ws}/secrets/{name}")
            .env("RESTACT_EGRESS_CONNECTOR_PREFIX", "ws/1/connectors")
            .env("RESTACT_EGRESS_ALLOW_LOOPBACK", "1")
            .env("RESTACT_DEMO_NATIVE", "1")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        for (k, v) in extra_env {
            cmd.env(k, v);
        }
        let mut child = cmd.spawn_owned().expect("spawn restactd");
        let stdout = child.stdout.take().expect("piped stdout");
        let stdout_log = Arc::new(Mutex::new(Vec::new()));
        let stdout_log2 = stdout_log.clone();
        std::thread::spawn(move || {
            let mut stdout = stdout;
            let mut buf = [0u8; 8192];
            loop {
                match stdout.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => stdout_log2.lock().expect("stdout mutex").extend_from_slice(&buf[..n]),
                }
            }
        });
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
        let port = wait_for_bound_port(&mut child, &stdout_log, &log, Duration::from_secs(45));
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
        Self { child, base, log, _data: data, _secrets_dir: secrets_dir }
    }

    fn stderr_text(&self) -> String {
        String::from_utf8_lossy(&self.log.lock().expect("log mutex")).into_owned()
    }

    fn stderr_len(&self) -> usize {
        self.log.lock().expect("log mutex").len()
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

    fn put_json(&self, path: &str, token: &str, body: &serde_json::Value) -> u16 {
        let url = format!("{}/act/{path}", self.base);
        let r = http()
            .put(&url)
            .header("Authorization", &format!("Bearer {token}"))
            .header("Content-Type", "application/json")
            .send(&body.to_string());
        match r {
            Ok(resp) => resp.status().as_u16(),
            Err(e) => panic!("PUT {path} failed to even get a status: {e}"),
        }
    }

    /// `POST /demo/egress?connector=...&target=...&method=...` (ADR-0094's
    /// embedder-shim route, `host/src/lib.rs`) — returns (status, body).
    fn demo_egress(&self, token: &str, connector: &str, target: &str, method: &str) -> (u16, String) {
        let url = format!(
            "{}/demo/egress?connector={}&target={}&method={method}",
            self.base,
            connector.replace('/', "%2F"),
            target.replace('/', "%2F"),
        );
        let r = http().post(&url).header("Authorization", &format!("Bearer {token}")).send_empty();
        match r {
            Ok(resp) => {
                let status = resp.status().as_u16();
                (status, resp.into_body().read_to_string().unwrap_or_default())
            }
            Err(e) => panic!("POST /demo/egress failed to even get a status: {e}"),
        }
    }
}

impl Drop for HostProc {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// **RED on current main.** A connector splices a governed secret (a canary
/// standing in for a real connector credential, e.g. an `llm` connector's
/// `x-api-key`) into an outbound header; the mediated call reaches a real
/// loopback stub. Under `RESTACT_LOG=debug`, `ureq`'s own `log::debug!` of
/// the outbound request prelude — bridged into this host's `tracing`
/// subscriber by `tracing-subscriber`'s default `tracing-log` feature
/// (ADR-0100 B.4) — prints that header, canary included, to stderr. The fix
/// (dropping the `tracing-log` feature) must make this GREEN while leaving
/// the (positive control) assertion — the canary still reaches the real
/// upstream — true throughout.
#[test]
fn a_connector_spliced_secret_never_reaches_stderr_under_restact_log_debug() {
    let jwt_secret = "logbridge-poc-jwt-secret-do-not-reuse";
    let canary = "CANARY-4f27b3e6c1a94d9db0a5e3a8b1c2d7f0-DO-NOT-LEAK";

    let stub_port = free_ipv6_loopback_port();
    let stub_seen: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
    spawn_stub_upstream(stub_port, stub_seen.clone());

    let host = HostProc::start(&[
        ("RESTACT_JWT_SECRET", jwt_secret),
        ("RESTACT_EGRESS_ALLOW", &format!("localhost:{stub_port}")),
        ("RESTACT_LOG", "debug"),
    ]);

    let token = mint_hs256(
        r#"{"alg":"HS256","typ":"JWT"}"#,
        &format!(
            r#"{{"sub":"logbridge-tester","exp":{}}}"#,
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs() + 86_400
        ),
        jwt_secret.as_bytes(),
    );

    // The connector: born governed (owner-only write/delete, ADR-0094 D1
    // rule 3), one declared secret reference, spliced into a header ureq
    // does NOT redact (unlike `Authorization`/`Cookie`) — exactly the
    // `x-api-key` shape the defect report names for the `llm` connector.
    let destination =
        serde_json::json!({"host": "localhost", "port": stub_port.to_string(), "tls": "required"}).to_string();
    let secret_refs = serde_json::json!(["ws/1/secrets/key"]).to_string();
    let splice = serde_json::json!({"headers": {"x-canary-secret": "${secret:ws/1/secrets/key}"}}).to_string();
    let connector_body = serde_json::json!({
        "$policy": {"read": ["owner"], "write": ["owner"], "delete": ["owner"]},
        "destination": destination,
        "secretRefs": secret_refs,
        "splice": splice,
    });
    assert_eq!(host.put_json("ws/1/connectors/api", &token, &connector_body), 201);

    // The secret reference: bound back to the connector (ADR-0094 D4.1's
    // two-sided binding).
    let connectors_back = serde_json::json!(["ws/1/connectors/api"]).to_string();
    let secret_ref_body = serde_json::json!({
        "$policy": {"read": ["owner"], "write": ["owner"], "delete": ["owner"]},
        "connectors": connectors_back,
    });
    assert_eq!(host.put_json("ws/1/secrets/key", &token, &secret_ref_body), 201);

    // The mediated write (ADR-0087 D4): rotates the CANARY into the file
    // secrets backend. Never persisted as a plain object property.
    let auth = format!("Bearer {token}");
    let (status, body) = crate::seal::seal(&host.base, "ws/1/secrets/key", canary, &[("Authorization", &auth)]);
    assert!((200..300).contains(&status), "the value write must succeed: {status} {body}");

    let (status, body) = host.demo_egress(&token, "ws/1/connectors/api", "/canary", "GET");
    assert_eq!(status, 200, "the mediated call itself must succeed; body: {body}");

    // Positive control: the canary DID travel — the whole point of the
    // feature under test, and proof this reproduction actually exercises the
    // real splice-and-send path rather than failing before it.
    let seen = stub_seen.lock().expect("seen mutex").clone();
    let seen = seen.unwrap_or_else(|| panic!("the stub upstream never received a request"));
    assert!(
        seen.contains(canary),
        "positive control failed: the stub upstream never saw the spliced canary header; \
         request it received:\n{seen}"
    );

    host.settle();
    let stderr = host.stderr_text();
    assert!(
        !stderr.contains(canary),
        "the resolved secret must NEVER reach stderr, under any RESTACT_LOG level — a \
         `log::debug!` record from a dependency (ureq's own outbound-request-prelude log, \
         ureq/src/unit.rs) must never be bridged into this host's tracing subscriber \
         (ADR-0100 amendment, 2026-09-22); full stderr:\n{stderr}"
    );
}
