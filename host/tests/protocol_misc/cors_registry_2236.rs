//! The served stack sends the registry's CORS fields on every answer to an allowed origin, refusals
//! built by the deadline and slot steps included (restactd#2236). Black-box: boots the real binary.

use crate::c7a_host::{http, HostProc};
use crate::require_artifact::{self, Artifact};
use std::collections::{BTreeMap, BTreeSet};
use std::io::{Read, Write};
use std::net::TcpStream;
use std::time::{Duration, Instant};

const ORIGIN: &str = "http://app.example";
const SECRET: &str = "cors-registry-test-secret-0123456789abcdef";

/// `registries/cors-header-fields.md` response rows at 366b36c60 plus restact/restact#450.
const RESPONSE_ROWS: &[(&str, Option<&str>)] = &[
    ("etag", None),
    ("location", None),
    ("retry-after", None),
    ("link", None),
    ("allow", None),
    ("www-authenticate", None),
    ("restact-write-scope", Some("invocation-write-scope")),
    ("restact-compute-units", Some("invocation-compute-units")),
    ("restact-read-set", Some("targeted-invalidation")),
    ("restact-read-set-coarse", Some("targeted-invalidation")),
    ("content-disposition", Some("verb-http-handler")),
    ("restact-webhook-replay", Some("webhook-verification")),
];

struct Answer {
    status: u16,
    headers: BTreeMap<String, String>,
}

impl Answer {
    fn list(&self, name: &str) -> BTreeSet<String> {
        self.headers
            .get(name)
            .map(|v| v.split(',').map(|s| s.trim().to_ascii_lowercase()).filter(|s| !s.is_empty()).collect())
            .unwrap_or_default()
    }
}

/// Send the head (and `body`, which may be shorter than a declared length) and return the open socket.
fn send(h: &HostProc, method: &str, path: &str, extra: &[(&str, &str)], body: &str) -> TcpStream {
    let addr = h.base.trim_start_matches("http://");
    let mut s = TcpStream::connect(addr).expect("connect");
    s.set_read_timeout(Some(Duration::from_secs(30))).expect("read timeout");
    let mut req = format!("{method} {path} HTTP/1.1\r\n");
    if !extra.iter().any(|(k, _)| k.eq_ignore_ascii_case("host")) {
        req.push_str(&format!("Host: {addr}\r\n"));
    }
    for (k, v) in extra {
        req.push_str(&format!("{k}: {v}\r\n"));
    }
    if !extra.iter().any(|(k, _)| k.eq_ignore_ascii_case("content-length")) {
        req.push_str(&format!("Content-Length: {}\r\n", body.len()));
    }
    req.push_str("\r\n");
    req.push_str(body);
    s.write_all(req.as_bytes()).expect("write");
    s
}

fn head(mut s: TcpStream) -> Answer {
    let mut buf = Vec::new();
    let mut byte = [0u8; 1];
    while !buf.ends_with(b"\r\n\r\n") {
        assert!(
            s.read(&mut byte).expect("read head") == 1,
            "closed before a head: {:?}",
            String::from_utf8_lossy(&buf)
        );
        buf.push(byte[0]);
    }
    let text = String::from_utf8_lossy(&buf).into_owned();
    let mut lines = text.split("\r\n");
    let status = lines.next().and_then(|l| l.split(' ').nth(1)).and_then(|c| c.parse().ok()).expect("status line");
    let mut headers = BTreeMap::new();
    for (k, v) in lines.filter_map(|l| l.split_once(':')) {
        headers
            .entry(k.to_ascii_lowercase())
            .and_modify(|e: &mut String| *e = format!("{e}, {}", v.trim()))
            .or_insert_with(|| v.trim().to_string());
    }
    Answer { status, headers }
}

fn ask(h: &HostProc, method: &str, path: &str, extra: &[(&str, &str)], body: &str) -> Answer {
    head(send(h, method, path, extra, body))
}

fn preflight(h: &HostProc, origin: &str, path: &str) -> Answer {
    ask(h, "OPTIONS", path, &[("Origin", origin), ("Access-Control-Request-Method", "POST")], "")
}

fn expected(h: &HostProc) -> BTreeSet<String> {
    let body = http()
        .get(&format!("{}/.well-known/restact", h.base))
        .call()
        .expect("discovery")
        .into_body()
        .read_to_string()
        .expect("discovery body");
    let doc: serde_json::Value = serde_json::from_str(&body).expect("discovery json");
    let features: BTreeSet<&str> =
        doc["service"]["features"].as_array().expect("features").iter().filter_map(|f| f.as_str()).collect();
    let mut want: BTreeSet<String> = RESPONSE_ROWS
        .iter()
        .filter(|(_, t)| t.is_none_or(|t| features.contains(t)))
        .map(|(f, _)| (*f).to_string())
        .collect();
    want.insert("restact-warning".into());
    want.insert("content-disposition".into());
    want
}

