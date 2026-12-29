//! restactd#1863: `RESTACT_PUBLIC_ORIGIN` (scheme and authority only, read from configuration, never a request
//! header) names the origin of an MCP resource uri, in place of `http://<Host>`.
//! It is a label: it neither widens the Host allowlist nor counts as same-origin. Black-box against the real
//! `restactd` binary on a loopback port 0. Run with
//! `cargo test -p restactd --test boot_config -- public_origin_1863::`.

use crate::drained;
use crate::kill_on_drop::{KillOnDrop, SpawnOwned};

use std::ffi::OsString;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const VAR: &str = "RESTACT_PUBLIC_ORIGIN";
const PUBLIC: &str = "https://api.example.com";
const BLOB: [u8; 6] = [0x89, 0x00, 0xFF, 0xFE, 0x80, 0xC3];

type Log = Arc<Mutex<Vec<u8>>>;

fn text(l: &Log) -> String {
    String::from_utf8_lossy(&l.lock().unwrap()).into_owned()
}

struct Proc {
    child: KillOnDrop,
    stdout: Log,
    stderr: Log,
    stdout_reader: Option<std::thread::JoinHandle<()>>,
    stderr_reader: Option<std::thread::JoinHandle<()>>,
}

impl Drop for Proc {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn spawn(env: &[(&str, OsString)]) -> Proc {
    let mut c = Command::new(env!("CARGO_BIN_EXE_restactd"));
    for (k, _) in std::env::vars() {
        if k.starts_with("RESTACT_") {
            c.env_remove(k);
        }
    }
    c.env("RESTACT_BIND", "127.0.0.1:0").env("RESTACT_MCP", "1");
    for (k, v) in env {
        c.env(k, v);
    }
    let mut child =
        c.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn_owned().expect("spawn restactd");
    let (stdout, stdout_reader) = drained::spawn_reader(child.stdout.take().unwrap());
    let (stderr, stderr_reader) = drained::spawn_reader(child.stderr.take().unwrap());
    Proc { child, stdout, stderr, stdout_reader, stderr_reader }
}

enum Outcome {
    Exited(Option<i32>),
    Serving,
}

fn settle(p: &mut Proc) -> Outcome {
    let end = Instant::now() + Duration::from_secs(60);
    loop {
        if let Some(st) = p.child.try_wait().unwrap() {
            drained::finish(&mut p.stdout_reader, &p.stdout, "stdout");
            drained::finish(&mut p.stderr_reader, &p.stderr, "stderr");
            return Outcome::Exited(st.code());
        }
        if text(&p.stdout).contains("REST:ACT host on http://") {
            return Outcome::Serving;
        }
        assert!(Instant::now() < end, "restactd neither exited nor served in 60s\nstderr: {}", text(&p.stderr));
        std::thread::sleep(Duration::from_millis(30));
    }
}

fn os(s: &str) -> OsString {
    OsString::from(s)
}

fn env_of(origin: Option<&str>, extra: &[(&str, &str)]) -> Vec<(&'static str, OsString)> {
    let mut e: Vec<(&'static str, OsString)> = Vec::new();
    if let Some(o) = origin {
        e.push((VAR, os(o)));
    }
    for (k, v) in extra {
        let k: &'static str = Box::leak(k.to_string().into_boxed_str());
        e.push((k, os(v)));
    }
    e
}

fn serving(env: &[(&str, OsString)], why: &str) -> (Proc, u16) {
    let mut p = spawn(env);
    match settle(&mut p) {
        Outcome::Serving => {}
        Outcome::Exited(code) => panic!("{why}: exited {code:?}\nstderr: {}", text(&p.stderr)),
    }
    let out = text(&p.stdout);
    let port = out
        .lines()
        .find(|l| l.starts_with("REST:ACT host on http://"))
        .and_then(|l| l.rsplit(':').next())
        .and_then(|t| t.trim().parse().ok())
        .unwrap_or_else(|| panic!("{why}: no port in the boot line:\n{out}"));
    (p, port)
}

/// One request with a chosen Host and extra header lines; returns the status and the text after the head.
fn http(port: u16, method: &str, path: &str, host: &str, headers: &[(&str, &str)], body: &[u8]) -> (u16, String) {
    let mut s = TcpStream::connect(("127.0.0.1", port)).expect("connect");
    s.set_read_timeout(Some(Duration::from_secs(15))).unwrap();
    let mut head = format!("{method} {path} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n");
    for (k, v) in headers {
        head.push_str(&format!("{k}: {v}\r\n"));
    }
    head.push_str(&format!("Content-Length: {}\r\n\r\n", body.len()));
    s.write_all(head.as_bytes()).unwrap();
    s.write_all(body).unwrap();
    let mut raw = Vec::new();
    let _ = s.read_to_end(&mut raw);
    let raw = String::from_utf8_lossy(&raw).into_owned();
    let status = raw.split_whitespace().nth(1).and_then(|c| c.parse().ok()).unwrap_or(0);
    (status, raw.split("\r\n\r\n").nth(1).unwrap_or("").to_string())
}

fn put_blob(port: u16, path: &str) {
    let (s, b) =
        http(port, "PUT", &format!("/act/{path}"), "127.0.0.1", &[("Content-Type", "application/octet-stream")], &BLOB);
    assert!(s == 200 || s == 201, "blob PUT {path}: {s} {b}");
}

const TOOLS_CALL: &str =
    r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"get_object","arguments":{"path":"PATH"}}}"#;
