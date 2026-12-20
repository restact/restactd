//! `httpVerb.requestQuery` in a verb's discovery entry (restactd#2206): the names the verb may read from a
//! call's query. A host that predates the member still parses, and the CLI and the bridge read the same list.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use restact::discovery::VerbDescriptor;
use serde_json::{json, Value};

fn parsed(http: Value) -> VerbDescriptor {
    serde_json::from_value(json!({"name": "recv", "kind": "action", "httpVerb": http})).expect("a verb descriptor")
}

#[test]
fn request_query_names_survive_parsing() {
    let v = parsed(json!({"requestHeaders": [], "produces": ["text/plain"], "redirects": "none",
        "requestQuery": ["alpha_q", "beta_q", "*"]}));
    assert_eq!(v.http_verb.unwrap().request_query, ["alpha_q", "beta_q", "*"]);
}

#[test]
fn a_descriptor_without_the_member_still_parses_and_names_nothing() {
    let v = parsed(json!({"requestHeaders": ["x-a"], "produces": ["text/plain"], "redirects": "none"}));
    let h = v.http_verb.unwrap();
    assert_eq!(h.request_headers, ["x-a"], "the other members are untouched");
    assert!(h.request_query.is_empty());
}
