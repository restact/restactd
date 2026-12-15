//! ADR-0100 C.7a pins 2, 3 and 4 — the endpoint the host exports to, and
//! the two boot refusals that guard it. Process-level: the real binary
//! against the in-repo stub receiver.
//!
//! - Pin 2 (plan F4): a programmatic endpoint is used verbatim by the SDK,
//!   so the host itself appends the signal path to the GENERIC variable
//!   (`OTEL_EXPORTER_OTLP_ENDPOINT` + `/v1/traces`) and uses a PER-SIGNAL
//!   variable verbatim (`…_TRACES_ENDPOINT=…/custom` → `/custom`).
//! - Pin 3 (ADR-0100 D2): otlp 0.33's `build_client`
//!   ALWAYS merges `OTEL_EXPORTER_OTLP_{,TRACES_,METRICS_,LOGS_}HEADERS` from
//!   the environment, so "never read by this host" can only be made true by
//!   refusing to boot: any of the four set AND an exporter would be built →
//!   exit ≠ 0, a `fatal:` line NAMING the variable, never its value, and no
//!   request reaches the stub. When no exporter would be built (no endpoint,
//!   or `OTEL_SDK_DISABLED=true`) the host boots.
//! - Pin 4: an endpoint carrying userinfo is refused the same way; the
//!   credential never reaches stderr.
//!
//! RED before C.7a: pin 2 sees no request at all; pins 3/4's refusals don't
//! exist (the host boots, and is killed after the wait), and their positive
//! controls see no export.
//!
//! Mutation this file must catch: delete the headers check → pin 3 RED.

#![cfg(feature = "otel")]
use crate::c7a_host;
use crate::otlp_stub;

use std::time::Duration;

use c7a_host::{fatal_lines, spawn_expect_exit, HostProc};
use otlp_stub::{has_span_named, log_records, spans, OtlpStub};

/// See `adr0100_c7a_d2_gating.rs`: four default batch-schedule periods.
const EXPORT_WAIT: Duration = Duration::from_secs(20);

/// A boot refusal runs before the listener opens; 15 s is the sibling
/// suite's bound for the same class of check (`spawn_expect_fast_exit`).
const REFUSAL_WAIT: Duration = Duration::from_secs(15);

fn wait_for_trace_export(stub: &OtlpStub) -> bool {
    stub.wait_for(EXPORT_WAIT, |r| has_span_named(r, "http.server"))
}

/// Every request path the stub saw that carried spans.
fn span_paths(stub: &OtlpStub) -> Vec<String> {
    stub.requests()
        .into_iter()
        .filter(|r| !spans(std::slice::from_ref(r)).is_empty())
        .map(|r| r.path)
        .collect()
}

/// A PER-SIGNAL traces endpoint (`OTEL_EXPORTER_OTLP_TRACES_ENDPOINT` alone,
/// no generic and no `…_LOGS_ENDPOINT`) does not imply a logs export: F4
/// resolves each signal's endpoint independently, so naming only the traces
/// signal configures no log exporter at all (C.7b). A GENERIC endpoint is a
/// different case — see `c7a_pin2_generic_endpoint_appends_v1_traces` below,
/// which asserts the opposite for that config.
fn assert_no_log_signal(stub: &OtlpStub) {
    let reqs = stub.requests();
    assert!(
        !reqs.iter().any(|r| r.path.ends_with("/v1/logs")),
        "a per-signal OTEL_EXPORTER_OTLP_TRACES_ENDPOINT must not configure a log exporter; \
         nothing may POST to /v1/logs. Saw:\n{}",
        stub.summary()
    );
}

