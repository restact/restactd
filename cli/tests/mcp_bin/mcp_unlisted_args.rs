//! A built-in tool refuses an argument its published schema does not list, before any host request.
//! Black-box: the real binary on stdio against a recording mock host.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use restact::testing::{json_reply, mock_router, problem_reply, MockHost};
use serde_json::{json, Map, Value};
use std::sync::atomic::{AtomicUsize, Ordering};

use crate::mcp_verb_tools::{refused, said, Bridge};
use crate::mcp_write_scope::{temp_root, TempRoot};

const DISCOVERY: &str = "/.well-known/restact";
const CANARY: &str = "canary-value-4b7e";
const EXTRA: &str = "zzz_unlisted";

/// Every built-in name, so a switch or feature that stops listing one cannot empty the walk.
const BUILT_INS: &[&str] = &[
    "call_action",
    "call_function",
    "create_schedule",
    "create_subscription",
    "delete_object",
    "delete_registration",
    "delete_verb",
    "deploy_verb",
    "get_access",
    "get_blob",
    "get_object",
    "get_operation",
    "get_policy",
    "get_provenance",
    "get_verb",
    "host_features",
    "list_objects",
    "list_registrations",
    "put_blob",
    "put_object",
    "rollback_verb",
    "set_verb_policy",
    "set_verb_props",
    "verb_history",
];

/// Every token that adds a tool or a property to the list.
const FEATURES: &[&str] = &[
    "data-plane",
    "async-operations",
    "schedules",
    "verb-subscriptions",
    "object-provenance",
    "object-access-read",
    "object-policy-read",
    "binary-values",
    "verb-conditional-requests",
    "conditional-requests",
    "verb-http-query",
    "object-query",
];

async fn host(features: &'static [&'static str]) -> MockHost {
    mock_router(move |req| {
        let path = req.path.split('?').next().unwrap_or("");
        if req.method == "GET" && path == DISCOVERY {
            let verbs = json!([
                {"route": "demo:fn", "ownedByCaller": true, "verb": {"name": "fn", "kind": "function"}},
                {"route": "demo:act", "ownedByCaller": true, "verb": {"name": "act", "kind": "action"}},
            ]);
            return json_reply(200, &json!({"service": {"features": features}, "verbs": verbs}));
        }
        if path.starts_with("/openapi.") {
            return problem_reply(404, "no document");
        }
        json_reply(200, &json!({"ok": true}))
    })
    .await
}

/// A directory for `RESTACT_MCP_FILE_ROOT`, which lists the blob tools. One per caller, since each
/// is removed when it drops and the tests run in parallel.
fn file_root() -> TempRoot {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    temp_root(&format!("unlisted-{}", NEXT.fetch_add(1, Ordering::Relaxed)))
}

/// Every gated tool and property switched on.
fn everything(root: &TempRoot, target: (&str, &str), more: &[(&str, &str)]) -> Bridge {
    let mut vars = vec![
        target,
        ("RESTACT_MCP_ALLOW_VERB_ADMIN", "true"),
        ("RESTACT_MCP_ALLOW_REGISTRATIONS", "true"),
        ("RESTACT_MCP_FILE_ROOT", root.to_str().unwrap()),
    ];
    vars.extend_from_slice(more);
    Bridge::start_vars(&vars)
}

fn single(root: &TempRoot, h: &MockHost) -> Bridge {
    everything(root, ("RESTACT_MCP_HOST_URL", &h.url), &[])
}

/// A value of the property's declared shape.
fn value_for(tool: &str, name: &str, schema: &Value) -> Value {
    match name {
        "route" if tool == "call_function" => return json!("demo:fn"),
        "route" | "target" => return json!("demo:act"),
        _ => {}
    }
    if let Some(first) = schema["enum"].as_array().and_then(|e| e.first()) {
        return first.clone();
    }
    match schema["type"].as_str() {
        Some("integer" | "number") => json!(60),
        Some("boolean") => json!(false),
        Some("object") => json!({}),
        Some("array") => json!([]),
        _ => json!("demo"),
    }
}

/// The required arguments, filled from the published schema.
fn required_args(tool: &Value) -> Map<String, Value> {
    let name = tool["name"].as_str().unwrap();
    let schema = &tool["inputSchema"];
    let required = schema["required"].as_array().cloned().unwrap_or_default();
    required
        .iter()
        .filter_map(Value::as_str)
        .map(|p| (p.to_string(), value_for(name, p, &schema["properties"][p])))
        .collect()
}

