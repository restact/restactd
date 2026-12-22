//! ADR-0100 C.9 pins 1 and 2 — the D5 route view, proved BY ATTACK through
//! an in-memory reader over the PRODUCTION meter-provider builder
//! (`restactd::telemetry::metrics_probe`, which starts from the same
//! `meter_provider_builder()` the host's exporter uses).
//!
//! - **Pin 1 (the bound).** 501 distinct `restact.verb.route` values through
//!   EACH of the three viewed instruments (`restact.invoke.duration`,
//!   `restact.invoke.fuel`, `restact.verb.lifecycle`) export exactly 500
//!   route-bearing points plus ONE `otel.metric.overflow=true` point
//!   (ADR-0100 D5: `cardinality_limit(500)`). Control, same test: the same 501
//!   values through an UNVIEWED D5 instrument (`restact.store.op.duration`)
//!   and through an unknown instrument keep all 501 and never overflow — so
//!   the view matches exactly the three names, not everything.
//! - **Pin 2 (the allowlist).** Through each viewed instrument, a data point
//!   recorded with every allowed key PLUS extra keys (`enduser.id`,
//!   `model`, `url.path`, a made-up key) exports carrying EXACTLY the allowed
//!   keys. Control, same test: the same extra keys through an unviewed
//!   instrument survive (so the absence is the view's doing, not the SDK's).
//! - **Pin 1c (one builder).** `SdkMeterProvider::builder()` is spelled
//!   exactly once in `host/src/telemetry.rs` (inside `meter_provider_builder`),
//!   so the probe and the exporting provider cannot diverge. Positive
//!   control: that one spelling exists.
//!
//! RED at C.9 start: `meter_provider_builder()` is a stub with no view
//! (pins 1/2: 501 route points, no overflow, extra keys kept), and the
//! exporter still builds its own provider (pin 1c: two spellings).
//!
//! Mutations these catch: the view made inert → 1, 2; attached to the wrong
//! instrument → 1 (the named instrument does not fold) and its control (the
//! wrong one does); the limit drifted (499/501/2000) → 1; a key dropped from
//! or added to an allowlist → 2; the exporter building its own provider → 1c.
//!
//! Run: `cargo test -p restactd --features otel --test adr0100_otel -- adr0100_c9_view::`.

#![cfg(feature = "otel")]
use crate::c9_d5;

use std::collections::BTreeSet;

use c9_d5::{OVERFLOW, ROUTE, VIEWED, VIEW_CARDINALITY_LIMIT};
use restactd::telemetry::metrics_probe::{Kind, MetricsProbe, Point};

const DISTINCT: usize = VIEW_CARDINALITY_LIMIT + 1;

fn kind_of(name: &str) -> Kind {
    match name {
        "restact.invoke.duration" | "restact.store.op.duration" | "c9.unviewed.histogram" => Kind::F64Histogram,
        "restact.invoke.fuel" => Kind::U64Histogram,
        "restact.verb.lifecycle" => Kind::U64Counter,
        other => panic!("no kind for {other}"),
    }
}

fn routes() -> Vec<Vec<(String, String)>> {
    (0..DISTINCT).map(|i| vec![(ROUTE.to_string(), format!("c9ws/{{id}}:verb{i:04}"))]).collect()
}

fn of<'a>(points: &'a [Point], instrument: &str) -> Vec<&'a Point> {
    points.iter().filter(|p| p.instrument == instrument).collect()
}

fn is_overflow(p: &Point) -> bool {
    p.attrs.get(OVERFLOW).map(String::as_str) == Some("true")
}

/// Pin 1: 501 routes → 500 route points + one overflow point, on each viewed
/// instrument; an unviewed instrument keeps all 501.
fn c9_pin1_route_view_folds_at_500_on_exactly_the_three_instruments() {
    let probe = MetricsProbe::new();
    let sets = routes();
    for (name, _) in VIEWED {
        probe.record(name, kind_of(name), &sets);
    }
    // Controls: a real D5 instrument whose view names no cardinality limit
    // (its histogram view sets boundaries only), and a made-up one.
    for name in ["restact.store.op.duration", "c9.unviewed.histogram"] {
        probe.record(name, kind_of(name), &sets);
    }
    let points = probe.collect();

    let mut failures = Vec::new();
    // Control first: the probe really exported the unviewed instruments at
    // full cardinality (else every "folded" verdict below is vacuous).
    for name in ["restact.store.op.duration", "c9.unviewed.histogram"] {
        let ps = of(&points, name);
        let distinct: BTreeSet<&String> = ps.iter().filter_map(|p| p.attrs.get(ROUTE)).collect();
        assert_eq!(
            distinct.len(),
            DISTINCT,
            "control: the UNVIEWED instrument {name} must keep all {DISTINCT} routes (SDK default limit 2000) — \
             a view that matches it is attached to the wrong instrument; got {} route points",
            distinct.len()
        );
        assert!(ps.iter().all(|p| !is_overflow(p)), "control: unviewed {name} must never overflow");
    }
    for (name, _) in VIEWED {
        let ps = of(&points, name);
        let route_points = ps.iter().filter(|p| p.attrs.contains_key(ROUTE)).count();
        let overflow: Vec<&&Point> = ps.iter().filter(|p| is_overflow(p)).collect();
        if route_points != VIEW_CARDINALITY_LIMIT {
            failures.push(format!(
                "{name}: {route_points} route-bearing points exported; the D5 view's cardinality_limit({VIEW_CARDINALITY_LIMIT}) \
                 must keep exactly {VIEW_CARDINALITY_LIMIT} of {DISTINCT}"
            ));
        }
        if overflow.len() != 1 {
            failures.push(format!(
                "{name}: {} `{OVERFLOW}=true` points; exactly one overflow point must carry the {} folded route(s)",
                overflow.len(),
                DISTINCT - VIEW_CARDINALITY_LIMIT
            ));
        } else if overflow[0].attrs.contains_key(ROUTE) {
            failures.push(format!("{name}: the overflow point must carry no route: {:?}", overflow[0].attrs));
        }
        if ps.len() != VIEW_CARDINALITY_LIMIT + 1 {
            failures.push(format!("{name}: {} points in total; want {}", ps.len(), VIEW_CARDINALITY_LIMIT + 1));
        }
    }
    assert!(failures.is_empty(), "pin 1 failures:\n{}", failures.join("\n"));
}

