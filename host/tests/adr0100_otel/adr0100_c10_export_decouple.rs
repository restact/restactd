//! ADR-0100 C.10 (C10-dec-1) — export decoupled from `RESTACT_LOG`.
//!
//! R2-1 (C.7b review round 2, 2026-09-25) proved live that a bare
//! `RESTACT_LOG=warn` `EnvFilter` layer, mixed into the same registry as the
//! OTel trace/log layers' own per-layer `export_filter()`, acted as a GLOBAL
//! gate on callsite interest: the INFO `http.server`/`restact.auth` request
//! spans were never CREATED at all under `warn`, so nothing an operator's
//! own stderr filter narrows should ever also narrow what leaves the box —
//! and conversely, WIDENING stderr verbosity (`RESTACT_LOG=debug`) must
//! never widen export either. The fix: `RESTACT_LOG` is attached to the
//! stderr layer ONLY (`.with_filter()`, never a bare `.with(filter)` on the
//! whole registry), so a fixed `LevelFilter::INFO` — composed with
//! `export_filter()` via `.and(...)` as a SEPARATE combinator at each export
//! layer's own call site (`otlp::trace_layer`/`otlp::log_layer`), never
//! folded into `export_filter()` itself — is what governs export, wholly
//! independent of whatever `RESTACT_LOG` says.
//!
//! Three pins:
//! - pin 1: under `RESTACT_LOG=warn`, a normal request still exports its
//!   INFO spans, and the allowlisted log record carries a real trace id.
//! - pin 2: under `RESTACT_LOG=debug`, a DEBUG event on a crate-owned target
//!   (`restact.sse`'s subscribe marker) is NOT exported, while stderr DOES
//!   show it (the positive control that debug widens stderr only).
//! - pin 3 (the D6 carry): a verb's `host.log` text stays excluded from
//!   export under BOTH `RESTACT_LOG=warn` and `RESTACT_LOG=debug` — the
//!   guest-target exclusion is unconditional on `RESTACT_LOG` before AND
//!   after this change, and this re-runs the C.7b pin 3 shape under the new
//!   filter wiring to prove that stays true.
//!
//! RED before C.10: pin 1 fails (the `http.server` span/`restact.access`
//! record never export under `RESTACT_LOG=warn`, R2-1's proven bug); pin 2
//! fails as a NEGATIVE (the DEBUG `restact.sse` event WAS wrongly exported,
//! because neither export layer had a level ceiling before this change).
//!
//! Mutations this file must catch: put `RESTACT_LOG`'s filter back on the
//! export layer (bare `.with(filter)` ahead of `trace_layer`/`log_layer`) →
//! pin 1 RED; drop the `LevelFilter::INFO` ceiling at the two export layer
//! call sites → pin 2 RED.
//!
//! Run: `RESTACT_REQUIRE_JS=1 cargo test -p restactd --features otel
//! --test adr0100_otel -- adr0100_c10_export_decouple::`.

#![cfg(feature = "otel")]
use crate::c7a_host;
use crate::otlp_stub;

use std::time::{Duration, Instant};

use c7a_host::{require_js_runner, HostProc};
use otlp_stub::{has_span_named, log_records, needle_hits, OtlpStub};

const EXPORT_WAIT: Duration = Duration::from_secs(20);

