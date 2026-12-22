//! ADR-0161 Channel reach: whose error an HTTP answer is. The client core decides it once, for the
//! command line and the bridge: the verb's own error only when the verb's discovery entry carries
//! `httpVerb`, the status is one of the kind's statuses at 400 or more, AND the content type is
//! one `httpVerb.produces` lists. Anything else is "HTTP NNN", since a proxy or the server can send it.
//!
//! The contract under test is `restact::http_verb::is_verbs_own_error(verb, status, content_type)`.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use restact::discovery::VerbDescriptor;
use restact::http_verb::is_verbs_own_error;
use serde_json::{json, Value};

fn verb(kind: &str, http: Option<Value>) -> VerbDescriptor {
    let mut d = json!({"name": "recv", "kind": kind});
    if let Some(h) = http {
        d["httpVerb"] = h;
    }
    serde_json::from_value(d).expect("a verb descriptor")
}

fn http(produces: &[&str]) -> Value {
    json!({"requestHeaders": [], "produces": produces, "redirects": "none"})
}

/// The statuses at 400 or more the draft lets a verb answer, for both kinds.
const VERB_STATUSES: [u16; 7] = [400, 403, 404, 409, 410, 415, 422];

#[test]
fn a_declared_status_in_a_declared_type_is_the_verbs_own() {
    for kind in ["function", "action"] {
        let v = verb(kind, Some(http(&["text/plain"])));
        for s in VERB_STATUSES {
            assert!(is_verbs_own_error(Some(&v), s, Some("text/plain")), "{kind} {s}");
        }
    }
}

#[test]
fn the_content_type_matches_as_a_media_type() {
    let v = verb("action", Some(http(&["text/plain", "application/json"])));
    for ct in
        ["text/plain; charset=utf-8", "TEXT/Plain", "text/plain;charset=UTF-8", " text/plain ", "application/json"]
    {
        assert!(is_verbs_own_error(Some(&v), 409, Some(ct)), "{ct}");
    }
}

#[test]
fn no_httpverb_means_never_the_verbs_own() {
    let plain = verb("action", None);
    for s in VERB_STATUSES {
        assert!(!is_verbs_own_error(Some(&plain), s, Some("text/plain")), "{s}");
    }
    for s in VERB_STATUSES {
        assert!(!is_verbs_own_error(None, s, Some("text/plain")), "an unlisted verb, {s}");
    }
}

#[test]
fn a_status_outside_the_verbs_set_is_never_its_own_whatever_the_type() {
    let v = verb("action", Some(http(&["text/plain"])));
    // 5xx and the host's own 401/412/429 and a proxy's 502: a verb cannot raise them, so a proxy may have.
    for s in [401, 405, 406, 407, 412, 413, 416, 429, 500, 501, 502, 503, 504] {
        assert!(!is_verbs_own_error(Some(&v), s, Some("text/plain")), "{s}");
    }
    // Below 400 is not an error at all.
    for s in [200, 201, 202, 204, 302, 303, 399] {
        assert!(!is_verbs_own_error(Some(&v), s, Some("text/plain")), "{s}");
    }
}

#[test]
fn a_type_the_verb_does_not_declare_is_never_its_own() {
    let v = verb("action", Some(http(&["text/plain"])));
    for ct in [
        "text/html",
        "application/json",
        "application/problem+json",
        "text/plainx",
        "text/plain/x",
        "text/*",
        "*/*",
        "",
    ] {
        assert!(!is_verbs_own_error(Some(&v), 409, Some(ct)), "{ct:?}");
    }
    // hyper's own 400 carries no content type at all.
    assert!(!is_verbs_own_error(Some(&v), 400, None));
}

#[test]
fn an_empty_produces_list_matches_nothing() {
    let v = verb("function", Some(http(&[])));
    assert!(!is_verbs_own_error(Some(&v), 409, Some("text/plain")));
    assert!(!is_verbs_own_error(Some(&v), 409, None));
}

#[test]
fn the_hosts_problem_json_is_the_verbs_own_only_when_the_verb_declares_it() {
    let declared = verb("function", Some(http(&["application/problem+json"])));
    assert!(is_verbs_own_error(Some(&declared), 409, Some("application/problem+json")));
    let undeclared = verb("function", Some(http(&["text/plain"])));
    assert!(!is_verbs_own_error(Some(&undeclared), 409, Some("application/problem+json")));
}
