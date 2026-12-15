//! ADR-0100 C.7a pins 5, 6 and 8 — what the trace layer exports.
//!
//! - Pin 5 (plan F5): `Config::default` reads `OTEL_TRACES_SAMPLER`, so the
//!   sampler is always set IN CODE (`AlwaysOn` until C.8's local sampler):
//!   `OTEL_TRACES_SAMPLER=always_off` must not silence the root span.
//! - Pin 6 (plan F2 + D4): the layer is spans-only (an event inside a span
//!   must not become a span EVENT — a second body route), its
//!   location/thread/inactivity/level/target switches are all off, and every
//!   exported span attribute key is one D4's allowlist names. The event
//!   sentinel is the access-log line's concrete object path (D4's
//!   never-list), carried by a `restact.access` event emitted INSIDE the
//!   request's `http.server` span.
//! - Pin 8: the stderr JSON `trace_id` (empty in stage B) is the exported
//!   OTel trace id of the same request.
//!
//! RED before C.7a: nothing is exported, so every test fails its "the span
//! IS exported" presence half (and pin 8 also on the empty `trace_id`).
//!
//! Mutations this file must catch: re-enable `with_target` or
//! `with_threads`, or drop the spans-only filter → pin 6 RED.

#![cfg(feature = "otel")]
use crate::c7a_host;
use crate::otlp_stub;

use std::time::Duration;

use base64::Engine as _;
use c7a_host::HostProc;
use otlp_stub::{attr_keys, has_span_named, log_records, span_name, spans, trace_id, OtlpStub};

/// See `adr0100_c7a_d2_gating.rs`: four default batch-schedule periods.
const EXPORT_WAIT: Duration = Duration::from_secs(20);

/// D4's attribute allowlist — the table's keys, verbatim. Stated here, not
/// read from the facade: the facade is what this pin checks, so reading its
/// constants would let a key added there pass silently.
const D4_SPAN_KEYS: &[&str] = &[
    "http.request.method",
    "http.route",
    "http.response.status_code",
    "url.scheme",
    "server.address",
    "restact.verb.route",
    "restact.verb.kind",
    "restact.verb.tier",
    "restact.invoke.depth",
    "restact.invoke.outcome",
    "restact.fuel.consumed",
    "restact.caller.kind",
    "restact.auth.mechanism",
    "enduser.id",
    "restact.trace.parent_source",
    "restact.agent.turn_id",
    "restact.store.backend",
    "restact.store.op",
    "restact.policy.decision",
    "restact.policy.reason",
    "restact.auth.outcome",
    "restact.connector",
    "restact.egress.outcome",
    "restact.worker.exit",
];

/// D4's span tree — every span name the facade mints. A third-party span
/// (the D4 `export_filter` ruling) is none of these.
const D4_SPAN_NAMES: &[&str] = &[
    "http.server",
    "restact.auth",
    "restact.policy",
    "restact.invoke",
    "restact.worker",
    "restact.store.op",
    "restact.egress.call",
    "restact.verb.deploy",
    "restact.verb.property",
    "restact.verb.rollback",
    "restact.object.delete",
    "restact.schedule.fire",
    "restact.subscription.deliver",
    "restact.mcp.call_tool",
];

/// Keys `tracing-opentelemetry` adds when a switch F2 turns off is left on:
/// `with_location` (both semconv spellings), `with_threads`,
/// `with_tracked_inactivity`, `with_level`, `with_target`.
const F2_FORBIDDEN_KEYS: &[&str] = &[
    "code.filepath",
    "code.file.path",
    "code.lineno",
    "code.line.number",
    "code.namespace",
    "code.module.name",
    "thread.id",
    "thread.name",
    "busy_ns",
    "idle_ns",
    "level",
    "target",
];

