//! `request::extract` (ADR-0161 D12): which request header fields a verb is handed, and the refusals
//! before it runs. The unit has no I/O: the declaration, the effective ceiling and deny, and the raw map.
//!
//! The two adapters below fix the shape the tests read `extract`'s answer through.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::collections::BTreeSet;

use axum::http::{HeaderMap, HeaderName, HeaderValue};

use super::request::extract;
use super::HttpDecl;

fn decl(names: &[&str]) -> HttpDecl {
    HttpDecl { request_headers: names.iter().map(|s| s.to_string()).collect(), ..Default::default() }
}

fn ceiling(names: &[&str]) -> Vec<String> {
    names.iter().map(|s| s.to_string()).collect()
}

fn deny(names: &[&str]) -> BTreeSet<String> {
    names.iter().map(|s| s.to_string()).collect()
}

fn raw(lines: &[(&str, &[u8])]) -> HeaderMap {
    let mut m = HeaderMap::new();
    for (k, v) in lines {
        m.append(HeaderName::from_bytes(k.as_bytes()).unwrap(), HeaderValue::from_bytes(v).unwrap());
    }
    m
}

/// The pairs a verb is handed, by name.
fn read(d: &[&str], c: &[&str], dn: &[&str], lines: &[(&str, &[u8])]) -> Vec<(String, String)> {
    extract(&decl(d), &ceiling(c), &deny(dn), &raw(lines))
        .unwrap_or_else(|e| panic!("expected pairs, got a refusal: {e:?}"))
}

/// The refusal's HTTP status and detail.
fn refused(d: &[&str], c: &[&str], dn: &[&str], lines: &[(&str, &[u8])]) -> (u16, String) {
    match extract(&decl(d), &ceiling(c), &deny(dn), &raw(lines)) {
        Err(e) => (e.status, e.detail),
        Ok(p) => panic!("expected a refusal, got {p:?}"),
    }
}

fn value<'a>(pairs: &'a [(String, String)], name: &str) -> Option<&'a str> {
    pairs.iter().find(|(n, _)| n == name).map(|(_, v)| v.as_str())
}

#[test]
fn values_are_trimmed() {
    let p = read(&["x-a"], &["x-a"], &[], &[("x-a", b" \t v1 \t")]);
    assert_eq!(value(&p, "x-a"), Some("v1"));
}

#[test]
fn accept_and_accept_language_combine_across_lines() {
    let p = read(
        &["accept", "accept-language"],
        &["accept", "accept-language"],
        &[],
        &[
            ("accept", b"text/plain"),
            ("accept", b" text/html "),
            ("accept-language", b"en"),
            ("accept-language", b"fr"),
        ],
    );
    assert_eq!(value(&p, "accept"), Some("text/plain, text/html"));
    assert_eq!(value(&p, "accept-language"), Some("en, fr"));
}

#[test]
fn any_other_field_on_two_lines_is_400() {
    let (s, d) = refused(&["x-a"], &["x-a"], &[], &[("x-a", b"1"), ("x-a", b"2")]);
    assert_eq!(s, 400, "{d}");
    // Control: the same field on one line is read.
    assert_eq!(value(&read(&["x-a"], &["x-a"], &[], &[("x-a", b"1")]), "x-a"), Some("1"));
    // content-type is the field OPT/HTTPV-REQUEST-ACCESS sends twice, and that check also accepts a combined read,
    // so the host's refusal of it is pinned here.
    let (s, d) =
        refused(&["content-type"], &["content-type"], &[], &[("content-type", b"one"), ("content-type", b"two")]);
    assert_eq!(s, 400, "{d}");
}

#[test]
fn a_byte_outside_visible_ascii_space_and_tab_is_400_in_a_declared_field() {
    for bad in [&b"a\x80b"[..], &b"a\xffb"[..]] {
        let (s, d) = refused(&["x-a"], &["x-a"], &[], &[("x-a", bad)]);
        assert_eq!(s, 400, "{bad:?}: {d}");
    }
    // Controls: space and tab inside the value are allowed.
    assert_eq!(value(&read(&["x-a"], &["x-a"], &[], &[("x-a", b"a b\tc")]), "x-a"), Some("a b\tc"));
}

#[test]
fn the_same_byte_in_an_undeclared_field_is_ignored() {
    let p = read(&["x-a"], &["x-a", "x-b"], &[], &[("x-b", b"a\x80b"), ("x-a", b"ok")]);
    assert_eq!(value(&p, "x-a"), Some("ok"));
    assert_eq!(value(&p, "x-b"), None, "an undeclared field is never handed over");
}

#[test]
fn a_declared_name_outside_the_ceiling_is_501_naming_the_field_and_the_variable() {
    let (s, d) = refused(&["x-custom"], &["x-a"], &[], &[("x-custom", b"v-secret")]);
    assert_eq!(s, 501);
    assert!(d.contains("x-custom") && d.contains("RESTACT_VERB_HTTP_REQUEST_HEADERS"), "{d}");
    assert!(!d.contains("v-secret"), "the request's value is never echoed: {d}");
}

#[test]
fn a_declared_name_on_the_deny_is_501_and_the_detail_does_not_name_it() {
    let (s, d) = refused(&["cookie"], &["cookie"], &["cookie"], &[("cookie", b"sid=1")]);
    assert_eq!(s, 501);
    assert!(!d.to_ascii_lowercase().contains("cookie") && !d.contains("sid=1"), "{d}");
}

#[test]
fn a_declared_name_the_request_lacks_is_absent_not_an_error() {
    let p = read(&["x-a", "x-b"], &["x-a", "x-b"], &[], &[("x-a", b"1")]);
    assert_eq!(value(&p, "x-a"), Some("1"));
    assert_eq!(value(&p, "x-b"), None);
}
