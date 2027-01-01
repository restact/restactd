//! restact#325: subjects from an external identity source (OIDC, the trusted identity
//! header) may not claim a namespace the operator or embedder reserved, and may not
//! contain a colon, whitespace or a format character; HS256 is exempt from those, and
//! a control character is refused on every ordinary path. Written FIRST (TDD).
//!
//! A header value must be ASCII to reach the host (a non-ASCII one reads as absent), so the
//! fullwidth-colon and format-character rules are exercised through OIDC and HS256 only.
//!
//! Black-box: spawns the REAL `restactd` binary, so it needs no symbol that does not
//! exist yet and fails on assertions today. Each scenario runs in-process and under
//! `RESTACT_ISOLATION=process`.
//!
//! The pure parsers, the `HostBuilder::reserve_subject_prefix` union and the exact
//! log/boot-line formatters are left to the implementer's own unit tests (they need
//! symbols this file cannot name yet); the observable halves are pinned here.
//!
//! Run with `umask 022 && cargo test -p restactd --test protocol_misc -- adr0121_reserved_subjects::`.

use crate::kill_on_drop::{KillOnDrop, SpawnOwned};
use std::io::{Read, Write};
use std::net::TcpListener;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use hmac::{Hmac, KeyInit, Mac};
use sha2::Sha256;

use crate::drained;
use crate::private_tempdir;

use crate::bound_port;
use bound_port::wait_for_bound_port;

const SECRET: &str = "adr0121-reserved-subjects-secret-padding-32";
const HDR: &str = "X-Forwarded-User";

use drained::Log;

/// The test client: 4xx/5xx come back as ordinary responses (ureq 3 would otherwise turn them
/// into an `Err` that drops the body), and no proxy variable is honoured.
fn http() -> ureq::Agent {
    ureq::Agent::config_builder().http_status_as_error(false).proxy(None).build().into()
}

fn text(log: &Log) -> String {
    String::from_utf8_lossy(&log.lock().expect("log")).into_owned()
}

fn mint_hs256(sub: &str) -> String {
    let header = URL_SAFE_NO_PAD.encode(r#"{"alg":"HS256","typ":"JWT"}"#);
    let payload = URL_SAFE_NO_PAD.encode(serde_json::json!({"sub": sub, "exp": std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs() + 86_400}).to_string());
    let signing_input = format!("{header}.{payload}");
    let mut mac = <Hmac<Sha256>>::new_from_slice(SECRET.as_bytes()).expect("hmac key");
    mac.update(signing_input.as_bytes());
    format!("{signing_input}.{}", URL_SAFE_NO_PAD.encode(mac.finalize().into_bytes()))
}

fn base_cmd(data: &std::path::Path, isolation: bool, env: &[(&str, &str)]) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_restactd"));
    for k in [
        "RESTACT_ISOLATION",
        "RESTACT_DATABASE_URL",
        "RESTACT_TRUSTED_IDENTITY_HEADER",
        "RESTACT_JWT_SECRET",
        "RESTACT_OIDC_ISSUER",
        "RESTACT_OIDC_JWKS_URL",
        "RESTACT_OIDC_AUDIENCE",
        "RESTACT_OIDC_SUBJECT_CLAIM",
        "RESTACT_OIDC_ROLES_CLAIM",
        "RESTACT_OIDC_GROUPS_CLAIM",
        "RESTACT_MCP",
        "RESTACT_RESERVED_SUBJECT_PREFIXES",
        "RESTACT_EXTERNAL_SUBJECT_ALLOW",
        "RESTACT_DELEGATION",
        "RESTACT_LOG",
        "RESTACT_LOG_FORMAT",
        "OTEL_EXPORTER_OTLP_ENDPOINT",
    ] {
        cmd.env_remove(k);
    }
    cmd.env("RESTACT_BIND", "127.0.0.1:0").env("RESTACT_DATA_DIR", data);
    if isolation {
        cmd.env("RESTACT_ISOLATION", "process");
    }
    for (k, v) in env {
        cmd.env(k, v);
    }
    cmd.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
    cmd
}

