//! ADR-0109 D9 (telemetry) - `restact.auth.actor` and `restact.auth.grant_id`
//! are span / access-log attributes ONLY, never metric attributes (the
//! cardinality budget: a grant id is unbounded, an actor id caller-mintable),
//! and `restact.caller.kind` may take the new value `delegated` as an ordinary
//! label value (the key is already on the D5 allowlist; the closed list of
//! VALUES is the span's).
//!
//! Proved BY ATTACK through the in-memory reader over the PRODUCTION
//! meter-provider builder, like `adr0100_c9_view.rs` pin 2: each viewed
//! instrument is recorded with every allowed key PLUS the two new attributes and
//! must export exactly the allowed keys; the same two keys through an UNVIEWED
//! instrument survive (control: the absence is the view's doing). A change that
//! adds either key to a D5 allowlist (`LIFECYCLE_KEYS`, `INVOKE_DURATION_KEYS`,
//! `INVOKE_FUEL_KEYS` in the view) turns this red.
//!
//! GREEN at Task 6 test time (it guards the implementer from widening the view).
//!
//! Run: `cargo test -p restact-host --features otel --test adr0100_deleg_attrs_not_metric`.
#![cfg(feature = "otel")]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

#[path = "support/c9_d5.rs"]
mod c9_d5;

use c9_d5::VIEWED;
use restact_host::telemetry::metrics_probe::{Kind, MetricsProbe};

const NEW: &[(&str, &str)] = &[
    ("restact.auth.actor", "deleg-actor-sentinel"),
    ("restact.auth.grant_id", "deleg-grant-sentinel"),
];

fn kind_of(name: &str) -> Kind {
    match name {
        "restact.invoke.duration" | "c9.unviewed.histogram" => Kind::F64Histogram,
        "restact.invoke.fuel" => Kind::U64Histogram,
        "restact.verb.lifecycle" => Kind::U64Counter,
        other => panic!("no kind for {other}"),
    }
}

#[test]
fn the_two_delegation_attributes_never_reach_a_viewed_metric_and_delegated_is_a_plain_label_value()
{
    let probe = MetricsProbe::new();
    let set_for = |allowed: &[&str]| -> Vec<(String, String)> {
        allowed
            .iter()
            .map(|k| {
                let v = if *k == "restact.caller.kind" {
                    "delegated".to_string()
                } else {
                    format!("v-{k}")
                };
                (k.to_string(), v)
            })
            .chain(NEW.iter().map(|(k, v)| (k.to_string(), v.to_string())))
            .collect()
    };
    for (name, allowed) in VIEWED {
        probe.record(name, kind_of(name), &[set_for(allowed)]);
    }
    probe.record("c9.unviewed.histogram", Kind::F64Histogram, &[set_for(&[])]);
    let points = probe.collect();

    // Control: the unviewed instrument keeps both keys, so the absence below is the view.
    let ctl: Vec<_> = points
        .iter()
        .filter(|p| p.instrument == "c9.unviewed.histogram")
        .collect();
    assert_eq!(ctl.len(), 1, "control point exported");
    for (k, _) in NEW {
        assert!(
            ctl[0].attrs.contains_key(*k),
            "control: an unviewed instrument keeps `{k}`: {:?}",
            ctl[0].attrs
        );
    }
    for (name, allowed) in VIEWED {
        let ps: Vec<_> = points.iter().filter(|p| p.instrument == *name).collect();
        assert_eq!(ps.len(), 1, "{name}: one point");
        for (k, v) in NEW {
            assert!(
                !ps[0].attrs.contains_key(*k),
                "D9: `{k}` must never be a metric attribute on {name}: {:?}",
                ps[0].attrs
            );
            assert!(
                !ps[0].attrs.values().any(|x| x == v),
                "{name}: the value leaked under another key: {:?}",
                ps[0].attrs
            );
        }
        for k in *allowed {
            assert!(
                ps[0].attrs.contains_key(*k),
                "{name}: allowed key `{k}` survives: {:?}",
                ps[0].attrs
            );
        }
        if allowed.contains(&"restact.caller.kind") {
            assert_eq!(
                ps[0].attrs.get("restact.caller.kind").map(String::as_str),
                Some("delegated"),
                "{name}: `delegated` is an ordinary label value"
            );
        }
    }
}
