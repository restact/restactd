//! ADR-0100 C.8 pin 7 — D7: propagation never leaves the perimeter. An
//! outbound request built by the mediated-egress `dispatch`
//! (`egress.rs:1355`) and one built by the LLM path (`llm.rs:412`
//! `dispatch` → `egress::send`) carry no `traceparent`, no `tracestate` and
//! no `baggage` — even while the request that triggered them HAS adopted
//! inbound context (a bearer + `traceparent`, grafted per ADR-0100 D8), which
//! is exactly when a propagator on egress would have something to inject.
//!
//! Controls in the same test:
//! - positive header control: the SAME outbound request carries the headers
//!   the path does set (the spliced connector credential; the LLM path's
//!   `x-api-key`), so the absence scan reads real header lines;
//! - presence control: the triggering request's spans are exported under the
//!   inbound trace id (adoption happened). This half is what is RED before
//!   C.8; the absence half is the regression guard for the plan's mutation
//!   "a propagator on egress → pin 7".
//!
//! Fixtures mirror `adr0100_logbridge_credential_leak.rs` (the egress
//! connector + governed secret on the file backend, the `/demo/egress`
//! shim `RESTACT_DEMO_NATIVE=1` mounts) and `http_tests.rs`'s
//! `js_llm_state` (the `llm` connector, its `budget` and budget state, one
//! secret, a js verb calling `llm.complete`), driven over HTTP here.

#![cfg(feature = "otel")]
use crate::c8_support;
use crate::otlp_stub;

use crate::private_tempdir;

use std::io::{Read, Write};
use std::net::{TcpListener, ToSocketAddrs as _};
use std::sync::{Arc, Mutex};

use c8_support::{base_env, bearer, collect, deploy_js_llm, dump, send, spans_in, start_js_host, Tp};
use otlp_stub::{span_name, OtlpStub};

/// A loopback upstream bound to the FIRST address `localhost` resolves to
/// (the host's egress resolves the connector's `localhost` destination the
/// same way — `http_tests.rs`'s `LlmStub` precedent). Records every request's
/// raw head+body and answers `reply` to each, until dropped.
struct Upstream {
    port: u16,
    seen: Arc<Mutex<Vec<String>>>,
}

impl Upstream {
    fn start(reply: String) -> Self {
        let addr = "localhost:0".to_socket_addrs().expect("resolve localhost").next().expect("an address");
        let listener = TcpListener::bind(addr).expect("bind the upstream stub");
        let port = listener.local_addr().expect("addr").port();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let seen2 = seen.clone();
        std::thread::spawn(move || {
            for conn in listener.incoming() {
                let Ok(mut sock) = conn else { continue };
                let mut data = Vec::new();
                let mut buf = [0u8; 16384];
                loop {
                    let text = String::from_utf8_lossy(&data).to_string();
                    if let Some(end) = text.find("\r\n\r\n") {
                        let len: usize = text[..end]
                            .lines()
                            .find_map(|l| {
                                let (k, v) = l.split_once(':')?;
                                k.trim().eq_ignore_ascii_case("content-length").then(|| v.trim().parse().ok())?
                            })
                            .unwrap_or(0);
                        if data.len() >= end + 4 + len {
                            break;
                        }
                    }
                    match sock.read(&mut buf) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => data.extend_from_slice(&buf[..n]),
                    }
                }
                if data.is_empty() {
                    continue;
                }
                seen2.lock().unwrap().push(String::from_utf8_lossy(&data).into_owned());
                let _ = sock.write_all(reply.as_bytes());
                let _ = sock.flush();
            }
        });
        Self { port, seen }
    }

    fn requests(&self) -> Vec<String> {
        self.seen.lock().unwrap().clone()
    }
}

