//! The charge rule and the bound's variable.
use super::component_charge::{
    charge, default_bound, exceeds_ceiling, floor, resolve, Census, CEILING, CENSUS_VERSION, CHARGE_GRANULE,
    C_DATA_SEGMENT, C_EXPORT, C_FUNCTION, C_GLOBAL, C_MEMORY_OR_TABLE, C_TYPE, C_VALTYPE, MAX_ARTIFACT_BYTES, VARIABLE,
};

const MIB: u64 = 1024 * 1024;
const FIELDS: usize = 7;
const COEFFICIENTS: [u64; FIELDS] =
    [C_FUNCTION, C_EXPORT, C_GLOBAL, C_TYPE, C_VALTYPE, C_DATA_SEGMENT, C_MEMORY_OR_TABLE];

fn env(v: Option<&'static str>) -> impl Fn(&str) -> Option<String> {
    move |k| (k == VARIABLE).then(|| v.map(str::to_string)).flatten()
}

/// A census with `n` items of the field at `field` (the order of `COEFFICIENTS`).
fn only(field: usize, n: u64) -> Census {
    let mut c = Census::default();
    match field {
        0 => c.functions = n,
        1 => c.exports = n,
        2 => c.globals = n,
        3 => c.types = n,
        4 => c.valtypes = n,
        5 => c.data_segments = n,
        6 => c.memories_and_tables = n,
        _ => unreachable!("seven fields"),
    }
    c
}

#[test]
fn with_an_empty_census_the_charge_is_64_kib_plus_twice_the_image_rounded_up() {
    let e = Census::default();
    assert_eq!(charge(0, &e), CHARGE_GRANULE, "an image of 0 is the base alone");
    assert_eq!(charge(1, &e), 2 * CHARGE_GRANULE);
    assert_eq!(charge(32_768, &e), 2 * CHARGE_GRANULE);
    assert_eq!(charge(32_769, &e), 3 * CHARGE_GRANULE);
    assert_eq!(charge(3 * MIB, &e), 6 * MIB + CHARGE_GRANULE);
}

#[test]
fn charge_never_decreases_and_is_always_a_granule_multiple() {
    for field in 0..FIELDS {
        let mut last = 0;
        for n in (0..300_000u64).step_by(4_999) {
            let c = charge(1_000_000, &only(field, n));
            assert_eq!(c % CHARGE_GRANULE, 0, "field {field} n {n}");
            assert!(c >= last, "field {field}: raising the count to {n} lowered the charge");
            last = c;
        }
    }
    let mut last = 0;
    for len in (0..4 * CHARGE_GRANULE).step_by(997) {
        let c = charge(len, &Census::default());
        assert_eq!(c % CHARGE_GRANULE, 0, "image {len}");
        assert!(c >= last, "image {len}");
        last = c;
    }
}

#[test]
fn the_largest_image_the_ceiling_accepts_is_charged_exactly_the_ceiling() {
    let e = Census::default();
    assert_eq!(charge(67_076_096, &e), 134_217_728);
    assert_eq!(charge(67_076_096, &e), CEILING);
    assert!(!exceeds_ceiling(67_076_096, &e));
    assert!(exceeds_ceiling(67_076_097, &e), "one byte more of image");
    for field in 0..FIELDS {
        assert!(exceeds_ceiling(67_076_096, &only(field, 1)), "one more item of field {field}");
    }
}

#[test]
fn each_census_term_adds_its_coefficient() {
    // 65,536 items make every sum a multiple of 64 KiB, so rounding adds nothing.
    let n = 65_536;
    let base = charge(0, &Census::default());
    for (field, coefficient) in COEFFICIENTS.iter().enumerate() {
        assert_eq!(charge(0, &only(field, n)) - base, n * coefficient, "field {field}");
    }
    let mut all = Census::default();
    for f in 0..FIELDS {
        let one = only(f, n);
        all.functions += one.functions;
        all.exports += one.exports;
        all.globals += one.globals;
        all.types += one.types;
        all.valtypes += one.valtypes;
        all.data_segments += one.data_segments;
        all.memories_and_tables += one.memories_and_tables;
    }
    assert_eq!(charge(0, &all) - base, n * COEFFICIENTS.iter().sum::<u64>(), "the terms add");
}

#[test]
fn census_round_trips() {
    let c = Census {
        functions: 1,
        exports: 2,
        globals: 3,
        types: 4,
        valtypes: 5,
        data_segments: 6,
        memories_and_tables: 7,
    };
    let bytes = c.encode();
    assert_eq!(bytes[0], CENSUS_VERSION, "the version byte comes first");
    assert!(bytes.len() <= 1024);
    assert_eq!(Census::decode(&bytes), Ok(c));
    let big = Census { functions: u64::MAX, exports: u64::MAX, ..Census::default() };
    assert_eq!(Census::decode(&big.encode()), Ok(big));
    assert_eq!(Census::decode(&Census::default().encode()), Ok(Census::default()));

    let mut wrong = bytes.clone();
    wrong[0] = wrong[0].wrapping_add(1);
    assert!(Census::decode(&wrong).is_err(), "a wrong version byte");
    assert!(Census::decode(&bytes[..bytes.len() - 1]).is_err(), "a short buffer");
    assert!(Census::decode(&[]).is_err(), "an empty buffer");
    let mut long = bytes.clone();
    long.resize(1025, 0);
    assert!(Census::decode(&long).is_err(), "more than 1 KiB");
}

#[test]
fn coefficients_are_pinned_to_the_census_version() {
    // A change to the table needs a version bump, and the other way round: edit both and this together.
    assert_eq!(
        (CENSUS_VERSION, COEFFICIENTS),
        (1, [64, 320, 128, 1120, 96, 32, 320]),
        "the coefficient table and the census version move together"
    );
}

#[test]
fn the_ceiling_is_twice_the_artifact_cap_and_equals_the_floor() {
    assert_eq!(CEILING, 2 * MAX_ARTIFACT_BYTES);
    assert_eq!(CEILING, 128 * MIB);
    assert_eq!(floor(), CEILING);
    assert_eq!(default_bound(), 4 * CEILING);
}

#[test]
fn floor_and_default_are_128_and_512_mib() {
    assert_eq!(floor(), 128 * MIB, "a different ceiling moves the approved floor and goes to a maintainer");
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
    assert_eq!(resolve(env(Some("17179869184"))), Ok(16 * 1024 * MIB), "there is no ceiling on the bound");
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

#[test]
fn the_empty_string_is_refused_naming_the_variable() {
    let e = resolve(env(Some(""))).expect_err("empty");
    assert!(e.contains(VARIABLE), "{e}");
}