/// A GENERIC endpoint (F4) drives every signal the host enables, which now
/// includes logs (C.7b) — symmetric with the `/v1/traces` assertion above.
///
/// Review C.7b m-6: asserts on a `restact.access` record this test's OWN
/// traffic causes, never on an incidental boot-time WARN. The caller must start the
/// host with `RESTACT_ACCESS_LOG=1` so `drive_traffic`'s GET produces one.
fn assert_generic_endpoint_also_exports_logs(stub: &OtlpStub) {
    let got = stub.wait_for(EXPORT_WAIT, |r| log_records(r).iter().any(|l| l.scope == "restact.access"));
    assert!(
        got,
        "pin 2 (F4): a generic OTEL_EXPORTER_OTLP_ENDPOINT must also export a restact.access log \
         record (C.7b), caused by this test's own traffic, within {EXPORT_WAIT:?}; saw:\n{}",
        stub.summary()
    );
    let recs = log_records(&stub.requests());
    let access: Vec<_> = recs.iter().filter(|r| r.scope == "restact.access").collect();
    assert!(
        access.iter().all(|r| r.path == "/v1/logs"),
        "pin 2 (F4): a generic OTEL_EXPORTER_OTLP_ENDPOINT must export restact.access log records \
         to exactly /v1/logs; record paths were {:?}",
        access.iter().map(|r| r.path.clone()).collect::<Vec<_>>()
    );
}

// ── Pin 2 (F4) ───────────────────────────────────────────────────────────

/// The generic endpoint is a BASE URL: the host appends `/v1/traces`.
fn c7a_pin2_generic_endpoint_appends_v1_traces() {
    let stub = OtlpStub::start();
    let host = HostProc::start(&[
        ("OTEL_EXPORTER_OTLP_ENDPOINT", &stub.base_url()),
        ("RESTACT_ACCESS_LOG", "1"),
    ]);
    host.drive_traffic("pin2a");
    assert!(
        wait_for_trace_export(&stub),
        "pin 2: expected spans exported to the stub within {EXPORT_WAIT:?}; saw:\n{}\nstderr:\n{}",
        stub.summary(),
        host.stderr_text()
    );
    let paths = span_paths(&stub);
    assert!(
        paths.iter().all(|p| p == "/v1/traces"),
        "pin 2 (F4): OTEL_EXPORTER_OTLP_ENDPOINT={} must export spans to exactly /v1/traces; \
         span-carrying request paths were {paths:?}",
        stub.base_url()
    );
    assert_generic_endpoint_also_exports_logs(&stub);
}

/// A base URL with a trailing slash, and one with a base path: the signal
/// path is appended as a path SEGMENT (OTLP exporter spec), never producing
/// `//v1/traces` and never dropping the base path.
fn c7a_pin2_generic_endpoint_with_trailing_slash_or_base_path() {
    for (suffix, want) in [("/", "/v1/traces"), ("/c7abase", "/c7abase/v1/traces")] {
        let stub = OtlpStub::start();
        let ep = format!("{}{suffix}", stub.base_url());
        let host = HostProc::start(&[("OTEL_EXPORTER_OTLP_ENDPOINT", &ep)]);
        host.drive_traffic("pin2b");
        assert!(
            wait_for_trace_export(&stub),
            "pin 2: OTEL_EXPORTER_OTLP_ENDPOINT={ep} — expected spans at the stub within \
             {EXPORT_WAIT:?}; saw:\n{}\nstderr:\n{}",
            stub.summary(),
            host.stderr_text()
        );
        let paths = span_paths(&stub);
        assert!(
            paths.iter().all(|p| p == want),
            "pin 2 (F4): OTEL_EXPORTER_OTLP_ENDPOINT={ep} must export spans to exactly {want}; \
             got {paths:?}"
        );
    }
}

/// A per-signal endpoint is used VERBATIM — no `/v1/traces` appended.
fn c7a_pin2_per_signal_traces_endpoint_is_verbatim() {
    let stub = OtlpStub::start();
    let ep = format!("{}/custom", stub.base_url());
    let host = HostProc::start(&[("OTEL_EXPORTER_OTLP_TRACES_ENDPOINT", &ep)]);
    host.drive_traffic("pin2c");
    assert!(
        wait_for_trace_export(&stub),
        "pin 2: OTEL_EXPORTER_OTLP_TRACES_ENDPOINT={ep} — expected spans at the stub within \
         {EXPORT_WAIT:?}; saw:\n{}\nstderr:\n{}",
        stub.summary(),
        host.stderr_text()
    );
    let paths = span_paths(&stub);
    assert!(
        paths.iter().all(|p| p == "/custom"),
        "pin 2 (F4): a per-signal traces endpoint is used verbatim — spans must go to exactly \
         /custom; got {paths:?}"
    );
    assert_no_log_signal(&stub);
}