fn http_reply(content_type: &str, body: &str) -> String {
    format!(
        "HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
}

/// The request-head header NAMES (lowercased) of one raw request.
fn header_names(raw: &str) -> Vec<String> {
    let head = raw.split("\r\n\r\n").next().unwrap_or("");
    head.lines().skip(1).filter_map(|l| l.split_once(':').map(|(k, _)| k.trim().to_ascii_lowercase())).collect()
}

const FORBIDDEN: &[&str] = &["traceparent", "tracestate", "baggage"];

fn put_json(base: &str, tok: &str, path: &str, body: &serde_json::Value) {
    let r = send(
        "PUT",
        &format!("{base}/act/{path}"),
        &[("Authorization", &format!("Bearer {tok}")), ("Content-Type", "application/json")],
        Some(&body.to_string()),
    );
    assert!((200..300).contains(&r.status), "harness: PUT {path} refused ({}): {}", r.status, r.body);
}

fn seal_value(base: &str, tok: &str, path: &str, value: &str) {
    let (status, body) = crate::seal::seal(base, path, value, &[("Authorization", &format!("Bearer {tok}"))]);
    assert!((200..300).contains(&status), "harness: value write at {path} refused ({status}): {body}");
}

fn owner_only() -> serde_json::Value {
    serde_json::json!({"read": ["owner"], "write": ["owner"], "delete": ["owner"]})
}

#[test]
fn c8_pin7_egress_and_llm_requests_carry_no_trace_context() {
    const EGRESS_CANARY: &str = "c8-egress-splice-canary-0f3a";
    const LLM_KEY: &str = "sk-ant-c8-pin7-credential-0123456789";
    let egress_up = Upstream::start(http_reply("text/plain", "ok"));
    let llm_up = Upstream::start(http_reply(
        "application/json",
        r#"{"content":[{"type":"text","text":"hello c8"}],"model":"claude-3-5-sonnet","stop_reason":"end_turn","usage":{"input_tokens":5,"output_tokens":3}}"#,
    ));
    let secrets = private_tempdir::private_tempdir();
    // ADR-0087 D2 refuses a group/world-writable secrets directory; do not
    // depend on the caller's umask.
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(secrets.path(), std::fs::Permissions::from_mode(0o700)).expect("chmod 700");
    }
    let stub = OtlpStub::start();
    let mut env = base_env(&stub);
    for (k, v) in [
        ("RESTACT_SECRETS_URL", format!("file:{}", secrets.path().join("secrets.json").display())),
        ("RESTACT_SECRETS_MOUNT", "ws/{ws}/secrets/{name}".to_string()),
        ("RESTACT_EGRESS_CONNECTOR_PREFIX", "ws/{ws}/connectors".to_string()),
        ("RESTACT_EGRESS_ALLOW_LOOPBACK", "1".to_string()),
        ("RESTACT_EGRESS_ALLOW", format!("localhost:{},localhost:{}", egress_up.port, llm_up.port)),
        ("RESTACT_DEMO_NATIVE", "1".to_string()),
    ] {
        env.push((k.to_string(), v));
    }
    let Some(mut host) = start_js_host(env) else { return };
    let tok = bearer();
    let base = host.base.clone();

    // ── the mediated-egress connector (ADR-0094) ──
    put_json(
        &base,
        &tok,
        "ws/1/connectors/api",
        &serde_json::json!({
            "$policy": owner_only(),
            "destination": serde_json::json!({"host": "localhost", "port": egress_up.port.to_string(), "tls": "required"}).to_string(),
            "secretRefs": serde_json::json!(["ws/1/secrets/apikey"]).to_string(),
            "splice": serde_json::json!({"headers": {"x-c8-splice": "${secret:ws/1/secrets/apikey}"}}).to_string(),
        }),
    );
    put_json(
        &base,
        &tok,
        "ws/1/secrets/apikey",
        &serde_json::json!({
            "$policy": owner_only(),
            "connectors": serde_json::json!(["ws/1/connectors/api"]).to_string(),
        }),
    );
    seal_value(&base, &tok, "ws/1/secrets/apikey", EGRESS_CANARY);

    // ── the `llm` typed connector (ADR-0095) + its budget ──
    put_json(
        &base,
        &tok,
        "ws/1/budget/state",
        &serde_json::json!({
            "$policy": owner_only(),
            "totals": r#"{"periodStart":"0","nextLedgerSeq":"1"}"#,
        }),
    );
    put_json(
        &base,
        &tok,
        "ws/1/connectors/llm",
        &serde_json::json!({
            "$policy": owner_only(),
            "kind": "llm",
            "provider": "anthropic-messages/v1",
            "destination": serde_json::json!({"host": "localhost", "port": llm_up.port.to_string(), "tls": "required"}).to_string(),
            "secretRefs": serde_json::json!(["ws/1/secrets/llmkey"]).to_string(),
            "models": r#"{"default":"claude-3-5-sonnet","allowed":["claude-3-5-sonnet"]}"#,
            "budget": "ws/1/budget",
        }),
    );
    put_json(
        &base,
        &tok,
        "ws/1/secrets/llmkey",
        &serde_json::json!({
            "$policy": owner_only(),
            "connectors": serde_json::json!(["ws/1/connectors/llm"]).to_string(),
        }),
    );
    seal_value(&base, &tok, "ws/1/secrets/llmkey", LLM_KEY);
    deploy_js_llm(
        &base,
        &tok,
        "c8pinseven/{id}:ask",
        "action",
        r#"function invoke(i){ const r = llm.complete({connector: "ws/1/connectors/llm", messages: [{role: "user", content: "hi"}]}); return JSON.stringify(r); }"#,
    );

    // ── the two traced requests ──
    let eg_tp = Tp::new(7, 1);
    let llm_tp = Tp::new(7, 2);
    let r = send(
        "POST",
        &format!("{base}/demo/egress?connector=ws%2F1%2Fconnectors%2Fapi&target=%2Fc8&method=GET"),
        &[("Authorization", &format!("Bearer {tok}")), ("traceparent", &eg_tp.header())],
        None,
    );
    assert_eq!(r.status, 200, "harness: the mediated egress call must succeed; body: {}", r.body);
    let r = send(
        "POST",
        &format!("{base}/act/c8pinseven/a:ask"),
        &[("Authorization", &format!("Bearer {tok}")), ("traceparent", &llm_tp.header())],
        Some(""),
    );
    assert_eq!(r.status, 200, "harness: the llm verb must complete against the stub; body: {}", r.body);
    assert!(r.body.contains("hello c8"), "harness: the llm reply must come from the stub; body: {}", r.body);

    let mut failures = Vec::new();
    for (label, up, control_header) in
        [("egress dispatch", &egress_up, "x-c8-splice"), ("llm dispatch", &llm_up, "x-api-key")]
    {
        let reqs = up.requests();
        if reqs.len() != 1 {
            failures.push(format!("[{label}] harness: the upstream must see exactly one request; saw {}", reqs.len()));
            continue;
        }
        let names = header_names(&reqs[0]);
        if !names.iter().any(|n| n == control_header) {
            failures.push(format!(
                "[{label}] positive control: the outbound request must carry the header the path \
                 sets ({control_header}); headers: {names:?}"
            ));
        }
        for f in FORBIDDEN {
            if names.iter().any(|n| n == f) {
                failures.push(format!(
                    "[{label}] the outbound request carries `{f}` (D7: never injected); headers: {names:?}"
                ));
            }
        }
        for tp in [&eg_tp, &llm_tp] {
            if reqs[0].contains(&tp.trace) || reqs[0].contains(&tp.span) {
                failures.push(format!("[{label}] the outbound request carries an inbound id:\n{}", reqs[0]));
            }
        }
    }

    let reqs = collect(&stub, &mut host);
    // Presence control: both triggering requests were ADOPTED (bearer +
    // traceparent → grafted), so there was context a propagator could inject.
    let eg_spans = spans_in(&reqs, &eg_tp.trace);
    if !eg_spans.iter().any(|s| span_name(s) == "restact.egress.call") {
        failures.push(format!(
            "presence control: the `/demo/egress` request (custom route, valid bearer) must be \
             grafted — its `restact.egress.call` exported under the inbound trace {}; spans there:\n{}",
            eg_tp.trace,
            dump(&eg_spans)
        ));
    }
    let llm_spans = spans_in(&reqs, &llm_tp.trace);
    if !llm_spans.iter().any(|s| span_name(s) == "restact.invoke") {
        failures.push(format!(
            "presence control: the llm verb request (bearer) must be grafted — its `restact.invoke` \
             exported under the inbound trace {}; spans there:\n{}",
            llm_tp.trace,
            dump(&llm_spans)
        ));
    }
    assert!(failures.is_empty(), "pin 7 failures:\n{}", failures.join("\n"));
}
