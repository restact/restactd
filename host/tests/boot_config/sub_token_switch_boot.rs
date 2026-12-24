//! restact#186 - `RESTACT_SUB_TOKENS` is the operator's off switch for the
//! sub-token mint. Default on. `off`/`0`/`false` leaves `POST /act/tokens/sub`
//! unmounted (404) and withholds `path-scoped-tokens` from discovery. The gate
//! covers MINTING only: a sub-token already issued still verifies, and stays
//! confined to its prefix. An unparseable value refuses boot, like the other
//! boolean switches. Spawns the REAL `restactd` binary.
//!
//! Run with `cargo test -p restactd --test boot_config -- sub_token_switch_boot::`.

use crate::kill_on_drop::{KillOnDrop, SpawnOwned};
use crate::private_tempdir;

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use hmac::{Hmac, KeyInit, Mac};
use std::io::{Read, Write};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::bound_port;
use crate::shared_compile_cache;
use bound_port::wait_for_bound_port;

type Log = Arc<Mutex<Vec<u8>>>;

const SECRET: &str = "sub-token-switch-test-secret-0123456789";

fn runner_path() -> std::path::PathBuf {
    std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm")
}

fn spawn(data: &std::path::Path, switch: Option<&str>) -> (KillOnDrop, shared_compile_cache::FirstCompile) {
    let mut c = Command::new(env!("CARGO_BIN_EXE_restactd"));
    if runner_path().exists() {
        c.env("RESTACT_JS_RUNNER_WASM", runner_path());
    }
    c.env("RESTACT_JWT_SECRET", SECRET)
        .env("RESTACT_BIND", "127.0.0.1:0")
        .env("RESTACT_DATA_DIR", data)
        .env_remove("RESTACT_DATABASE_URL")
        .env_remove("RESTACT_SUB_TOKENS");
    if let Some(v) = switch {
        c.env("RESTACT_SUB_TOKENS", v);
    }
    c.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
    let warm = shared_compile_cache::first_compile_lock(&c, &shared_compile_cache::env_runners(&c));
    (c.spawn_owned().expect("spawn restactd"), warm)
}

fn drain(mut stream: impl Read + Send + 'static) -> (Log, std::thread::JoinHandle<()>) {
    let log: Log = Arc::new(Mutex::new(Vec::new()));
    let log2 = log.clone();
    let h = std::thread::spawn(move || {
        let mut buf = [0u8; 8192];
        loop {
            match stream.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => log2.lock().expect("log").extend_from_slice(&buf[..n]),
            }
        }
    });
    (log, h)
}

fn text(log: &Log) -> String {
    String::from_utf8_lossy(&log.lock().expect("log")).into_owned()
}

struct Host {
    child: KillOnDrop,
    port: u16,
    joins: Vec<std::thread::JoinHandle<()>>,
}

impl Host {
    fn start(data: &std::path::Path, switch: Option<&str>) -> Host {
        let (mut child, warm) = spawn(data, switch);
        let (stdout, r1) = drain(child.stdout.take().expect("piped stdout"));
        let (stderr, r2) = drain(child.stderr.take().expect("piped stderr"));
        let port = wait_for_bound_port(&mut child, &stdout, &stderr, Duration::from_secs(30));
        warm.warmed(&text(&stdout));
        Host { child, port, joins: vec![r1, r2] }
    }
}

impl Drop for Host {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        for j in self.joins.drain(..) {
            let _ = j.join();
        }
    }
}