// ── Pin 3 (F3, §6-2) ─────────────────────────────────────────────────────

const HEADER_VARS: [&str; 4] = [
    "OTEL_EXPORTER_OTLP_HEADERS",
    "OTEL_EXPORTER_OTLP_TRACES_HEADERS",
    "OTEL_EXPORTER_OTLP_METRICS_HEADERS",
    "OTEL_EXPORTER_OTLP_LOGS_HEADERS",
];

/// Each `*_HEADERS` variable, set together with an endpoint, refuses the
/// boot: exit ≠ 0, a `fatal:` line naming THAT variable, the header value's
/// sentinel absent from all of stderr, and nothing at the stub.
fn c7a_pin3_headers_with_endpoint_refuse_boot_naming_the_variable() {
    let mut failures = Vec::new();
    for (i, var) in HEADER_VARS.iter().enumerate() {
        let stub = OtlpStub::start();
        let sentinel = format!("C7AHDRSENTINEL{i}q");
        let value = format!("x-c7a-auth={sentinel}");
        let (stderr, status) = spawn_expect_exit(
            &[("OTEL_EXPORTER_OTLP_ENDPOINT", &stub.base_url()), (var, &value)],
            REFUSAL_WAIT,
        );
        let Some(status) = status else {
            failures.push(format!(
                "{var}: the host BOOTED (still running after {REFUSAL_WAIT:?}) with {var} and an \
                 endpoint set — ADR-0100 D2 requires a boot refusal. stderr:\n{stderr}"
            ));
            continue;
        };
        if status.success() {
            failures.push(format!("{var}: exited 0; a refusal must exit non-zero. stderr:\n{stderr}"));
        }
        let fatals = fatal_lines(&stderr);
        if !fatals.iter().any(|l| l.contains(var)) {
            failures.push(format!(
                "{var}: no `fatal:` line names {var}; fatal lines were {fatals:?}"
            ));
        }
        if stderr.contains(&sentinel) || stderr.contains("x-c7a-auth") {
            failures.push(format!(
                "{var}: the header VALUE reached stderr (the fatal line names the variable, \
                 never its value). stderr:\n{stderr}"
            ));
        }
        if stub.connection_count() != 0 {
            failures.push(format!("{var}: the stub was contacted:\n{}", stub.summary()));
        }
    }
    assert!(failures.is_empty(), "pin 3 failures:\n{}", failures.join("\n---\n"));
}

/// Controls for pin 3: headers set but NO exporter would be built (no
/// endpoint; or an endpoint with `OTEL_SDK_DISABLED=true`) → the host boots,
/// and the value never reaches stderr. Plus the positive: the same endpoint
/// WITHOUT headers boots and exports — so the refusal above is caused by the
/// headers variable, not by the endpoint.
fn c7a_pin3_controls_headers_without_exporter_boot_and_endpoint_alone_exports() {
    for var in HEADER_VARS {
        let value = "x-c7a-auth=C7AHDRCONTROLq";
        {
            let host = HostProc::start(&[(var, value)]);
            let stderr = host.stderr_text();
            assert!(
                !stderr.contains("C7AHDRCONTROLq"),
                "control: {var} with no endpoint boots and never echoes the value; stderr:\n{stderr}"
            );
        }
        {
            let host = HostProc::start(&[
                ("OTEL_EXPORTER_OTLP_ENDPOINT", "http://127.0.0.1:9"),
                ("OTEL_SDK_DISABLED", "true"),
                (var, value),
            ]);
            let stderr = host.stderr_text();
            assert!(
                !stderr.contains("C7AHDRCONTROLq"),
                "control: {var} + endpoint + OTEL_SDK_DISABLED=true builds no exporter, so it \
                 boots; stderr:\n{stderr}"
            );
        }
    }
    let stub = OtlpStub::start();
    let host = HostProc::start(&[("OTEL_EXPORTER_OTLP_ENDPOINT", &stub.base_url())]);
    host.drive_traffic("pin3ctl");
    assert!(
        wait_for_trace_export(&stub),
        "pin 3 positive control: the same endpoint with NO headers variable must boot and export \
         within {EXPORT_WAIT:?}; saw:\n{}\nstderr:\n{}",
        stub.summary(),
        host.stderr_text()
    );
}

