//! The server's own subscriber drops `rmcp`'s `trace` lines whatever `RESTACT_LOG` says: they hold whole
//! tool answers (ADR-0100 D3). Installed as the server installs it, in a child, so the default and the
//! `otel` build each run their own composition.
//!
//! Mutants: pass every line in `no_mcp_payloads`; match the `rmcp` target exactly, or every target that
//! starts with it; leave the filter off either build's stderr layer.

use std::process::Command;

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
