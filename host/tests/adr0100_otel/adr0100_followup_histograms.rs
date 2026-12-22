//! ADR-0100 follow-up (2026-09-29) — every host histogram carries a UCUM
//! unit and explicit bucket boundaries fitted to its value range, driven
//! through the in-memory probe over the PRODUCTION meter-provider builder.
//!
//! Defect: no unit and no boundaries meant the SDK default
//! `[0,5,10,25,…,10000]` applied. Durations are recorded in SECONDS, so
//! every request under 5 s shared one bucket and fuel (millions) fell into
//! `+Inf`; percentiles computed from the export were meaningless.
//!
//! Pins, per histogram: the unit, the exact boundaries, and the exact bucket
//! index of a representative value (and of a value just past the 30 s ceiling).
//! Negative control: the label set of the D5 viewed instruments is unchanged
//! by the aggregation (same allowlist, same overflow behaviour).
//!
//! Run: `cargo test -p restactd --features otel --test adr0100_otel -- adr0100_followup_histograms::`.

#![cfg(feature = "otel")]
use restactd::telemetry::metrics_probe::{Kind, MetricsProbe, Point};

const HTTP: &[f64] = &[0.005, 0.01, 0.025, 0.05, 0.075, 0.1, 0.25, 0.5, 0.75, 1.0, 2.5, 5.0, 7.5, 10.0];
const LONG: &[f64] = &[0.001, 0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0, 30.0, 60.0];
const STORE: &[f64] = &[
    0.0001, 0.00025, 0.0005, 0.001, 0.0025, 0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0, 30.0, 60.0,
];
const FUEL: &[f64] = &[1e3, 1e4, 1e5, 3e5, 1e6, 3e6, 1e7, 3e7, 1e8, 1e9, 1e10, 1e11];

/// (instrument, unit, boundaries, representative value, EXACT expected bucket
/// index). Every histogram is probed as f64, as production records them
/// (fuel included: `facade::record_invoke_fuel_metric` casts to f64). The
/// indices are chosen so the OLD SDK default `[0,5,10,25,...,10000]` fails
/// them (0.12 s landed at index 1; 5e6 fuel in `+Inf`). The last rows are the
/// ceiling cases: a call cut off at the 30 s default wall/statement bound
/// records slightly MORE than 30 s and must land in (30,60], not `+Inf`.
#[allow(clippy::type_complexity)]
fn table() -> Vec<(&'static str, &'static str, &'static [f64], f64, usize)> {
    vec![
        ("http.server.request.duration", "s", HTTP, 0.12, 6),
        ("restact.invoke.duration", "s", LONG, 0.12, 6),
        ("restact.invoke.fuel", "{fuel}", FUEL, 5_000_000.0, 6),
        ("restact.worker.spawn.duration", "s", LONG, 0.12, 6),
        ("restact.store.op.duration", "s", STORE, 0.12, 10),
        ("restact.egress.duration", "s", LONG, 0.12, 6),
        ("restact.invoke.duration", "s", LONG, 30.5, 13),
        ("restact.worker.spawn.duration", "s", LONG, 30.5, 13),
        ("restact.egress.duration", "s", LONG, 30.5, 13),
        ("restact.store.op.duration", "s", STORE, 30.5, 17),
        ("restact.store.op.duration", "s", STORE, 20.0, 16),
    ]
}

fn only(points: &[Point], name: &str) -> Point {
    let v: Vec<&Point> = points.iter().filter(|p| p.instrument == name).collect();
    assert_eq!(v.len(), 1, "{name}: exactly one data point, got {}", v.len());
    v[0].clone()
}

fn every_histogram_has_its_unit_boundaries_and_the_exact_expected_bucket() {
    for (name, unit, bounds, value, want_idx) in table() {
        let probe = MetricsProbe::new();
        probe.record_value(name, Kind::F64Histogram, value, &[]);
        let p = only(&probe.collect(), name);
        assert_eq!(p.unit, unit, "{name}: unit");
        assert_eq!(p.bounds, bounds, "{name}: boundaries");
        let idx = p.bucket_counts.iter().position(|c| *c == 1).unwrap_or_else(|| panic!("{name}: no bucket counted"));
        assert_eq!(idx, want_idx, "{name}: {value} landed in bucket {idx}, expected {want_idx}");
    }
}

fn viewed_instruments_keep_their_label_allowlist() {
    // Negative control: the aggregation change must not disturb the D5 keys.
    let probe = MetricsProbe::new();
    let attrs: Vec<(String, String)> =
        [("restact.verb.route", "ws/{id}:v"), ("restact.verb.kind", "function"), ("enduser.id", "leak")]
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
    probe.record_value("restact.invoke.fuel", Kind::F64Histogram, 5e6, &attrs);
    let p = only(&probe.collect(), "restact.invoke.fuel");
    let keys: Vec<&str> = p.attrs.keys().map(String::as_str).collect();
    assert_eq!(keys, ["restact.verb.kind", "restact.verb.route"]);
}

#[test]
fn adr0100_followup_histograms_batch_01() {
    batch!(
        every_histogram_has_its_unit_boundaries_and_the_exact_expected_bucket,
        viewed_instruments_keep_their_label_allowlist,
    );
}
