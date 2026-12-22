//! restact#1235: the WASI allocation caps and the table-element cap are settings, parsed once at boot.
//!
//! `WasiLimits` parsing: the defaults, each setting's accepted range and the refusal text, with a
//! lookup closure standing in for the environment so no test touches the process environment. The
//! worker's stricter parse (every variable required) is covered here too.
//! A refusal message names the variable; a ranged one also states the upper bound.
use crate::wasi_limits::WasiLimits;
use std::collections::HashMap;
use std::ffi::{OsStr, OsString};

fn parse(pairs: &[(&str, &str)]) -> Result<WasiLimits, String> {
    let m: HashMap<String, OsString> = pairs.iter().map(|(k, v)| ((*k).to_string(), OsString::from(v))).collect();
    WasiLimits::from_lookup(|k| m.get(k).cloned())
}

fn parse_os(var: &str, v: &OsStr) -> Result<WasiLimits, String> {
    let v = v.to_os_string();
    WasiLimits::from_lookup(|k| (k == var).then(|| v.clone()))
}

const RANDOM: &str = "RESTACT_WASI_MAX_RANDOM_BYTES";
const HANDLES: &str = "RESTACT_WASI_MAX_HANDLES";
const POLL: &str = "RESTACT_WASI_MAX_POLL_LIST";
const STREAM: &str = "RESTACT_WASI_MAX_STREAM_WRITE_BYTES";
const BLOCKING: &str = "RESTACT_WASI_MAX_BLOCKING_WRITE_BYTES";
const TABLE: &str = "RESTACT_WASM_MAX_TABLE_ELEMENTS";

/// Text that is never a plain positive decimal integer. Whitespace is refused like
/// `RESTACT_MAX_ROUTE_BYTES` does.
const MALFORMED: [&str; 11] =
    ["", "abc", "-1", "+5", " 5", "5 ", "1.5", "1e4", "10k", "0x10", "99999999999999999999999999"];

fn assert_refused(var: &str, v: &str, bound: Option<&str>) {
    let e = parse(&[(var, v)]).expect_err(&format!("{var}={v:?} must be refused"));
    assert!(e.contains(var), "{var}={v:?}: the message must name the variable: {e}");
    if let Some(b) = bound {
        assert!(e.contains(b), "{var}={v:?}: the message must state the accepted range ({b}): {e}");
    }
}

#[test]
fn unset_gives_todays_values() {
    let d = parse(&[]).unwrap();
    assert_eq!(d.random_bytes, 65_536);
    assert_eq!(d.handles, 10_000);
    assert_eq!(d.poll_list, 10_000);
    assert_eq!(d.stream_write_bytes, 65_536);
    assert_eq!(d.blocking_write_bytes, 4096);
    assert_eq!(d.table_elements, 100_000);
    let def = WasiLimits::default();
    assert_eq!((def.random_bytes, def.handles, def.poll_list), (d.random_bytes, d.handles, d.poll_list));
    assert_eq!(
        (def.stream_write_bytes, def.blocking_write_bytes, def.table_elements),
        (d.stream_write_bytes, d.blocking_write_bytes, d.table_elements)
    );
}

#[test]
fn each_setting_sets_only_its_own_field() {
    let l = parse(&[(RANDOM, "256"), (HANDLES, "22"), (POLL, "33"), (STREAM, "44"), (BLOCKING, "55"), (TABLE, "66")])
        .unwrap();
    assert_eq!((l.random_bytes, l.handles, l.poll_list), (256, 22, 33));
    assert_eq!((l.stream_write_bytes, l.blocking_write_bytes, l.table_elements), (44, 55, 66));
    // The poll list is its own setting: lowering the handle cap leaves it at the default, and back.
    let l = parse(&[(HANDLES, "50")]).unwrap();
    assert_eq!((l.handles, l.poll_list), (50, 10_000));
    let l = parse(&[(POLL, "50")]).unwrap();
    assert_eq!((l.handles, l.poll_list), (10_000, 50));
}

#[test]
fn random_bytes_accepts_256_and_up() {
    assert_eq!(parse(&[(RANDOM, "256")]).unwrap().random_bytes, 256);
    assert_eq!(parse(&[(RANDOM, "1048576")]).unwrap().random_bytes, 1_048_576);
    assert_refused(RANDOM, "0", None);
}

