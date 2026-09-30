//! ADR-0100 follow-up (2026-09-29) — every host histogram carries a UCUM
//! unit and explicit bucket boundaries fitted to its value range, driven
//! through the in-memory probe over the PRODUCTION meter-provider builder.
//!
//! Defect: no unit and no boundaries meant the SDK default
//! `[0,5,10,25,…,10000]` applied. Durations are recorded in SECONDS, so
//! every request under 5 s shared one bucket and fuel (millions) fell into
//! `+Inf`; percentiles computed from the export were meaningless.
//!
//! Pins, per histogram: the unit, the exact boundaries, and that a
//! representative value does NOT land in the first bucket (nor overflow).
//! Negative control: the label set of the D5 viewed instruments is unchanged
//! by the aggregation (same allowlist, same overflow behaviour).
//!
//! Run: `cargo test -p restact-host --features otel --test adr0100_followup_histograms`.
#![cfg(feature = "otel")]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use restact_host::telemetry::metrics_probe::{Kind, MetricsProbe, Point};

const HTTP: &[f64] = &[0.005, 0.01, 0.025, 0.05, 0.075, 0.1, 0.25, 0.5, 0.75, 1.0, 2.5, 5.0, 7.5, 10.0];
const LONG: &[f64] = &[0.001, 0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0, 30.0];
const STORE: &[f64] = &[0.0001, 0.00025, 0.0005, 0.001, 0.0025, 0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0];
const FUEL: &[f64] = &[1e3, 1e4, 1e5, 3e5, 1e6, 3e6, 1e7, 3e7, 1e8, 1e9, 1e10, 1e11];

/// (instrument, kind, unit, boundaries, representative value)
fn table() -> Vec<(&'static str, Kind, &'static str, &'static [f64], f64)> {
    vec![
        ("http.server.request.duration", Kind::F64Histogram, "s", HTTP, 0.12),
        ("restact.invoke.duration", Kind::F64Histogram, "s", LONG, 0.12),
        ("restact.invoke.fuel", Kind::U64Histogram, "{fuel}", FUEL, 5_000_000.0),
        ("restact.worker.spawn.duration", Kind::F64Histogram, "s", LONG, 0.12),
        ("restact.store.op.duration", Kind::F64Histogram, "s", STORE, 0.12),
        ("restact.egress.duration", Kind::F64Histogram, "s", LONG, 0.12),
    ]
}

fn only(points: &[Point], name: &str) -> Point {
    let v: Vec<&Point> = points.iter().filter(|p| p.instrument == name).collect();
    assert_eq!(v.len(), 1, "{name}: exactly one data point, got {}", v.len());
    v[0].clone()
}

#[test]
fn every_histogram_has_its_unit_and_boundaries_and_a_value_lands_mid_range() {
    for (name, kind, unit, bounds, value) in table() {
        let probe = MetricsProbe::new();
        probe.record_value(name, kind, value, &[]);
        let p = only(&probe.collect(), name);
        assert_eq!(p.unit, unit, "{name}: unit");
        assert_eq!(p.bounds, bounds, "{name}: boundaries");
        let idx = p.bucket_counts.iter().position(|c| *c == 1).unwrap_or_else(|| panic!("{name}: no bucket counted"));
        assert_ne!(idx, 0, "{name}: {value} landed in the FIRST bucket");
        assert_ne!(idx, p.bounds.len(), "{name}: {value} landed in +Inf");
    }
}

#[test]
fn viewed_instruments_keep_their_label_allowlist() {
    // Negative control: the aggregation change must not disturb the D5 keys.
    let probe = MetricsProbe::new();
    let attrs: Vec<(String, String)> = [
        ("restact.verb.route", "ws/{id}:v"),
        ("restact.verb.kind", "function"),
        ("enduser.id", "leak"),
    ]
    .iter()
    .map(|(k, v)| (k.to_string(), v.to_string()))
    .collect();
    probe.record_value("restact.invoke.fuel", Kind::U64Histogram, 5e6, &attrs);
    let p = only(&probe.collect(), "restact.invoke.fuel");
    let keys: Vec<&str> = p.attrs.keys().map(String::as_str).collect();
    assert_eq!(keys, ["restact.verb.kind", "restact.verb.route"]);
}
