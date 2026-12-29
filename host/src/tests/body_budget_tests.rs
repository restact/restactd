//! The per-node byte budget for buffered request bodies: accounting and the env parser.
//!
//! Written against the seam `body_budget::{BodyBudget, Charge, parse, DEFAULT_BYTES}`. `new` takes
//! any cap (no floor), so these cells use KiB-sized budgets; the floor lives in `parse`.
//!
//! The anonymous share (ADR-0170) adds `BodyBudget::with_anonymous_share`, `charge_for`,
//! `Charge::try_take` (which names the limit that refused), `anonymous_used` and
//! `parse_anonymous_share`; the cells for them are at the end.
use crate::body_budget::{self, BodyBudget, Refusal};
use std::sync::Arc;

const VAR: &str = "RESTACT_MAX_INFLIGHT_BODY_BYTES";
const SHARE_VAR: &str = "RESTACT_MAX_INFLIGHT_BODY_BYTES_ANONYMOUS";

fn charges_fill_to_exactly_the_cap_and_the_next_byte_is_refused() {
    let b = Arc::new(BodyBudget::new(1000));
    let c = b.charge();
    assert!(c.try_add(600));
    assert!(c.try_add(400), "the last byte up to the cap fits");
    assert_eq!(b.used(), 1000);
    assert!(!c.try_add(1), "one byte over the cap is refused");
    assert_eq!(b.used(), 1000, "a refused charge leaves the counter unchanged");
    assert_eq!(c.held(), 1000);
    assert_eq!(b.cap(), 1000);
}

fn a_refused_charge_is_all_or_nothing() {
    let b = Arc::new(BodyBudget::new(100));
    let c = b.charge();
    assert!(c.try_add(90));
    assert!(!c.try_add(11), "a frame that does not fit is not partly charged");
    assert_eq!(b.used(), 90);
    assert_eq!(c.held(), 90);
    assert!(c.try_add(10), "a smaller frame still fits after a refusal");
    assert_eq!(b.used(), 100);
}

fn a_zero_byte_charge_never_fails_even_when_full() {
    let b = Arc::new(BodyBudget::new(10));
    let c = b.charge();
    assert!(c.try_add(10));
    assert!(c.try_add(0));
    assert_eq!(b.used(), 10);
}

fn an_overflowing_charge_is_refused_not_wrapped() {
    let b = Arc::new(BodyBudget::new(usize::MAX));
    let c = b.charge();
    assert!(c.try_add(usize::MAX - 5));
    assert!(!c.try_add(10), "used + n overflowing usize is a refusal");
    assert_eq!(b.used(), usize::MAX - 5);
}

fn dropping_the_last_handle_returns_exactly_what_was_charged() {
    let b = Arc::new(BodyBudget::new(1000));
    let c = b.charge();
    assert!(c.try_add(300));
    let other = b.charge();
    assert!(other.try_add(200));
    assert_eq!(b.used(), 500);
    drop(c);
    assert_eq!(b.used(), 200, "only the dropped charge is returned");
    drop(other);
    assert_eq!(b.used(), 0, "no leak");
}

fn a_shared_charge_is_returned_once_when_the_last_holder_drops() {
    let b = Arc::new(BodyBudget::new(1000));
    let c = b.charge();
    assert!(c.try_add(400));
    let second = c.clone();
    drop(c);
    assert_eq!(b.used(), 400, "an async continuation still holds the charge");
    drop(second);
    assert_eq!(b.used(), 0, "returned exactly once, not twice");
}

fn a_dropped_charge_frees_room_for_a_new_one() {
    let b = Arc::new(BodyBudget::new(100));
    let c = b.charge();
    assert!(c.try_add(100));
    let d = b.charge();
    assert!(!d.try_add(1));
    drop(c);
    assert!(d.try_add(100));
}

fn concurrent_charges_never_exceed_the_cap_and_end_at_zero() {
    let b = Arc::new(BodyBudget::new(10_000));
    let handles: Vec<_> = (0..16u64)
        .map(|t| {
            let b = b.clone();
            std::thread::spawn(move || {
                let mut x = 0x9E37_79B9_7F4A_7C15u64 ^ (t + 1).wrapping_mul(0xBF58_476D_1CE4_E5B9);
                for _ in 0..2_000 {
                    x ^= x << 13;
                    x ^= x >> 7;
                    x ^= x << 17;
                    let c = b.charge();
                    let _ = c.try_add((x % 700) as usize);
                    let _ = c.try_add((x % 311) as usize);
                    assert!(b.used() <= b.cap(), "used {} over cap {}", b.used(), b.cap());
                }
            })
        })
        .collect();
    for h in handles {
        h.join().expect("worker");
    }
    assert_eq!(b.used(), 0);
}

fn parse(raw: Option<&str>) -> Result<Option<usize>, String> {
    body_budget::parse(raw)
}

