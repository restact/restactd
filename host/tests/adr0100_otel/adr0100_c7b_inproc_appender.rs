//! ADR-0100 C.7b — the log appender's per-event rules, driven IN PROCESS.
//!
//! This test binary installs the host's real subscriber through the public
//! `restactd::telemetry::init` (with the generic endpoint pointed at the
//! in-repo stub OTLP receiver), then emits `tracing` events ITSELF — shapes
//! no production site emits today, which is exactly why they need an
//! in-process pin — drops the guard (the bounded shutdown flush), and reads
//! what the stub received. ONE `#[test]` only: the subscriber is
//! process-global and can be installed once per binary.
//!
//! Sub-pins (each negative has its positive control in the same run):
//! - **M-10 (carried from the C.7a review):** an error-typed field
//!   (`err = &e as &dyn Error`), a `%e` and a `?e` field never reach any
//!   export path — no attribute (neither `err` nor `err.chain` nor
//!   `exception.*`), no body; the record itself IS exported.
//! - **§6-3 on an ALLOWLISTED target:** a `restact.lifecycle` /
//!   `restact.sse` event's body is exactly its `message` — no field
//!   appended — and its field becomes no attribute.
//! - **Pin 5 (exact matching):** targets that merely share a prefix with an
//!   entry (`restact.lifecycle.sub`, `restact.lifecycle_x`,
//!   `restact.lifecyclex`, `restact.sse.sub`, `restact.ssex`) or that an
//!   entry starts with (`restact.ss`) are exported WITHOUT a body; the exact
//!   entries are the positive control.
//! - **D6 on the appender:** `restact.guest`, `restact.guest.x`,
//!   `restact.guest_x` produce no record at all.
//! - **`RESTACT_LOG` gating (carried):** an event the filter disables (DEBUG
//!   under the default `restact.=info`) never reaches the appender; the
//!   INFO event on the same target IS exported — exactly one record, INFO.
//! - **Facade-owned route/subject:** `http.route` / `enduser.id` /
//!   `restact.verb.route` FIELDS on a non-facade ancestor span (one with a
//!   `restact.` target, one without) are never copied onto a record — those
//!   keys come only from the facade-owned span extension (§6-6).
//! - **m-1 (review C.7b):** every exported record's OWN `timeUnixNano` is
//!   non-zero and falls inside the wall-clock window bracketing the emitting
//!   call — never left at the SDK's own `0` default.
//!
//! RED before C.7b: there is no log provider, so no record is exported and
//! every presence half fails.
//!
//! Mutations this file must catch: `starts_with` matching → pin 5; body set
//! unconditionally → the non-allowlisted "no body" checks; every event field
//! copied → M-10 / §6-3; `export_filter()` removed from the appender → D6;
//! `set_timestamp` removed from `on_event` → m-1.
//!
//! Run: `cargo test -p restactd --features otel --test adr0100_otel -- adr0100_c7b_inproc_appender::`.

#![cfg(feature = "otel")]
use crate::otlp_stub;

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use otlp_stub::{log_records, needle_hits, severity_for, LogRec, OtlpStub};
use restactd::telemetry::{self, LogFormat, TelemetryConfig, DEFAULT_LOG_FILTER};

/// Every variable the SDK or the host's `otlp` module reads — removed so
/// the ambient shell never leaks one into this process's install.
const STRIPPED: &[&str] = &[
    "OTEL_EXPORTER_OTLP_ENDPOINT",
    "OTEL_EXPORTER_OTLP_TRACES_ENDPOINT",
    "OTEL_EXPORTER_OTLP_METRICS_ENDPOINT",
    "OTEL_EXPORTER_OTLP_LOGS_ENDPOINT",
    "OTEL_EXPORTER_OTLP_HEADERS",
    "OTEL_EXPORTER_OTLP_TRACES_HEADERS",
    "OTEL_EXPORTER_OTLP_METRICS_HEADERS",
    "OTEL_EXPORTER_OTLP_LOGS_HEADERS",
    "OTEL_EXPORTER_OTLP_PROTOCOL",
    "OTEL_EXPORTER_OTLP_TIMEOUT",
    "OTEL_EXPORTER_OTLP_COMPRESSION",
    "OTEL_SDK_DISABLED",
    "OTEL_LOGS_EXPORTER",
    "OTEL_BLRP_SCHEDULE_DELAY",
    "OTEL_BLRP_EXPORT_TIMEOUT",
    "OTEL_BLRP_MAX_QUEUE_SIZE",
    "OTEL_BLRP_MAX_EXPORT_BATCH_SIZE",
    "RESTACT_WORKER",
];

