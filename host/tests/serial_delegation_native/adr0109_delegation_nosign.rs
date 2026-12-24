//! ADR-0109 D12 (fix round 2, N1) - a node that cannot sign PAUSES delegated
//! code, and does not revoke. The real `restactd` binary over one fs data dir:
//!
//! 1. boot ON with a signing secret: alice governs an object owner-only, grants
//!    bob, bob (delegated) deploys a stamped `runs_as=owner exec=public` action;
//!    an anonymous invoke runs it (control: 200);
//! 2. reboot with NO `RESTACT_JWT_SECRET` and the switch unset: nothing is
//!    advertised, yet D12's "enabled, when signing is possible" makes the grant
//!    not live, so the same anonymous invoke is `403 delegation-bound`;
//! 3. reboot WITH the secret again: the invoke runs again, because pausing is not
//!    revoking (the grant was untouched).
//!
//! Run twice: in-process, and under `RESTACT_ISOLATION=process`, where the worker
//! cannot see the secret and must be TOLD the parent's computed liveness
//! (`RESTACT_DELEGATION=on|off` on the spawn); a worker that re-derived it from
//! the switch alone would run the stamped code as alice.
//!
//! Run with `cargo test -p restactd --test serial_delegation_native -- adr0109_delegation_nosign::`.

use crate::kill_on_drop::{KillOnDrop, SpawnOwned};
use crate::private_tempdir;

use std::io::{Read, Write};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine as _;
use hmac::{Hmac, KeyInit, Mac};
use sha2::Sha256;

use crate::bound_port;
use crate::shared_compile_cache;
use bound_port::wait_for_bound_port;

type Log = Arc<Mutex<Vec<u8>>>;
const SECRET: &str = "nosign-pin-secret-0123456789abcdef";
const COUNT: &str =
    r#"function invoke(i){ var n=Number(obj.get("n")||"0")+1; obj.set("n",String(n)); return String(n); }"#;

fn b64(b: &[u8]) -> String {
    URL_SAFE_NO_PAD.encode(b)
}