/// Pin 2: extra keys through a viewed instrument are dropped; the allowed
/// keys survive; the same extras through an unviewed instrument survive.
fn c9_pin2_viewed_instruments_keep_exactly_their_allowed_keys() {
    const EXTRAS: &[(&str, &str)] = &[
        ("enduser.id", "c9-subject-sentinel"),
        ("model", "SENTINEL-MODEL"),
        ("url.path", "/act/c9ws/c9pathsentinel/x"),
        ("restact.c9.extra", "x"),
    ];
    let probe = MetricsProbe::new();
    let set_for = |allowed: &[&str]| -> Vec<(String, String)> {
        allowed
            .iter()
            .map(|k| (k.to_string(), format!("v-{k}")))
            .chain(EXTRAS.iter().map(|(k, v)| (k.to_string(), v.to_string())))
            .collect()
    };
    for (name, allowed) in VIEWED {
        probe.record(name, kind_of(name), &[set_for(allowed)]);
    }
    probe.record("c9.unviewed.histogram", Kind::F64Histogram, &[set_for(&[ROUTE])]);
    let points = probe.collect();

    // Control: the unviewed instrument keeps every extra key.
    let ctl = of(&points, "c9.unviewed.histogram");
    assert_eq!(ctl.len(), 1, "control: one point on the unviewed instrument");
    for (k, _) in EXTRAS {
        assert!(
            ctl[0].attrs.contains_key(*k),
            "control: unviewed instrument keeps extra key {k:?}: {:?}",
            ctl[0].attrs
        );
    }

    let mut failures = Vec::new();
    for (name, allowed) in VIEWED {
        let ps = of(&points, name);
        if ps.len() != 1 {
            failures.push(format!("{name}: {} points exported; want exactly 1", ps.len()));
            continue;
        }
        let got: BTreeSet<&str> = ps[0].attrs.keys().map(String::as_str).collect();
        let want: BTreeSet<&str> = allowed.iter().copied().collect();
        if got != want {
            failures.push(format!(
                "{name}: exported keys {got:?} != its D5 allowlist {want:?} (extra keys must be dropped by the view, \
                 allowed keys must all survive)"
            ));
        }
    }
    assert!(failures.is_empty(), "pin 2 failures:\n{}", failures.join("\n"));
}

/// Pin 1c: one meter-provider builder in `telemetry.rs`.
fn c9_pin1c_one_meter_provider_builder_serves_probe_and_exporter() {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/telemetry.rs");
    let text = std::fs::read_to_string(&path).expect("read telemetry.rs");
    let sites: Vec<(usize, &str)> = text
        .lines()
        .enumerate()
        .filter(|(_, l)| !l.trim_start().starts_with("//"))
        .filter(|(_, l)| l.contains("SdkMeterProvider::builder()"))
        .map(|(i, l)| (i + 1, l.trim()))
        .collect();
    assert!(
        text.contains("fn meter_provider_builder("),
        "control: telemetry.rs defines `meter_provider_builder` (the probe's entry point)"
    );
    assert_eq!(
        sites.len(),
        1,
        "`SdkMeterProvider::builder()` must be spelled exactly once in telemetry.rs (inside \
         `meter_provider_builder`), so the exporting provider carries the SAME views the in-memory pins \
         prove; found {} site(s): {sites:?}",
        sites.len()
    );
}

#[test]
fn adr0100_c9_view_batch_01() {
    batch!(
        c9_pin1_route_view_folds_at_500_on_exactly_the_three_instruments,
        c9_pin2_viewed_instruments_keep_exactly_their_allowed_keys,
        c9_pin1c_one_meter_provider_builder_serves_probe_and_exporter,
    );
}