/// Pin 1: `RESTACT_LOG=warn` must not narrow export. A normal request's
/// `http.server` root still exports, and the `restact.access` log record
/// (INFO, admitted) carries a real (non-empty, non-all-zero) trace id — the
/// exact symptom R2-1 found missing under the pre-fix bare global filter.
fn c10_pin1_restact_log_warn_does_not_narrow_export() {
    let stub = OtlpStub::start();
    let host = HostProc::start(&[
        ("OTEL_EXPORTER_OTLP_ENDPOINT", &stub.base_url()),
        ("RESTACT_LOG", "warn"),
        ("RESTACT_ACCESS_LOG", "1"),
    ]);
    host.drive_traffic("c10pin1");
    let got = stub.wait_for(EXPORT_WAIT, |r| {
        has_span_named(r, "http.server") && log_records(r).iter().any(|l| l.scope == "restact.access")
    });
    assert!(
        got,
        "pin 1 (C10-dec-1): under RESTACT_LOG=warn, the http.server span and a restact.access log \
         record must still export within {EXPORT_WAIT:?} — R2-1 proved neither did under the \
         pre-fix bare global filter (INFO request spans were never created at all). stub saw:\n{}\n\
         stderr:\n{}",
        stub.summary(),
        host.stderr_text()
    );
    let reqs = stub.requests();
    let recs = log_records(&reqs);
    let access = recs.iter().find(|r| r.scope == "restact.access").unwrap_or_else(|| {
        panic!(
            "no restact.access log record exported; scopes: {:?}",
            recs.iter().map(|r| r.scope.clone()).collect::<Vec<_>>()
        )
    });
    let tid = access.trace_id();
    assert!(
        !tid.is_empty() && tid.chars().any(|c| c != '0'),
        "pin 1 (C10-dec-1): the restact.access log record exported under RESTACT_LOG=warn must carry \
         a REAL trace id (R2-1: under the bug, no INFO request span existed to supply one, so it \
         exported empty/all-zero); got {tid:?}"
    );
}

/// Pin 2: `RESTACT_LOG=debug` must not widen export. `restact.sse`'s
/// subscribe marker (`lib.rs`'s `tracing::debug!(target: TARGET_SSE, "sse
/// subscribe")`, triggered by an SSE GET on the host-reserved,
/// no-object-needed `@host/checkpoint` topic, ADR-0048) reaches stderr under
/// an explicit `debug` filter but must NEVER reach export — `export_filter`'s
/// INFO ceiling is fixed, not a mirror of `RESTACT_LOG`.
fn c10_pin2_restact_log_debug_does_not_widen_export() {
    let stub = OtlpStub::start();
    let mut host = HostProc::start(&[("OTEL_EXPORTER_OTLP_ENDPOINT", &stub.base_url()), ("RESTACT_LOG", "debug")]);
    let url = format!("{}/act/@host/checkpoint", host.base);
    let resp = ureq::get(&url).header("Accept", "text/event-stream").call();
    assert!(resp.is_ok(), "SSE subscribe request failed: {resp:?}");
    drop(resp);

    let deadline = Instant::now() + Duration::from_secs(10);
    while !host.stderr_text().lines().any(|l| l.contains("sse subscribe")) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    // Force the bounded shutdown flush (the same mechanism c7a_pin5 relies
    // on) so the absence check below is against a real flush, not a race
    // against the batch processor's own schedule delay.
    host.sigterm();
    assert!(
        host.wait_exit(Duration::from_secs(30)).is_some(),
        "harness: the host did not exit within 30s of SIGTERM; stderr:\n{}",
        host.stderr_text()
    );
    let stderr = host.stderr_text();
    assert!(
        stderr.lines().any(|l| l.contains("sse subscribe")),
        "control: under RESTACT_LOG=debug, the restact.sse subscribe marker must reach stderr; \
         stderr:\n{stderr}"
    );

    std::thread::sleep(Duration::from_millis(500));
    let reqs = stub.requests();
    assert!(
        has_span_named(&reqs, "http.server"),
        "control: something must have exported after the flush (else the absence below is \
         vacuous); stub saw:\n{}",
        stub.summary()
    );
    let sse_records: Vec<String> = log_records(&reqs)
        .into_iter()
        .filter(|r| r.scope == "restact.sse")
        .map(|r| format!("severity={} body={:?}", r.severity_number(), r.body()))
        .collect();
    assert!(
        sse_records.is_empty(),
        "pin 2 (C10-dec-1): under RESTACT_LOG=debug, no restact.sse record may ever export — \
         export_filter()'s INFO ceiling must reject a DEBUG event on an admitted target regardless \
         of RESTACT_LOG's own verbosity; got: {sse_records:?}; stub:\n{}",
        stub.summary()
    );
}

/// Echo the request body to the guest log (the C.7b pin 3 fixture, reused).
const LOG_PASSTHROUGH: &str = r#"function invoke(i){ log(i); return "ok"; }"#;

