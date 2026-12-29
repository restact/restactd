//! The bridge never writes a secret: on a host with `secrets-management`, the mount's `seal` gets
//! no tool and a call of it is refused before anything is sent.
//! Black-box: the real binary on stdio against a recording mock host.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use restact::testing::{json_reply, mock_router, problem_reply, CapturedRequest, MockHost};
use serde_json::{json, Value};

use crate::mcp_verb_tools::{refused, said, Bridge};

const DISCOVERY: &str = "/.well-known/restact";
const NATIVE: &str = "application/x-native";
const CANARY: &str = "canary-secret-value-8d1f";
const MOUNT_SEAL: &str = "{t}/secrets/{n}:seal";
const SLOT_SEAL: &str = "acme/secrets/gh:seal";

fn entry(route: &str, source: &str) -> Value {
    let name = route.rsplit(':').next().unwrap_or(route);
    json!({"route": route, "ownedByCaller": true,
           "verb": {"name": name, "kind": "action", "sourceMediaType": source}})
}

fn mount_verbs() -> Vec<Value> {
    vec![entry(MOUNT_SEAL, NATIVE), entry("doc:seal", "text/javascript"), entry("demo:act", "text/javascript")]
}

async fn host(secrets: bool, verbs: Vec<Value>) -> MockHost {
    let features = if secrets { json!(["data-plane", "secrets-management"]) } else { json!(["data-plane"]) };
    mock_router(move |req| {
        let path = req.path.split('?').next().unwrap_or("");
        if req.method == "GET" && path == DISCOVERY {
            return json_reply(200, &json!({"service": {"features": features}, "verbs": verbs}));
        }
        if path.starts_with("/openapi.") {
            return problem_reply(404, "no document");
        }
        if req.method == "OPTIONS" {
            return (204, "allow: POST, OPTIONS\r\n".to_string(), Vec::new());
        }
        if req.method == "PUT" {
            return problem_reply(400, "a value at this path is set with :seal only");
        }
        json_reply(200, &json!({"version": "1"}))
    })
    .await
}

/// Everything but the discovery and OpenAPI reads, OPTIONS probes included.
fn sent(h: &MockHost) -> Vec<CapturedRequest> {
    h.requests().into_iter().filter(|r| !r.path.starts_with(DISCOVERY) && !r.path.starts_with("/openapi.")).collect()
}

fn names(b: &mut Bridge) -> Vec<String> {
    b.tools().iter().filter_map(|t| t["name"].as_str().map(String::from)).collect()
}

/// The name the mount entry's tool has where the rule does not apply.
async fn mount_tool_name() -> String {
    let h = host(false, vec![entry(MOUNT_SEAL, NATIVE)]).await;
    let mut b = Bridge::start(&h.url);
    let found = names(&mut b).into_iter().find(|n| n.contains("secrets"));
    found.expect("the control host lists a tool for the native entry")
}