const ERR_SENTINEL: &str = "c7binerrsnt3kd";
const SRC_SENTINEL: &str = "c7binsrcsnt8wy";
const FIELD_SENTINEL: &str = "c7binfldsnt2hx";
const EXACT_SENTINEL: &str = "c7binexasnt6pv";
const GUEST_SENTINEL: &str = "c7bingstsnt9rc";
const GATED_SENTINEL: &str = "c7bingatsnt4nb";
const ROUTE_SENTINEL: &str = "c7binrtesnt5jm";
const USER_SENTINEL: &str = "c7binusrsnt7tf";

const LIFECYCLE_BODY: &str = "c7b in-process lifecycle probe body";
const SSE_BODY: &str = "c7b in-process sse probe body";

#[derive(Debug)]
struct SourceErr;
impl std::fmt::Display for SourceErr {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "source {SRC_SENTINEL}")
    }
}
impl std::error::Error for SourceErr {}

#[derive(Debug)]
struct ProbeErr(SourceErr);
impl std::fmt::Display for ProbeErr {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "probe failed {ERR_SENTINEL}")
    }
}
impl std::error::Error for ProbeErr {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.0)
    }
}

fn scoped<'a>(recs: &'a [LogRec], scope: &str) -> Vec<&'a LogRec> {
    recs.iter().filter(|r| r.scope == scope).collect()
}