struct Host {
    child: KillOnDrop,
    base: String,
    err: Log,
    err_reader: Option<std::thread::JoinHandle<()>>,
    _data: tempfile::TempDir,
}

impl Host {
    fn start(isolation: bool, env: &[(&str, &str)]) -> Self {
        let data = private_tempdir::private_tempdir();
        let mut child = base_cmd(data.path(), isolation, env).spawn_owned().expect("spawn restactd");
        let (out, _out_reader) = drained::spawn_reader(child.stdout.take().expect("stdout"));
        let (err, err_reader) = drained::spawn_reader(child.stderr.take().expect("stderr"));
        let port = wait_for_bound_port(&mut child, &out, &err, Duration::from_secs(60));
        let base = format!("http://127.0.0.1:{port}");
        let deadline = Instant::now() + Duration::from_secs(45);
        while !http().get(&format!("{base}/healthz")).call().is_ok_and(|r| r.status().is_success()) {
            assert!(Instant::now() < deadline, "host not healthy; stderr:\n{}", text(&err));
            std::thread::sleep(Duration::from_millis(50));
        }
        Host { child, base, err, err_reader, _data: data }
    }

    /// `(status, body)` of a request with an optional bearer and extra headers.
    fn req(
        &self,
        method: &str,
        path: &str,
        bearer: Option<&str>,
        hs: &[(&str, &str)],
        body: Option<&str>,
    ) -> (u16, String) {
        let mut r = ureq::http::Request::builder().method(method).uri(format!("{}{path}", self.base));
        if let Some(b) = bearer {
            r = r.header("Authorization", format!("Bearer {b}"));
        }
        for (k, v) in hs {
            r = r.header(*k, *v);
        }
        let res = match body {
            Some(b) => http().run(r.header("Content-Type", "application/json").body(b.to_string()).expect("request")),
            None => http().run(r.body(()).expect("request")),
        };
        match res {
            Ok(resp) => (resp.status().as_u16(), resp.into_body().read_to_string().unwrap_or_default()),
            Err(e) => panic!("{method} {path}: {e}; stderr:\n{}", text(&self.err)),
        }
    }