fn assert_seal_refusal(r: &Value, what: &str) {
    assert!(refused(r), "{what}: {r}");
    let text = said(r);
    assert!(text.contains("restact call"), "{what}: says how a person sets a secret: {text}");
    assert!(text.contains("HTTP"), "{what}: {text}");
    assert!(text.to_lowercase().contains("nothing was sent"), "{what}: {text}");
    assert!(!r.to_string().contains(CANARY), "{what}: repeats the input: {r}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_mount_seal_entry_gets_no_tool() {
    let stale = mount_tool_name().await;
    let h = host(true, mount_verbs()).await;
    let mut b = Bridge::start(&h.url);
    let tools = names(&mut b);
    assert!(!tools.contains(&stale), "the mount seal entry is still a tool: {tools:?}");
    assert_eq!(tools.iter().filter(|n| n.contains("seal")).count(), 1, "only doc:seal: {tools:?}");
    assert!(tools.iter().any(|n| n.starts_with("doc") && n.contains("seal")), "{tools:?}");

    let r = b.call(&stale, json!({"__path": "acme/secrets/gh", "value": CANARY}));
    assert!(refused(&r), "{r}");
    assert!(!r.to_string().contains(CANARY), "repeats the input: {r}");
    assert!(sent(&h).is_empty(), "{:?}", sent(&h));
}

#[tokio::test(flavor = "multi_thread")]
async fn the_verb_tools_refuse_a_mount_seal_and_send_nothing() {
    let listed = host(true, mount_verbs()).await;
    // A credential that cannot see the entry: nothing is listed for the route.
    let unlisted = host(true, vec![]).await;
    for (h, route, case) in [
        (&listed, SLOT_SEAL, "listed"),
        (&listed, "doc/other:seal", "no listed entry beside the mount"),
        (&unlisted, SLOT_SEAL, "unlisted"),
    ] {
        let mut b = Bridge::start(&h.url);
        for tool in ["call_action", "call_function"] {
            let r = b.call(tool, json!({"route": route, "input": {"value": CANARY}}));
            assert_seal_refusal(&r, &format!("{tool} {case}"));
            assert!(sent(h).is_empty(), "{tool} {case}: {:?}", sent(h));
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_malformed_input_is_refused_without_repeating_it() {
    let h = host(true, mount_verbs()).await;
    let mut b = Bridge::start(&h.url);
    for args in [json!({"route": SLOT_SEAL, "input": CANARY}), json!({"route": SLOT_SEAL, "value": CANARY})] {
        let r = b.call("call_action", args.clone());
        assert!(refused(&r), "{args}: {r}");
        assert!(!r.to_string().contains(CANARY), "{args}: repeats the input: {r}");
    }
    assert!(sent(&h).is_empty(), "{:?}", sent(&h));
}

/// An unlisted argument: a name that only starts like `seal` sends nothing, and a real seal route
/// still gets the seal refusal.
#[tokio::test(flavor = "multi_thread")]
async fn only_the_verb_name_seal_reads_discovery_before_the_unlisted_argument_refusal() {
    let h = host(true, mount_verbs()).await;
    let mut b = Bridge::start(&h.url);
    for tool in ["call_action", "call_function"] {
        let before = h.requests().len();
        let r = b.call(tool, json!({"route": "demo:sealed", "zzz_unlisted": CANARY}));
        assert_eq!(r["error"]["code"], json!(-32602), "{tool}: {r}");
        assert!(said(&r).contains("unexpected argument 'zzz_unlisted'"), "{tool}: {r}");
        assert_eq!(h.requests().len(), before, "{tool}: a request was sent");

        let r = b.call(tool, json!({"route": SLOT_SEAL, "zzz_unlisted": CANARY}));
        assert_seal_refusal(&r, tool);
        assert!(sent(&h).is_empty(), "{tool}: {:?}", sent(&h));
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_templated_tool_cannot_reach_a_mount_seal() {
    // An upload of the same shape is a tool, and its `__path` can name a mount slot.
    let h = host(true, vec![entry(MOUNT_SEAL, NATIVE), entry("{a}/{b}/{c}:seal", "text/javascript")]).await;
    let mut b = Bridge::start(&h.url);
    let tools = names(&mut b);
    let upload: Vec<&String> = tools.iter().filter(|n| n.contains("seal")).collect();
    let upload = upload.iter().find(|n| !n.contains("secrets")).expect("the upload's tool").to_string();

    let r = b.call(&upload, json!({"__path": "acme/secrets/gh", "value": CANARY}));
    assert_seal_refusal(&r, "templated tool");
    assert!(sent(&h).is_empty(), "{:?}", sent(&h));

    // Off the mount the same tool still works.
    let r = b.call(&upload, json!({"__path": "x/y/z"}));
    assert!(!refused(&r), "{r}");
    let after = sent(&h);
    assert_eq!(
        after.iter().map(|r| (r.method.as_str(), r.path.as_str())).collect::<Vec<_>>(),
        [("POST", "/act/x/y/z:seal")]
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_listed_template_that_outranks_the_mount_entry_does_not_turn_the_rule_off() {
    let h = host(true, vec![entry(MOUNT_SEAL, NATIVE), entry("acme/{a}/{b}:seal", "text/javascript")]).await;
    let mut b = Bridge::start(&h.url);
    let tool = names(&mut b).into_iter().find(|n| n.contains("seal")).expect("the upload's tool");
    for name in ["call_action", "call_function"] {
        let r = b.call(name, json!({"route": SLOT_SEAL, "input": {"value": CANARY}}));
        assert_seal_refusal(&r, name);
    }
    let r = b.call(&tool, json!({"__path": "acme/secrets/gh", "value": CANARY}));
    assert_seal_refusal(&r, "templated tool");
    assert!(sent(&h).is_empty(), "{:?}", sent(&h));

    // Off the mount the verb stays callable, both ways.
    let r = b.call("call_action", json!({"route": "acme/x/y:seal"}));
    assert!(!refused(&r), "{r}");
    let r = b.call(&tool, json!({"__path": "acme/x/y"}));
    assert!(!refused(&r), "{r}");
    let got = sent(&h);
    assert_eq!(got.len(), 2, "{got:?}");
    assert!(got.iter().all(|r| r.method == "POST" && r.path == "/act/acme/x/y:seal"), "{got:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_parse_error_never_quotes_the_input() {
    let h = host(true, mount_verbs()).await;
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

#[tokio::test(flavor = "multi_thread")]
async fn an_ordinary_listed_seal_verb_is_callable() {
    let h = host(true, mount_verbs()).await;
    let mut b = Bridge::start(&h.url);
    let r = b.call("call_action", json!({"route": "doc:seal"}));
    assert!(!refused(&r), "{r}");
    let tool = names(&mut b).into_iter().find(|n| n.starts_with("doc") && n.contains("seal")).expect("doc:seal tool");
    let r = b.call(&tool, json!({}));
    assert!(!refused(&r), "{r}");
    let got = sent(&h);
    assert_eq!(got.len(), 2, "{got:?}");
    assert!(got.iter().all(|r| r.method == "POST" && r.path == "/act/doc:seal"), "{got:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn no_secrets_management_no_rule() {
    let h = host(false, mount_verbs()).await;
    let mut b = Bridge::start(&h.url);
    assert!(names(&mut b).iter().any(|n| n.contains("secrets")), "the entry is a plain tool");
    for route in [SLOT_SEAL, "doc/other:seal"] {
        let r = b.call("call_action", json!({"route": route}));
        assert!(!refused(&r), "{route}: {r}");
    }
    assert_eq!(sent(&h).iter().filter(|r| r.method == "POST").count(), 2, "{:?}", sent(&h));
}

#[tokio::test(flavor = "multi_thread")]
async fn the_rule_follows_the_host_the_call_goes_to() {
    for secrets_first in [true, false] {
        let sealed = host(true, vec![entry(MOUNT_SEAL, NATIVE)]).await;
        let plain = host(false, vec![entry(MOUNT_SEAL, NATIVE)]).await;
        let mut pair = [format!("sealed={}", sealed.url), format!("plain={}", plain.url)];
        if !secrets_first {
            pair.reverse();
        }
        let mut b = Bridge::start_env("RESTACT_MCP_HOSTS", &pair.join(","));

        let r = b.call("call_action", json!({"host": "sealed", "route": SLOT_SEAL, "input": {"value": CANARY}}));
        assert_seal_refusal(&r, "sealed host");
        assert!(sent(&sealed).is_empty(), "{:?}", sent(&sealed));

        let r = b.call("call_action", json!({"host": "plain", "route": SLOT_SEAL}));
        assert!(!refused(&r), "{r}");
        assert_eq!(sent(&plain).len(), 1, "{:?}", sent(&plain));
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn put_object_on_a_mount_path_relays_the_hosts_400() {
    let h = host(true, mount_verbs()).await;
    let mut b = Bridge::start(&h.url);
    let r = b.call("put_object", json!({"path": "acme/secrets/gh", "value": {"value": CANARY}}));
    assert!(refused(&r), "{r}");
    assert!(said(&r).contains("set with :seal only"), "{}", said(&r));
    assert_eq!(sent(&h).len(), 1, "{:?}", sent(&h));
}