/// The published built-ins: every listed tool with a closed schema that is not a discovered verb's.
fn built_ins(b: &mut Bridge) -> Vec<Value> {
    let tools: Vec<Value> = b
        .tools()
        .into_iter()
        .filter(|t| t["inputSchema"]["additionalProperties"] == json!(false))
        .filter(|t| !t["name"].as_str().unwrap().contains("__"))
        .collect();
    let names: Vec<&str> = tools.iter().filter_map(|t| t["name"].as_str()).collect();
    for wanted in BUILT_INS {
        assert!(names.contains(wanted), "{wanted} is not listed with a closed schema: {names:?}");
    }
    tools
}

/// Why `r` is not the bridge's refusal of `name`, if it is not.
fn not_the_refusal(r: &Value, name: &str) -> Option<String> {
    let message = r["error"]["message"].as_str().unwrap_or_default();
    if r["error"]["code"] != json!(-32602) {
        return Some(format!("not an invalid-params error: {r}"));
    }
    if !message.contains(&format!("unexpected argument '{name}'")) || !message.contains("nothing was sent") {
        return Some(format!("unexpected message: {message}"));
    }
    r.to_string().contains(CANARY).then(|| format!("the answer repeats the value: {r}"))
}

/// Call each built-in with `extra` beside its required arguments; every one must refuse unsent.
fn assert_all_refuse(h: &MockHost, b: &mut Bridge, extra: &str, value: Value) {
    let tools = built_ins(b);
    assert_refused_by(h, b, &tools, extra, value);
}

fn assert_refused_by(h: &MockHost, b: &mut Bridge, tools: &[Value], extra: &str, value: Value) {
    let mut wrong = Vec::new();
    for tool in tools {
        let name = tool["name"].as_str().unwrap();
        let mut args = required_args(tool);
        args.insert(extra.to_string(), value.clone());
        let before = h.requests().len();
        let r = b.call(name, Value::Object(args));
        if let Some(why) = not_the_refusal(&r, extra) {
            wrong.push(format!("{name}: {why}"));
        }
        let sent: Vec<String> = h.requests()[before..].iter().map(|q| format!("{} {}", q.method, q.path)).collect();
        if !sent.is_empty() {
            wrong.push(format!("{name}: sent {sent:?}"));
        }
    }
    assert!(wrong.is_empty(), "{} of {} tools:\n{}", wrong.len(), tools.len(), wrong.join("\n"));
}

#[tokio::test(flavor = "multi_thread")]
async fn every_built_in_tool_refuses_an_argument_it_does_not_list() {
    let h = host(FEATURES).await;
    let root = file_root();
    let mut b = single(&root, &h);
    assert_all_refuse(&h, &mut b, EXTRA, json!(CANARY));
}

/// `null` is how an argument the parser reads can be left out; an unlisted name is still refused.
#[tokio::test(flavor = "multi_thread")]
async fn a_null_unlisted_argument_is_refused_too() {
    let h = host(FEATURES).await;
    let root = file_root();
    let mut b = single(&root, &h);
    assert_all_refuse(&h, &mut b, EXTRA, Value::Null);
}

