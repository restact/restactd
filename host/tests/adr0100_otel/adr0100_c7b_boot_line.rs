//! ADR-0100 C.7b, carried from the C.7a review: the `telemetry: otlp …`
//! boot line names the LOG signal.
//!
//! C.7a printed `none` for a host configured with ONLY
//! `OTEL_EXPORTER_OTLP_LOGS_ENDPOINT` (it had no log provider). With the
//! log signal built, the boot line's signal list names every provider this
//! process actually built, in the fixed order `traces,metrics,logs`. Pinned
//! character for character for the three single-signal cases and for the
//! generic endpoint (all three).
//!
//! RED before C.7b: logs-only prints `none`, the generic endpoint prints
//! `traces,metrics`. The traces-only and metrics-only cases are GREEN
//! today and stay GREEN (controls: the list names exactly what was built).
//!
//! NOTE for the implementer: C.7a's
//! `adr0100_c7a_boot_line_and_query.rs::c7a_i1_exporting_host_prints_exactly_the_otlp_boot_line_once`
//! pins `traces,metrics` for the generic endpoint; C.7b changes that line to
//! `traces,metrics,logs`, so that C.7a expectation is updated in the same
//! change (this file's `c7b_boot_line_generic_endpoint_names_all_three` is
//! the authority).
//!
//! Run: `cargo test -p restactd --features otel --test adr0100_otel -- adr0100_c7b_boot_line::`.

#![cfg(feature = "otel")]
use crate::c7a_host;
use crate::otlp_stub;

use std::time::Duration;

use c7a_host::HostProc;
use otlp_stub::OtlpStub;

fn boot_lines(host: &HostProc) -> Vec<String> {
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        let lines: Vec<String> = host
            .stderr_text()
            .lines()
            .filter(|l| l.starts_with("telemetry:"))
            .map(str::to_string)
            .collect();
        if !lines.is_empty() || std::time::Instant::now() > deadline {
            return lines;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn assert_boot_line(var: &str, suffix: &str, signals: &str) {
    let stub = OtlpStub::start();
    let ep = format!("{}{suffix}", stub.base_url());
    let host = HostProc::start(&[(var, &ep)]);
    let want = format!("telemetry: otlp {ep} {signals} sampler=1.0 enduser=raw export=ok");
    assert_eq!(
        boot_lines(&host),
        vec![want],
        "{var}={ep}: exactly one `telemetry:` line naming the signals built ({signals}); stderr:\n{}",
        host.stderr_text()
    );
}

fn c7b_boot_line_logs_only_names_logs() {
    assert_boot_line("OTEL_EXPORTER_OTLP_LOGS_ENDPOINT", "/v1/logs", "logs");
}

fn c7b_boot_line_traces_only_names_traces() {
    assert_boot_line("OTEL_EXPORTER_OTLP_TRACES_ENDPOINT", "/v1/traces", "traces");
}

fn c7b_boot_line_metrics_only_names_metrics() {
    assert_boot_line("OTEL_EXPORTER_OTLP_METRICS_ENDPOINT", "/v1/metrics", "metrics");
}

fn c7b_boot_line_generic_endpoint_names_all_three() {
    assert_boot_line("OTEL_EXPORTER_OTLP_ENDPOINT", "", "traces,metrics,logs");
}

/// F4 for the log signal: a per-signal logs endpoint is used VERBATIM, and a
/// logs-only host really exports (the `restact.lifecycle` SIGTERM record
/// reaches exactly that path) — the boot line's `logs` is not a label only.
fn c7b_logs_only_endpoint_is_used_verbatim_and_exports() {
    let stub = OtlpStub::start();
    let ep = format!("{}/c7b/custom-logs", stub.base_url());
    let mut host = HostProc::start(&[("OTEL_EXPORTER_OTLP_LOGS_ENDPOINT", &ep)]);
    host.sigterm();
    assert!(host.wait_exit(Duration::from_secs(15)).is_some(), "host must exit after SIGTERM");
    assert!(
        host.stderr_text().contains("shutdown signal received"),
        "control: the lifecycle line is on stderr; stderr:\n{}",
        host.stderr_text()
    );
    let got = stub.wait_for(Duration::from_secs(10), |r| {
        otlp_stub::log_records(r).iter().any(|l| l.scope == "restact.lifecycle")
    });
    let reqs = stub.requests();
    assert!(
        got,
        "a logs-only host must export the lifecycle record (flushed at shutdown); stub saw:\n{}",
        stub.summary()
    );
    for r in &reqs {
        assert_eq!(
            r.path, "/c7b/custom-logs",
            "F4: the per-signal logs endpoint is used verbatim, and a logs-only host posts nothing else"
        );
    }
}

#[test]
fn adr0100_c7b_boot_line_batch_01() {
    batch!(
        c7b_boot_line_logs_only_names_logs,
        c7b_boot_line_traces_only_names_traces,
        c7b_boot_line_metrics_only_names_metrics,
        c7b_boot_line_generic_endpoint_names_all_three,
    );
}

#[test]
fn adr0100_c7b_boot_line_batch_02() {
    batch!(
        c7b_logs_only_endpoint_is_used_verbatim_and_exports,
    );
}
