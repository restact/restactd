//! The shared pre-check both clients run before sending a request whose target carries user data:
//! hyper refuses a target over 65,534 bytes with a bare 414, so the client refuses first, names the
//! limit and the largest contributing field.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use restact::cmdargs::{check_request_target, with_query, MAX_REQUEST_TARGET};

fn target_of_len(n: usize) -> String {
    let head = "/v1/modules?verb=a&input_schema=";
    format!("{head}{}", "x".repeat(n - head.len()))
}

#[test]
fn the_limit_is_hypers_65534() {
    assert_eq!(MAX_REQUEST_TARGET, 65_534);
}

#[test]
fn a_target_of_exactly_the_limit_is_allowed() {
    check_request_target(&target_of_len(65_534)).unwrap();
}

#[test]
fn a_target_one_byte_over_is_refused_naming_the_limit_and_the_field() {
    let err = check_request_target(&target_of_len(65_535)).unwrap_err().to_string();
    assert!(err.contains("65534") || err.contains("65,534"), "names the limit: {err}");
    assert!(err.contains("input_schema"), "names the field: {err}");
}

#[test]
fn the_largest_field_is_named_not_the_first_or_last() {
    let q = format!(
        "/v1/modules?verb=a&description={}&input_schema={}&requires=b",
        "d".repeat(1000),
        "s".repeat(70_000)
    );
    let err = check_request_target(&q).unwrap_err().to_string();
    assert!(err.contains("input_schema"), "{err}");
    assert!(!err.contains("description"), "{err}");
}

#[test]
fn a_short_target_and_one_without_a_query_pass() {
    check_request_target("/v1/modules?verb=a").unwrap();
    check_request_target("/v1/demo:shout/code").unwrap();
}

/// The length counted is the percent-encoded one: 30,000 `{` is 30 KB raw and 90 KB on the wire.
#[test]
fn the_encoded_length_is_what_counts_not_the_raw_length() {
    let raw = "{".repeat(30_000);
    assert!(raw.len() < MAX_REQUEST_TARGET);
    let target = with_query(
        "/v1/modules",
        &[("verb".into(), "a".into()), ("input_schema".into(), raw)],
    );
    assert!(target.len() > MAX_REQUEST_TARGET);
    let err = check_request_target(&target).unwrap_err().to_string();
    assert!(err.contains("input_schema"), "{err}");
}

#[test]
fn braces_that_encode_to_exactly_the_limit_are_allowed() {
    let base = with_query("/v1/modules", &[("verb".into(), "a".into()), ("input_schema".into(), String::new())]);
    let room = MAX_REQUEST_TARGET - base.len();
    let value = format!("{}{}", "{".repeat(room / 3), "x".repeat(room % 3));
    let target = with_query("/v1/modules", &[("verb".into(), "a".into()), ("input_schema".into(), value)]);
    assert_eq!(target.len(), MAX_REQUEST_TARGET);
    check_request_target(&target).unwrap();
}
