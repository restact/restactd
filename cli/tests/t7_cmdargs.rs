//! restact#486 (T7): unit tests for the pure helpers behind `deploy`, `call`, `get`, `put` and `rm`
//! (design: oss-readiness cli.md section 3.1, task T7).
//!
//! These tests do not compile until the implementer adds `pub mod cmdargs;` to `cli/src/lib.rs`
//! with the functions used below. The names and signatures are the contract; the bodies are the
//! implementer's. The black-box suite `scripts/cli-test.sh` drives the same functions through the
//! binary.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use restact::cmdargs::{
    call_method, data_url_path, default_content_type, language_for_path, rm_url_path,
    route_url_path,
};
use restact::discovery::VerbKind;

#[test]
fn language_comes_from_the_extension() {
    assert_eq!(language_for_path("verb.wasm"), Some("application/wasm"));
    assert_eq!(language_for_path("dir/verb.js"), Some("text/javascript"));
    assert_eq!(language_for_path("verb.py"), Some("text/x-python"));
    assert_eq!(language_for_path("VERB.JS"), Some("text/javascript"));
}

#[test]
fn an_unknown_extension_has_no_language() {
    assert_eq!(language_for_path("verb.rb"), None);
    assert_eq!(language_for_path("verb"), None);
    assert_eq!(language_for_path("verb.js.bak"), None);
    assert_eq!(language_for_path(""), None);
}

#[test]
fn the_kind_picks_the_method() {
    assert_eq!(call_method(Some(VerbKind::Function), false, false), Ok("GET"));
    assert_eq!(call_method(Some(VerbKind::Action), false, false), Ok("POST"));
}

#[test]
fn a_flag_overrides_the_kind() {
    assert_eq!(call_method(Some(VerbKind::Action), true, false), Ok("GET"));
    assert_eq!(call_method(Some(VerbKind::Function), false, true), Ok("POST"));
    assert_eq!(call_method(None, true, false), Ok("GET"));
    assert_eq!(call_method(None, false, true), Ok("POST"));
}

#[test]
fn an_unknown_or_ambiguous_kind_without_a_flag_is_an_error_naming_the_flags() {
    let e = call_method(None, false, false).unwrap_err();
    assert!(e.contains("--get") && e.contains("--post"), "{e}");
}

#[test]
fn both_method_flags_together_are_an_error() {
    assert!(call_method(Some(VerbKind::Function), true, true).is_err());
    assert!(call_method(None, true, true).is_err());
}

#[test]
fn a_route_becomes_a_v1_path_with_the_braces_encoded_once() {
    let p = route_url_path("docs/{id}:read").unwrap();
    assert!(
        p == "/v1/docs/%7Bid%7D:read" || p == "/v1/docs/%7Bid%7D%3Aread",
        "{p}"
    );
    assert!(!p.contains("%25"), "double-encoded: {p}");
    assert_eq!(route_url_path("docs:summarize").unwrap().replace("%3A", ":"), "/v1/docs:summarize");
    assert_eq!(route_url_path("docs/42:read").unwrap().replace("%3A", ":"), "/v1/docs/42:read");
}

#[test]
fn an_unsafe_route_is_refused() {
    for r in ["a/../b:c", "a/./b:c", "a?x:c", "a#x:c", "a%2fb:c", "a\\b:c", "a:b c", "x:"] {
        assert!(route_url_path(r).is_err(), "{r} must be refused");
    }
}

#[test]
fn a_data_path_is_passed_through_including_verb_properties() {
    assert_eq!(data_url_path("docs/a").unwrap(), "/v1/docs/a");
    assert_eq!(
        data_url_path("docs:summarize/policy").unwrap().replace("%3A", ":"),
        "/v1/docs:summarize/policy"
    );
}

#[test]
fn an_unsafe_data_path_is_refused() {
    for p in ["../x", "a/../b", "a/./b", "a?b", "a#b", "a%2e%2e/b", "a\\b", "a\nb", ""] {
        assert!(data_url_path(p).is_err(), "{p:?} must be refused");
    }
}

#[test]
fn rm_of_a_route_removes_its_code_and_of_an_object_removes_the_object() {
    assert_eq!(rm_url_path("docs/a").unwrap(), "/v1/docs/a");
    assert_eq!(
        rm_url_path("docs:rec").unwrap().replace("%3A", ":"),
        "/v1/docs:rec/code"
    );
    assert!(rm_url_path("a/../b").is_err());
}

#[test]
fn put_content_type_follows_the_flag_then_the_extension() {
    assert_eq!(default_content_type(Some("x.json"), None), "application/json");
    assert_eq!(default_content_type(Some("x.dat"), None), "application/octet-stream");
    assert_eq!(default_content_type(None, None), "application/octet-stream");
    assert_eq!(default_content_type(Some("x.json"), Some("text/plain")), "text/plain");
}
