//! Hardening item 2b: the bridge's log filter must never let a dependency (rmcp, hyper,
//! reqwest, ...) log tool-call arguments or credentials, whatever `RUST_LOG` asks for.
//!
//! Required behaviour: the bridge installs a tracing subscriber on stderr honouring
//! `RUST_LOG`, but ONLY crate-owned targets (`verbsmith*`) get the requested level;
//! every other target is capped at INFO. Black-box: spawn the real binary on stdio,
//! send a `tools/call` whose arguments carry a sentinel, and scan captured stderr.
//!
//! Non-vacuity: with no subscriber at all (today's state) nothing leaks either, so each
//! case ALSO requires a crate-owned DEBUG event on stderr — proof the requested level
//! reached our own target. That second assertion is what fails before the fix.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::io::{BufRead, BufReader, Read, Write};
use std::process::{Command, Stdio};
use std::time::Duration;

const ARG_SENTINEL: &str = "SENTINEL-ARG-7f3a9c1e";
const BEARER_SENTINEL: &str = "SENTINEL-BEARER-5b2d8e4a";

/// Runs one stdio MCP session and returns everything the bridge wrote to stderr.
fn session_stderr(rust_log: &str) -> String {
    let mut child = Command::new(env!("CARGO_BIN_EXE_verbsmith"))
        .env_clear()
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env("RUST_LOG", rust_log)
        .env("VERBSMITH_HOST_URL", "http://127.0.0.1:1")
        .env("VERBSMITH_BEARER", BEARER_SENTINEL)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn verbsmith");

    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());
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
        let mut line = String::new();
        let n = stdout.read_line(&mut line).expect("read stdout");
        assert!(n > 0, "bridge closed stdout before answering id {id}");
        if let Ok(v) = serde_json::from_str::<serde_json::Value>(&line) {
            if v.get("id").and_then(|i| i.as_u64()) == Some(id) {
                return v;
            }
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
    err_thread.join().unwrap()
}

fn assert_no_leak_and_crate_debug_present(rust_log: &str) {
    let err = session_stderr(rust_log);
    assert!(
        !err.contains(ARG_SENTINEL),
        "RUST_LOG={rust_log}: tool-call argument leaked to stderr:\n{err}"
    );
    assert!(
        !err.contains(BEARER_SENTINEL),
        "RUST_LOG={rust_log}: bearer leaked to stderr:\n{err}"
    );
    assert!(
        err.lines()
            .any(|l| l.contains("DEBUG") && l.contains("verbsmith")),
        "RUST_LOG={rust_log}: expected a crate-owned DEBUG event proving the requested level \
         reached the bridge's own target (no subscriber / wrong filter?). stderr:\n{err}"
    );
}

#[test]
fn debug_level_leaks_no_tool_call_arguments_or_bearer() {
    assert_no_leak_and_crate_debug_present("debug");
}

#[test]
fn trace_level_leaks_nothing_either() {
    assert_no_leak_and_crate_debug_present("trace");
}

#[test]
fn explicitly_raising_a_dependency_target_is_still_capped_at_info() {
    // An operator asking for `rmcp=trace` must not buy argument logging: only
    // crate-owned targets honour the requested level.
    assert_no_leak_and_crate_debug_present("debug,rmcp=trace,hyper=trace,reqwest=trace");
}

#[test]
fn dependencies_emit_nothing_below_info() {
    let err = session_stderr("debug");
    for line in err.lines() {
        // fmt output is `LEVEL target: message`; a DEBUG/TRACE line from any target
        // that is not ours is the leak surface itself, whatever it carries.
        if line.contains(" DEBUG ")
            || line.contains(" TRACE ")
            || line.starts_with("DEBUG")
            || line.starts_with("TRACE")
        {
            assert!(
                line.contains("verbsmith"),
                "non-crate target logged below INFO: {line}"
            );
        }
    }
}
