//! ADR-0100 C.7b pin 3 — D6's guest pin re-run with the log appender live.
//!
//! A verb's `host.log` text (target `restact.guest`, D6's structural
//! exclusion) and the guest-log drop marker's text
//! (`telemetry: guest log dropped route=…`, target `restact.telemetry`) are
//! absent from all three exported signals, while the same run proves:
//! the guest line and the marker ARE on stderr (else the absence is
//! vacuous); the marker's own `restact.telemetry` record IS exported (a
//! host target `export_filter()` admits — without a body, P-2); spans for
//! the invocations ARE exported; and NO record is ever exported under any
//! `restact.guest` / `restact.guest.*` / `restact.guest_*` target (the
//! per-layer `export_filter()` on the appender — a record with no body and
//! no sentinel would slip past a text-only absence check, so the scope-name
//! check is what catches a removed filter).
//!
//! RED before C.7b: no log signal, so the marker's record is never exported.
//!
//! Mutation this file must catch: remove `export_filter()` from the
//! appender layer → the `restact.guest` scope check.
//!
//! Run: `RESTACT_REQUIRE_JS=1 cargo test -p restactd --features otel
//! --test adr0100_c7b_guest_text`.
#![cfg(feature = "otel")]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

#[path = "common/private_tempdir.rs"]
mod private_tempdir;
#[path = "support/c7a_host.rs"]
mod c7a_host;
#[path = "support/otlp_stub.rs"]
mod otlp_stub;

use std::time::{Duration, Instant};

use c7a_host::{require_js_runner, HostProc};
use otlp_stub::{has_span_named, log_records, needle_hits, severity_for, OtlpStub};

const EXPORT_WAIT: Duration = Duration::from_secs(20);

/// Echo the request body to the guest log (the sibling suites' fixture).
const LOG_PASSTHROUGH: &str = r#"function invoke(i){ log(i); return "ok"; }"#;

#[test]
fn c7b_pin3_guest_log_text_and_drop_marker_never_exported() {
    const GUEST_SENTINEL: &str = "c7bgstsnt5vmq8";
    const MARKER_TEXT: &str = "guest log dropped";
    let Some(runner) = require_js_runner() else { return };
    let runner_s = runner.to_str().expect("utf8 runner path").to_string();
    let stub = OtlpStub::start();
    let mut host = HostProc::start(&[
        ("OTEL_EXPORTER_OTLP_ENDPOINT", &stub.base_url()),
        ("RESTACT_JS_RUNNER_WASM", &runner_s),
        ("RESTACT_GUEST_LOG_MAX_BYTES", "64"),
    ]);
    assert_eq!(host.deploy_js("c7bglog:t1", "action", LOG_PASSTHROUGH), 201, "deploy the guest-log verb");
    // Under the byte cap: the guest line reaches stderr.
    assert_eq!(host.post("/v1/c7bglog:t1", GUEST_SENTINEL), 200, "guest log within the cap");
    // Over the cap (one oversized message): dropped whole, one marker.
    let big = format!("{GUEST_SENTINEL}{}", "A".repeat(100));
    assert_eq!(host.post("/v1/c7bglog:t1", &big), 200, "guest log over the cap");

    let deadline = Instant::now() + Duration::from_secs(10);
    let ready = |t: &str| {
        t.lines().any(|l| l.contains(GUEST_SENTINEL) && !l.contains(MARKER_TEXT))
            && t.lines().any(|l| l.starts_with("telemetry: guest log dropped route=c7bglog:t1"))
    };
    while !ready(&host.stderr_text()) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
    }
    host.sigterm();
    assert!(host.wait_exit(Duration::from_secs(15)).is_some(), "host must exit after SIGTERM");
    let stderr = host.stderr_text();

    // Presence controls on stderr.
    assert!(
        stderr.lines().any(|l| l.contains(GUEST_SENTINEL)),
        "control: the guest `host.log` line carrying {GUEST_SENTINEL} must be on stderr; stderr:\n{stderr}"
    );
    assert!(
        stderr.lines().any(|l| l.starts_with("telemetry: guest log dropped route=c7bglog:t1")),
        "control: the drop marker must be on stderr; stderr:\n{stderr}"
    );

    stub.wait_for(EXPORT_WAIT, |r| {
        log_records(r).iter().any(|l| l.scope == "restact.telemetry") && has_span_named(r, "http.server")
    });
    let reqs = stub.requests();
    let recs = log_records(&reqs);
    let mut failures = Vec::new();

    // Absence: the guest text and the marker text, every signal.
    failures.extend(needle_hits(&reqs, GUEST_SENTINEL));
    for r in &reqs {
        if String::from_utf8_lossy(&r.body).contains(MARKER_TEXT) {
            failures.push(format!("{} {}: the drop-marker text {MARKER_TEXT:?} was exported", r.method, r.path));
        }
    }
    // No guest-target record, under any spelling of the reserved namespace.
    for r in &recs {
        if r.scope == "restact.guest" || r.scope.starts_with("restact.guest.") || r.scope.starts_with("restact.guest_") {
            failures.push(format!(
                "a record was exported under the guest target {:?} — the appender must carry D6's \
                 export_filter() (body={:?})",
                r.scope,
                r.body()
            ));
        }
    }
    // Presence: the marker's host-target record IS exported, bodiless.
    match recs.iter().find(|r| r.scope == "restact.telemetry") {
        None => failures.push(
            "no `restact.telemetry` record exported — the drop marker is a host target `export_filter()` \
             admits, so its (bodiless) record must reach the log signal"
                .into(),
        ),
        Some(r) => {
            if r.severity_number() != severity_for("WARN") {
                failures.push(format!("marker record severityNumber {} != WARN (13)", r.severity_number()));
            }
            if let Some(b) = r.body() {
                failures.push(format!("`restact.telemetry` is not allowlisted, yet its record carries a body {b:?}"));
            }
        }
    }
    if !has_span_named(&reqs, "http.server") {
        failures.push("control: no `http.server` span exported for the invocations".into());
    }

    assert!(
        failures.is_empty(),
        "pin 3 failures:\n{}\n\nlog record scopes: {:?}\nstub:\n{}",
        failures.join("\n"),
        recs.iter().map(|r| r.scope.as_str()).collect::<Vec<_>>(),
        stub.summary()
    );
}
