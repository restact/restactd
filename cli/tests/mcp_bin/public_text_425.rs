//! restact#425: design-record ids (`ADR-0111` and friends) stay in code comments. The `restact`
//! client and its MCP bridge show a reader none: not in an error message, not in a tool
//! description an agent reads, not in the authoring guide resource.
//!
//! Black-box: the redirect refusal through the public function, and the real `restact mcp`
//! binary on stdio against a stub host.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::Duration;

use serde_json::{json, Value};

const DISCOVERY: &str = include_str!("../fixtures/discovery-real.json");

/// A minimal stub host: discovery at `/.well-known/restact`, an empty object listing under
/// `/v1`, 404 for anything else. Returns its base URL.
fn stub_host() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    std::thread::spawn(move || {
        for stream in listener.incoming().map_while(Result::ok) {
            std::thread::spawn(move || {
                let mut stream = stream;
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut request_line = String::new();
                if reader.read_line(&mut request_line).is_err() {
                    return;
                }
                loop {
                    let mut h = String::new();
                    if reader.read_line(&mut h).unwrap_or(0) == 0 || h == "\r\n" {
                        break;
                    }
                }
                let path = request_line.split_whitespace().nth(1).unwrap_or("/");
                let (status, body) = if path.starts_with("/.well-known/restact") {
                    ("200 OK", DISCOVERY.to_string())
                } else if path.starts_with("/v1") {
                    ("200 OK", r#"{"objects":[]}"#.to_string())
                } else {
                    ("404 Not Found", "{}".to_string())
                };
                let _ = write!(
                    stream,
                    "HTTP/1.1 {status}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
            });
        }
    });
    url
}

/// Spawns restact-mcp on stdio; `exchange` is a list of `(id, request)` pairs sent in order
/// after the handshake closure runs. Returns the responses keyed by request id.
fn session(handshake: Vec<Value>, requests: Vec<Value>) -> Vec<Value> {
    session_env(&[], handshake, requests)
}

/// `session` with extra environment variables for the bridge process.
fn session_env(extra: &[(&str, &str)], handshake: Vec<Value>, requests: Vec<Value>) -> Vec<Value> {
    let host = stub_host();
    let mut child = Command::new(env!("CARGO_BIN_EXE_restact"))
        .arg("mcp")
        .env_clear()
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env("RESTACT_MCP_HOST_URL", host)
        .envs(extra.iter().copied())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn restact-mcp");
    let mut stdin = child.stdin.take().unwrap();
    let stdout = BufReader::new(child.stdout.take().unwrap());
    let mut stderr = child.stderr.take().unwrap();
    std::thread::spawn(move || {
        let mut s = String::new();
        let _ = stderr.read_to_string(&mut s);
    });
    let (tx, rx) = mpsc::channel::<Value>();
    std::thread::spawn(move || {
        for line in stdout.lines().map_while(Result::ok) {
            if let Ok(v) = serde_json::from_str::<Value>(&line) {
                if tx.send(v).is_err() {
                    break;
                }
            }
        }
    });
    let mut send = |v: &Value| {
        writeln!(stdin, "{v}").unwrap();
        stdin.flush().unwrap();
    };
    let recv = |id: u64| -> Value {
        loop {
            let v = rx
                .recv_timeout(Duration::from_secs(30))
                .unwrap_or_else(|_| panic!("no response for id {id}"));
            if v.get("id").and_then(Value::as_u64) == Some(id) {
                return v;
            }
        }
    };
    for msg in &handshake {
        send(msg);
        if let Some(id) = msg.get("id").and_then(Value::as_u64) {
            recv(id);
        }
    }
    let mut out = Vec::new();
    for req in &requests {
        send(req);
        out.push(recv(req["id"].as_u64().unwrap()));
    }
    drop(stdin);
    let _ = child.kill();
    let _ = child.wait();
    out
}

fn meta() -> Value {
    json!({
        "io.modelcontextprotocol/protocolVersion": "2026-07-28",
        "io.modelcontextprotocol/clientInfo": {"name": "text-test", "version": "0"},
        "io.modelcontextprotocol/clientCapabilities": {}
    })
}

fn req(id: u64, method: &str, mut params: Value) -> Value {
    params["_meta"] = meta();
    json!({"jsonrpc":"2.0","id":id,"method":method,"params":params})
}

fn adr_ids(s: &str) -> Vec<String> {
    let b = s.as_bytes();
    let mut out = Vec::new();
    for i in 0..b.len().saturating_sub(7) {
        if &b[i..i + 4] == b"ADR-" && b[i + 4..i + 8].iter().all(u8::is_ascii_digit) {
            let (a, e) = (i.saturating_sub(40), (i + 60).min(b.len()));
            out.push(String::from_utf8_lossy(&b[a..e]).replace('\n', " "));
        }
    }
    out
}

#[test]
fn the_http_to_https_redirect_refusal_names_no_design_record() {
    let seen = vec![reqwest::Url::parse("http://a.example/1").unwrap()];
    let next = reqwest::Url::parse("https://a.example/2").unwrap();
    match restact::host::redirect_decision(&seen, &next) {
        restact::host::RedirectDecision::Error(m) => {
            assert!(m.contains("configure the https URL"), "the refusal changed shape: {m}");
            assert!(adr_ids(&m).is_empty(), "refusal carries a design-record id: {m}");
        }
        _ => panic!("an http to https hop must be refused"),
    }
}

#[test]
fn tool_descriptions_and_the_authoring_guide_name_no_design_record() {
    let out = session(
        vec![],
        vec![
            req(1, "tools/list", json!({})),
            req(2, "resources/read", json!({"uri": "restact-mcp:guide/authoring"})),
        ],
    );
    let tools = out[0]["result"]["tools"].as_array().expect("tools array");
    let names: Vec<&str> = tools.iter().filter_map(|t| t["name"].as_str()).collect();
    for want in ["deploy_verb", "delete_object"] {
        assert!(names.contains(&want), "tool {want} missing from {names:?}: the survey's tools are not listed");
    }
    let mut hits = Vec::new();
    for t in tools {
        for h in adr_ids(&t.to_string()) {
            hits.push(format!("tool {}: {h}", t["name"]));
        }
    }
    let guide = out[1]["result"]["contents"][0]["text"].as_str().expect("guide text");
    assert!(guide.len() > 500, "guide did not render");
    for h in adr_ids(guide) {
        hits.push(format!("guide: {h}"));
    }
    assert!(hits.is_empty(), "bridge text carries design-record ids:\n  {}", hits.join("\n  "));
}

/// The tool descriptions that carried an id before restact#425 sit behind the opt-in gates
/// (`set_verb_policy` and the other verb-admin tools). Open every gate, read the whole list,
/// then drive the `owner` hint in `set_verb_policy`, which the bridge refuses before any host
/// call. The warning text in `forge.rs` shows only on a deploy result that needs a live host
/// with the llm capability, so the m9 black-box suite covers it, not this test.
#[test]
fn gated_admin_tool_descriptions_name_no_design_record() {
    let out = session_env(
        &[
            ("RESTACT_MCP_ALLOW_VERB_ADMIN", "1"),
            ("RESTACT_MCP_ALLOW_REGISTRATIONS", "1"),
            ("RESTACT_MCP_ALLOW_DEPLOY", "1"),
            ("RESTACT_MCP_ALLOW_DATA_WRITES", "1"),
        ],
        vec![],
        vec![req(1, "tools/list", json!({}))],
    );
    let tools = out[0]["result"]["tools"].as_array().expect("tools array");
    let names: Vec<&str> = tools.iter().filter_map(|t| t["name"].as_str()).collect();
    for want in ["set_verb_policy", "set_verb_props", "rollback_verb", "deploy_verb", "delete_object"] {
        assert!(names.contains(&want), "tool {want} missing from {names:?}: the gated tools are not listed");
    }
    let mut hits = Vec::new();
    for t in tools {
        for h in adr_ids(&t.to_string()) {
            hits.push(format!("tool {}: {h}", t["name"]));
        }
    }
    assert!(hits.is_empty(), "gated tool text carries design-record ids:\n  {}", hits.join("\n  "));

    let out = session_env(
        &[("RESTACT_MCP_ALLOW_VERB_ADMIN", "1")],
        vec![],
        vec![req(
            1,
            "tools/call",
            json!({"name": "set_verb_policy", "arguments": {"object": "docs", "verb": "read", "policy": {"owner": ["alice"]}}}),
        )],
    );
    let msg = out[0].to_string();
    assert!(msg.contains("does not set 'owner'"), "the owner hint did not fire: {msg}");
    assert!(adr_ids(&msg).is_empty(), "owner hint carries a design-record id: {msg}");
}
