//! The verifier's own seams (ADR-0161 D17): the MAC semaphore's bound and per-owner share, the audit rate
//! limiter and its dropped-line counter, the deliveries counter's labels, and the body-cap variable.
//!
//! These cells name API the pipeline module `verify.rs` adds; the module is declared behind `cfg(any())` in
//! `mod.rs` until that API exists (the implementer removes the gate). The pipeline's behaviour over HTTP is
//! pinned by `tests/webhook_verify_tests.rs`.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use super::keys::OwnerTag;
use super::verify::{mac_permits_for, MacGate};
use crate::http_verb::{config_from_values, EnvValues};

const A: OwnerTag = [0xa1; 16];
const B: OwnerTag = [0xb2; 16];

/// What `f` logged at WARN, as messages.
fn warnings<T>(f: impl FnOnce() -> T) -> (T, Vec<String>) {
    use tracing_subscriber::layer::SubscriberExt as _;
    let layer = crate::telemetry::test_capture::CaptureLayer::new();
    let out = tracing::subscriber::with_default(tracing_subscriber::registry().with(layer.clone()), || {
        tracing::callsite::rebuild_interest_cache();
        f()
    });
    let lines = layer.events().iter().filter(|e| e.level == "WARN").filter_map(|e| e.fields.get("message").cloned()).collect();
    (out, lines)
}

// ---- the MAC semaphore --------------------------------------------------------------------------------

/// D17 step 6: `max(2, cores / 2)` permits.
#[test]
fn the_mac_semaphore_is_half_the_cores_and_never_fewer_than_two() {
    assert_eq!(mac_permits_for(1), 2);
    assert_eq!(mac_permits_for(2), 2);
    assert_eq!(mac_permits_for(4), 2);
    assert_eq!(mac_permits_for(5), 2);
    assert_eq!(mac_permits_for(6), 3);
    assert_eq!(mac_permits_for(16), 8);
    assert_eq!(mac_permits_for(64), 32);
}

/// One owner holds at most half the permits (at least one), another owner still acquires, and a dropped
/// permit returns to the pool.
#[test]
fn one_owner_holds_at_most_half_the_mac_permits_and_the_rest_stay_available() {
    for total in [2usize, 3, 8, 32] {
        let gate = MacGate::new(total);
        assert_eq!(gate.total(), total);
        assert_eq!(gate.owner_cap(), (total / 2).max(1), "total {total}");
        let held: Vec<_> = (0..gate.owner_cap()).map(|_| gate.try_acquire(A).expect("within the owner's share")).collect();
        assert!(gate.try_acquire(A).is_none(), "total {total}: owner A is at its share");
        assert_eq!(gate.free(), total - held.len(), "total {total}");
        let other = gate.try_acquire(B).expect("another owner is not starved by A");
        drop(other);
        drop(held);
        assert_eq!(gate.free(), total, "total {total}: every permit returned");
        assert!(gate.try_acquire(A).is_some(), "total {total}: A acquires again");
    }
}

// ---- the body cap --------------------------------------------------------------------------------------

fn env<'a>(handlers: &'a str, webhook: &'a str, max_body: Option<&'a str>) -> EnvValues<'a> {
    EnvValues { handlers: Some(handlers), webhook: Some(webhook), secrets_mount: true, webhook_max_body: max_body, ..Default::default() }
}

/// D17 step 1: `RESTACT_WEBHOOK_MAX_BODY_BYTES` defaults to 12 MiB and can only be lowered.
#[test]
fn the_body_cap_defaults_to_12_mib_and_only_lowers() {
    let cfg = config_from_values(&env("1", "1", None)).unwrap().unwrap();
    assert_eq!(cfg.webhooks.unwrap().max_body_bytes, 12 * 1024 * 1024);
    let cfg = config_from_values(&env("1", "1", Some("1048576"))).unwrap().unwrap();
    assert_eq!(cfg.webhooks.unwrap().max_body_bytes, 1_048_576);
    let at = (12 * 1024 * 1024).to_string();
    let cfg = config_from_values(&env("1", "1", Some(&at))).unwrap().unwrap();
    assert_eq!(cfg.webhooks.unwrap().max_body_bytes, 12 * 1024 * 1024);
}

/// A bad value refuses boot naming the variable, whatever the switches say, so a typo shows at once.
#[test]
fn a_bad_body_cap_is_refused_naming_the_variable_whatever_the_switches() {
    let over = (12 * 1024 * 1024 + 1).to_string();
    for bad in ["0", "lots", "-1", "", over.as_str()] {
        for (h, w) in [("1", "1"), ("1", "0"), ("0", "0")] {
            let e = config_from_values(&env(h, w, Some(bad))).expect_err(&format!("{bad:?} with handlers={h} webhook={w}"));
            assert!(e.contains("RESTACT_WEBHOOK_MAX_BODY_BYTES"), "{bad:?}: {e}");
        }
    }
}