fn assert_readable(a: &Answer, status: u16, want: &BTreeSet<String>, what: &str) {
    assert_eq!(a.status, status, "{what}: {:?}", a.headers);
    assert_eq!(
        a.headers.get("access-control-allow-origin").map(String::as_str),
        Some(ORIGIN),
        "{what} ({status}) has no allow-origin: {:?}",
        a.headers
    );
    assert_eq!(&a.list("access-control-expose-headers"), want, "{what} ({status}) expose list");
}

fn assert_unlisted(a: &Answer, status: u16, what: &str) {
    assert_eq!(a.status, status, "{what}: {:?}", a.headers);
    assert!(!a.headers.contains_key("access-control-allow-origin"), "{what} ({status}): {:?}", a.headers);
}

fn authed(extra: &[(&str, &str)]) -> HostProc {
    let mut env = vec![
        ("RESTACT_CORS_ALLOW_ORIGIN", ORIGIN),
        ("RESTACT_JWT_SECRET", SECRET),
        ("RESTACT_MAX_INFLIGHT_ANONYMOUS", "1"),
    ];
    env.extend_from_slice(extra);
    HostProc::start(&env)
}

/// Hold the one anonymous slot with a body that never completes, and prove it is held.
fn fill_anonymous_share(h: &HostProc) -> TcpStream {
    let hold = || send(h, "POST", "/act/cors:hold", &[("Content-Length", "1000")], "x");
    let mut held = hold();
    let deadline = Instant::now() + Duration::from_secs(20);
    while ask(h, "GET", "/act/cors2236/absent", &[], "").status != 429 {
        assert!(Instant::now() < deadline, "the trickled body never held the anonymous slot");
        // A probe can take the slot first, which refuses the held request at once.
        if answered(&held) {
            held = hold();
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    held
}

/// Whether the server has already answered or closed this connection.
fn answered(s: &TcpStream) -> bool {
    s.set_nonblocking(true).expect("nonblocking");
    let got = s.peek(&mut [0u8; 1]);
    s.set_nonblocking(false).expect("blocking");
    !matches!(got, Err(e) if e.kind() == std::io::ErrorKind::WouldBlock)
}

#[test]
fn the_200_401_404_and_429_carry_one_expose_list() {
    let h = authed(&[]);
    let want = expected(&h);
    let cases: [(u16, &str, Option<&str>); 3] = [
        (200, "/.well-known/restact", None),
        (401, "/.well-known/restact", Some("Bearer nonsense")),
        (404, "/act/cors2236/absent", None),
    ];
    for (origin, listed) in [(ORIGIN, true), ("http://other.example", false)] {
        let check = |a: Answer, status: u16| {
            if listed {
                assert_readable(&a, status, &want, "answer");
            } else {
                assert_unlisted(&a, status, "unlisted origin");
            }
        };
        for (status, path, bearer) in cases {
            let mut hs = vec![("Origin", origin)];
            if let Some(b) = bearer {
                hs.push(("Authorization", b));
            }
            check(ask(&h, "GET", path, &hs, ""), status);
        }
        let held = fill_anonymous_share(&h);
        let refused = ask(&h, "GET", "/act/cors2236/absent", &[("Origin", origin)], "");
        assert!(refused.headers.contains_key("retry-after"), "the slot refusal: {:?}", refused.headers);
        check(refused, 429);
        drop(held);
        let deadline = Instant::now() + Duration::from_secs(20);
        while ask(&h, "GET", "/act/cors2236/absent", &[], "").status == 429 {
            assert!(Instant::now() < deadline, "the slot never came back");
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

#[test]
fn a_preflight_answers_on_any_path_even_with_the_anonymous_share_full() {
    let h = authed(&[]);
    let _held = fill_anonymous_share(&h);
    for path in [
        "/",
        "/act",
        "/act/cors2236/absent",
        "/act/cors2236/absent:nothing",
        "/operations/cors2236",
        "/mcp",
        "/openapi.json",
        "/.well-known/restact",
    ] {
        let a = preflight(&h, ORIGIN, path);
        assert!((200..300).contains(&a.status), "{path}: {} {:?}", a.status, a.headers);
        assert_eq!(a.headers.get("access-control-allow-origin").map(String::as_str), Some(ORIGIN), "{path}");
        assert!(a.list("access-control-allow-methods").contains("head"), "{path}: allow-methods lacks HEAD");
        assert_unlisted(&preflight(&h, "http://other.example", path), 200, path);
    }
}

#[test]
fn the_lists_drop_the_event_rows_when_events_are_off() {
    let h = HostProc::start(&[("RESTACT_CORS_ALLOW_ORIGIN", ORIGIN), ("RESTACT_DISABLE_EVENTS", "1")]);
    let want = expected(&h);
    assert!(!want.contains("restact-read-set"), "control: discovery drops targeted-invalidation: {want:?}");
    let allowed = preflight(&h, ORIGIN, "/act").list("access-control-allow-headers");
    assert!(allowed.contains("authorization"), "control: {allowed:?}");
    assert!(!allowed.contains("last-event-id"), "Last-Event-ID binds event-subscriptions only: {allowed:?}");
    assert_readable(&ask(&h, "GET", "/.well-known/restact", &[("Origin", ORIGIN)], ""), 200, &want, "events off");
}

#[test]
fn the_mcp_request_fields_are_allowed_only_while_the_facet_is_on() {
    for facet in [true, false] {
        let mut env = vec![("RESTACT_CORS_ALLOW_ORIGIN", ORIGIN)];
        env.extend(facet.then_some(("RESTACT_MCP", "1")));
        let h = HostProc::start(&env);
        let allowed = preflight(&h, ORIGIN, "/mcp").list("access-control-allow-headers");
        assert!(allowed.contains("authorization"), "control, facet {facet}: {allowed:?}");
        for field in ["mcp-protocol-version", "mcp-method", "mcp-name"] {
            assert_eq!(allowed.contains(field), facet, "{field}, facet {facet}: {allowed:?}");
        }
    }
}

/// The fields a browser needs a preflight's leave for, on a `tools/call` of the revision that requires them.
const TOOLS_CALL_FIELDS: &[(&str, &str)] = &[
    ("Content-Type", "application/json"),
    ("MCP-Protocol-Version", "2026-07-28"),
    ("Mcp-Method", "tools/call"),
    ("Mcp-Name", "list_verbs"),
];

#[test]
fn a_preflight_allows_every_field_a_2026_07_28_tools_call_requires() {
    let h = HostProc::start(&[("RESTACT_CORS_ALLOW_ORIGIN", ORIGIN), ("RESTACT_MCP", "1")]);
    let body = serde_json::json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {
        "name": "list_verbs",
        "arguments": {},
        "_meta": {
            "io.modelcontextprotocol/protocolVersion": "2026-07-28",
            "io.modelcontextprotocol/clientInfo": {"name": "t", "version": "0"},
            "io.modelcontextprotocol/clientCapabilities": {}
        }
    }})
    .to_string();
    let call = |left_out: Option<&str>| {
        let mut fields = vec![("Origin", ORIGIN), ("Accept", "application/json, text/event-stream")];
        fields.extend(TOOLS_CALL_FIELDS.iter().filter(|(k, _)| Some(*k) != left_out));
        ask(&h, "POST", "/mcp", &fields, &body)
    };
    let sent = call(None);
    assert_eq!(sent.status, 200, "{:?}", sent.headers);
    assert_eq!(sent.headers.get("access-control-allow-origin").map(String::as_str), Some(ORIGIN));
    for required in ["Mcp-Method", "Mcp-Name"] {
        assert_eq!(call(Some(required)).status, 400, "control: a call without {required}");
    }

    let names = TOOLS_CALL_FIELDS.iter().map(|(k, _)| k.to_ascii_lowercase()).collect::<Vec<_>>();
    let asked = [
        ("Origin", ORIGIN),
        ("Access-Control-Request-Method", "POST"),
        ("Access-Control-Request-Headers", &names.join(",")),
    ];
    let allowed = ask(&h, "OPTIONS", "/mcp", &asked, "").list("access-control-allow-headers");
    for name in &names {
        assert!(allowed.contains(name), "{name} is not allowed: {allowed:?}");
    }
}

#[test]
fn the_outer_deadline_504_and_the_cut_body_408_are_readable() {
    let demo = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../examples/demo/target/wasm32-wasip1/release/demo.wasm");
    if !demo.exists() {
        require_artifact::missing(Artifact::Demo, "demo.wasm");
        return;
    }
    let h = HostProc::start(&[("RESTACT_CORS_ALLOW_ORIGIN", ORIGIN), ("RESTACT_REQUEST_TIMEOUT_MS", "2000")]);
    let deployed = http()
        .post(&format!("{}/act/modules?verb=cors2236:spin&kind=action&fuel=100000000000000&wall_ms=8000", h.base))
        .header("content-type", "application/wasm")
        .send(&std::fs::read(&demo).expect("demo.wasm")[..])
        .expect("deploy");
    assert_eq!(deployed.status().as_u16(), 201);
    let want = expected(&h);

    let slow = ask(&h, "POST", "/act/cors2236:spin", &[("Origin", ORIGIN)], "loop");
    assert_readable(&slow, 504, &want, "outer deadline");
    let cut = ask(&h, "POST", "/act/cors2236:spin", &[("Origin", ORIGIN), ("Content-Length", "1000")], "x");
    assert_readable(&cut, 408, &want, "cut body");
    let other = ask(&h, "POST", "/act/cors2236:spin", &[("Origin", "http://other.example")], "loop");
    assert_eq!(other.status, 403, "control: an unlisted origin's write is refused: {:?}", other.headers);
    assert!(!other.headers.contains_key("access-control-allow-origin"));
}

/// A preflight carrying exactly these `Host` lines.
fn preflight_as(h: &HostProc, hosts: &[&str], path: &str) -> Answer {
    let mut extra = vec![("Origin", ORIGIN), ("Access-Control-Request-Method", "PUT")];
    extra.extend(hosts.iter().map(|v| ("Host", *v)));
    ask(h, "OPTIONS", path, &extra, "")
}

/// The `Host` guard's problem answer: neither the CORS layer nor a handler answered.
fn assert_guard_refused(a: &Answer, status: u16, what: &str) {
    assert_eq!(a.status, status, "{what}: {:?}", a.headers);
    assert_eq!(a.headers.get("content-type").map(String::as_str), Some("application/problem+json"), "{what}");
    for name in ["access-control-allow-methods", "access-control-allow-headers", "allow"] {
        assert!(!a.headers.contains_key(name), "{what}: {name} in {:?}", a.headers);
    }
}

fn assert_preflight_answered(a: &Answer, what: &str) {
    assert_eq!(a.status, 200, "{what}: {:?}", a.headers);
    assert!(a.list("access-control-allow-methods").contains("put"), "{what}: {:?}", a.headers);
}

#[test]
fn a_preflight_the_host_guard_refuses_is_not_answered_by_cors() {
    let h = HostProc::start(&[
        ("RESTACT_CORS_ALLOW_ORIGIN", ORIGIN),
        ("RESTACT_ALLOWED_HOSTS", "api.example"),
        ("RESTACT_MCP", "1"),
    ]);
    for path in ["/act", "/act/no/such/object", "/nowhere", "/mcp"] {
        assert_guard_refused(&preflight_as(&h, &["evil.example"], path), 403, path);
    }
    let target = preflight_as(&h, &["api.example"], "http://evil.example/act");
    assert_guard_refused(&target, 403, "the request target's authority");
    assert_guard_refused(&preflight_as(&h, &["a@evil.example"], "/act"), 400, "malformed Host");
    assert_guard_refused(&preflight_as(&h, &["api.example", "api.example"], "/act"), 400, "repeated Host");
    for host in ["api.example", "API.example:8443", "127.0.0.1"] {
        assert_preflight_answered(&preflight_as(&h, &[host], "/act"), host);
    }
    for probe in ["/healthz", "/readyz"] {
        assert_preflight_answered(&preflight_as(&h, &["evil.example"], probe), probe);
    }
}

#[test]
fn a_preflight_is_answered_for_any_host_when_the_allowlist_is_off() {
    let h = HostProc::start(&[("RESTACT_CORS_ALLOW_ORIGIN", ORIGIN), ("RESTACT_ALLOWED_HOSTS", "*")]);
    assert_preflight_answered(&preflight_as(&h, &["evil.example"], "/act"), "any Host");
}

/// A refused preflight takes a slot like any request; a permitted one never does, so forged ones cannot starve it.
#[test]
fn a_refused_preflight_takes_a_slot_and_cannot_starve_a_permitted_one() {
    let h = authed(&[("RESTACT_ALLOWED_HOSTS", "api.example")]);
    let held = fill_anonymous_share(&h);
    let refused = preflight_as(&h, &["evil.example"], "/act");
    assert_eq!(refused.status, 429, "{:?}", refused.headers);
    assert_preflight_answered(&preflight_as(&h, &["api.example"], "/act"), "with the share full");
    drop(held);
    let deadline = Instant::now() + Duration::from_secs(20);
    while preflight_as(&h, &["evil.example"], "/act").status == 429 {
        assert!(Instant::now() < deadline, "the slot never came back");
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_guard_refused(&preflight_as(&h, &["evil.example"], "/act"), 403, "after the share frees");
}

#[test]
fn a_downloaded_blob_exposes_content_disposition_with_http_handlers_off() {
    let h = HostProc::start(&[("RESTACT_CORS_ALLOW_ORIGIN", ORIGIN), ("RESTACT_VERB_HTTP_HANDLERS", "off")]);
    let put = ask(&h, "PUT", "/act/cors2236/drawing", &[("Content-Type", "image/svg+xml")], "<svg/>");
    assert_eq!(put.status, 201, "{:?}", put.headers);
    let got = ask(&h, "GET", "/act/cors2236/drawing", &[("Origin", ORIGIN)], "");
    assert_eq!(got.headers.get("content-disposition").map(String::as_str), Some("attachment"), "{:?}", got.headers);
    assert!(got.list("access-control-expose-headers").contains("content-disposition"), "{:?}", got.headers);
}
