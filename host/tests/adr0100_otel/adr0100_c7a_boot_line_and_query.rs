//! ADR-0100 C.7a fix round (I-1 and M-2).
//!
//! - **I-1**: the `telemetry: otlp …` boot-line cell an EXPORTING `otel`
//!   host prints — exactly one `telemetry:` line, character for character,
//!   with the endpoint routed through `redact_url` (an `@` outside the
//!   authority turns the whole endpoint into `<unparseable url>`). Before
//!   this pin, replacing the otlp cell with the `off (otel feature not
//!   compiled)` text survived every otel test.
//! - **M-2** (orchestrator ruling, C.7a review): an endpoint carrying a
//!   query string or a fragment is REFUSED at boot, like userinfo — a
//!   `?tok=…` would otherwise reach the boot line verbatim and the SDK's
//!   debug network-error lines, and F4's path append would land after it.
//!   Every endpoint variable the userinfo check covers is covered here; the
//!   `fatal:` line names the variable, never its value; nothing reaches the
//!   stub. Control: the same endpoints without the query/fragment boot.
//!
//! Run: `RESTACT_REQUIRE_JS=1 cargo test -p restactd --features otel
//! --test adr0100_otel -- adr0100_c7a_boot_line_and_query::`.

#![cfg(feature = "otel")]
use crate::c7a_host;
use crate::otlp_stub;

use std::time::Duration;

use c7a_host::{fatal_lines, spawn_expect_exit, HostProc};
use otlp_stub::OtlpStub;

const REFUSAL_WAIT: Duration = Duration::from_secs(15);

fn telemetry_lines(stderr: &str) -> Vec<String> {
    stderr
        .lines()
        .filter(|l| l.starts_with("telemetry:"))
        .map(str::to_string)
        .collect()
}

/// Wait (bounded) until the boot line has been printed; it precedes
/// `/healthz` answering, so it is normally already there.
fn boot_lines(host: &HostProc) -> Vec<String> {
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        let lines = telemetry_lines(&host.stderr_text());
        if !lines.is_empty() || std::time::Instant::now() > deadline {
            return lines;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// I-1: an exporting host prints exactly one `telemetry:` line, and it is
/// the otlp cell, byte for byte.
fn c7a_i1_exporting_host_prints_exactly_the_otlp_boot_line_once() {
    let stub = OtlpStub::start();
    let host = HostProc::start(&[("OTEL_EXPORTER_OTLP_ENDPOINT", &stub.base_url())]);
    let lines = boot_lines(&host);
    let want = format!(
        "telemetry: otlp {} traces,metrics,logs sampler=1.0 enduser=raw export=ok",
        stub.base_url()
    );
    assert_eq!(
        lines,
        vec![want],
        "I-1: an exporting otel host prints exactly one `telemetry:` line, the otlp cell; \
         stderr:\n{}",
        host.stderr_text()
    );
}

/// I-1: the endpoint on the boot line goes through `redact_url` — an `@`
/// in the PATH (not userinfo, so not refused) makes it the placeholder.
fn c7a_i1_boot_line_endpoint_goes_through_redact_url() {
    let stub = OtlpStub::start();
    let ep = format!("{}/p@q", stub.base_url());
    let host = HostProc::start(&[("OTEL_EXPORTER_OTLP_ENDPOINT", &ep)]);
    let lines = boot_lines(&host);
    assert_eq!(
        lines,
        vec!["telemetry: otlp <unparseable url> traces,metrics,logs sampler=1.0 enduser=raw export=ok"
            .to_string()],
        "I-1: the boot line prints the endpoint only via redact_url; stderr:\n{}",
        host.stderr_text()
    );
}

const ENDPOINT_VARS: [&str; 4] = [
    "OTEL_EXPORTER_OTLP_ENDPOINT",
    "OTEL_EXPORTER_OTLP_TRACES_ENDPOINT",
    "OTEL_EXPORTER_OTLP_METRICS_ENDPOINT",
    "OTEL_EXPORTER_OTLP_LOGS_ENDPOINT",
];

/// M-2: a query string or fragment on any endpoint variable refuses boot.
fn c7a_m2_endpoint_query_or_fragment_is_refused_without_echo() {
    let mut failures = Vec::new();
    for var in ENDPOINT_VARS {
        for (suffix, sentinel) in [("/base?tok=C7AQSENTINELq", "C7AQSENTINELq"), ("/base#C7AFRAGSENTq", "C7AFRAGSENTq")] {
            let stub = OtlpStub::start();
            let ep = format!("{}{suffix}", stub.base_url());
            let (stderr, status) = spawn_expect_exit(&[(var, &ep)], REFUSAL_WAIT);
            let Some(status) = status else {
                failures.push(format!(
                    "{var}=…{suffix}: the host BOOTED with a query/fragment-carrying endpoint; it \
                     must refuse. stderr:\n{stderr}"
                ));
                continue;
            };
            if status.success() {
                failures.push(format!("{var}=…{suffix}: exited 0; a refusal must exit non-zero"));
            }
            let fatals = fatal_lines(&stderr);
            if !fatals.iter().any(|l| l.contains(var)) {
                failures.push(format!("{var}=…{suffix}: no `fatal:` line names {var}; fatal lines were {fatals:?}"));
            }
            if stderr.contains(sentinel) {
                failures.push(format!("{var}=…{suffix}: the endpoint's secret reached stderr:\n{stderr}"));
            }
            if stub.connection_count() != 0 {
                failures.push(format!("{var}=…{suffix}: the stub was contacted:\n{}", stub.summary()));
            }
        }
    }
    assert!(failures.is_empty(), "M-2 failures:\n{}", failures.join("\n---\n"));
}

/// M-2 control: the same endpoints WITHOUT the query/fragment boot.
fn c7a_m2_control_same_endpoints_without_query_boot() {
    for var in ENDPOINT_VARS {
        let stub = OtlpStub::start();
        let ep = format!("{}/base", stub.base_url());
        let host = HostProc::start(&[(var, &ep)]);
        assert!(
            fatal_lines(&host.stderr_text()).is_empty(),
            "control: {var}={ep} must boot without a fatal line; stderr:\n{}",
            host.stderr_text()
        );
    }
}

#[test]
fn adr0100_c7a_boot_line_and_query_batch_01() {
    batch!(
        c7a_i1_exporting_host_prints_exactly_the_otlp_boot_line_once,
        c7a_i1_boot_line_endpoint_goes_through_redact_url,
        c7a_m2_endpoint_query_or_fragment_is_refused_without_echo,
        c7a_m2_control_same_endpoints_without_query_boot,
    );
}