    fn put(&self, path: &str, bearer: Option<&str>, hs: &[(&str, &str)]) -> (u16, String) {
        self.req("PUT", path, bearer, hs, Some(r#"{"k":"v"}"#))
    }

    fn stderr(&self) -> String {
        text(&self.err)
    }

    /// Stop the host and return its whole stderr: the reader runs on its own thread, so a log read
    /// while the host lives can trail what it has written.
    fn stderr_after_stop(&mut self) -> String {
        let _ = self.child.kill();
        let _ = self.child.wait();
        drained::finish(&mut self.err_reader, &self.err, "stderr");
        text(&self.err)
    }
}

impl Drop for Host {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn modes() -> [bool; 2] {
    [false, true]
}

fn label(iso: bool) -> &'static str {
    if iso {
        "process"
    } else {
        "in-process"
    }
}

fn trusted_env<'a>(extra: &[(&'a str, &'a str)]) -> Vec<(&'a str, &'a str)> {
    let mut v = vec![("RESTACT_JWT_SECRET", SECRET), ("RESTACT_TRUSTED_IDENTITY_HEADER", HDR)];
    v.extend_from_slice(extra);
    v
}

/// Refused: a `PUT` with this header subject is `401` and creates nothing (the object
/// is absent for the HS256 reader afterwards). The body names no rule, prefix or
/// subject.
fn assert_header_refused(h: &Host, value: &str, what: &str) {
    let path = format!("/act/rxs/{}", what.replace(|c: char| !c.is_ascii_alphanumeric(), "-"));
    let (s, b) = h.put(&path, None, &[(HDR, value)]);
    assert_eq!(s, 401, "{what}: header {value:?} must be refused, got {s}: {b}");
    let low = b.to_lowercase();
    for leak in ["reserved", "prefix", "colon", "whitespace", "format", "rule"] {
        assert!(!low.contains(leak), "{what}: the refusal names the rule ({leak}): {b}");
    }
    assert!(b.contains("the credential is not accepted"), "{what}: refusal body: {b}");
    assert_absent(h, &path, what);
}

/// Nothing is stored at `path`: another writer's `PUT` creates it (`201`), and the object is removed again.
fn assert_absent(h: &Host, path: &str, what: &str) {
    let writer = mint_hs256("reader");
    let (s, b) = h.put(path, Some(&writer), &[]);
    assert_eq!(s, 201, "{what}: a refused write must create nothing: {b}");
    let (s, b) = h.req("DELETE", path, Some(&writer), &[], None);
    assert_eq!(s, 204, "{what}: {b}");
}

fn assert_header_served(h: &Host, value: &str, what: &str) {
    let path = format!("/act/rxs/ok-{}", what.replace(|c: char| !c.is_ascii_alphanumeric(), "-"));
    let (s, b) = h.put(&path, None, &[(HDR, value)]);
    assert_eq!(s, 201, "{what}: header {value:?} must be served, got {s}: {b}");
    // Read as the owner: a new object is private.
    let (g, body) = h.req("GET", &format!("{path}?meta=provenance"), None, &[(HDR, value)], None);
    assert_eq!(g, 200, "{what}: {body}");
    let v: serde_json::Value = serde_json::from_str(&body).unwrap_or_default();
    assert_eq!(v["created"]["subject"], serde_json::json!(value.trim()), "{what}: provenance subject: {body}");
}

// ---- trusted identity header ------------------------------------------------

/// A reserved prefix, a colon, whitespace and a tab are refused from
/// the trusted header; an ordinary subject is served (control); HS256 may mint the
/// reserved namespace and the other shapes (it is exempt from the external rules).
fn rxs_trusted_header_external_rules_and_hs256_exemption() {
    for iso in modes() {
        let m = label(iso);
        let h = Host::start(iso, &trusted_env(&[("RESTACT_RESERVED_SUBJECT_PREFIXES", "agent:")]));
        assert_header_served(&h, "alice", &format!("[{m}] control"));
        assert_header_refused(&h, "agent:ws:slug", &format!("[{m}] reserved prefix"));
        assert_header_refused(&h, "  agent:ws:slug  ", &format!("[{m}] reserved prefix, padded"));
        assert_header_refused(&h, "repo:o/r:ref:main", &format!("[{m}] colon"));
        assert_header_refused(&h, "alice smith", &format!("[{m}] interior whitespace"));
        assert_header_refused(&h, "alice\tsmith", &format!("[{m}] interior tab"));
        // Case-sensitive, exact-prefix: these are ordinary subjects (no colon, no space).
        assert_header_served(&h, "Agentx", &format!("[{m}] near-miss"));

        // HS256 may use the reserved namespace and the shapes the external rules refuse.
        for (sub, name) in [
            ("agent:ws:slug", "agent"),
            ("repo:o/r:x", "colon"),
            ("alice smith", "space"),
            ("agent\u{FF1A}x", "fullwidth"),
        ] {
            let tok = mint_hs256(sub);
            let (s, b) = h.put(&format!("/act/rxs/hs-{name}"), Some(&tok), &[]);
            assert_eq!(s, 201, "[{m}] HS256 {sub:?} must be served: {b}");
            let (g, body) = h.req("GET", &format!("/act/rxs/hs-{name}?meta=provenance"), Some(&tok), &[], None);
            assert_eq!(g, 200, "[{m}] {body}");
            assert!(body.contains(&serde_json::to_string(sub).unwrap()), "[{m}] provenance names {sub:?}: {body}");
        }
    }
}

/// A control character is refused on every ordinary path, HS256 included (NUL, newline,
/// DEL, C1); other shapes an HS256 secret holder mints stay served.
fn rxs_hs256_refuses_a_control_character_subject() {
    for iso in modes() {
        let m = label(iso);
        let h = Host::start(iso, &[("RESTACT_JWT_SECRET", SECRET)]);
        let (s, b) = h.put("/act/rxs/ctl-ok", Some(&mint_hs256("alice")), &[]);
        assert_eq!(s, 201, "[{m}] control: {b}");
        let forged = h.put("/act/rxs/ctl-forged", Some(&mint_hs256("bad-signature")), &[]).0;
        assert_eq!(forged, 201, "[{m}] control: a well-formed subject is served");
        let reference = {
            let mut t = mint_hs256("alice");
            let last = t.pop().unwrap();
            // 'A' and 'E' are canonical final base64url characters of a 32-byte signature.
            t.push(if last == 'A' { 'E' } else { 'A' });
            h.req("GET", "/act/rxs/ctl-ok", Some(&t), &[], None)
        };
        assert_eq!(reference.0, 401, "[{m}] reference: a damaged signature is 401");
        for sub in ["al\u{0}ice", "al\nice", "al\tice", "al\u{7f}ice", "al\u{85}ice"] {
            let (s, b) = h.put("/act/rxs/ctl-refused", Some(&mint_hs256(sub)), &[]);
            assert_eq!(s, 401, "[{m}] HS256 {sub:?} must be refused: {b}");
            assert_eq!(b, reference.1, "[{m}] the refusal body must equal the invalid-signature 401 body ({sub:?})");
        }
        assert_absent(&h, "/act/rxs/ctl-refused", &format!("[{m}] control characters"));
        // Not control characters: still ordinary on HS256.
        for (i, sub) in ["al\u{200B}ice", "alice smith", "a:b"].into_iter().enumerate() {
            let (s, b) = h.put(&format!("/act/rxs/ctl-other{i}"), Some(&mint_hs256(sub)), &[]);
            assert_eq!(s, 201, "[{m}] HS256 {sub:?} stays served: {b}");
        }
    }
}

/// `RESTACT_EXTERNAL_SUBJECT_ALLOW=colon` admits a colon subject from the header but
/// leaves reserved prefixes, whitespace and the rest refused; `whitespace` relaxes only
/// whitespace; both relax both; neither relaxes a control character.
fn rxs_external_subject_allow_relaxes_only_colon_and_whitespace() {
    for iso in modes() {
        let m = label(iso);
        let pre = ("RESTACT_RESERVED_SUBJECT_PREFIXES", "agent:");
        let h = Host::start(iso, &trusted_env(&[pre, ("RESTACT_EXTERNAL_SUBJECT_ALLOW", "colon")]));
        assert_header_served(&h, "repo:o/r:ref:main", &format!("[{m}] colon allowed"));
        assert_header_refused(&h, "agent:ws:slug", &format!("[{m}] prefix survives colon allow"));
        assert_header_refused(&h, "alice smith", &format!("[{m}] whitespace still refused under colon allow"));
        drop(h);

        let h = Host::start(iso, &trusted_env(&[pre, ("RESTACT_EXTERNAL_SUBJECT_ALLOW", "whitespace")]));
        assert_header_served(&h, "alice smith", &format!("[{m}] whitespace allowed"));
        assert_header_refused(&h, "repo:o/r:x", &format!("[{m}] colon still refused under whitespace allow"));
        assert_header_refused(&h, "agent:ws:slug", &format!("[{m}] prefix survives whitespace allow"));
        drop(h);

        let h = Host::start(iso, &trusted_env(&[pre, ("RESTACT_EXTERNAL_SUBJECT_ALLOW", " colon , whitespace ")]));
        assert_header_served(&h, "repo:o/r:x", &format!("[{m}] both: colon"));
        assert_header_served(&h, "alice smith", &format!("[{m}] both: whitespace"));
        assert_header_refused(&h, "agent:ws:slug", &format!("[{m}] both: prefix survives"));
        assert_header_refused(&h, "alice\tsmith", &format!("[{m}] both: a tab is a control character, never relaxed"));
    }
}

/// Without any configuration the defaults already refuse a colon or interior whitespace
/// from an external source, and a built-in `agent:` reservation is NOT assumed.
fn rxs_defaults_refuse_colon_and_whitespace_but_reserve_no_prefix() {
    for iso in modes() {
        let m = label(iso);
        let h = Host::start(iso, &trusted_env(&[]));
        assert_header_served(&h, "alice", &format!("[{m}] control"));
        assert_header_refused(&h, "agent:ws:slug", &format!("[{m}] colon by default"));
        assert_header_refused(&h, "alice smith", &format!("[{m}] whitespace by default"));
        assert_header_served(&h, "agentx", &format!("[{m}] no built-in prefix without a colon"));
    }
}

/// The remote MCP facet runs the same chain: a refused header subject is the HTTP `401`
/// `unauthorized` problem; an ordinary subject succeeds.
fn rxs_mcp_facet_refuses_a_reserved_header_subject() {
    for iso in modes() {
        let m = label(iso);
        let h =
            Host::start(iso, &trusted_env(&[("RESTACT_RESERVED_SUBJECT_PREFIXES", "agent:"), ("RESTACT_MCP", "1")]));
        let call = |who: &str| {
            let body =
                r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"list_verbs","arguments":{}}}"#;
            let r = http()
                .post(&format!("{}/mcp", h.base))
                .header("Content-Type", "application/json")
                .header("Accept", "application/json, text/event-stream")
                .header("mcp-protocol-version", "2025-11-25")
                .header(HDR, who)
                .send(body);
            let (s, challenge, t) = match r {
                Ok(x) => (
                    x.status().as_u16(),
                    x.headers().contains_key("www-authenticate"),
                    x.into_body().read_to_string().unwrap_or_default(),
                ),
                Err(e) => panic!("[{m}] /mcp: {e}"),
            };
            (s, challenge, serde_json::from_str::<serde_json::Value>(&t).unwrap_or_default(), t)
        };
        let (s, _, v, t) = call("alice");
        assert!(s == 200 && v["result"]["isError"] == serde_json::json!(false), "[{m}] control: {s} {t}");
        let (s, challenge, v, t) = call("agent:ws:slug");
        assert!(s == 401 && challenge, "[{m}] a 401 with WWW-Authenticate: {s} {t}");
        assert_eq!(v["restact_code"], serde_json::json!("unauthorized"), "[{m}] {t}");
    }
}