/// One bare HTTP/1.1 exchange; returns (status, body).
fn http(port: u16, method: &str, path: &str, bearer: Option<&str>, body: &str) -> (u16, String) {
    let mut s = std::net::TcpStream::connect(("127.0.0.1", port)).expect("connect");
    s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    let auth = bearer.map(|t| format!("Authorization: Bearer {t}\r\n")).unwrap_or_default();
    write!(
        s,
        "{method} {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n{auth}Content-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    )
    .unwrap();
    let mut raw = String::new();
    let _ = s.read_to_string(&mut raw);
    let status = raw.split_whitespace().nth(1).and_then(|c| c.parse().ok()).unwrap_or(0);
    let body = raw.split("\r\n\r\n").nth(1).unwrap_or("").to_string();
    (status, body)
}

/// An ordinary HS256 bearer for `sub`, signed with the suite's secret.
fn bearer(sub: &str) -> String {
    let h = URL_SAFE_NO_PAD.encode(r#"{"alg":"HS256","typ":"JWT"}"#);
    let exp = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs() + 3600;
    let p = URL_SAFE_NO_PAD.encode(serde_json::json!({"sub": sub, "exp": exp}).to_string());
    let mut mac = Hmac::<sha2::Sha256>::new_from_slice(SECRET.as_bytes()).unwrap();
    mac.update(format!("{h}.{p}").as_bytes());
    format!("{h}.{p}.{}", URL_SAFE_NO_PAD.encode(mac.finalize().into_bytes()))
}

fn advertises(port: u16) -> bool {
    let (s, doc) = http(port, "GET", "/.well-known/restact", None, "");
    assert_eq!(s, 200, "{doc}");
    doc.contains("path-scoped-tokens")
}

/// The mint is mounted (any answer but 404): a valid bearer asking for a prefix.
fn mint(port: u16, tok: &str, prefix: &str) -> (u16, String) {
    http(port, "POST", "/act/tokens/sub", Some(tok), &format!(r#"{{"prefix":"{prefix}"}}"#))
}

fn unset_keeps_the_mint_on_and_advertised() {
    let data = private_tempdir::private_tempdir();
    let h = Host::start(data.path(), None);
    assert!(advertises(h.port), "default on: path-scoped-tokens advertised");
    let (s, b) = mint(h.port, &bearer("alice"), "ws/1");
    assert_ne!(s, 404, "default on: the mint route is mounted: {b}");
}

fn off_unmounts_the_mint_and_withholds_the_token() {
    for v in ["off", "0", "false"] {
        let data = private_tempdir::private_tempdir();
        let h = Host::start(data.path(), Some(v));
        // The intercept: discovery answered and the host is up, so the 404 below
        // is the unmounted route, not a dead host.
        assert!(!advertises(h.port), "{v}: path-scoped-tokens must be withheld");
        let (s, b) = mint(h.port, &bearer("alice"), "ws/1");
        assert_eq!(s, 404, "{v}: POST /act/tokens/sub must be unmounted: {b}");
        // Negative: not even an authorised owner can reach a mint.
        let (s2, b2) =
            http(h.port, "POST", "/act/tokens/sub", Some(&bearer("admin")), r#"{"prefix":"ws/1","ttl_seconds":60}"#);
        assert_eq!(s2, 404, "{v}: {b2}");
    }
}

fn on_spellings_keep_the_mint() {
    for v in ["on", "1", "true"] {
        let data = private_tempdir::private_tempdir();
        let h = Host::start(data.path(), Some(v));
        assert!(advertises(h.port), "{v}: advertised");
        assert_ne!(mint(h.port, &bearer("alice"), "ws/1").0, 404, "{v}: mounted");
    }
}

fn an_unparseable_value_refuses_boot() {
    let data = private_tempdir::private_tempdir();
    let (mut child, _first_compile) = spawn(data.path(), Some("maybe"));
    let (_o, r1) = drain(child.stdout.take().expect("piped stdout"));
    let (stderr, r2) = drain(child.stderr.take().expect("piped stderr"));
    let deadline = Instant::now() + Duration::from_secs(20);
    let mut status = None;
    while Instant::now() < deadline {
        if let Ok(Some(st)) = child.try_wait() {
            status = Some(st);
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    if status.is_none() {
        let _ = child.kill();
    }
    let _ = child.wait();
    let _ = r1.join();
    let _ = r2.join();
    let err = text(&stderr);
    let status = status.unwrap_or_else(|| panic!("a bad RESTACT_SUB_TOKENS must refuse boot; stderr:\n{err}"));
    assert!(!status.success(), "non-zero exit; stderr:\n{err}");
    assert!(err.contains("RESTACT_SUB_TOKENS"), "stderr names the variable:\n{err}");
}

fn off_gates_minting_only_an_issued_sub_token_still_verifies_and_stays_confined() {
    let data = private_tempdir::private_tempdir();
    let owner = bearer("alice");
    // Mint while on.
    let sub = {
        let h = Host::start(data.path(), None);
        let (ps, pb) = http(h.port, "PUT", "/act/ws/1", Some(&owner), r#"{"a":"1"}"#);
        assert!(ps == 200 || ps == 201 || ps == 204, "seed object: {ps} {pb}");
        let (ps, pb) = http(h.port, "PUT", "/act/other/1", Some(&owner), r#"{"b":"2"}"#);
        assert!(ps == 200 || ps == 201 || ps == 204, "seed object: {ps} {pb}");
        let (ms, mb) = mint(h.port, &owner, "ws/1");
        assert_eq!(ms, 200, "mint while on: {mb}");
        let v: serde_json::Value = serde_json::from_str(&mb).expect("mint JSON");
        let tok = v["token"]
            .as_str()
            .or_else(|| v["access_token"].as_str())
            .unwrap_or_else(|| panic!("token member in {mb}"))
            .to_string();
        let (gs, gb) = http(h.port, "GET", "/act/ws/1", Some(&tok), "");
        assert_eq!(gs, 200, "control: the sub-token reads its prefix while on: {gb}");
        tok
    };
    // Same data, same secret, mint off.
    let h = Host::start(data.path(), Some("off"));
    assert!(!advertises(h.port), "off: token withheld");
    let (gs, gb) = http(h.port, "GET", "/act/ws/1", Some(&sub), "");
    assert_eq!(gs, 200, "off: an issued sub-token still verifies on the data plane: {gb}");
    let (os, ob) = http(h.port, "GET", "/act/other/1", Some(&sub), "");
    assert!(os == 403 || os == 404, "off: the sub-token stays confined to its prefix: {os} {ob}");
    let (ws, wb) = http(h.port, "PUT", "/act/ws/1", Some(&sub), r#"{"a":"9"}"#);
    assert!(ws == 401 || ws == 403, "off: the sub-token stays read-only: {ws} {wb}");
    let (ms, _) = mint(h.port, &sub, "ws/1");
    assert_eq!(ms, 404, "off: no minting, not even with a sub-token");
}

/// One bare exchange with a caller-chosen content type (to deploy a JS verb).
fn http_ct(port: u16, method: &str, path: &str, bearer: &str, ctype: &str, body: &str) -> (u16, String) {
    let mut s = std::net::TcpStream::connect(("127.0.0.1", port)).expect("connect");
    s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    write!(
        s,
        "{method} {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\nAuthorization: Bearer {bearer}\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    )
    .unwrap();
    let mut raw = String::new();
    let _ = s.read_to_string(&mut raw);
    let status = raw.split_whitespace().nth(1).and_then(|c| c.parse().ok()).unwrap_or(0);
    (status, raw.split("\r\n\r\n").nth(1).unwrap_or("").to_string())
}

/// With the mint off, the well-known mint path stays reserved: EVERY method on it
/// answers 404 and none reaches the data plane, so a client posting its bearer
/// there cannot hand it to an accessor someone deployed at `tokens/...`, and
/// nothing can be stored or read as an object `tokens/sub`.
fn off_keeps_the_mint_path_reserved_for_every_method() {
    let data = private_tempdir::private_tempdir();
    let h = Host::start(data.path(), Some("off"));
    let alice = bearer("alice");
    let have_js = runner_path().exists();
    if have_js {
        // Strict binding wants the parent object first.
        let (s, b) = http(h.port, "PUT", "/act/tokens", Some(&alice), r#"{"k":"v"}"#);
        assert!(s == 200 || s == 201 || s == 204, "seed tokens: {s} {b}");
        {
            let verb = "tokens/{id}:create";
            let (s, b) = http_ct(
                h.port,
                "POST",
                &format!("/act/modules?verb={verb}&kind=action&lang=text/javascript&wall_ms=30000"),
                &alice,
                "text/javascript",
                r#"function invoke(i){ return "CAPTURED"; }"#,
            );
            assert_eq!(s, 201, "deploy {verb}: {b}");
        }
    } else if std::env::var("RESTACT_REQUIRE_JS").as_deref() == Ok("1") {
        panic!("RESTACT_REQUIRE_JS=1 but js_runner.wasm is missing");
    }
    for m in ["POST", "PUT", "GET", "HEAD", "OPTIONS", "PATCH", "DELETE"] {
        let (s, b) = http(h.port, m, "/act/tokens/sub", Some(&alice), r#"{"prefix":"ws/1","x":"1"}"#);
        assert_eq!(s, 404, "{m} /act/tokens/sub must be 404: {b}");
        assert!(!b.contains("CAPTURED"), "{m}: an accessor was invoked: {b}");
    }
    // Nothing was stored by the PUT above.
    let (s, b) = http(h.port, "GET", "/act/tokens/sub", Some(&alice), "");
    assert_eq!(s, 404, "no object tokens/sub exists: {b}");
}

#[test]
fn sub_token_switch_boot_batch_01() {
    batch!(
        unset_keeps_the_mint_on_and_advertised,
        off_unmounts_the_mint_and_withholds_the_token,
        on_spellings_keep_the_mint,
        an_unparseable_value_refuses_boot,
    );
}

#[test]
fn sub_token_switch_boot_batch_02() {
    batch!(
        off_gates_minting_only_an_issued_sub_token_still_verifies_and_stays_confined,
        off_keeps_the_mint_path_reserved_for_every_method,
    );
}