const MCP_HEADERS: &[(&str, &str)] = &[
    ("Content-Type", "application/json"),
    ("Accept", "application/json, text/event-stream"),
    ("MCP-Protocol-Version", "2025-11-25"),
];

fn mcp(port: u16, host: &str, extra: &[(&str, &str)], body: &str) -> (u16, String) {
    let mut h: Vec<(&str, &str)> = MCP_HEADERS.to_vec();
    h.extend_from_slice(extra);
    http(port, "POST", "/mcp", host, &h, body.as_bytes())
}

/// The uri of the one embedded blob resource that `get_object` returns for `path`.
fn resource_uri(port: u16, host: &str, extra: &[(&str, &str)], path: &str) -> String {
    let (s, b) = mcp(port, host, extra, &TOOLS_CALL.replace("PATH", path));
    assert_eq!(s, 200, "tools/call: {b}");
    let json = &b[b.find('{').expect("a JSON body")..=b.rfind('}').expect("a JSON body")];
    let v: serde_json::Value = serde_json::from_str(json).unwrap_or_else(|e| panic!("{e}: {b}"));
    let r = &v["result"]["content"][0]["resource"];
    // The intercept: the call reached the facet and produced a blob resource, so a uri mismatch is the origin.
    assert_eq!(v["result"]["isError"], false, "{b}");
    r["uri"].as_str().unwrap_or_else(|| panic!("no resource uri in {b}")).to_string()
}

fn refused(origin: &str) -> String {
    let mut p = spawn(&env_of(Some(origin), &[]));
    match settle(&mut p) {
        Outcome::Exited(code) => assert_eq!(code, Some(1), "{origin:?}: exit {code:?}\nstderr: {}", text(&p.stderr)),
        Outcome::Serving => panic!("{origin:?}: booted and served; it must refuse\nstderr: {}", text(&p.stderr)),
    }
    assert!(!text(&p.stdout).contains("REST:ACT host on"), "{origin:?}: printed the boot line before refusing");
    text(&p.stderr)
}

