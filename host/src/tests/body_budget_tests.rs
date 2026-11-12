//! The per-node byte budget for buffered request bodies: accounting and the env parser.
//!
//! Written against the seam `body_budget::{BodyBudget, Charge, parse, DEFAULT_BYTES}`. `new` takes
//! any cap (no floor), so these cells use KiB-sized budgets; the floor lives in `parse`.
use crate::body_budget::{self, BodyBudget};
use std::sync::Arc;

const VAR: &str = "RESTACT_MAX_INFLIGHT_BODY_BYTES";

#[test]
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

#[test]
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

#[test]
fn a_zero_byte_charge_never_fails_even_when_full() {
    let b = Arc::new(BodyBudget::new(10));
    let c = b.charge();
    assert!(c.try_add(10));
    assert!(c.try_add(0));
    assert_eq!(b.used(), 10);
}

#[test]
fn an_overflowing_charge_is_refused_not_wrapped() {
    let b = Arc::new(BodyBudget::new(usize::MAX));
    let c = b.charge();
    assert!(c.try_add(usize::MAX - 5));
    assert!(!c.try_add(10), "used + n overflowing usize is a refusal");
    assert_eq!(b.used(), usize::MAX - 5);
}

#[test]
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

#[test]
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

#[test]
fn a_dropped_charge_frees_room_for_a_new_one() {
    let b = Arc::new(BodyBudget::new(100));
    let c = b.charge();
    assert!(c.try_add(100));
    let d = b.charge();
    assert!(!d.try_add(1));
    drop(c);
    assert!(d.try_add(100));
}

#[test]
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

#[test]
fn parse_unset_is_the_default() {
    assert_eq!(body_budget::DEFAULT_BYTES, 268_435_456);
    assert_eq!(parse(None), Ok(Some(268_435_456)));
}

#[test]
fn parse_off_and_zero_switch_the_budget_off() {
    for raw in ["off", " off ", "0", "000", " 0 "] {
        assert_eq!(parse(Some(raw)), Ok(None), "{raw:?}");
    }
}

#[test]
fn parse_accepts_the_floor_and_above() {
    assert_eq!(parse(Some("12582912")), Ok(Some(12_582_912)));
    assert_eq!(parse(Some("268435456")), Ok(Some(268_435_456)));
    assert_eq!(parse(Some(" 20000000 ")), Ok(Some(20_000_000)));
}

#[test]
fn parse_refuses_below_the_floor_naming_the_floor() {
    let e = parse(Some("12582911")).expect_err("one byte below the floor");
    assert!(e.contains(VAR), "{e}");
    assert!(e.contains("12582911") && e.contains("12582912"), "{e}");
    assert!(e.ends_with("refusing to start"), "{e}");
    assert!(parse(Some("1")).is_err());
}

#[test]
fn parse_refuses_every_malformed_value() {
    for raw in ["", " ", "-1", "+1", "1e9", "256MiB", "12MiB", "0x100", "1.5", "OFF", "none", "18446744073709551616"] {
        let e = parse(Some(raw)).expect_err(raw);
        assert!(e.contains(VAR), "{raw:?}: {e}");
        assert!(e.ends_with("refusing to start"), "{raw:?}: {e}");
    }
}

#[test]
fn parse_echoes_a_control_character_escaped() {
    let e = parse(Some("12\u{1b}[31m")).expect_err("control character");
    assert!(!e.contains('\u{1b}'), "the raw escape byte must not reach the log: {e:?}");
    let e = parse(Some("1\n2")).expect_err("newline");
    assert!(!e.contains('\n'), "a newline would forge a log line: {e:?}");
}

#[test]
fn the_request_body_ceiling_is_the_module_cap_plus_two_mib() {
    assert_eq!(crate::MAX_REQUEST_BODY_BYTES, 12_582_912);
    assert_eq!(crate::MAX_REQUEST_BODY_BYTES, crate::MAX_MODULE_BYTES + 2 * 1024 * 1024);
}