fn parse_unset_is_the_default() {
    assert_eq!(body_budget::DEFAULT_BYTES, 268_435_456);
    assert_eq!(parse(None), Ok(Some(268_435_456)));
}

fn parse_off_and_zero_switch_the_budget_off() {
    for raw in ["off", " off ", "0", "000", " 0 "] {
        assert_eq!(parse(Some(raw)), Ok(None), "{raw:?}");
    }
}

fn parse_accepts_the_floor_and_above() {
    assert_eq!(parse(Some("12582912")), Ok(Some(12_582_912)));
    assert_eq!(parse(Some("268435456")), Ok(Some(268_435_456)));
    assert_eq!(parse(Some(" 20000000 ")), Ok(Some(20_000_000)));
}

fn parse_refuses_below_the_floor_naming_the_floor() {
    let e = parse(Some("12582911")).expect_err("one byte below the floor");
    assert!(e.contains(VAR), "{e}");
    assert!(e.contains("12582911") && e.contains("12582912"), "{e}");
    assert!(e.ends_with("refusing to start"), "{e}");
    assert!(parse(Some("1")).is_err());
}

fn parse_refuses_every_malformed_value() {
    for raw in ["", " ", "-1", "+1", "1e9", "256MiB", "12MiB", "0x100", "1.5", "OFF", "none", "18446744073709551616"] {
        let e = parse(Some(raw)).expect_err(raw);
        assert!(e.contains(VAR), "{raw:?}: {e}");
        assert!(e.ends_with("refusing to start"), "{raw:?}: {e}");
    }
}

fn parse_echoes_a_control_character_escaped() {
    let e = parse(Some("12\u{1b}[31m")).expect_err("control character");
    assert!(!e.contains('\u{1b}'), "the raw escape byte must not reach the log: {e:?}");
    let e = parse(Some("1\n2")).expect_err("newline");
    assert!(!e.contains('\n'), "a newline would forge a log line: {e:?}");
}

fn the_request_body_ceiling_is_the_module_cap_plus_two_mib() {
    assert_eq!(crate::MAX_REQUEST_BODY_BYTES, 12_582_912);
    assert_eq!(crate::MAX_REQUEST_BODY_BYTES, crate::MAX_MODULE_BYTES + 2 * 1024 * 1024);
}

// ---- the anonymous share (ADR-0170) ---------------------------------------------------

const KIB: usize = 1024;

/// The share's parse for a budget of `budget` bytes.
fn share(raw: Option<&str>, budget: usize) -> Result<Option<usize>, String> {
    body_budget::parse_anonymous_share(raw, Some(budget))
}

fn u1_the_share_defaults_to_half_the_budget_clamped_to_the_floor() {
    for (budget, want) in
        [(268_435_456, 134_217_728), (30_000_000, 15_000_000), (20_971_520, 12_582_912), (12_582_912, 12_582_912)]
    {
        assert_eq!(share(None, budget), Ok(Some(want)), "budget {budget}");
    }
}

fn u2_the_share_is_off_for_off_or_zeros_and_otherwise_a_whole_number() {
    for raw in ["off", "0", "000", " 0 "] {
        assert_eq!(share(Some(raw), 268_435_456), Ok(None), "{raw:?}");
    }
    assert_eq!(share(Some(" 13000000 "), 268_435_456), Ok(Some(13_000_000)));
}

fn u3_a_malformed_or_under_floor_share_refuses_naming_the_variable() {
    let bad =
        ["", " ", "-1", "+5", "1e9", "128MiB", "0x10", "OFF", "12582911", "99999999999999999999999", "12\u{1b}[31m"];
    for raw in bad {
        let e = share(Some(raw), 268_435_456).expect_err(raw);
        assert!(e.contains(SHARE_VAR), "{raw:?}: {e}");
        assert!(e.ends_with("refusing to start"), "{raw:?}: {e}");
        assert!(!e.contains('\u{1b}'), "the raw escape byte must not reach the log: {e:?}");
    }
    let e = share(Some("12582911"), 268_435_456).expect_err("one byte below the floor");
    assert!(e.contains("12582911") && e.contains("12582912"), "{e}");
    let e = share(Some("1\n2"), 268_435_456).expect_err("newline");
    assert!(!e.contains('\n'), "a newline would forge a log line: {e:?}");
}

fn with_share(cap: usize, share: usize) -> Arc<BodyBudget> {
    Arc::new(BodyBudget::with_anonymous_share(cap, Some(share)))
}