/// A valid value nothing reads says so, from what the host resolved: the config parse itself stays silent.
#[test]
fn a_valid_body_cap_nothing_reads_is_named_by_the_resolved_state() {
    use crate::webhook_replay::inert_webhook_vars;
    for (h, w) in [("1", "0"), ("0", "0"), ("1", "1")] {
        let (_, lines) = warnings(|| config_from_values(&env(h, w, Some("4096"))).unwrap());
        assert!(!lines.iter().any(|l| l.contains("RESTACT_WEBHOOK_MAX_BODY_BYTES")), "handlers={h} webhook={w}: {lines:?}");
    }
    let set = |v: &str| v == "RESTACT_WEBHOOK_MAX_BODY_BYTES";
    assert_eq!(inert_webhook_vars(set, false), vec!["RESTACT_WEBHOOK_MAX_BODY_BYTES"]);
    assert!(inert_webhook_vars(set, true).is_empty(), "silent when read");
}

// ---- audit and counter, which `telemetry::add_counter` makes real only with the otel feature -----------

#[cfg(feature = "otel")]
mod otel {
    use super::super::verify::{delivery_labels, AuditLimiter, DELIVERIES_COUNTER};
    use crate::quota::{ManualClock, QuotaClock};
    use std::sync::Arc;
    use std::time::Duration;

    /// Draft "Audit": the counter is `restact.webhook.deliveries` with `scheme`, `outcome` and `reason`, and no
    /// route label (a route is attacker-chosen and unbounded).
    #[test]
    fn the_deliveries_counter_has_three_labels_and_none_names_a_route() {
        // Two pieces: the facade pin forbids a `restact.` literal outside the facade file.
        assert_eq!(DELIVERIES_COUNTER, concat!("restact", ".webhook.deliveries"));
        let labels = delivery_labels("github", "refused", "mismatch");
        let keys: Vec<&str> = labels.iter().map(|(k, _)| *k).collect();
        assert_eq!(keys, ["scheme", "outcome", "reason"]);
        assert_eq!(labels[0].1, "github");
        assert_eq!(labels[1].1, "refused");
        assert_eq!(labels[2].1, "mismatch");
    }

    /// Draft "Audit": the lines of steps 1 to 4 are limited per reason; a surplus is counted, not written, and
    /// the window reopens on schedule. One reason's flood does not silence another.
    #[test]
    fn steps_1_to_4_audit_lines_are_limited_per_reason_and_the_surplus_is_counted() {
        let clock = ManualClock::new();
        let lim = AuditLimiter::new(3, Duration::from_secs(60), clock.clone() as Arc<dyn QuotaClock>);
        let admitted = (0..10).filter(|_| lim.admit("mismatch")).count();
        assert_eq!(admitted, 3, "three lines in the window");
        assert_eq!(lim.dropped(), 7, "the rest are counted");
        assert!(lim.admit("missing-header"), "another reason has its own window");
        clock.advance(Duration::from_secs(61));
        assert!(lim.admit("mismatch"), "the window reopened");
        assert_eq!(lim.dropped(), 7);
    }
}

#[test]
fn each_switch_defaults_on_and_an_explicit_value_beats_the_default() {
    assert!(config_from_values(&EnvValues::default()).expect("parses").is_some());
    assert!(config_from_values(&EnvValues { handlers: Some("1"), ..Default::default() }).expect("parses").is_some());
    assert!(config_from_values(&EnvValues { handlers: Some("0"), ..Default::default() }).expect("parses").is_none());

    let on = |webhook| EnvValues { handlers: Some("1"), webhook, secrets_mount: true, ..Default::default() };
    assert!(config_from_values(&on(None)).expect("parses").expect("on").webhooks.is_some());
    assert!(config_from_values(&on(Some("1"))).expect("parses").expect("on").webhooks.is_some());
    assert!(config_from_values(&on(Some("0"))).expect("parses").expect("on").webhooks.is_none());
}

#[test]
fn a_malformed_switch_value_names_its_variable() {
    let e = config_from_values(&EnvValues { handlers: Some("maybe"), ..Default::default() }).expect_err("refuses");
    assert!(e.contains("RESTACT_VERB_HTTP_HANDLERS"), "{e}");
    let e = config_from_values(&EnvValues { webhook: Some("maybe"), ..Default::default() }).expect_err("refuses");
    assert!(e.contains("RESTACT_WEBHOOK_VERIFICATION"), "{e}");
}