/// Each way an operator writes more than a scheme and an authority, or an origin a client could not
/// reach. The set matches restact-js's `publicOrigin` (new URL(value).origin round trip, http or https only,
/// no `*`, empty label or port 0).
fn a_malformed_origin_refuses_boot_and_names_the_variable() {
    let cases: &[(&str, &str)] = &[
        ("a path", "https://api.example.com/mcp"),
        ("a trailing slash", "https://api.example.com/"),
        ("a query", "https://api.example.com?x=1"),
        ("a fragment", "https://api.example.com#f"),
        ("userinfo", "https://user@api.example.com"),
        ("userinfo with a password", "https://user:pw@api.example.com"),
        ("the default https port", "https://api.example.com:443"),
        ("the default http port", "http://api.example.com:80"),
        ("a non-http scheme", "ftp://api.example.com"),
        ("a websocket scheme", "wss://api.example.com"),
        ("an empty value", ""),
        ("no scheme", "api.example.com"),
        ("scheme-relative", "//api.example.com"),
        ("an upper-case scheme", "HTTPS://api.example.com"),
        ("an upper-case host", "https://API.example.com"),
        ("port 0", "https://api.example.com:0"),
        ("a port over 65535", "https://api.example.com:65536"),
        ("a wildcard host", "https://*.example.com"),
        ("an empty label", "https://api..example.com"),
        ("a leading dot", "https://.example.com"),
        ("a non-canonical IPv6 literal", "https://[0:0:0:0:0:0:0:1]"),
        ("the literal null", "null"),
        ("an internal space", "https://api example.com"),
        ("leading whitespace", " https://api.example.com"),
        ("trailing whitespace", "https://api.example.com "),
    ];
    for (why, v) in cases {
        let err = refused(v);
        assert!(err.contains(VAR), "{why} ({v:?}): the refusal must name {VAR}\nstderr: {err}");
    }
}

/// The control for the refusals: a well-formed origin boots, so the refusals above are the parser, not a host
/// that refuses every value.
fn a_well_formed_origin_boots() {
    for v in [
        PUBLIC,
        "https://api.example.com:8443",
        "http://127.0.0.1:8080",
        "https://[::1]:8443",
        "http://h.example:443",
        "https://api.example.com.",
    ] {
        let (_p, port) = serving(&env_of(Some(v), &[]), v);
        assert_eq!(http(port, "GET", "/healthz", "127.0.0.1", &[], b"").0, 200, "{v}");
    }
}

/// The uri carries the configured origin, not `http://` and the request's Host.
fn the_resource_uri_names_the_public_origin_not_the_host() {
    let (_p, port) = serving(&env_of(Some(PUBLIC), &[]), "set");
    put_blob(port, "files/raw");
    put_blob(port, "files/q3%20report%232.bin");
    let host = format!("127.0.0.1:{port}");
    assert_eq!(resource_uri(port, &host, &[], "files/raw"), format!("{PUBLIC}/act/files/raw"));
    assert_eq!(
        resource_uri(port, &host, &[], "files/q3 report#2.bin"),
        format!("{PUBLIC}/act/files/q3%20report%232.bin"),
        "the path encoding is unchanged"
    );
}

fn a_non_default_port_is_written_through() {
    let (_p, port) = serving(&env_of(Some("https://api.example.com:8443"), &[]), "set");
    put_blob(port, "files/raw");
    let host = format!("127.0.0.1:{port}");
    assert_eq!(resource_uri(port, &host, &[], "files/raw"), "https://api.example.com:8443/act/files/raw");
}

/// Unset keeps today's form: `http://` and the request's Host.
fn unset_keeps_http_and_the_request_host() {
    let (_p, port) = serving(&env_of(None, &[]), "unset");
    put_blob(port, "files/raw");
    let host = format!("127.0.0.1:{port}");
    assert_eq!(resource_uri(port, &host, &[], "files/raw"), format!("http://{host}/act/files/raw"));
    let alt = format!("localhost:{port}");
    assert_eq!(resource_uri(port, &alt, &[], "files/raw"), format!("http://{alt}/act/files/raw"));
}