// ---- logging ------------------------------------------------------------------

/// The boot line states the reserved prefix; each refusal writes a line naming the
/// mechanism and the rule class but never the subject, the prefix or a token byte; the
/// colon/whitespace classes name the opt-out variable and the reserved-prefix and
/// format classes do not.
fn rxs_logs_name_the_rule_class_and_never_the_subject() {
    let mut h = Host::start(false, &trusted_env(&[("RESTACT_RESERVED_SUBJECT_PREFIXES", "agent:")]));
    let _ = h.put("/act/rxs/log1", None, &[(HDR, "agent:wsmarker:slugmarker")]);
    let _ = h.put("/act/rxs/log2", None, &[(HDR, "repo:colonmarker/r")]);
    let _ = h.put("/act/rxs/log3", None, &[(HDR, "alice whitemarker")]);
    // The refusal lines are what the assertions read: wait for all three, then stop the host so the
    // negative check below runs on the whole log.
    let end = Instant::now() + Duration::from_secs(30);
    while ["reserved-prefix", "colon", "whitespace"]
        .iter()
        .any(|c| !h.stderr().lines().any(|l| l.contains("refused") && l.contains(c)))
    {
        assert!(Instant::now() < end, "the refusal lines never reached stderr:\n{}", h.stderr());
        std::thread::sleep(Duration::from_millis(20));
    }
    let log = h.stderr_after_stop();
    assert!(
        log.lines().any(|l| l.contains("agent:") && l.to_lowercase().contains("reserved")),
        "the boot output must state the reserved prefixes:\n{log}"
    );
    let lines: Vec<&str> = log.lines().collect();
    let find = |class: &str| lines.iter().find(|l| l.contains("refused") && l.contains(class)).copied();
    let rp = find("reserved-prefix").unwrap_or_else(|| panic!("no refusal line with class reserved-prefix:\n{log}"));
    assert!(rp.contains("trusted-header"), "the line names the mechanism: {rp}");
    assert!(!rp.contains("RESTACT_EXTERNAL_SUBJECT_ALLOW"), "the reserved-prefix line names no opt-out: {rp}");
    let col = find("colon").unwrap_or_else(|| panic!("no refusal line with class colon:\n{log}"));
    assert!(col.contains("RESTACT_EXTERNAL_SUBJECT_ALLOW"), "the colon line names the opt-out: {col}");
    let ws = find("whitespace").unwrap_or_else(|| panic!("no refusal line with class whitespace:\n{log}"));
    assert!(ws.contains("RESTACT_EXTERNAL_SUBJECT_ALLOW"), "the whitespace line names the opt-out: {ws}");
    for secret in ["wsmarker", "slugmarker", "colonmarker", "whitemarker"] {
        assert!(!log.contains(secret), "a log line carries part of a refused subject ({secret}):\n{log}");
    }
}