fn u4_an_anonymous_charge_stops_at_the_share_while_a_subject_still_has_the_node() {
    let b = with_share(64 * KIB, 24 * KIB);
    let anon = b.charge_for(None);
    assert!(anon.try_take(24 * KIB).is_ok(), "the share's last byte fits");
    assert!(matches!(anon.try_take(1), Err(Refusal::Share)), "the next byte is over the share, not the node");
    assert_eq!(b.used(), 24 * KIB, "a refused take leaves the node counter unchanged");
    assert_eq!(b.anonymous_used(), 24 * KIB);
    let alice = b.charge_for(Some("alice"));
    assert!(alice.try_take(40 * KIB).is_ok(), "a charge with a subject is bounded by the node only");
    assert_eq!(b.used(), 64 * KIB);
    assert_eq!(b.anonymous_used(), 24 * KIB, "a subject's bytes never count against the share");
}

fn u5_a_node_refusal_gives_the_shares_bytes_back() {
    let b = with_share(64 * KIB, 24 * KIB);
    let alice = b.charge_for(Some("alice"));
    assert!(alice.try_take(60 * KIB).is_ok());
    let anon = b.charge_for(None);
    assert!(matches!(anon.try_take(8 * KIB), Err(Refusal::Node)), "the share had room, the node did not");
    assert_eq!(b.anonymous_used(), 0, "the share must not keep bytes the node refused");
    assert_eq!(b.used(), 60 * KIB);
    assert!(anon.try_take(4 * KIB).is_ok(), "what fits still fits afterwards");
}

fn u6_the_two_limits_hold_under_contention_and_both_return_to_zero() {
    let (cap, share) = (4 * KIB, 2 * KIB);
    let b = with_share(cap, share);
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let over = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let sampler = {
        let (b, stop, over) = (b.clone(), stop.clone(), over.clone());
        std::thread::spawn(move || {
            while !stop.load(std::sync::atomic::Ordering::SeqCst) {
                if b.used() > cap || b.anonymous_used() > share {
                    over.store(true, std::sync::atomic::Ordering::SeqCst);
                }
            }
        })
    };
    let workers: Vec<_> = (0..16usize)
        .map(|t| {
            let b = b.clone();
            std::thread::spawn(move || {
                let mut held = Vec::new();
                for i in 0..1000 {
                    let c = if t % 2 == 0 { b.charge_for(None) } else { b.charge_for(Some("alice")) };
                    if c.try_take(97).is_ok() {
                        held.push(c);
                    }
                    // Keep a few charges alive at once so the limits are reached, then return them.
                    if i % 7 == 0 {
                        held.clear();
                    }
                }
            })
        })
        .collect();
    for w in workers {
        w.join().expect("worker");
    }
    stop.store(true, std::sync::atomic::Ordering::SeqCst);
    sampler.join().expect("sampler");
    assert!(!over.load(std::sync::atomic::Ordering::SeqCst), "a limit was seen above its cap");
    assert_eq!((b.used(), b.anonymous_used()), (0, 0), "every byte is returned");
}

fn u7_a_charge_with_a_subject_ignores_the_share() {
    let b = with_share(64 * KIB, 24 * KIB);
    let alice = b.charge_for(Some("alice"));
    assert!(alice.try_take(60 * KIB).is_ok());
    assert_eq!(b.anonymous_used(), 0);
}

#[test]
fn body_budget_charge_drop_and_concurrency_cases() {
    crate::tests::test_support::run_cases!(
        charges_fill_to_exactly_the_cap_and_the_next_byte_is_refused,
        a_refused_charge_is_all_or_nothing,
        a_zero_byte_charge_never_fails_even_when_full,
        an_overflowing_charge_is_refused_not_wrapped,
        dropping_the_last_handle_returns_exactly_what_was_charged,
        a_shared_charge_is_returned_once_when_the_last_holder_drops,
        a_dropped_charge_frees_room_for_a_new_one,
        concurrent_charges_never_exceed_the_cap_and_end_at_zero,
    );
}

#[test]
fn body_budget_env_parsing_and_ceiling_cases() {
    crate::tests::test_support::run_cases!(
        parse_unset_is_the_default,
        parse_off_and_zero_switch_the_budget_off,
        parse_accepts_the_floor_and_above,
        parse_refuses_below_the_floor_naming_the_floor,
        parse_refuses_every_malformed_value,
        parse_echoes_a_control_character_escaped,
        the_request_body_ceiling_is_the_module_cap_plus_two_mib,
    );
}

#[test]
fn body_budget_anonymous_share_cases() {
    crate::tests::test_support::run_cases!(
        u1_the_share_defaults_to_half_the_budget_clamped_to_the_floor,
        u2_the_share_is_off_for_off_or_zeros_and_otherwise_a_whole_number,
        u3_a_malformed_or_under_floor_share_refuses_naming_the_variable,
        u4_an_anonymous_charge_stops_at_the_share_while_a_subject_still_has_the_node,
        u5_a_node_refusal_gives_the_shares_bytes_back,
        u6_the_two_limits_hold_under_contention_and_both_return_to_zero,
        u7_a_charge_with_a_subject_ignores_the_share,
    );
}
