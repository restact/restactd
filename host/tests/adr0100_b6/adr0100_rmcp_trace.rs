//! The server's own subscriber drops `rmcp`'s `trace` lines whatever `RESTACT_LOG` says: they hold whole
//! tool answers (ADR-0100 D3). Installed as the server installs it, in a child, so the default and the
//! `otel` build each run their own composition.
//!
//! Mutants: pass every line in `no_mcp_payloads`; match the `rmcp` target exactly, or every target that
//! starts with it; leave the filter off either build's stderr layer.
//!
//! A real `tools/call` against a real host covers what the sample lines cannot: a payload the SDK prints
//! at another level or target.

use std::process::Command;
use std::time::{Duration, Instant};

use serde_json::json;

use crate::adr0100_telemetry_boot::{http, js_runner_path, HostProc};

#[path = "../common/fresh_process.rs"]
mod fresh_process;

const CHILD: &str = "RESTACT_TEST_RMCP_TRACE_CHILD";
const LINES: [&str; 6] = [
    "root-trace-line",
    "sub-trace-line",
    "root-debug-line",
    "sub-debug-line",
    "neighbour-trace-line",
    "other-trace-line",
];

fn child() {
    let config = restactd::telemetry::TelemetryConfig::from_env();
    let _guard = restactd::telemetry::init(config).expect("install the subscriber");
    tracing::trace!(target: "rmcp", "root-trace-line");
    tracing::trace!(target: "rmcp::service", "sub-trace-line");
    tracing::debug!(target: "rmcp", "root-debug-line");
    tracing::debug!(target: "rmcp::service", "sub-debug-line");
    tracing::trace!(target: "rmcp_gateway", "neighbour-trace-line");
    tracing::trace!(target: "another_crate", "other-trace-line");
}

#[test]
fn rmcp_trace_lines_are_dropped_whatever_restact_log_says() {
    if std::env::var_os(CHILD).is_some() {
        child();
        return;
    }
    let test = "adr0100_rmcp_trace::rmcp_trace_lines_are_dropped_whatever_restact_log_says";
    let debugs: &[&str] = &["root-debug-line", "sub-debug-line", "neighbour-trace-line", "other-trace-line"];
    for (directive, shown) in [
        ("trace", debugs),
        ("rmcp=trace,another_crate=trace", debugs),
        ("rmcp::service=trace,another_crate=trace", &["sub-debug-line", "other-trace-line"]),
    ] {
        // no-first-compile-lock: the child installs a subscriber and compiles no component
        let mut cmd = Command::new(std::env::current_exe().expect("current_exe"));
        for (name, _) in std::env::vars_os() {
            let name = name.to_string_lossy().into_owned();
            if name.starts_with("OTEL_") || name.starts_with("RESTACT_LOG") || name == "RESTACT_WORKER" {
                cmd.env_remove(name);
            }
        }
        let out = cmd
            .args(["--exact", test, "--nocapture", "--test-threads=1"])
            .env(CHILD, "1")
            .env("RESTACT_LOG", directive)
            .output()
            .expect("re-exec the test binary");
        let (stdout, stderr) = (String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
        assert!(out.status.success(), "RESTACT_LOG={directive}: {stdout}\n{stderr}");
        fresh_process::assert_ran_one(test, &stdout);
        for line in LINES {
            assert_eq!(stderr.contains(line), shown.contains(&line), "RESTACT_LOG={directive}, {line}:\n{stderr}");
        }
    }
}

const ARGUMENT_MARK: &str = "argument-mark-7d41c9";
/// The script holds it in two halves, so only the verb's answer ever carries it whole.
const ANSWER_MARK: &str = "answer-mark-b83e05";
const ANSWERING_VERB: &str = r#"function invoke(i){ return "answer-mark-" + "b83e05"; }"#;

/// One `call_function` under `version`, with the argument marker in the verb's input.
fn call_with_mark(host: &HostProc, version: &str, route: &str) -> (u16, String) {
    let mut params = json!({
        "name": "call_function",
        "arguments": {"route": route, "input": {"note": ARGUMENT_MARK}}
    });
    let mut req = http()
        .post(format!("{}/mcp", host.base))
        .header("Content-Type", "application/json")
        .header("Accept", "application/json, text/event-stream")
        .header("mcp-protocol-version", version);
    // This revision has no `initialize`, and takes rmcp's other request path.
    if version == "2026-07-28" {
        params["_meta"] = json!({
            "io.modelcontextprotocol/protocolVersion": version,
            "io.modelcontextprotocol/clientInfo": {"name": "t", "version": "0"},
            "io.modelcontextprotocol/clientCapabilities": {}
        });
        req = req.header("mcp-method", "tools/call").header("mcp-name", "call_function");
    }
    let body = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": params});
    let mut resp = req.send(body.to_string()).expect("POST /mcp");
    let status = resp.status().as_u16();
    (status, resp.body_mut().read_to_string().expect("body"))
}

#[test]
fn a_tool_call_leaves_no_argument_or_answer_in_the_most_verbose_log() {
    let Some(runner) = js_runner_path() else {
        assert_ne!(std::env::var("RESTACT_REQUIRE_JS").as_deref(), Ok("1"), "RESTACT_REQUIRE_JS=1 and no js runner");
        eprintln!("SKIP: no js runner; run scripts/build-js-runner.sh");
        return;
    };
    // JSON, because the text format prints an event's message only and would hide its fields.
    let env = [("RESTACT_MCP", "1"), ("RESTACT_LOG", "trace"), ("RESTACT_LOG_FORMAT", "json")];
    let host = HostProc::start(Some(&runner), &env);
    assert_eq!(host.deploy_js("demo:answer", "function", ANSWERING_VERB), 201);

    for version in ["2025-11-25", "2026-07-28"] {
        let (status, body) = call_with_mark(&host, version, "demo:answer");
        assert_eq!(status, 200, "{version}: {body}");
        let response: serde_json::Value = serde_json::from_str(&body).expect("JSON response");
        assert_eq!(response["result"]["isError"], false, "{version}: {body}");
        assert!(body.contains(ANSWER_MARK), "{version}: the answer must reach the caller: {body}");
    }
    // The SDK prints one `debug` line per answer; waiting for both shows its log reaches this test.
    let answered = || host.stderr_text().lines().filter(|l| l.contains(r#""response message""#)).count();
    let deadline = Instant::now() + Duration::from_secs(10);
    while answered() < 2 && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    host.settle();

    let (stdout, stderr) = (host.stdout_text(), host.stderr_text());
    assert_eq!(answered(), 2, "one answer line per call, or an absent marker proves nothing:\n{stderr}");
    let leaked: Vec<(&str, &str)> = stdout
        .lines()
        .chain(stderr.lines())
        .flat_map(|line| [ARGUMENT_MARK, ANSWER_MARK].into_iter().filter(|m| line.contains(m)).map(move |m| (m, line)))
        .collect();
    assert!(leaked.is_empty(), "a tool call's payload reached the log: {leaked:#?}");
}
