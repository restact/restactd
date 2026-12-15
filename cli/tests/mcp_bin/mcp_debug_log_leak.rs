//! Regression guard for hardening item 2b: a dependency (rmcp, hyper, reqwest, ...) must
//! never log tool-call arguments or credentials, whatever `RUST_LOG` asks for.
//!
//! The bridge installs NO tracing subscriber today, so nothing logs and this passes. It
//! is a tripwire: if anyone wires a subscriber without capping dependency targets at
//! INFO, a DEBUG/TRACE line from a non-crate target (or a sentinel) appears on stderr and
//! this goes red. Black-box: spawn the real binary on stdio, send a `tools/call` whose
//! arguments carry a sentinel, and scan captured stderr AND stdout. Stdout is the MCP
//! wire, so any non-JSON line on it is itself a failure (`tracing_subscriber::fmt()`
//! writes to stdout by default).

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::io::{BufRead, BufReader, Read, Write};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::Duration;

const ARG_SENTINEL: &str = "SENTINEL-ARG-7f3a9c1e";
const BEARER_SENTINEL: &str = "SENTINEL-BEARER-5b2d8e4a";

/// Runs one stdio MCP session and returns `(non-JSON stdout lines, stderr)`.
fn session_output(rust_log: &str) -> (Vec<String>, String) {
    let mut child = Command::new(env!("CARGO_BIN_EXE_restact"))
        .arg("mcp")
        .env_clear()
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env("RUST_LOG", rust_log)
        .env("RESTACT_MCP_HOST_URL", "http://127.0.0.1:1")
        .env("RESTACT_MCP_BEARER", BEARER_SENTINEL)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn restact-mcp");

    let mut stdin = child.stdin.take().unwrap();
    let stdout = BufReader::new(child.stdout.take().unwrap());
    // Every stdout line goes through one reader thread so nothing is dropped unseen.
    let (tx, rx) = mpsc::channel::<String>();
    let out_thread = std::thread::spawn(move || {
        for line in stdout.lines().map_while(Result::ok) {
            if tx.send(line).is_err() {
                break;
            }
        }
    });
    let mut stray: Vec<String> = Vec::new();
    let mut stderr = child.stderr.take().unwrap();
    let err_thread = std::thread::spawn(move || {
        let mut s = String::new();
        let _ = stderr.read_to_string(&mut s);
        s
    });

    let mut send = |v: serde_json::Value| {
        writeln!(stdin, "{v}").unwrap();
        stdin.flush().unwrap();
    };
    let mut read_response = |id: u64| loop {
        let line = rx
            .recv_timeout(Duration::from_secs(30))
            .unwrap_or_else(|_| panic!("bridge closed or stalled before answering id {id}"));
        match serde_json::from_str::<serde_json::Value>(&line) {
            Ok(v) => {
                if v.get("id").and_then(|i| i.as_u64()) == Some(id) {
                    return v;
                }
            }
            Err(_) => stray.push(line),
        }
    };

    send(
        serde_json::json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{
        "protocolVersion":"2025-03-26","capabilities":{},
        "clientInfo":{"name":"leak-test","version":"0"}}}),
    );
    read_response(1);
    send(serde_json::json!({"jsonrpc":"2.0","method":"notifications/initialized"}));
    send(
        serde_json::json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{
        "name":"invoke_verb",
        "arguments":{"route":"tasks:addTask","input":{"title":ARG_SENTINEL}}}}),
    );
    // The host is unreachable, so this is a tool error — the arguments were still
    // parsed and passed through every layer that might log them.
    read_response(2);

    drop(stdin);
    std::thread::sleep(Duration::from_millis(200));
    let _ = child.kill();
    let _ = child.wait();
    out_thread.join().unwrap();
    // Lines that arrived after the last response was read.
    while let Ok(line) = rx.try_recv() {
        if serde_json::from_str::<serde_json::Value>(&line).is_err() {
            stray.push(line);
        }
    }
    (stray, err_thread.join().unwrap())
}

#[test]
fn dependencies_emit_nothing_below_info() {
    // `trace` is the most permissive filter a subscriber could be asked for, so a
    // DEBUG or TRACE line from a dependency target can appear here.
    let (stray, err) = session_output("trace");
    assert!(
        stray.is_empty(),
        "non-JSON line(s) on stdout (the MCP wire carries only JSON-RPC):\n{}",
        stray.join("\n")
    );
    assert!(
        !err.contains(ARG_SENTINEL),
        "tool-call argument leaked to stderr:\n{err}"
    );
    assert!(
        !err.contains(BEARER_SENTINEL),
        "bearer leaked to stderr:\n{err}"
    );
    for line in err.lines() {
        // fmt output is `LEVEL target: message` (possibly ANSI-coloured); a DEBUG/TRACE
        // line from any target that is not ours is the leak surface itself, whatever it
        // carries.
        if line.contains("DEBUG") || line.contains("TRACE") {
            assert!(
                line.contains("restact-mcp"),
                "non-crate target logged below INFO: {line}"
            );
        }
    }
}
