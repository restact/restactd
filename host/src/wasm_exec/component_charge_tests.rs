//! The charge rule and the bound's variable.
use super::component_charge::{charge, default_bound, floor, resolve, CHARGE_GRANULE, MAX_ARTIFACT_BYTES, VARIABLE};

const MIB: u64 = 1024 * 1024;

fn env(v: Option<&'static str>) -> impl Fn(&str) -> Option<String> {
    move |k| (k == VARIABLE).then(|| v.map(str::to_string)).flatten()
}

#[test]
fn charge_is_twice_the_image_rounded_up_to_64_kib() {
    assert_eq!(charge(0), CHARGE_GRANULE, "a zero-length image is one granule");
    assert_eq!(charge(1), CHARGE_GRANULE);
    assert_eq!(charge(32 * 1024), CHARGE_GRANULE, "twice 32 KiB is exactly one granule");
    assert_eq!(charge(32 * 1024 + 1), 2 * CHARGE_GRANULE);
    assert_eq!(charge(CHARGE_GRANULE), 2 * CHARGE_GRANULE);
    assert_eq!(charge(CHARGE_GRANULE + 1), 3 * CHARGE_GRANULE);
    assert_eq!(charge(350_000), 11 * CHARGE_GRANULE, "700,000 bytes rounds up to 11 granules");
    assert_eq!(charge(3 * MIB), 6 * MIB);
}

#[test]
fn charge_never_decreases_and_is_always_a_granule_multiple() {
    let mut last = 0;
    for len in (0..4 * CHARGE_GRANULE).step_by(997) {
        let c = charge(len);
        assert_eq!(c % CHARGE_GRANULE, 0, "len {len}");
        assert!(c >= 2 * len && c < 2 * len + CHARGE_GRANULE.max(1) + 1, "len {len} charged {c}");
        assert!(c >= last, "len {len}");
        last = c;
    }
}

#[test]
fn the_largest_image_under_the_cap_is_charged_exactly_the_floor() {
    assert_eq!(charge(MAX_ARTIFACT_BYTES), floor());
    assert!(charge(MAX_ARTIFACT_BYTES - 1) <= floor());
    assert!(charge(MAX_ARTIFACT_BYTES + 1) > floor(), "an image over the cap is charged over the floor");
}

#[test]
fn floor_and_default_are_128_and_512_mib() {
    assert_eq!(floor(), 128 * MIB, "a different multiplier moves the approved floor and goes to a maintainer");
    assert_eq!(default_bound(), 512 * MIB);
    assert_eq!(default_bound(), 4 * floor());
}

#[test]
fn unset_gives_the_default() {
    assert_eq!(resolve(env(None)), Ok(512 * MIB));
    assert_eq!(resolve(env(None)), Ok(default_bound()));
}

#[test]
fn a_whole_number_at_or_above_the_floor_is_taken() {
    assert_eq!(resolve(env(Some("134217728"))), Ok(128 * MIB));
    assert_eq!(resolve(env(Some("134217729"))), Ok(128 * MIB + 1));
    assert_eq!(resolve(env(Some("17179869184"))), Ok(16 * 1024 * MIB), "there is no ceiling");
}

#[test]
fn a_value_below_the_floor_is_refused_naming_the_variable_and_the_floor() {
    for v in ["134217727", "1", "65536"] {
        let e = resolve(env(Some(v))).expect_err(v);
        assert!(e.contains(VARIABLE), "{v}: {e}");
        assert!(e.contains(&floor().to_string()) || e.contains("128 MiB"), "{v} names the floor: {e}");
    }
}

#[test]
fn zero_off_negative_fraction_and_text_are_each_refused_naming_the_variable() {
    for v in ["0", "off", "OFF", "-1", "-134217728", "1.5", "134217728.0", "abc", "512MiB", "1e9", "99999999999999999999999"] {
        let e = resolve(env(Some(v))).expect_err(v);
        assert!(e.contains(VARIABLE), "{v}: {e}");
    }
}