// ---- boot errors ----------------------------------------------------------------

/// Boot with `env` must exit non-zero on its own with a `fatal:` line naming `needle`;
/// a host that comes up instead fails the test.
fn assert_boot_refused(env: &[(&str, &str)], needle: &str) {
    let data = private_tempdir::private_tempdir();
    let mut child = base_cmd(data.path(), false, env).spawn_owned().expect("spawn");
    let (out, mut out_reader) = drained::spawn_reader(child.stdout.take().expect("stdout"));
    let (err, mut err_reader) = drained::spawn_reader(child.stderr.take().expect("stderr"));
    let deadline = Instant::now() + Duration::from_secs(30);
    let mut status = None;
    while Instant::now() < deadline {
        if let Ok(Some(st)) = child.try_wait() {
            status = Some(st);
            break;
        }
        std::thread::sleep(Duration::from_millis(30));
    }
    if status.is_none() {
        let _ = child.kill();
    }
    // Reap on every path (also satisfies clippy::zombie_processes).
    let _ = child.wait();
    drained::finish(&mut out_reader, &out, "stdout");
    drained::finish(&mut err_reader, &err, "stderr");
    let (e, o) = (text(&err), text(&out));
    let st =
        status.unwrap_or_else(|| panic!("{env:?}: the host booted instead of refusing; stdout:\n{o}\nstderr:\n{e}"));
    assert!(!st.success(), "{env:?}: exit status {st}; stderr:\n{e}");
    assert!(
        e.lines().any(|l| l.contains("fatal:") && l.contains(needle)),
        "{env:?}: want a `fatal:` line naming {needle:?}; stderr:\n{e}"
    );
}