// ── Pin 4 (userinfo) ─────────────────────────────────────────────────────

/// An endpoint with userinfo — `user:password@`, or a bare token as the
/// username — is refused on the generic AND the per-signal variable; no
/// userinfo byte reaches stderr; nothing reaches the stub.
fn c7a_pin4_endpoint_userinfo_is_refused_without_echo() {
    let mut failures = Vec::new();
    let cases = [
        ("OTEL_EXPORTER_OTLP_ENDPOINT", "c7auser:C7APWSENTINELq@", ["c7auser", "C7APWSENTINELq"]),
        ("OTEL_EXPORTER_OTLP_ENDPOINT", "C7ATOKSENTINELq@", ["C7ATOKSENTINELq", "C7ATOKSENTINELq"]),
        ("OTEL_EXPORTER_OTLP_TRACES_ENDPOINT", "c7auser:C7APWSENTINELq@", ["c7auser", "C7APWSENTINELq"]),
    ];
    for (var, userinfo, secrets) in cases {
        let stub = OtlpStub::start();
        let ep = format!("http://{userinfo}127.0.0.1:{}", stub.port());
        let (stderr, status) = spawn_expect_exit(&[(var, &ep)], REFUSAL_WAIT);
        let Some(status) = status else {
            failures.push(format!(
                "{var}={userinfo}…: the host BOOTED with a userinfo-carrying endpoint; it must \
                 refuse. stderr:\n{stderr}"
            ));
            continue;
        };
        if status.success() {
            failures.push(format!("{var}: exited 0; a refusal must exit non-zero"));
        }
        let fatals = fatal_lines(&stderr);
        if !fatals.iter().any(|l| l.contains(var)) {
            failures.push(format!("{var}: no `fatal:` line names {var}; fatal lines were {fatals:?}"));
        }
        for s in secrets {
            if stderr.contains(s) {
                failures.push(format!("{var}: userinfo `{s}` reached stderr:\n{stderr}"));
            }
        }
        if stub.connection_count() != 0 {
            failures.push(format!("{var}: the stub was contacted:\n{}", stub.summary()));
        }
    }
    assert!(failures.is_empty(), "pin 4 failures:\n{}", failures.join("\n---\n"));
}

/// Control for pin 4: the SAME endpoint without userinfo boots and exports.
fn c7a_pin4_control_same_endpoint_without_userinfo_exports() {
    let stub = OtlpStub::start();
    let host = HostProc::start(&[("OTEL_EXPORTER_OTLP_ENDPOINT", &stub.base_url())]);
    host.drive_traffic("pin4ctl");
    assert!(
        wait_for_trace_export(&stub),
        "pin 4 control: the endpoint without userinfo must boot and export within \
         {EXPORT_WAIT:?}; saw:\n{}\nstderr:\n{}",
        stub.summary(),
        host.stderr_text()
    );
}

// ── Follow-up (2026-09-29), amended 2026-09-30: only http and https ─────
//
// The exporter used to be compiled without TLS, so `https://` was a fatal
// boot refusal (it would have booted `export=ok` and then failed every
// send). The 2026-09-30 D12 amendment adds optional TLS (reqwest with
// `rustls-no-provider`, ring, the platform verifier): `https://` now boots,
// on the generic AND every per-signal variable. Every OTHER scheme is still a
// fatal boot refusal naming the variable and the fix, never echoing the
// endpoint. The live TLS export and the untrusted-certificate rejection are
// in `adr0100_otlp_tls.rs`.