/// Pin 3 (the D6 carry): a verb's `host.log` text stays excluded from every
/// exported signal, under BOTH `RESTACT_LOG=warn` and `RESTACT_LOG=debug` —
/// the guest-target exclusion in `export_filter()` is checked BEFORE the new
/// C10-dec-1 level ceiling and is unconditional on `RESTACT_LOG` either way,
/// but this re-proves it under the new per-layer filter wiring rather than
/// trusting that by construction.
///
/// `restact_log` is the actual `RESTACT_LOG` value under test; `label` is a
/// route/sentinel-safe short name for it (a directive can carry characters —
/// `,`/`.`/`=` — a route pattern must not).
fn guest_log_excluded_under(label: &str, restact_log: &str) {
    let Some(runner) = require_js_runner() else { return };
    let runner_s = runner.to_str().expect("utf8 runner path").to_string();
    let sentinel = format!("c10pin3gstsnt{label}");
    let route = format!("c10glog{label}:t1");
    let stub = OtlpStub::start();
    let mut host = HostProc::start(&[
        ("OTEL_EXPORTER_OTLP_ENDPOINT", &stub.base_url()),
        ("RESTACT_JS_RUNNER_WASM", &runner_s),
        ("RESTACT_LOG", restact_log),
    ]);
    assert_eq!(host.deploy_js(&route, "action", LOG_PASSTHROUGH), 201, "deploy the guest-log verb");
    assert_eq!(host.post(&format!("/act/{route}"), &sentinel), 200, "guest log call");

    let deadline = Instant::now() + Duration::from_secs(10);
    while !host.stderr_text().lines().any(|l| l.contains(&sentinel)) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    host.sigterm();
    assert!(
        host.wait_exit(Duration::from_secs(15)).is_some(),
        "harness: the host (RESTACT_LOG={restact_log}) did not exit within 15s of SIGTERM; \
         stderr:\n{}",
        host.stderr_text()
    );
    let stderr = host.stderr_text();
    assert!(
        stderr.lines().any(|l| l.contains(&sentinel)),
        "control: the guest `host.log` line must reach stderr under RESTACT_LOG={restact_log}; \
         stderr:\n{stderr}"
    );

    std::thread::sleep(Duration::from_millis(500));
    let reqs = stub.requests();
    assert!(
        has_span_named(&reqs, "http.server"),
        "control: something must have exported under RESTACT_LOG={restact_log} (else the absence \
         below is vacuous); stub:\n{}",
        stub.summary()
    );
    let text_hits = needle_hits(&reqs, &sentinel);
    assert!(
        text_hits.is_empty(),
        "pin 3 (D6 carry) under RESTACT_LOG={restact_log}: the guest text leaked into export: \
         {text_hits:?}"
    );
    for r in log_records(&reqs) {
        assert!(
            !(r.scope == "restact.guest"
                || r.scope.starts_with("restact.guest.")
                || r.scope.starts_with("restact.guest_")),
            "pin 3 (D6 carry) under RESTACT_LOG={restact_log}: a record was exported under the \
             guest target {:?}",
            r.scope
        );
    }
}

fn c10_pin3_guest_log_excluded_under_warn() {
    // A bare `warn` also narrows STDERR's own admission of `restact.guest`
    // below the guest log line's level (D3 residual (c) — an explicit
    // `RESTACT_LOG` can silence a target the default filter would show,
    // which is an operator CHOICE, not what this pin is about) — so the
    // stderr positive control needs the same spelling that residual
    // documents for keeping a guest-adjacent target under a narrowed
    // directive: `restact.guest=info` alongside `warn`.
    guest_log_excluded_under("warn", "warn,restact.guest=info");
}

fn c10_pin3_guest_log_excluded_under_debug() {
    guest_log_excluded_under("debug", "debug");
}

#[test]
fn adr0100_c10_export_decouple_batch_01() {
    batch!(
        c10_pin1_restact_log_warn_does_not_narrow_export,
        c10_pin2_restact_log_debug_does_not_widen_export,
        c10_pin3_guest_log_excluded_under_warn,
        c10_pin3_guest_log_excluded_under_debug,
    );
}