fn rxs_bad_reservation_config_is_a_boot_error() {
    assert_boot_refused(&[("RESTACT_JWT_SECRET", SECRET), ("RESTACT_RESERVED_SUBJECT_PREFIXES", "agent :")], "agent :");
    assert_boot_refused(
        &[("RESTACT_JWT_SECRET", SECRET), ("RESTACT_RESERVED_SUBJECT_PREFIXES", "ok:,ag\u{1}ent:")],
        "RESTACT_RESERVED_SUBJECT_PREFIXES",
    );
    assert_boot_refused(&[("RESTACT_JWT_SECRET", SECRET), ("RESTACT_EXTERNAL_SUBJECT_ALLOW", "colons")], "colons");
    assert_boot_refused(
        &[("RESTACT_JWT_SECRET", SECRET), ("RESTACT_EXTERNAL_SUBJECT_ALLOW", "colon,control")],
        "control",
    );
    assert_boot_refused(&[("RESTACT_JWT_SECRET", SECRET), ("RESTACT_EXTERNAL_SUBJECT_ALLOW", "*")], "*");
}

/// Blank values add nothing and are not errors.
fn rxs_blank_reservation_config_boots() {
    let h = Host::start(
        false,
        &trusted_env(&[("RESTACT_RESERVED_SUBJECT_PREFIXES", " , "), ("RESTACT_EXTERNAL_SUBJECT_ALLOW", "")]),
    );
    assert_header_served(&h, "alice", "blank config");
    assert_header_refused(&h, "agent:ws:slug", "blank config colon");
}

