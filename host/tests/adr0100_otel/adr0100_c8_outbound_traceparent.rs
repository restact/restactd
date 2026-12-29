//! ADR-0100 C.8 — the public `telemetry::outbound_traceparent()` accessor
//! (ADR-0100 D7): in a `RESTACT_WORKER` child it returns
//! the `TRACEPARENT` the parent set on the child's `Command`, so an embedder's
//! own code running inside a worker can continue the SAME (grafted) trace on
//! its trusted hop.
//!
//! In-process, in its own test binary: the process environment is set to a
//! worker's (`RESTACT_WORKER=1`, a valid `TRACEPARENT`) BEFORE the one
//! `telemetry::init` this binary ever makes — `init` installs a
//! process-global subscriber exactly once, so this file holds exactly one
//! test. The server-side half (a grafted request's value) is pinned
//! end-to-end by pin 9 (`adr0100_c8_worker.rs`), whose child environment is
//! built from the same graft state.
//!
//! RED before C.8: the compile-only stub returns `None`.

#![cfg(feature = "otel")]
use restactd::telemetry::{init, outbound_traceparent, TelemetryConfig};

const INHERITED: &str = "00-c8c8000a000000010000000000000001-5a5a000a00000001-01";

#[test]
fn c8_outbound_traceparent_in_a_worker_returns_the_inherited_carrier() {
    crate::run_in_fresh_process(
        "adr0100_c8_outbound_traceparent::c8_outbound_traceparent_in_a_worker_returns_the_inherited_carrier",
        || {
            c8_outbound_traceparent_in_a_worker_returns_the_inherited_carrier_inner();
        },
    );
}

fn c8_outbound_traceparent_in_a_worker_returns_the_inherited_carrier_inner() {
    // Only this test runs in this binary, before any other thread touches the
    // environment.
    for k in [
        "OTEL_EXPORTER_OTLP_ENDPOINT",
        "OTEL_EXPORTER_OTLP_TRACES_ENDPOINT",
        "OTEL_EXPORTER_OTLP_METRICS_ENDPOINT",
        "OTEL_EXPORTER_OTLP_LOGS_ENDPOINT",
        "OTEL_SDK_DISABLED",
        "RESTACT_LOG",
        "RESTACT_LOG_FORMAT",
    ] {
        std::env::remove_var(k);
    }
    std::env::set_var("RESTACT_WORKER", "1");
    std::env::set_var("TRACEPARENT", INHERITED);
    let config = TelemetryConfig::from_env();
    assert!(config.is_worker, "harness: RESTACT_WORKER=1 must make this a worker config");
    let _guard = init(config).expect("telemetry::init in a worker must succeed");
    assert_eq!(
        outbound_traceparent().as_deref(),
        Some(INHERITED),
        "D7/D9 (§6-7): inside a RESTACT_WORKER child, `outbound_traceparent()` must return the \
         strictly-parsed TRACEPARENT the parent put on the child's Command"
    );
}