fn mint(sub: &str) -> String {
    let h = b64(br#"{"alg":"HS256","typ":"JWT"}"#);
    let exp = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs() + 86_400;
    let p = b64(format!(r#"{{"sub":"{sub}","exp":{exp}}}"#).as_bytes());
    let mut mac = Hmac::<Sha256>::new_from_slice(SECRET.as_bytes()).unwrap();
    mac.update(format!("{h}.{p}").as_bytes());
    format!("{h}.{p}.{}", b64(&mac.finalize().into_bytes()))
}

fn drain(mut s: impl Read + Send + 'static) -> (Log, std::thread::JoinHandle<()>) {
    let log: Log = Arc::new(Mutex::new(Vec::new()));
    let l2 = log.clone();
    let h = std::thread::spawn(move || {
        let mut buf = [0u8; 8192];
        while let Ok(n) = s.read(&mut buf) {
            if n == 0 {
                break;
            }
            l2.lock().unwrap().extend_from_slice(&buf[..n]);
        }
    });
    (log, h)
}

struct Host {
    child: KillOnDrop,
    port: u16,
    threads: Vec<std::thread::JoinHandle<()>>,
}

impl Host {
    fn boot(data: &std::path::Path, with_secret: bool, process: bool) -> Host {
        let repo = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_restactd"));
        cmd.current_dir(repo)
            .env("RESTACT_BIND", "127.0.0.1:0")
            .env("RESTACT_DATA_DIR", data)
            .env_remove("RESTACT_DATABASE_URL")
            .env_remove("RESTACT_DELEGATION")
            .env_remove("RESTACT_JWT_SECRET")
            .env_remove("RESTACT_ISOLATION");
        if with_secret {
            cmd.env("RESTACT_JWT_SECRET", SECRET);
        }
        if process {
            cmd.env("RESTACT_ISOLATION", "process");
        }
        cmd.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
        let warm = shared_compile_cache::first_compile_lock(&cmd, &shared_compile_cache::env_runners(&cmd));
        let mut child = cmd.spawn_owned().expect("spawn");
        let (out, t1) = drain(child.stdout.take().unwrap());
        let (err, t2) = drain(child.stderr.take().unwrap());
        let port = wait_for_bound_port(&mut child, &out, &err, Duration::from_secs(60));
        warm.warmed(&String::from_utf8_lossy(&out.lock().unwrap()));
        Host { child, port, threads: vec![t1, t2] }
    }

    fn req(&self, method: &str, path: &str, headers: &[(&str, &str)], body: &str) -> (u16, String) {
        let mut s = std::net::TcpStream::connect(("127.0.0.1", self.port)).expect("connect");
        s.set_read_timeout(Some(Duration::from_secs(30))).unwrap();
        let mut head = format!(
            "{method} {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\nContent-Length: {}\r\n",
            body.len()
        );
        for (k, v) in headers {
            head.push_str(&format!("{k}: {v}\r\n"));
        }
        write!(s, "{head}\r\n{body}").unwrap();
        let mut raw = String::new();
        let _ = s.read_to_string(&mut raw);
        let status = raw.split_whitespace().nth(1).and_then(|c| c.parse().ok()).unwrap_or(0);
        (status, raw.split("\r\n\r\n").nth(1).unwrap_or("").to_string())
    }

    fn stop(mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        for t in self.threads.drain(..) {
            let _ = t.join();
        }
    }
}

fn json_get(body: &str, key: &str) -> String {
    serde_json::from_str::<serde_json::Value>(body).unwrap()[key]
        .as_str()
        .unwrap_or_else(|| panic!("{key} in {body}"))
        .to_string()
}

/// The JS runner this file's deploys need (`lang=text/javascript`). Without it the
/// tests SKIP loudly, UNLESS `RESTACT_REQUIRE_JS=1`, where a missing runner is a
/// HARD FAILURE (the house convention, as `adr0100_guestlog_accesslog.rs`).
fn runner_available() -> bool {
    if let Ok(p) = std::env::var("RESTACT_JS_RUNNER_WASM") {
        // An explicit override governs: the spawned host reads the same variable.
        if std::path::Path::new(&p).exists() {
            return true;
        }
    } else {
        let default = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm");
        if default.exists() {
            return true;
        }
    }
    let msg = "js_runner.wasm is missing - run `scripts/build-js-runner.sh` once before \
               `cargo test --test serial_delegation_native -- adr0109_delegation_nosign::`.";
    if std::env::var("RESTACT_REQUIRE_JS").as_deref() == Ok("1") {
        panic!("RESTACT_REQUIRE_JS=1 but {msg}");
    }
    eprintln!("SKIP: {msg}");
    false
}

fn run(process: bool) {
    if !runner_available() {
        return;
    }
    let data = private_tempdir::private_tempdir();
    let u = std::process::id();
    let (alice, bob) = (format!("alice{u}"), format!("bob{u}"));
    let (at, bt) = (mint(&alice), mint(&bob));
    let sw = format!("sw{u}");
    let json = |t: &str| [("Authorization", format!("Bearer {t}")), ("Content-Type", "application/json".to_string())];
    let h = |v: &[(String, String)]| -> Vec<(String, String)> { v.to_vec() };
    let _ = h;

    // Phase 1: on, with a secret.
    let host = Host::boot(data.path(), true, process);
    let auth_a = json(&at);
    let hdr_a: Vec<(&str, &str)> = auth_a.iter().map(|(k, v)| (*k, v.as_str())).collect();
    let (s, b) = host.req(
        "PUT",
        &format!("/act/{sw}"),
        &hdr_a,
        r#"{"seed":"1","$policy":{"read":["owner"],"write":["owner"],"delete":["owner"]}}"#,
    );
    assert!(s == 201 || s == 204 || s == 200, "create: {s} {b}");
    let (s, g) = host.req("POST", "/act/tokens/grants", &hdr_a, &format!(r#"{{"actor":"{bob}","read_only":false}}"#));
    assert_eq!(s, 201, "grant: {g}");
    let gid = json_get(&g, "id");
    let form = format!(
        "grant_type=urn%3Aietf%3Aparams%3Aoauth%3Agrant-type%3Atoken-exchange&subject_token={gid}&subject_token_type=urn%3Arestact%3Aparams%3Aoauth%3Atoken-type%3Agrant&actor_token={bt}&actor_token_type=urn%3Aietf%3Aparams%3Aoauth%3Atoken-type%3Aaccess_token"
    );
    let (s, x) =
        host.req("POST", "/act/tokens/exchange", &[("Content-Type", "application/x-www-form-urlencoded")], &form);
    assert_eq!(s, 200, "exchange: {x}");
    let dt = json_get(&x, "access_token");
    let (s, b) = host.req(
        "POST",
        // restact#342: not a timing test; the 2 s default 504s on a loaded runner.
        &format!("/act/modules?verb={sw}:act&lang=text/javascript&wall_ms=30000&kind=action&runs_as=owner&exec=public"),
        &[("Authorization", &format!("Bearer {dt}")), ("Content-Type", "text/javascript")],
        COUNT,
    );
    assert!(s == 200 || s == 201, "deploy: {s} {b}");
    let anon = |h: &Host| h.req("POST", &format!("/act/{sw}:act"), &[("Content-Type", "application/json")], "{}");
    let (s, b) = anon(&host);
    assert_eq!(s, 200, "control (live grant): {b}");
    host.stop();

    // Phase 2: NO secret, switch unset. Paused.
    let host = Host::boot(data.path(), false, process);
    let (s, b) = anon(&host);
    assert_eq!(s, 403, "process={process}: a node that cannot sign must pause stamped code: {b}");
    assert!(b.contains("delegation-bound"), "{b}");
    host.stop();

    // Phase 3: the secret is back. Pausing was not revoking.
    let host = Host::boot(data.path(), true, process);
    let (s, b) = anon(&host);
    assert_eq!(s, 200, "process={process}: the grant was only paused: {b}");
    host.stop();
}

fn a_node_that_cannot_sign_pauses_stamped_code_in_process() {
    run(false);
}

fn a_node_that_cannot_sign_pauses_stamped_code_under_process_isolation() {
    run(true);
}

#[test]
fn adr0109_delegation_nosign_batch_01() {
    batch!(
        a_node_that_cannot_sign_pauses_stamped_code_in_process,
        a_node_that_cannot_sign_pauses_stamped_code_under_process_isolation,
    );
}