// ---- OIDC -------------------------------------------------------------------------

struct Jwks {
    url: String,
    enc: jsonwebtoken::EncodingKey,
}

/// A throwaway JWKS server (ES256, key generated at runtime) on a loopback port, for
/// the lifetime of the process.
fn jwks_server() -> Jwks {
    let kp = rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256).expect("keypair");
    let raw = rcgen::PublicKeyData::der_bytes(&kp).to_vec();
    let b64 = |b: &[u8]| URL_SAFE_NO_PAD.encode(b);
    let jwks = serde_json::json!({"keys": [{"kty": "EC", "crv": "P-256", "alg": "ES256", "use": "sig", "kid": "rxs-1",
        "x": b64(&raw[1..33]), "y": b64(&raw[33..65])}]})
    .to_string();
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind jwks");
    let url = format!("http://{}/jwks", listener.local_addr().unwrap());
    std::thread::spawn(move || {
        for conn in listener.incoming() {
            let Ok(mut c) = conn else { continue };
            let mut buf = [0u8; 2048];
            let _ = c.read(&mut buf);
            let resp = format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{jwks}", jwks.len());
            let _ = c.write_all(resp.as_bytes());
        }
    });
    Jwks { url, enc: jsonwebtoken::EncodingKey::from_ec_der(&kp.serialize_der()) }
}

fn oidc_token(j: &Jwks, sub: &str) -> String {
    let mut h = jsonwebtoken::Header::new(jsonwebtoken::Algorithm::ES256);
    h.kid = Some("rxs-1".into());
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs();
    let claims = serde_json::json!({"sub": sub, "iss": "https://issuer.rxs.test/", "aud": "rxs-aud", "exp": now + 600, "nbf": now - 60, "iat": now});
    jsonwebtoken::encode(&h, &claims, &j.enc).expect("sign")
}

fn oidc_env<'a>(j: &'a Jwks, extra: &[(&'a str, &'a str)]) -> Vec<(&'a str, &'a str)> {
    let mut v = vec![
        ("RESTACT_OIDC_ISSUER", "https://issuer.rxs.test/"),
        ("RESTACT_OIDC_JWKS_URL", j.url.as_str()),
        ("RESTACT_OIDC_AUDIENCE", "rxs-aud"),
    ];
    v.extend_from_slice(extra);
    v
}

