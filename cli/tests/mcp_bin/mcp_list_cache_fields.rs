//! SEP-2549 pins: every tools and resources list/read result restact-mcp returns to a `2026-07-28` peer
//! carries `ttlMs` 0 and `cacheScope` `private`, so a shared cache never holds one bearer's data. rmcp models both as optional (older protocol
//! versions lack them) and `with_all_items`/`ReadResourceResult::new` leave them unset, so
//! a strict `2026-07-28` client (Claude Code 2.1.294) rejected `tools/list` and
//! `resources/list` outright. Black-box: spawn the real binary on stdio against a stub host.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use crate::kill_on_drop::SpawnOwned as _;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::Duration;

use serde_json::{json, Value};

const DISCOVERY: &str = include_str!("../fixtures/discovery-real.json");

/// A minimal stub host: discovery at `/.well-known/restact`, an empty object listing under
/// `/act`, 404 for anything else. Returns its base URL.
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
                } else if path.starts_with("/act") {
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

/// Spawns restact-mcp on stdio, sends `handshake` and then `requests`, each after the previous one's answer.
/// Returns the answers to `requests`, in order.
fn session(handshake: Vec<Value>, requests: Vec<Value>) -> Vec<Value> {
    let host = stub_host();
    let mut child = Command::new(env!("CARGO_BIN_EXE_restact"))
        .arg("mcp")
        .env_clear()
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env("RESTACT_MCP_HOST_URL", host)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn_owned()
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
            let v = rx.recv_timeout(Duration::from_secs(30)).unwrap_or_else(|_| panic!("no response for id {id}"));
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

fn meta_2026() -> Value {
    json!({
        "io.modelcontextprotocol/protocolVersion": "2026-07-28",
        "io.modelcontextprotocol/clientInfo": {"name": "cache-test", "version": "0"},
        "io.modelcontextprotocol/clientCapabilities": {}
    })
}

fn req_2026(id: u64, method: &str, mut params: Value) -> Value {
    params["_meta"] = meta_2026();
    json!({"jsonrpc":"2.0","id":id,"method":method,"params":params})
}

fn assert_cache_fields(method: &str, resp: &Value) {
    let result = resp.get("result").unwrap_or_else(|| panic!("{method}: no result in {resp}"));
    assert_eq!(result["ttlMs"], 0, "{method}: {resp}");
    assert_eq!(result["cacheScope"], "private", "{method}: {resp}");
    assert_eq!(result["resultType"], "complete", "{method}: {resp}");
}

#[test]
fn a_2026_07_28_peer_gets_ttl_and_scope_on_every_list_and_read() {
    let out = session(
        vec![],
        vec![
            req_2026(1, "tools/list", json!({})),
            req_2026(2, "resources/list", json!({})),
            req_2026(3, "resources/templates/list", json!({})),
            req_2026(4, "resources/read", json!({"uri": "restact-mcp:guide/authoring"})),
        ],
    );
    for (method, resp) in
        ["tools/list", "resources/list", "resources/templates/list", "resources/read"].iter().zip(&out)
    {
        assert_cache_fields(method, resp);
    }
}

#[test]
fn a_2025_06_18_peer_still_negotiates_and_lists() {
    let out = session(
        vec![
            json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{
                "protocolVersion":"2025-06-18","capabilities":{},
                "clientInfo":{"name":"legacy","version":"0"}}}),
            json!({"jsonrpc":"2.0","method":"notifications/initialized"}),
        ],
        vec![
            json!({"jsonrpc":"2.0","id":2,"method":"tools/list","params":{}}),
            json!({"jsonrpc":"2.0","id":3,"method":"resources/list","params":{}}),
        ],
    );
    assert!(out[0]["result"]["tools"].as_array().is_some_and(|t| !t.is_empty()));
    assert!(out[1]["result"]["resources"].is_array());
    // `resultType` is a `2026-07-28` member: an older peer's result does not carry it.
    for resp in &out {
        assert!(resp["result"].get("resultType").is_none(), "{resp}");
    }
}