/// The JS runner draws a runtime's hash key in one request (56 bytes) and wasmtime traps a request over the cap,
/// so a cap below 56 would trap every JS call. The floor is 256, getentropy's chunk size, kept as margin.
#[test]
fn random_bytes_below_256_is_refused_naming_the_floor() {
    for v in ["255", "56", "55", "8", "1"] {
        assert_refused(RANDOM, v, Some("256"));
    }
}

#[test]
fn handles_accepts_two_and_up() {
    assert_eq!(parse(&[(HANDLES, "2")]).unwrap().handles, 2);
    assert_eq!(parse(&[(HANDLES, "500000")]).unwrap().handles, 500_000);
    assert_refused(HANDLES, "1", None);
    assert_refused(HANDLES, "0", None);
}

#[test]
fn poll_list_accepts_one_and_up() {
    assert_eq!(parse(&[(POLL, "1")]).unwrap().poll_list, 1);
    assert_eq!(parse(&[(POLL, "500000")]).unwrap().poll_list, 500_000);
    assert_refused(POLL, "0", None);
}

#[test]
fn stream_write_bytes_is_bounded_by_the_permit() {
    assert_eq!(parse(&[(STREAM, "1")]).unwrap().stream_write_bytes, 1);
    assert_eq!(parse(&[(STREAM, "65536")]).unwrap().stream_write_bytes, 65_536);
    assert_refused(STREAM, "0", Some("65536"));
    assert_refused(STREAM, "65537", Some("65536"));
}

#[test]
fn blocking_write_bytes_is_bounded_by_the_wasi_maximum() {
    assert_eq!(parse(&[(BLOCKING, "1")]).unwrap().blocking_write_bytes, 1);
    assert_eq!(parse(&[(BLOCKING, "4096")]).unwrap().blocking_write_bytes, 4096);
    assert_refused(BLOCKING, "0", Some("4096"));
    assert_refused(BLOCKING, "4097", Some("4096"));
}

#[test]
fn table_elements_accepts_one_and_up() {
    assert_eq!(parse(&[(TABLE, "1")]).unwrap().table_elements, 1);
    assert_eq!(parse(&[(TABLE, "1000000")]).unwrap().table_elements, 1_000_000);
    assert_refused(TABLE, "0", None);
}

#[test]
fn malformed_values_are_refused_naming_the_variable() {
    for var in [RANDOM, HANDLES, POLL, STREAM, BLOCKING, TABLE] {
        for bad in MALFORMED {
            assert_refused(var, bad, None);
        }
    }
}

#[cfg(unix)]
#[test]
fn a_non_utf8_value_is_refused_naming_the_variable() {
    use std::os::unix::ffi::OsStrExt;
    for var in [RANDOM, HANDLES, POLL, STREAM, BLOCKING, TABLE] {
        let e = parse_os(var, OsStr::from_bytes(&[0xff, 0xfe])).expect_err(var);
        assert!(e.contains(var), "{var}: {e}");
    }
}

#[test]
fn one_bad_setting_refuses_even_when_the_others_are_valid() {
    let e = parse(&[(RANDOM, "256"), (POLL, "7"), (HANDLES, "1")]).expect_err("handles=1 is below the floor");
    assert!(e.contains(HANDLES), "{e}");
}

#[test]
fn a_worker_refuses_when_any_variable_is_missing() {
    let all: Vec<(&str, String)> = WasiLimits::default().as_env().into_iter().collect();
    let ok = |skip: Option<&str>| {
        let m: HashMap<String, OsString> =
            all.iter().filter(|(k, _)| Some(*k) != skip).map(|(k, v)| ((*k).to_string(), OsString::from(v))).collect();
        WasiLimits::for_worker_lookup(|k| m.get(k).cloned())
    };
    assert_eq!(ok(None).unwrap(), WasiLimits::default());
    for var in [RANDOM, HANDLES, POLL, STREAM, BLOCKING, TABLE] {
        let e = ok(Some(var)).expect_err(var);
        assert!(e.contains(var), "{var}: {e}");
    }
}