/// A single-host bridge publishes no `host`, so it is one more unlisted name.
#[tokio::test(flavor = "multi_thread")]
async fn host_is_unlisted_on_a_single_host_bridge() {
    let h = host(FEATURES).await;
    let root = file_root();
    let mut b = single(&root, &h);
    assert_all_refuse(&h, &mut b, "host", json!(CANARY));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_multi_host_bridge_refuses_an_unlisted_argument_beside_host() {
    let h = host(FEATURES).await;
    let root = file_root();
    let hosts = format!("a={url},b={url}", url = h.url);
    let mut b = everything(&root, ("RESTACT_MCP_HOSTS", &hosts), &[]);
    assert_all_refuse(&h, &mut b, EXTRA, json!(CANARY));
}

/// Whether the published schema lists no property.
fn takes_nothing(tool: &Value) -> bool {
    tool["inputSchema"]["properties"].as_object().is_some_and(Map::is_empty)
}

/// The built-ins that publish no property on a one-host bridge; with several hosts each lists `host`.
const NO_PROPERTY: [&str; 2] = ["host_features", "list_registrations"];

#[tokio::test(flavor = "multi_thread")]
async fn a_tool_with_no_property_ignores_random_string() {
    // The write-scope token, so a call under `RESTACT_MCP_WRITE_SCOPE` is answered rather than refused.
    let h = host([FEATURES, &["invocation-write-scope"]].concat().leak()).await;
    let root = file_root();
    let sent = |from: usize| -> Vec<String> {
        h.requests()[from..].iter().map(|q| format!("{} {}", q.method, q.path)).collect()
    };
    for vars in [
        &[][..],
        &[("RESTACT_MCP_WRITE_SCOPE", "\"agent\"")][..],
        &[("RESTACT_MCP_FOREIGN_ACTIONS", "read-only"), ("RESTACT_MCP_BEARER", "t0k3n")][..],
    ] {
        let mut b = everything(&root, ("RESTACT_MCP_HOST_URL", &h.url), vars);
        let empty: Vec<String> = built_ins(&mut b)
            .iter()
            .filter(|t| takes_nothing(t))
            .filter_map(|t| t["name"].as_str().map(String::from))
            .collect();
        assert_eq!(empty, NO_PROPERTY);
        for name in NO_PROPERTY {
            let before = h.requests().len();
            let plain = b.call(name, json!({}));
            let plain_sent = sent(before);
            let before = h.requests().len();
            let filled = b.call(name, json!({"random_string": CANARY}));
            assert!(!refused(&filled), "{filled}");
            assert_eq!(filled["result"], plain["result"]);
            assert_eq!(sent(before), plain_sent);
            let echoed = h.requests()[before..]
                .iter()
                .any(|q| q.path.contains(CANARY) || String::from_utf8_lossy(&q.body).contains(CANARY));
            assert!(!echoed, "the value reached the host");
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_tool_with_no_property_refuses_every_other_name() {
    let h = host(FEATURES).await;
    let root = file_root();
    let mut b = single(&root, &h);
    for name in NO_PROPERTY {
        for other in [EXTRA, "Random_String", "random_string2", "host"] {
            for args in [json!({other: CANARY}), json!({other: CANARY, "random_string": CANARY})] {
                let before = h.requests().len();
                let r = b.call(name, args);
                assert_eq!(not_the_refusal(&r, other), None, "{name}");
                assert_eq!(h.requests().len(), before, "a request was sent");
            }
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_tool_that_takes_arguments_refuses_random_string() {
    let h = host(FEATURES).await;
    let root = file_root();
    let hosts = format!("a={url},b={url}", url = h.url);
    for (target, ignoring) in
        [(("RESTACT_MCP_HOST_URL", h.url.as_str()), NO_PROPERTY.len()), (("RESTACT_MCP_HOSTS", hosts.as_str()), 0)]
    {
        let mut b = everything(&root, target, &[]);
        let all = built_ins(&mut b);
        let taking: Vec<Value> = all.iter().filter(|t| !takes_nothing(t)).cloned().collect();
        assert_eq!(all.len() - taking.len(), ignoring);
        assert_refused_by(&h, &mut b, &taking, "random_string", json!(CANARY));
    }
}

/// The write scope and the foreign-action default both read discovery before a call; neither may
/// run for a call that is refused anyway.
#[tokio::test(flavor = "multi_thread")]
async fn the_refusal_comes_before_the_write_scope_and_ownership_reads() {
    let h = host(FEATURES).await;
    let root = file_root();
    for vars in [
        &[("RESTACT_MCP_WRITE_SCOPE", "\"agent\"")][..],
        &[("RESTACT_MCP_FOREIGN_ACTIONS", "read-only"), ("RESTACT_MCP_BEARER", "t0k3n")][..],
    ] {
        let mut b = everything(&root, ("RESTACT_MCP_HOST_URL", &h.url), vars);
        assert_all_refuse(&h, &mut b, EXTRA, json!(CANARY));
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn the_refused_name_is_bounded_and_clean() {
    let h = host(FEATURES).await;
    let root = file_root();
    let mut b = single(&root, &h);
    let name = format!("bad\n\u{1b}[31m\u{202e}{}", "x".repeat(10_000));
    let before = h.requests().len();
    let r = b.call("call_action", json!({"route": "demo:act", name: CANARY}));
    let message = r["error"]["message"].as_str().unwrap_or_default();
    assert_eq!(r["error"]["code"], json!(-32602), "{r}");
    assert!(message.contains("unexpected argument 'bad"), "{message}");
    assert!(message.contains("nothing was sent"), "{message}");
    assert!(message.len() < 600, "unbounded: {} bytes", message.len());
    assert!(!message.chars().any(|c| c.is_control() || c == '\u{202e}'), "{message:?}");
    assert!(!r.to_string().contains(CANARY), "{r}");
    assert_eq!(h.requests().len(), before, "a request was sent");
}

/// One call per listed property, so one argument's own check cannot hide another.
#[tokio::test(flavor = "multi_thread")]
async fn every_listed_argument_is_still_accepted() {
    let h = host(FEATURES).await;
    let root = file_root();
    let hosts = format!("a={url},b={url}", url = h.url);
    for target in [("RESTACT_MCP_HOST_URL", h.url.as_str()), ("RESTACT_MCP_HOSTS", hosts.as_str())] {
        let mut b = everything(&root, target, &[]);
        for tool in built_ins(&mut b) {
            let name = tool["name"].as_str().unwrap().to_string();
            let properties = tool["inputSchema"]["properties"].as_object().cloned().unwrap_or_default();
            // A call with no property at all covers the tools that list none.
            let r = b.call(&name, Value::Object(required_args(&tool)));
            assert!(!said(&r).contains("unexpected argument"), "{name}: {r}");
            for (property, schema) in &properties {
                let mut args = required_args(&tool);
                args.insert(property.clone(), value_for(&name, property, schema));
                let r = b.call(&name, Value::Object(args));
                assert!(!said(&r).contains("unexpected argument"), "{name}.{property}: {r}");
            }
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_listed_call_still_reaches_the_host() {
    let h = host(FEATURES).await;
    let root = file_root();
    let mut b = single(&root, &h);
    let r = b.call("call_action", json!({"route": "demo:act", "input": {"n": 1}, "idempotency_key": "k-1"}));
    assert!(!refused(&r), "{r}");
    assert!(h.requests().iter().any(|q| q.method == "POST" && q.path == "/act/demo:act"), "{:?}", h.requests());
}

/// A discovered verb's tool has an open schema: its extra members are the verb's input.
#[tokio::test(flavor = "multi_thread")]
async fn a_discovered_verb_tool_still_takes_any_member() {
    let h = host(FEATURES).await;
    let root = file_root();
    let mut b = single(&root, &h);
    let r = b.call("demo__act", json!({EXTRA: CANARY}));
    assert!(!refused(&r), "{r}");
    let posted = h.requests().into_iter().find(|q| q.method == "POST" && q.path == "/act/demo:act");
    let body = posted.expect("the verb was invoked").body;
    assert_eq!(serde_json::from_slice::<Value>(&body).unwrap(), json!({EXTRA: CANARY}));
}

/// The refusals that say more than "unexpected argument" keep their answer beside one.
#[tokio::test(flavor = "multi_thread")]
async fn the_more_specific_refusals_still_answer() {
    let h = host(&["data-plane", "secrets-management"]).await;
    let mut b = Bridge::start_vars(&[("RESTACT_MCP_HOST_URL", &h.url), ("RESTACT_MCP_ALLOW_DATA_WRITES", "false")]);
    for (tool, args, wanted) in [
        (
            "call_function",
            json!({"route": "demo:fn", "idempotency_key": "k"}),
            "call_function does not take it; call_action does",
        ),
        ("call_action", json!({"route": "demo:act", "input": CANARY}), "'input' must be a JSON object"),
        ("call_function", json!({"route": "demo:fn", "query": {"a": "1"}}), "does not declare the query parameter"),
        ("get_object", json!({"path": "a/b", "if_match": "\"v1\""}), "'get_object'"),
        ("delete_verb", json!({"object": "demo", "verb": "fn", "if_none_match": "*"}), "create-only"),
        ("call_action", json!({"route": "acme/secrets/gh:seal", "value": CANARY}), "restact call"),
        ("deploy_verb", json!({"runs_as": "owner"}), "RESTACT_MCP_ALLOW_VERB_ADMIN"),
        ("put_object", json!({"path": "a/b", "value": {}, EXTRA: 1}), "RESTACT_MCP_ALLOW_DATA_WRITES"),
    ] {
        let r = b.call(tool, args);
        assert!(refused(&r), "{tool}: {r}");
        assert!(said(&r).contains(wanted), "{tool}: {r}");
        assert!(!r.to_string().contains(CANARY), "{tool}: {r}");
    }
}