/// The value is configuration only: no request field names the origin, set or unset.
fn no_request_field_steers_the_origin() {
    let fields: &[(&str, &str)] = &[
        ("Forwarded", "proto=https;host=evil.example"),
        ("X-Forwarded-Host", "evil.example"),
        ("X-Forwarded-Proto", "https"),
        ("X-Forwarded-Prefix", "/evil"),
    ];
    let (_p, port) = serving(&env_of(Some(PUBLIC), &[]), "set");
    put_blob(port, "files/raw");
    let host = format!("127.0.0.1:{port}");
    for f in fields {
        assert_eq!(resource_uri(port, &host, &[*f], "files/raw"), format!("{PUBLIC}/act/files/raw"), "set, {}", f.0);
    }
    let (_q, port) = serving(&env_of(None, &[]), "unset");
    put_blob(port, "files/raw");
    let host = format!("127.0.0.1:{port}");
    for f in fields {
        assert_eq!(
            resource_uri(port, &host, &[*f], "files/raw"),
            format!("http://{host}/act/files/raw"),
            "unset, {}",
            f.0
        );
    }
}

/// The public name is a label, not a Host the server answers to: with no `RESTACT_ALLOWED_HOSTS` a request
/// naming it is still refused, on the data plane and on /mcp, while the loopback Host answers.
fn the_public_origin_does_not_widen_the_host_allowlist() {
    let (_p, port) = serving(&env_of(Some(PUBLIC), &[]), "set");
    assert_eq!(http(port, "GET", "/act", "127.0.0.1", &[], b"").0, 200, "the control: a loopback Host is admitted");
    let (s, b) = http(port, "GET", "/act", "api.example.com", &[], b"");
    assert_eq!(s, 403, "Host: api.example.com must stay refused: {b}");
    let (s, b) = mcp(port, "api.example.com", &[], &TOOLS_CALL.replace("PATH", "files/raw"));
    assert_eq!(s, 403, "/mcp with Host: api.example.com must stay refused: {b}");
    let (s, _) = http(port, "GET", "/act", "api.example.com:443", &[], b"");
    assert_eq!(s, 403, "the port form of the public name is refused too");
}

/// The public origin is not same-origin for the cross-origin check: a browser page there is refused on /mcp and
/// on an unsafe data-plane write unless `RESTACT_CORS_ALLOW_ORIGIN` lists it.
fn the_public_origin_is_not_a_same_origin_name() {
    let init = r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-11-25","capabilities":{},"clientInfo":{"name":"t","version":"0"}}}"#;
    let (_p, port) = serving(&env_of(Some(PUBLIC), &[]), "set, unlisted");
    let host = format!("127.0.0.1:{port}");
    assert_eq!(mcp(port, &host, &[], init).0, 200, "the control: no Origin is admitted");
    let (s, b) = mcp(port, &host, &[("Origin", PUBLIC)], init);
    assert_eq!(s, 403, "POST /mcp with Origin {PUBLIC} must be refused cross-origin: {b}");
    let (s, b) = http(port, "PUT", "/act/x/y", &host, &[("Origin", PUBLIC), ("Content-Type", "text/plain")], b"v");
    assert_eq!(s, 403, "an unsafe data-plane write from {PUBLIC} must be refused: {b}");
    let (s, _) = mcp(port, &host, &[("Origin", "https://evil.example")], init);
    assert_eq!(s, 403, "an unrelated origin is refused");

    let (_q, port) = serving(&env_of(Some(PUBLIC), &[("RESTACT_CORS_ALLOW_ORIGIN", PUBLIC)]), "set, listed");
    let host = format!("127.0.0.1:{port}");
    let (s, b) = mcp(port, &host, &[("Origin", PUBLIC)], init);
    assert_eq!(s, 200, "listed in RESTACT_CORS_ALLOW_ORIGIN, the origin is admitted: {b}");
}

#[test]
fn public_origin_1863_refusals() {
    batch!(a_malformed_origin_refuses_boot_and_names_the_variable, a_well_formed_origin_boots,);
}

#[test]
fn public_origin_1863_mcp_uris() {
    batch!(
        the_resource_uri_names_the_public_origin_not_the_host,
        a_non_default_port_is_written_through,
        unset_keeps_http_and_the_request_host,
        no_request_field_steers_the_origin,
    );
}

#[test]
fn public_origin_1863_is_a_label_only() {
    batch!(the_public_origin_does_not_widen_the_host_allowlist, the_public_origin_is_not_a_same_origin_name,);
}