/// Pin 5 (ADR-0100 C.8 superseding edit):
/// C.7a's sampler was hard-coded `AlwaysOn`, so `OTEL_TRACES_SAMPLER` was
/// never honoured and this pin asserted the root exported regardless. C.8
/// makes the sampler local and ruled: under `always_off` NOTHING
/// is recorded, and the `always_on` control in the SAME test does export —
/// this is now a control pair, not a single "env ignored" assertion.
fn c7a_pin5_env_sampler_is_honoured_always_off_records_nothing_always_on_does() {
    let off_stub = OtlpStub::start();
    let mut off_host = HostProc::start(&[
        ("OTEL_EXPORTER_OTLP_ENDPOINT", &off_stub.base_url()),
        ("OTEL_TRACES_SAMPLER", "always_off"),
        ("OTEL_TRACES_SAMPLER_ARG", "0"),
        ("RESTACT_ACCESS_LOG", "1"),
    ]);
    off_host.drive_traffic("pin5off");
    // Fix round 1 (B2): a bounded wait races the batch
    // processor's own default 5 s schedule delay (`c7a_host.rs` scrubs
    // `OTEL_BSP_SCHEDULE_DELAY`, so it stays at that default) — a 3 s window
    // proved nothing, because the first export simply hadn't ticked yet
    // either way. SIGTERM the host instead, the same bounded-shutdown flush
    // every other pin in this suite relies on (`c8_support::collect`), so
    // the assertion below is a real "off", not a race against an unflushed
    // batch.
    off_host.sigterm();
    let exited = off_host.wait_exit(Duration::from_secs(30));
    assert!(
        exited.is_some(),
        "harness: the always_off host did not exit within 30 s of SIGTERM; stderr:\n{}",
        off_host.stderr_text()
    );
    std::thread::sleep(Duration::from_millis(500));
    let off_reqs = off_stub.requests();
    assert!(
        !has_span_named(&off_reqs, "http.server"),
        "pin 5 (ADR-0100 D8): OTEL_TRACES_SAMPLER=always_off must record NOTHING, even after a \
         flush; stub saw:\n{}\nstderr:\n{}",
        off_stub.summary(),
        off_host.stderr_text()
    );
    // Same-host presence control (B2): something DID flush and reach the
    // stub after SIGTERM, so the absence above is a real "off" and not a
    // dead stub or a harness no-op that could never have caught a
    // wrongly-exporting host either.
    assert!(
        log_records(&off_reqs).iter().any(|r| r.scope == "restact.access"),
        "harness: the always_off host's own access-log record never reached the stub after a flush; \
         the negative above would be vacuous (it could never distinguish a correct host from a dead \
         stub). stub saw:\n{}",
        off_stub.summary()
    );

    let on_stub = OtlpStub::start();
    let on_host = HostProc::start(&[
        ("OTEL_EXPORTER_OTLP_ENDPOINT", &on_stub.base_url()),
        ("OTEL_TRACES_SAMPLER", "always_on"),
    ]);
    on_host.drive_traffic("pin5on");
    let got = on_stub.wait_for(EXPORT_WAIT, |r| has_span_named(r, "http.server"));
    assert!(
        got,
        "control: OTEL_TRACES_SAMPLER=always_on must export the `http.server` root within \
         {EXPORT_WAIT:?}. Stub saw:\n{}\nstderr:\n{}",
        on_stub.summary(),
        on_host.stderr_text()
    );
    let root = spans(&on_stub.requests())
        .into_iter()
        .find(|s| span_name(s) == "http.server")
        .unwrap();
    let parent = root.get("parentSpanId").and_then(|v| v.as_str()).unwrap_or("");
    assert!(
        parent.is_empty() || parent.chars().all(|c| c == '0'),
        "the exported `http.server` span is a ROOT (no parent); parentSpanId={parent:?}"
    );
}

/// Every searchable form of `needle`: plain, percent-encoded (lower and upper
/// hex), standard and URL-safe base64 (padded and not), and a 12-char prefix.
fn needle_forms(needle: &str) -> Vec<String> {
    let pct: String = needle.bytes().map(|b| format!("%{b:02x}")).collect();
    let b64 = base64::engine::general_purpose::STANDARD.encode(needle);
    let b64u = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(needle);
    vec![
        needle.to_string(),
        pct.clone(),
        pct.to_ascii_uppercase(),
        b64.clone(),
        b64.trim_end_matches('=').to_string(),
        b64u,
        needle.chars().take(12).collect(),
    ]
}

