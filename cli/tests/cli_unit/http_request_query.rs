//! `httpVerb.requestQuery` in a verb's discovery entry (restactd#2206): the names the verb may read from a
//! call's query. A host that predates the member still parses, and the CLI and the bridge read the same list.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use restact::discovery::VerbDescriptor;
use serde_json::{json, Value};

fn parsed(http: Value) -> VerbDescriptor {
    serde_json::from_value(json!({"name": "recv", "kind": "action", "httpVerb": http})).expect("a verb descriptor")
}

// The assertions read the parsed value's debug form so this file compiles before the field exists and a
// missing member fails as a test, not as a build error that hides every other test in the crate.
fn holds(v: &VerbDescriptor, name: &str) -> bool {
    format!("{:?}", v.http_verb).contains(&format!("{name:?}"))
}

#[test]
fn request_query_names_survive_parsing() {
    let v = parsed(json!({"requestHeaders": [], "produces": ["text/plain"], "redirects": "none",
        "requestQuery": ["alpha_q", "beta_q", "*"]}));
    for name in ["alpha_q", "beta_q", "*"] {
        assert!(holds(&v, name), "{name} must be parsed: {:?}", v.http_verb);
    }
}

#[test]
fn a_descriptor_without_the_member_still_parses_and_names_nothing() {
    let v = parsed(json!({"requestHeaders": ["x-a"], "produces": ["text/plain"], "redirects": "none"}));
    assert!(holds(&v, "x-a"), "the other members are untouched: {:?}", v.http_verb);
    assert!(!holds(&v, "alpha_q"));
}