/// `https://` on the generic and on each per-signal variable BOOTS: no
/// `fatal:` line. (The collector is unreachable on purpose -- a closed port --
/// because a boot check is all this pin is about.)
fn followup_https_endpoint_boots_on_every_variable() {
    let mut failures = Vec::new();
    for var in [
        "OTEL_EXPORTER_OTLP_ENDPOINT",
        "OTEL_EXPORTER_OTLP_TRACES_ENDPOINT",
        "OTEL_EXPORTER_OTLP_METRICS_ENDPOINT",
        "OTEL_EXPORTER_OTLP_LOGS_ENDPOINT",
    ] {
        let closed = c7a_host::closed_port();
        let ep = format!("https://127.0.0.1:{closed}");
        let (stderr, status) = spawn_expect_exit(&[(var, &ep)], Duration::from_secs(6));
        if let Some(status) = status {
            failures.push(format!("{var}: an https endpoint must boot; it exited ({status}). stderr:\n{stderr}"));
        }
        if !fatal_lines(&stderr).is_empty() {
            failures.push(format!("{var}: unexpected fatal: {:?}", fatal_lines(&stderr)));
        }
    }
    assert!(failures.is_empty(), "https boot failures:\n{}", failures.join("\n---\n"));
}

/// A non-http(s) scheme on the generic and on each per-signal variable:
/// exit non-zero, exactly one `fatal:` line naming the variable and both
/// accepted schemes, the host part of the endpoint never on stderr.
fn followup_other_schemes_are_refused_naming_the_fix_without_echo() {
    let mut failures = Vec::new();
    for var in [
        "OTEL_EXPORTER_OTLP_ENDPOINT",
        "OTEL_EXPORTER_OTLP_TRACES_ENDPOINT",
        "OTEL_EXPORTER_OTLP_METRICS_ENDPOINT",
        "OTEL_EXPORTER_OTLP_LOGS_ENDPOINT",
    ] {
        for ep in [
            "ftp://fuschemesentinelhost.invalid:4318",
            "grpc://fuschemesentinelhost.invalid:4317",
            "httpx://fuschemesentinelhost.invalid:4318",
            "fuschemesentinelhost.invalid:4318",
        ] {
            let (stderr, status) = spawn_expect_exit(&[(var, ep)], REFUSAL_WAIT);
            let Some(status) = status else {
                failures.push(format!("{var}={ep}: the host BOOTED; it must refuse. stderr:\n{stderr}"));
                continue;
            };
            if status.success() {
                failures.push(format!("{var}={ep}: exited 0; a refusal must exit non-zero"));
            }
            let fatals = fatal_lines(&stderr);
            if fatals.len() != 1 {
                failures.push(format!("{var}={ep}: expected exactly one `fatal:` line, got {fatals:?}"));
            }
            if !fatals.iter().any(|l| l.contains(var) && l.contains("http://") && l.contains("https://")) {
                failures.push(format!("{var}={ep}: no `fatal:` line names {var}, http:// and https://: {fatals:?}"));
            }
            if stderr.contains("fuschemesentinelhost") {
                failures.push(format!("{var}={ep}: the endpoint host reached stderr:\n{stderr}"));
            }
        }
    }
    assert!(failures.is_empty(), "scheme refusal failures:\n{}", failures.join("\n---\n"));
}

/// Control: an `http://` endpoint still boots and exports.
fn followup_http_endpoint_control_boots_and_exports() {
    let stub = OtlpStub::start();
    let host = HostProc::start(&[("OTEL_EXPORTER_OTLP_ENDPOINT", &stub.base_url())]);
    host.drive_traffic("httpctl");
    assert!(
        wait_for_trace_export(&stub),
        "an http:// endpoint must boot and export; saw:\n{}\nstderr:\n{}",
        stub.summary(),
        host.stderr_text()
    );
}

/// Control: no endpoint at all is unchanged — the `off` boot line, no refusal.
fn followup_no_endpoint_control_boot_line_is_off() {
    let host = HostProc::start(&[]);
    let stderr = host.stderr_text();
    assert!(stderr.contains("telemetry: off (no OTEL_EXPORTER_OTLP_ENDPOINT)"), "stderr:\n{stderr}");
    assert!(fatal_lines(&stderr).is_empty(), "stderr:\n{stderr}");
}