/// Pin 6: spans only, the F2 switches off, and every span attribute key in
/// D4's allowlist; an event sentinel emitted inside `http.server` never
/// leaves the process while the span itself does.
fn c7a_pin6_spans_only_d4_keys_and_event_sentinel_absent() {
    const SENTINEL: &str = "c7asentsix9zq";
    let stub = OtlpStub::start();
    let host = HostProc::start(&[
        ("OTEL_EXPORTER_OTLP_ENDPOINT", &stub.base_url()),
        ("RESTACT_ACCESS_LOG", "1"),
        // Raise the stderr filter so every `restact.*` / third-party event
        // and span that CAN fire does — the export side must still carry
        // only facade spans with no events.
        ("RESTACT_LOG", "debug"),
    ]);
    let path = format!("/v1/{SENTINEL}/obj");
    assert!((200..300).contains(&host.put(&path, r#"{"k":"v"}"#)), "PUT {path}");
    assert_eq!(host.get(&path), 200, "GET {path}");
    host.drive_traffic("pin6");

    // Presence half 1: the event carrying the sentinel DID fire (on stderr).
    let stderr_has = || {
        host.stderr_text()
            .lines()
            .any(|l| l.starts_with("access ") && l.contains(SENTINEL))
    };
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while !stderr_has() && std::time::Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(
        stderr_has(),
        "control: the `access …` event carrying {SENTINEL} must be on stderr (else the absence \
         check below is vacuous); stderr:\n{}",
        host.stderr_text()
    );

    // Presence half 2: the request's `http.server` span IS exported.
    let got = stub.wait_for(EXPORT_WAIT, |r| has_span_named(r, "http.server"));
    assert!(
        got,
        "pin 6: the `http.server` span for the sentinel request must be exported within \
         {EXPORT_WAIT:?}; stub saw:\n{}",
        stub.summary()
    );
    // Let one more batch land (the second request's spans may trail).
    std::thread::sleep(Duration::from_secs(6));

    let reqs = stub.requests();
    let all = spans(&reqs);
    let mut failures = Vec::new();

    // The sentinel, in every form, is absent from every exported body.
    for r in &reqs {
        let body = String::from_utf8_lossy(&r.body);
        for form in needle_forms(SENTINEL) {
            if body.contains(&form) {
                failures.push(format!(
                    "{} {}: the concrete-path sentinel reached the exporter as {form:?} (an event \
                     inside `http.server` became exportable, or the path became an attribute)",
                    r.method, r.path
                ));
            }
        }
    }
    for sp in &all {
        let name = span_name(sp);
        if !D4_SPAN_NAMES.contains(&name) {
            failures.push(format!("span {name:?} is not a D4 facade span (export_filter bypassed?)"));
        }
        let events = sp.get("events").and_then(|v| v.as_array()).map_or(0, Vec::len);
        if events != 0 {
            failures.push(format!(
                "span {name:?} carries {events} span EVENT(s) — the trace layer must be spans-only (F2)"
            ));
        }
        for k in attr_keys(sp) {
            if F2_FORBIDDEN_KEYS.contains(&k.as_str()) {
                failures.push(format!("span {name:?} carries {k:?} — an F2 switch was left on"));
            } else if !D4_SPAN_KEYS.contains(&k.as_str()) {
                failures.push(format!("span {name:?} carries {k:?}, which D4's allowlist does not name"));
            }
        }
    }
    assert!(
        failures.is_empty(),
        "pin 6 failures ({} spans exported):\n{}",
        all.len(),
        failures.join("\n")
    );
}

/// Pin 8: under `RESTACT_LOG_FORMAT=json`, the `trace_id` of a request's
/// access line is the trace id of the `http.server` span exported for it.
fn c7a_pin8_json_trace_id_equals_exported_trace_id() {
    let stub = OtlpStub::start();
    let host = HostProc::start(&[
        ("OTEL_EXPORTER_OTLP_ENDPOINT", &stub.base_url()),
        ("RESTACT_ACCESS_LOG", "1"),
        ("RESTACT_LOG_FORMAT", "json"),
    ]);
    let path = "/v1/c7apineight/obj";
    assert!((200..300).contains(&host.put(path, r#"{"k":"v"}"#)), "PUT {path}");

    let find_line = || -> Option<serde_json::Value> {
        host.stderr_text()
            .lines()
            .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
            .find(|j| {
                j.get("target").and_then(|t| t.as_str()) == Some("restact.access")
                    && j.get("message")
                        .and_then(|m| m.as_str())
                        .is_some_and(|m| m.contains("c7apineight"))
            })
    };
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    let mut line = find_line();
    while line.is_none() && std::time::Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
        line = find_line();
    }
    let line = line.unwrap_or_else(|| {
        panic!("control: a JSON `restact.access` line for {path} must be on stderr; stderr:\n{}", host.stderr_text())
    });
    let tid = line.get("trace_id").and_then(|v| v.as_str()).unwrap_or("").to_ascii_lowercase();
    assert!(
        tid.len() == 32 && tid.chars().all(|c| c.is_ascii_hexdigit()) && tid.chars().any(|c| c != '0'),
        "pin 8: the JSON line's `trace_id` must be a real 32-hex OTel trace id once an exporter \
         is built (it is \"\" in stage B); got {tid:?} in {line}"
    );

    let got = stub.wait_for(EXPORT_WAIT, |r| {
        spans(r)
            .iter()
            .any(|s| span_name(s) == "http.server" && trace_id(s) == tid)
    });
    let exported: Vec<String> = spans(&stub.requests())
        .iter()
        .filter(|s| span_name(s) == "http.server")
        .map(trace_id)
        .collect();
    assert!(
        got,
        "pin 8: an exported `http.server` span must carry the JSON line's trace_id {tid}; \
         exported http.server trace ids: {exported:?}"
    );
}

#[test]
fn adr0100_c7a_span_export_batch_01() {
    batch!(
        c7a_pin5_env_sampler_is_honoured_always_off_records_nothing_always_on_does,
        c7a_pin6_spans_only_d4_keys_and_event_sentinel_absent,
        c7a_pin8_json_trace_id_equals_exported_trace_id,
    );
}
