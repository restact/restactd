//! On a host with `secrets-management` a verb named `seal` is a verb like any other, and the refusal of a
//! malformed call never repeats what the caller sent.
//! Black-box: the real binary on stdio against a recording mock host.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use restact::testing::{json_reply, mock_router, problem_reply, CapturedRequest, MockHost};
use serde_json::{json, Value};

use crate::mcp_verb_tools::{refused, Bridge};

const DISCOVERY: &str = "/.well-known/restact";
const CANARY: &str = "canary-secret-value-8d1f";
const TEMPLATE: &str = "{t}/secrets/{n}:seal";
const BELOW_IT: &str = "acme/secrets/gh:seal";

fn entry(route: &str) -> Value {
    let name = route.rsplit(':').next().unwrap_or(route);
    json!({"route": route, "ownedByCaller": true,
           "verb": {"name": name, "kind": "action", "sourceMediaType": "text/javascript"}})
}

async fn host() -> MockHost {
    let verbs = [TEMPLATE, "doc:seal", "demo:act"].map(entry);
    mock_router(move |req| {
        let path = req.path.split('?').next().unwrap_or("");
        if req.method == "GET" && path == DISCOVERY {
            let features = json!(["data-plane", "secrets-management"]);
            return json_reply(200, &json!({"service": {"features": features}, "verbs": verbs}));
        }
        if path.starts_with("/openapi.") {
            return problem_reply(404, "no document");
        }
        if req.method == "OPTIONS" {
            return (204, "allow: POST, OPTIONS\r\n".to_string(), Vec::new());
        }
        json_reply(200, &json!({"version": "1"}))
    })
    .await
}

/// Everything but the discovery and OpenAPI reads, OPTIONS probes included.
fn sent(h: &MockHost) -> Vec<CapturedRequest> {
    h.requests().into_iter().filter(|r| !r.path.starts_with(DISCOVERY) && !r.path.starts_with("/openapi.")).collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_verb_named_seal_is_listed_and_callable() {
    let h = host().await;
    let mut b = Bridge::start(&h.url);
    let names: Vec<String> = b.tools().iter().filter_map(|t| t["name"].as_str().map(String::from)).collect();
    let tool = |part: &str| {
        let found = names.iter().find(|n| n.contains("seal") && n.contains(part));
        found.unwrap_or_else(|| panic!("no {part} tool: {names:?}")).clone()
    };
    let (below, doc) = (tool("secrets"), tool("doc"));
    for (name, args) in [
        ("call_action", json!({"route": BELOW_IT})),
        (below.as_str(), json!({"__path": "acme/secrets/gh"})),
        ("call_action", json!({"route": "doc:seal"})),
        (doc.as_str(), json!({})),
    ] {
        let r = b.call(name, args);
        assert!(!refused(&r), "{name}: {r}");
    }
    let got: Vec<String> = sent(&h).iter().map(|r| format!("{} {}", r.method, r.path)).collect();
    let want = [BELOW_IT, BELOW_IT, "doc:seal", "doc:seal"].map(|route| format!("POST /act/{route}"));
    assert_eq!(got, want);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_malformed_input_is_refused_without_repeating_it() {
    let h = host().await;
    let mut b = Bridge::start(&h.url);
    for args in [json!({"route": BELOW_IT, "input": CANARY}), json!({"route": BELOW_IT, "value": CANARY})] {
        for tool in ["call_action", "call_function"] {
            let r = b.call(tool, args.clone());
            assert!(refused(&r), "{tool} {args}: {r}");
            assert!(!r.to_string().contains(CANARY), "{tool} {args}: repeats the input: {r}");
        }
    }
    assert!(sent(&h).is_empty(), "{:?}", sent(&h));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_parse_error_never_quotes_the_input() {
    let h = host().await;
    let mut b = Bridge::start(&h.url);
    for route in [
        "acme/secrets/gh%3Aseal",
        "acme/secrets/gh:se%61l",
        "acme/secrets/gh:seal?x=1",
        "acme/secrets/gh: seal",
        "demo:act",
    ] {
        for tool in ["call_action", "call_function"] {
            let r = b.call(tool, json!({"route": route, "input": CANARY}));
            assert!(refused(&r), "{tool} {route}: {r}");
            assert!(!r.to_string().contains(CANARY), "{tool} {route}: repeats the input: {r}");
        }
    }
    assert!(sent(&h).is_empty(), "{:?}", sent(&h));
}