/// F1: the scheme is judged on the TRIMMED value, exactly as the SDK sees it.
/// A leading-space `http://` endpoint used to boot and export; it must still.
fn followup_leading_space_http_endpoint_boots_and_exports() {
    let stub = OtlpStub::start();
    let host = HostProc::start(&[("OTEL_EXPORTER_OTLP_ENDPOINT", &format!(" {}", stub.base_url()))]);
    host.drive_traffic("spacehttp");
    assert!(
        wait_for_trace_export(&stub),
        "a leading-space http:// endpoint must boot and export; saw:\n{}\nstderr:\n{}",
        stub.summary(),
        host.stderr_text()
    );
}

/// F1: a leading-space `https://` endpoint is judged on the TRIMMED value
/// too, so it boots like the plain one.
fn followup_leading_space_https_endpoint_boots() {
    let closed = c7a_host::closed_port();
    let ep = format!(" https://127.0.0.1:{closed}");
    let (stderr, status) = spawn_expect_exit(&[("OTEL_EXPORTER_OTLP_ENDPOINT", &ep)], Duration::from_secs(6));
    assert!(status.is_none(), "a leading-space https endpoint must boot; it exited. stderr:\n{stderr}");
    assert!(fatal_lines(&stderr).is_empty(), "{:?}", fatal_lines(&stderr));
}

/// F6: a valid general endpoint must not mask a bad per-signal one. Only the
/// METRICS variable has a bad scheme; the refusal names METRICS, and the path
/// sentinel never reaches stderr.
fn followup_bad_scheme_metrics_endpoint_is_refused_even_with_a_valid_general_endpoint() {
    let stub = OtlpStub::start();
    let (stderr, status) = spawn_expect_exit(
        &[
            ("OTEL_EXPORTER_OTLP_ENDPOINT", &stub.base_url()),
            ("OTEL_EXPORTER_OTLP_METRICS_ENDPOINT", "ftp://collector.invalid/fupathsentinel"),
        ],
        REFUSAL_WAIT,
    );
    let status = status.unwrap_or_else(|| panic!("the host BOOTED with a bad-scheme metrics endpoint. stderr:\n{stderr}"));
    assert!(!status.success(), "exit must be non-zero");
    let fatals = fatal_lines(&stderr);
    assert!(fatals.iter().any(|l| l.contains("OTEL_EXPORTER_OTLP_METRICS_ENDPOINT")), "{fatals:?}");
    assert!(!stderr.contains("fupathsentinel"), "path sentinel echoed:\n{stderr}");
}

#[test]
fn adr0100_c7a_endpoint_guards_batch_01() {
    batch!(
        c7a_pin2_generic_endpoint_appends_v1_traces,
        c7a_pin2_generic_endpoint_with_trailing_slash_or_base_path,
        c7a_pin2_per_signal_traces_endpoint_is_verbatim,
        c7a_pin3_headers_with_endpoint_refuse_boot_naming_the_variable,
    );
}

#[test]
fn adr0100_c7a_endpoint_guards_batch_02() {
    batch!(
        c7a_pin3_controls_headers_without_exporter_boot_and_endpoint_alone_exports,
        c7a_pin4_endpoint_userinfo_is_refused_without_echo,
        c7a_pin4_control_same_endpoint_without_userinfo_exports,
        followup_https_endpoint_boots_on_every_variable,
    );
}

#[test]
fn adr0100_c7a_endpoint_guards_batch_03() {
    batch!(
        followup_other_schemes_are_refused_naming_the_fix_without_echo,
        followup_http_endpoint_control_boots_and_exports,
        followup_no_endpoint_control_boot_line_is_off,
        followup_leading_space_http_endpoint_boots_and_exports,
    );
}

#[test]
fn adr0100_c7a_endpoint_guards_batch_04() {
    batch!(
        followup_leading_space_https_endpoint_boots,
        followup_bad_scheme_metrics_endpoint_is_refused_even_with_a_valid_general_endpoint,
    );
}
