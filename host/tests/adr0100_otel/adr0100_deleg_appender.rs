//! ADR-0109 D9 (telemetry), fix round 1 (M5) - the OTLP LOG appender carries
//! `restact.auth.actor` and `restact.auth.grant_id` from a delegated request's
//! `restact.auth` span onto every log record inside that request, the same
//! facade-owned-extension route `enduser.id` takes, and carries nothing when no
//! delegation recorded them.
//!
//! The in-process pattern of `adr0100_c7b_inproc_appender.rs`: the host's real
//! subscriber through the public `telemetry::init`, pointed at the stub OTLP
//! receiver; the test builds the facade's span shapes itself (same target, same
//! span names, same declared-empty fields `facade::auth_span` declares) because
//! the facade is crate-private. ONE `#[test]`: the subscriber is process-global.
//!
//! Mutations this file must catch: dropping the `on_record` carry of either key,
//! or the `on_event` copy of either key.
//!
//! Run: `cargo test -p restactd --features otel --test adr0100_otel -- adr0100_deleg_appender::`.

#![cfg(feature = "otel")]
use crate::otlp_stub;

use std::time::Duration;

use otlp_stub::{log_records, OtlpStub};
use restactd::telemetry::{self, LogFormat, TelemetryConfig, DEFAULT_LOG_FILTER};

/// `telemetry::FACADE_TARGET`: `module_path!()` of the telemetry module + `::facade`.
const FACADE: &str = "restactd::telemetry::facade";

fn request(actor: Option<(&str, &str)>, marker: &str) {
    let root = tracing::info_span!(target: "restactd::telemetry::facade", "http.server");
    let _r = root.enter();
    {
        let auth = tracing::info_span!(
            target: "restactd::telemetry::facade",
            "restact.auth",
            "enduser.id" = tracing::field::Empty,
            "restact.auth.actor" = tracing::field::Empty,
            "restact.auth.grant_id" = tracing::field::Empty,
        );
        auth.record("enduser.id", "alice-d9");
        if let Some((a, g)) = actor {
            auth.record("restact.auth.actor", a);
            auth.record("restact.auth.grant_id", g);
        }
    }
    tracing::info!(target: "restact.d9.appender", marker = marker, "inside the request");
}

#[test]
fn the_log_appender_carries_the_delegated_actor_and_grant_id() {
    crate::run_in_fresh_process(
        "adr0100_deleg_appender::the_log_appender_carries_the_delegated_actor_and_grant_id",
        || {
            the_log_appender_carries_the_delegated_actor_and_grant_id_inner();
        },
    );
}

fn the_log_appender_carries_the_delegated_actor_and_grant_id_inner() {
    assert!(FACADE.starts_with("restactd::"));
    let stub = OtlpStub::start();
    for k in ["OTEL_EXPORTER_OTLP_LOGS_ENDPOINT", "OTEL_SDK_DISABLED", "RESTACT_WORKER"] {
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

    request(Some(("bob-d9", "grant-d9")), "delegated");
    request(None, "ordinary");
    drop(guard);

    stub.wait_for(Duration::from_secs(10), |r| {
        log_records(r).iter().filter(|l| l.scope == "restact.d9.appender").count() >= 2
    });
    let reqs = stub.requests();
    let recs = log_records(&reqs);
    let in_scope: Vec<_> = recs.iter().filter(|l| l.scope == "restact.d9.appender").collect();
    assert_eq!(in_scope.len(), 2, "two records: {:?}", in_scope.iter().map(|r| r.attr_keys()).collect::<Vec<_>>());
    // Records are told apart by arrival order (one batch, emit order).
    let (del, ord) = (in_scope[0], in_scope[1]);
    assert_eq!(del.attr_str("enduser.id").as_deref(), Some("alice-d9"), "control: {:?}", del.attr_keys());
    assert_eq!(del.attr_str("restact.auth.actor").as_deref(), Some("bob-d9"), "{:?}", del.attr_keys());
    assert_eq!(del.attr_str("restact.auth.grant_id").as_deref(), Some("grant-d9"), "{:?}", del.attr_keys());
    assert_eq!(ord.attr_str("enduser.id").as_deref(), Some("alice-d9"), "control: {:?}", ord.attr_keys());
    for k in ["restact.auth.actor", "restact.auth.grant_id"] {
        assert!(ord.attr_str(k).is_none(), "an ordinary request's record must not carry `{k}`: {:?}", ord.attr_keys());
    }
}