fn emit_everything() {
    // M-10: error-typed, Display and Debug fields.
    let e = ProbeErr(SourceErr);
    tracing::warn!(
        target: "restact.c7b.err",
        err = &e as &(dyn std::error::Error + 'static),
        disp = %e,
        dbg = ?e,
        "c7b error-field probe"
    );

    // Allowlisted targets: body = message only; the field is never copied.
    tracing::info!(target: "restact.lifecycle", extra = FIELD_SENTINEL, "c7b in-process lifecycle probe body");
    tracing::info!(target: "restact.sse", extra = FIELD_SENTINEL, "c7b in-process sse probe body");

    // Pin 5: near-miss targets — exported, never with a body.
    tracing::info!(target: "restact.lifecycle.sub", "near-miss {}", EXACT_SENTINEL);
    tracing::info!(target: "restact.lifecycle_x", "near-miss {}", EXACT_SENTINEL);
    tracing::info!(target: "restact.lifecyclex", "near-miss {}", EXACT_SENTINEL);
    tracing::info!(target: "restact.sse.sub", "near-miss {}", EXACT_SENTINEL);
    tracing::info!(target: "restact.ssex", "near-miss {}", EXACT_SENTINEL);
    tracing::info!(target: "restact.ss", "near-miss {}", EXACT_SENTINEL);

    // D6: the reserved guest namespace — no record at all.
    tracing::info!(target: "restact.guest", "guest {}", GUEST_SENTINEL);
    tracing::info!(target: "restact.guest.x", "guest {}", GUEST_SENTINEL);
    tracing::info!(target: "restact.guest_x", "guest {}", GUEST_SENTINEL);

    // RESTACT_LOG gating: DEBUG is below the default `restact.=info`.
    tracing::debug!(target: "restact.c7b.gated", "gated {}", GATED_SENTINEL);
    tracing::info!(target: "restact.c7b.gated", "c7b gating positive control");

    // Route/subject FIELDS on non-facade ancestor spans are never copied.
    {
        // WARN: the default filter's bare `warn` is what admits a span whose
        // target (this test crate's module path) is outside `restact.`.
        let outer = tracing::warn_span!(
            "c7b.nonfacade",
            "http.route" = ROUTE_SENTINEL,
            "enduser.id" = USER_SENTINEL,
            "restact.verb.route" = ROUTE_SENTINEL
        );
        let _o = outer.enter();
        tracing::info!(target: "restact.c7b.inspan", "c7b in non-facade span");
    }
    {
        let outer = tracing::info_span!(
            target: "restact.c7b.span",
            "c7b.restact_prefixed",
            "http.route" = ROUTE_SENTINEL,
            "enduser.id" = USER_SENTINEL,
            "restact.verb.route" = ROUTE_SENTINEL
        );
        let _o = outer.enter();
        tracing::info!(target: "restact.c7b.inspan2", "c7b in restact-prefixed non-facade span");
    }
}

#[test]
fn c7b_inproc_appender_rules() {
    crate::run_in_fresh_process("adr0100_c7b_inproc_appender::c7b_inproc_appender_rules", || {
        c7b_inproc_appender_rules_inner();
    });
}

fn c7b_inproc_appender_rules_inner() {
    let stub = OtlpStub::start();
    for k in STRIPPED {
        std::env::remove_var(k);
    }
    std::env::set_var("OTEL_EXPORTER_OTLP_ENDPOINT", stub.base_url());
    let guard = telemetry::init(TelemetryConfig {
        log_filter: DEFAULT_LOG_FILTER.to_string(),
        format: LogFormat::Text,
        endpoint: Some(stub.base_url()),
        sdk_disabled: false,
        is_worker: false,
    })
    .expect("telemetry::init with the stub endpoint");

    // Review C.7b m-1: bracket every event's own `timeUnixNano` (never the
    // SDK-filled `observedTimeUnixNano`, a separate field) between these two
    // wall-clock reads, taken immediately around the emitting call.
    let before_ns = SystemTime::now().duration_since(UNIX_EPOCH).expect("clock").as_nanos() as u64;
    emit_everything();
    let after_ns = SystemTime::now().duration_since(UNIX_EPOCH).expect("clock").as_nanos() as u64;
    // The bounded shutdown flush (ADR-0100 D12: 2 s) exports every pending batch.
    drop(guard);

    stub.wait_for(Duration::from_secs(10), |r| {
        let recs = log_records(r);
        ["restact.c7b.err", "restact.lifecycle", "restact.sse", "restact.c7b.gated", "restact.c7b.inspan2"]
            .iter()
            .all(|s| recs.iter().any(|l| l.scope == *s))
    });
    let reqs = stub.requests();
    let recs = log_records(&reqs);
    let mut failures = Vec::new();

    // No sentinel, in any form, in any payload of any signal.
    for s in [ERR_SENTINEL, SRC_SENTINEL, FIELD_SENTINEL, EXACT_SENTINEL, GUEST_SENTINEL, GATED_SENTINEL] {
        failures.extend(needle_hits(&reqs, s));
    }
    // The route/subject sentinels sit on a `restact.`-targeted test span the
    // C.7a trace layer legitimately exports with its fields (that is the
    // trace signal's D4 business, not this pin's) — so for these two, only
    // the LOG payloads are searched.
    let log_reqs: Vec<otlp_stub::Recorded> =
        reqs.iter().filter(|r| r.json.as_ref().is_some_and(|j| j.get("resourceLogs").is_some())).cloned().collect();
    for s in [ROUTE_SENTINEL, USER_SENTINEL] {
        failures.extend(needle_hits(&log_reqs, s));
    }

    // M-10: the error-field record IS exported, bare.
    match scoped(&recs, "restact.c7b.err").as_slice() {
        [r] => {
            if r.severity_number() != severity_for("WARN") {
                failures.push(format!("M-10: severityNumber {} != WARN (13)", r.severity_number()));
            }
            if !r.attr_keys().is_empty() {
                failures.push(format!("M-10: the error-field record carries attributes {:?}", r.attr_keys()));
            }
            if let Some(b) = r.body() {
                failures.push(format!("M-10: the error-field record carries a body {b:?}"));
            }
        }
        other => failures.push(format!("M-10: expected exactly one `restact.c7b.err` record, got {}", other.len())),
    }

    // m-1: every exported record carries its OWN event timestamp (never 0),
    // bracketed by the wall-clock reads taken around `emit_everything()`.
    for r in &recs {
        let ts = r.time_unix_nano();
        if ts == 0 {
            failures.push(format!("m-1: {:?} record's timeUnixNano is 0 (never set)", r.scope));
        } else if !(before_ns..=after_ns).contains(&ts) {
            failures.push(format!(
                "m-1: {:?} record's timeUnixNano {ts} is outside the emit window [{before_ns}, {after_ns}]",
                r.scope
            ));
        }
    }

    // §6-3 on the allowlist: body = message, nothing else.
    for (scope, body) in [("restact.lifecycle", LIFECYCLE_BODY), ("restact.sse", SSE_BODY)] {
        match scoped(&recs, scope).as_slice() {
            [r] => {
                if r.body().as_deref() != Some(body) {
                    failures.push(format!("{scope}: body must be exactly the message {body:?}; got {:?}", r.body()));
                }
                if !r.attr_keys().is_empty() {
                    failures.push(format!("{scope}: the event's field became attribute(s) {:?}", r.attr_keys()));
                }
                if r.severity_number() != severity_for("INFO") {
                    failures.push(format!("{scope}: severityNumber {} != INFO (9)", r.severity_number()));
                }
            }
            other => failures.push(format!("{scope}: expected exactly one record, got {}", other.len())),
        }
    }

    // Pin 5: exact matching only.
    for scope in [
        "restact.lifecycle.sub",
        "restact.lifecycle_x",
        "restact.lifecyclex",
        "restact.sse.sub",
        "restact.ssex",
        "restact.ss",
    ] {
        match scoped(&recs, scope).as_slice() {
            [r] => {
                if let Some(b) = r.body() {
                    failures.push(format!(
                        "pin 5: {scope:?} is not an EXACT entry of EXPORT_BODY_TARGETS, yet its record carries \
                         a body {b:?} (prefix matching?)"
                    ));
                }
            }
            other => failures.push(format!(
                "pin 5 control: {scope:?} is admitted by export_filter(), so exactly one (bodiless) record \
                 must be exported; got {}",
                other.len()
            )),
        }
    }

    // D6: nothing under the guest namespace.
    for r in &recs {
        if r.scope == "restact.guest" || r.scope.starts_with("restact.guest.") || r.scope.starts_with("restact.guest_")
        {
            failures.push(format!("D6: a record was exported under the guest target {:?}", r.scope));
        }
    }

    // RESTACT_LOG gating: exactly the INFO event.
    match scoped(&recs, "restact.c7b.gated").as_slice() {
        [r] => {
            if r.severity_number() != severity_for("INFO") {
                failures.push(format!(
                    "gating: the one `restact.c7b.gated` record must be the INFO control, got severityNumber {}",
                    r.severity_number()
                ));
            }
        }
        other => failures.push(format!(
            "gating: expected exactly one `restact.c7b.gated` record (the INFO control; the DEBUG event is \
             disabled by RESTACT_LOG and never reaches the appender), got {}",
            other.len()
        )),
    }

    // Facade-owned route/subject only.
    for scope in ["restact.c7b.inspan", "restact.c7b.inspan2"] {
        match scoped(&recs, scope).as_slice() {
            [r] => {
                if !r.attr_keys().is_empty() {
                    failures.push(format!(
                        "{scope}: route/subject keys {:?} were copied from a NON-facade span's fields; they \
                         come only from the facade-owned span extension",
                        r.attr_keys()
                    ));
                }
            }
            other => failures.push(format!("{scope}: expected exactly one record, got {}", other.len())),
        }
    }

    let described: Vec<String> = recs
        .iter()
        .map(|r| {
            format!("scope={:?} sev={} body={:?} keys={:?}", r.scope, r.severity_number(), r.body(), r.attr_keys())
        })
        .collect();
    assert!(
        failures.is_empty(),
        "in-process appender failures:\n{}\n\nexported log records:\n{}\n\nstub:\n{}",
        failures.join("\n"),
        if described.is_empty() { "<none>".to_string() } else { described.join("\n") },
        stub.summary()
    );
}