/// OIDC: each rule refuses with the same `401` body as a damaged-signature token; the
/// allow variable relaxes only colon and whitespace; HS256 on the same header is served.
fn rxs_oidc_external_rules() {
    let j = jwks_server();
    for iso in modes() {
        let m = label(iso);
        let pre = ("RESTACT_RESERVED_SUBJECT_PREFIXES", "agent:");
        let refuse = |h: &Host, sub: &str, what: &str| {
            let tok = oidc_token(&j, sub);
            let (s, b) = h.put("/act/rxs/oidc", Some(&tok), &[]);
            assert_eq!(s, 401, "[{m}] {what}: OIDC {sub:?} must be refused: {b}");
            let mut damaged = tok.clone();
            let last = damaged.pop().unwrap();
            damaged.push(if last == 'A' { 'B' } else { 'A' });
            let (ds, db) = h.put("/act/rxs/oidc", Some(&damaged), &[]);
            assert_eq!(ds, 401, "[{m}] reference damaged token: {db}");
            assert_eq!(b, db, "[{m}] {what}: the refusal body must equal the invalid-token 401 body");
            assert_absent(h, "/act/rxs/oidc", &format!("[{m}] {what}"));
        };
        let serve = |h: &Host, sub: &str, what: &str| {
            let (s, b) = h.put(&format!("/act/rxs/oidc-ok-{}", what.len()), Some(&oidc_token(&j, sub)), &[]);
            assert_eq!(s, 201, "[{m}] {what}: OIDC {sub:?} must be served: {b}");
        };
        let h = Host::start(iso, &oidc_env(&j, &[pre, ("RESTACT_JWT_SECRET", SECRET)]));
        serve(&h, "alice@example.com", "control");
        refuse(&h, "agent:ws:slug", "reserved prefix");
        refuse(&h, "repo:o/r:ref:main", "colon by default");
        refuse(&h, "alice smith", "whitespace by default");
        refuse(&h, "agent\u{FF1A}ws", "fullwidth colon");
        for sub in ["al\u{200B}ice", "al\u{200D}ice", "al\u{202E}ice", "\u{FEFF}alice", "al\u{AD}ice"] {
            refuse(&h, sub, "format character");
        }
        for sub in ["al\u{0}ice", "al\nice", "al\u{7f}ice"] {
            refuse(&h, sub, "control character");
        }
        // HS256 on the same header (an HS256 token falls through OIDC) mints the namespace.
        let (s, b) = h.put("/act/rxs/oidc-hs", Some(&mint_hs256("agent:ws:slug")), &[]);
        assert_eq!(s, 201, "[{m}] HS256 agent: beside OIDC must be served: {b}");
        drop(h);

        let h = Host::start(
            iso,
            &oidc_env(&j, &[pre, ("RESTACT_EXTERNAL_SUBJECT_ALLOW", "colon"), ("RESTACT_JWT_SECRET", SECRET)]),
        );
        serve(&h, "repo:o/r:ref:main", "colon allowed");
        refuse(&h, "agent:ws:slug", "prefix survives colon allow");
        refuse(&h, "alice smith", "whitespace survives colon allow");
        refuse(&h, "al\u{200B}ice", "format survives allow");
        drop(h);

        let h = Host::start(
            iso,
            &oidc_env(&j, &[("RESTACT_EXTERNAL_SUBJECT_ALLOW", "colon,whitespace"), ("RESTACT_JWT_SECRET", SECRET)]),
        );
        serve(&h, "alice smith", "whitespace allowed");
        refuse(&h, "al\u{200B}ice", "format never relaxed");
        refuse(&h, "al\u{0}ice", "control never relaxed");
    }
}

#[test]
fn adr0121_reserved_subjects_batch_01() {
    batch!(
        rxs_trusted_header_external_rules_and_hs256_exemption,
        rxs_hs256_refuses_a_control_character_subject,
        rxs_external_subject_allow_relaxes_only_colon_and_whitespace,
    );
}

#[test]
fn adr0121_reserved_subjects_batch_02() {
    batch!(
        rxs_defaults_refuse_colon_and_whitespace_but_reserve_no_prefix,
        rxs_mcp_facet_refuses_a_reserved_header_subject,
        rxs_logs_name_the_rule_class_and_never_the_subject,
    );
}

#[test]
fn adr0121_reserved_subjects_batch_03() {
    batch!(rxs_bad_reservation_config_is_a_boot_error, rxs_blank_reservation_config_boots, rxs_oidc_external_rules,);
}
