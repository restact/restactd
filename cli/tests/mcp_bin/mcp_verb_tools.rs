//! The bridge's two verb tools, `call_function` and `call_action`, and `get_operation`'s `name`.
//! Black-box: the real binary on stdio against a recording mock host.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::io::{BufRead, BufReader, Write};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::time::Duration;

use restact::testing::{json_reply, mock_router, problem_reply, CapturedRequest, MockHost};
use serde_json::{json, Value};

pub(crate) struct Bridge {
    child: Child,
    stdin: std::process::ChildStdin,
    rx: Receiver<Value>,
    next: u64,
    pub(crate) instructions: String,
    /// The methods of the server's notifications seen while waiting for an answer.
    notified: Vec<String>,
}

impl Drop for Bridge {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Bridge {
    pub(crate) fn start(url: &str) -> Bridge {
        Bridge::start_env("RESTACT_MCP_HOST_URL", url)
    }

    /// A bridge whose target comes from one variable (`RESTACT_MCP_HOST_URL` or `_HOSTS`).
    pub(crate) fn start_env(var: &str, value: &str) -> Bridge {
        Bridge::start_vars(&[(var, value)])
    }

    /// A bridge with exactly these variables; a `RESTACT_MCP_FOREIGN_ACTIONS` among them wins.
    pub(crate) fn start_vars(vars: &[(&str, &str)]) -> Bridge {
        let mut child = Command::new(env!("CARGO_BIN_EXE_restact"))
            .arg("mcp")
            .env_clear()
            .env("PATH", std::env::var("PATH").unwrap_or_default())
            .env("RESTACT_MCP_FOREIGN_ACTIONS", "allow")
            .envs(vars.iter().copied())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn restact mcp");
        let stdin = child.stdin.take().unwrap();
        let stdout = BufReader::new(child.stdout.take().unwrap());
        let (tx, rx) = mpsc::channel::<Value>();
        std::thread::spawn(move || {
            for line in stdout.lines().map_while(Result::ok) {
                if let Ok(v) = serde_json::from_str::<Value>(&line) {
                    if tx.send(v).is_err() {
                        break;
                    }
                }
            }
        });
        let mut b = Bridge { child, stdin, rx, next: 0, instructions: String::new(), notified: Vec::new() };
        let init = b.rpc(
            "initialize",
            json!({"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "t", "version": "0"}}),
        );
        b.instructions = init["result"]["instructions"].as_str().unwrap_or_default().to_string();
        writeln!(b.stdin, r#"{{"jsonrpc":"2.0","method":"notifications/initialized"}}"#).unwrap();
        b.stdin.flush().unwrap();
        b
    }

    pub(crate) fn rpc(&mut self, method: &str, params: Value) -> Value {
        let id = self.next;
        self.next += 1;
        writeln!(self.stdin, "{}", json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params})).unwrap();
        self.stdin.flush().unwrap();
        loop {
            let v = self.rx.recv_timeout(Duration::from_secs(30)).unwrap_or_else(|_| panic!("no answer to {method}"));
            if v.get("id").and_then(Value::as_u64) == Some(id) {
                return v;
            }
            self.notified.extend(v["method"].as_str().map(str::to_string));
        }
    }

    pub(crate) fn call(&mut self, tool: &str, args: Value) -> Value {
        self.rpc("tools/call", json!({"name": tool, "arguments": args}))
    }

    pub(crate) fn tools(&mut self) -> Vec<Value> {
        self.rpc("tools/list", json!({}))["result"]["tools"].as_array().cloned().unwrap_or_default()
    }
}

const DISCOVERY: &str = "/.well-known/restact";

fn entry(route: &str, kind: &str) -> Value {
    let name = route.rsplit(':').next().unwrap_or(route);
    json!({"route": route, "ownedByCaller": true, "verb": {"name": name, "kind": kind}})
}

/// A host listing `verbs`; `demo:hidden-fn` and `demo:hidden-act` are deployed but unlisted.
async fn host(verbs: Vec<Value>) -> MockHost {
    mock_router(move |req| {
        let path = req.path.split('?').next().unwrap_or("");
        if req.method == "GET" && path == DISCOVERY {
            return json_reply(
                200,
                &json!({"service": {"features": ["data-plane", "async-operations"]}, "verbs": verbs}),
            );
        }
        if path.starts_with("/openapi.") {
            return problem_reply(404, "no document");
        }
        if req.method == "OPTIONS" {
            let allow = match path {
                "/act/demo:hidden-fn" => "GET, HEAD, OPTIONS",
                "/act/demo:hidden-act" => "POST, OPTIONS",
                _ => return problem_reply(404, "not deployed"),
            };
            return (204, format!("allow: {allow}\r\n"), Vec::new());
        }
        if path == "/operations/op1" {
            return json_reply(200, &json!({"name": "operations/op1", "done": true, "result": {"ok": 1}}));
        }
        json_reply(200, &json!({"ok": true}))
    })
    .await
}

fn demo_verbs() -> Vec<Value> {
    vec![entry("demo:fn", "function"), entry("demo:act", "action"), entry("ws/{id}:row", "action")]
}

/// Every request that is neither a discovery read nor the unauthenticated route probe.
fn invocations(h: &MockHost) -> Vec<CapturedRequest> {
    h.requests()
        .into_iter()
        .filter(|r| r.method != "OPTIONS" && !r.path.starts_with(DISCOVERY) && !r.path.starts_with("/openapi."))
        .collect()
}

pub(crate) fn said(r: &Value) -> String {
    let err = r["error"]["message"].as_str().unwrap_or("");
    let texts: Vec<&str> = r["result"]["content"]
        .as_array()
        .map(|c| c.iter().filter_map(|b| b["text"].as_str()).collect())
        .unwrap_or_default();
    format!("{err} {}", texts.join(" "))
}

pub(crate) fn refused(r: &Value) -> bool {
    r.get("error").is_some() || r["result"]["isError"] == json!(true)
}

#[tokio::test(flavor = "multi_thread")]
async fn both_verb_tools_are_listed_with_their_annotations_and_schemas() {
    let h = host(demo_verbs()).await;
    let mut b = Bridge::start(&h.url);
    let tools = b.tools();
    let find = |name: &str| tools.iter().find(|t| t["name"] == name).unwrap_or_else(|| panic!("no {name}: {tools:?}"));
    assert!(!tools.iter().any(|t| t["name"] == "invoke_verb"), "invoke_verb is still listed");

    for (name, members) in
        [("call_function", &["input", "route"][..]), ("call_action", &["idempotency_key", "input", "route"][..])]
    {
        let schema = &find(name)["inputSchema"];
        assert_eq!(schema["additionalProperties"], json!(false), "{name}");
        assert_eq!(schema["required"], json!(["route"]), "{name}");
        let mut got: Vec<&String> = schema["properties"].as_object().unwrap().keys().collect();
        got.sort();
        assert_eq!(got, members, "{name}");
    }
    assert_eq!(find("call_function")["annotations"]["readOnlyHint"], json!(true));
    let action = &find("call_action")["annotations"];
    assert_ne!(action["readOnlyHint"], json!(true));
    assert!(action.get("destructiveHint").is_none(), "{action}");

    for name in ["call_function", "call_action"] {
        assert!(b.instructions.contains(name), "instructions do not name {name}");
    }
    assert!(!b.instructions.contains("invoke_verb"), "instructions still name invoke_verb");
}

#[tokio::test(flavor = "multi_thread")]
async fn invoke_verb_is_an_unknown_tool_and_sends_nothing() {
    let h = host(demo_verbs()).await;
    let mut b = Bridge::start(&h.url);
    for route in ["demo:fn", "demo:act"] {
        let r = b.call("invoke_verb", json!({"route": route}));
        assert!(refused(&r), "{r}");
        let text = said(&r);
        assert!(text.contains("unknown tool"), "{text}");
        assert!(text.contains("call_function") && text.contains("call_action"), "the hint names both: {text}");
    }
    assert!(invocations(&h).is_empty(), "{:?}", invocations(&h));
}

#[tokio::test(flavor = "multi_thread")]
async fn the_wrong_kind_is_refused_naming_the_other_tool_and_the_verb_is_never_invoked() {
    let h = host(demo_verbs()).await;
    let mut b = Bridge::start(&h.url);
    for (tool, route, other) in [
        ("call_action", "demo:fn", "call_function"),
        ("call_function", "demo:act", "call_action"),
        ("call_function", "ws/a1:row", "call_action"),
        // Unlisted: the kind comes from the OPTIONS probe.
        ("call_action", "demo:hidden-fn", "call_function"),
        ("call_function", "demo:hidden-act", "call_action"),
    ] {
        let r = b.call(tool, json!({"route": route}));
        assert!(r.get("error").is_none(), "{tool} {route}: a tool error, not a protocol error: {r}");
        assert_eq!(r["result"]["isError"], json!(true), "{tool} {route}: {r}");
        assert!(said(&r).contains(other), "{tool} {route}: must name {other}: {}", said(&r));
        assert!(invocations(&h).is_empty(), "{tool} {route}: {:?}", invocations(&h));
    }
    let probed: Vec<String> = h.requests().into_iter().filter(|r| r.method == "OPTIONS").map(|r| r.path).collect();
    for path in ["/act/demo:hidden-fn", "/act/demo:hidden-act"] {
        assert!(probed.iter().any(|p| p == path), "the probe fired for {path}: {probed:?}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn each_tool_invokes_its_own_kind_listed_or_probed() {
    let h = host(demo_verbs()).await;
    let mut b = Bridge::start(&h.url);
    for (tool, route, method) in [
        ("call_function", "demo:fn", "GET"),
        ("call_action", "demo:act", "POST"),
        ("call_function", "demo:hidden-fn", "GET"),
        ("call_action", "demo:hidden-act", "POST"),
    ] {
        let before = invocations(&h).len();
        let r = b.call(tool, json!({"route": route}));
        assert!(!refused(&r), "{tool} {route}: {r}");
        let sent = invocations(&h);
        assert_eq!(sent.len(), before + 1, "{tool} {route}");
        assert_eq!((sent[before].method.as_str(), sent[before].path.as_str()), (method, &*format!("/act/{route}")));
    }
    let before = invocations(&h).len();
    let r = b.call("call_action", json!({"route": "demo:act", "idempotency_key": "k-1"}));
    assert!(!refused(&r), "{r}");
    assert_eq!(invocations(&h)[before].header("idempotency-key"), Some("k-1"));
}

#[tokio::test(flavor = "multi_thread")]
async fn get_operation_takes_the_operation_name() {
    let h = host(vec![]).await;
    let mut b = Bridge::start(&h.url);
    let tools = b.tools();
    let schema = &tools.iter().find(|t| t["name"] == "get_operation").expect("get_operation")["inputSchema"];
    assert_eq!(schema["required"], json!(["name"]));
    assert_eq!(schema["properties"].as_object().unwrap().keys().collect::<Vec<_>>(), vec!["name"]);

    let r = b.call("get_operation", json!({"name": "operations/op1"}));
    assert!(!refused(&r), "{r}");
    assert_eq!(r["result"]["structuredContent"]["done"], json!(true), "{r}");
    assert_eq!(invocations(&h)[0].path, "/operations/op1");
    let before = invocations(&h).len();
    for args in [
        json!({"id": "op1"}),
        json!({}),
        json!({"name": 1}),
        json!({"name": "op1"}),
        json!({"name": "operations/"}),
        json!({"name": "operations/a/b"}),
        json!({"name": "operations/op1/"}),
        json!({"name": "/operations/op1"}),
        json!({"name": "//operations/op1"}),
        json!({"name": "operations/.."}),
        json!({"name": "operations/op1?x=1"}),
        json!({"name": "operations/op%2e1"}),
        json!({"name": "Operations/op1"}),
    ] {
        let r = b.call("get_operation", args.clone());
        assert!(refused(&r), "{args} must be refused: {r}");
    }
    assert_eq!(invocations(&h).len(), before, "nothing was sent: {:?}", invocations(&h));
}

#[tokio::test(flavor = "multi_thread")]
async fn tools_call_arguments_may_be_omitted_but_not_null() {
    let h = host(demo_verbs()).await;
    let mut b = Bridge::start(&h.url);
    let r = b.rpc("tools/call", json!({"name": "host_features", "arguments": null}));
    assert_eq!(r["error"]["code"], json!(-32602), "{r}");
    assert!(r["error"]["data"]["detail"].as_str().is_some_and(|d| d.contains("`arguments`")), "{r}");

    let r = b.rpc("tools/call", json!({"name": "host_features"}));
    assert!(!refused(&r), "{r}");
}

/// The rollback is in place whatever the host says about it, so the tool list must be re-read.
#[tokio::test(flavor = "multi_thread")]
async fn a_rollback_with_an_unreadable_answer_still_announces_the_tool_list() {
    for (status, announced) in [(200, true), (409, false)] {
        let h = mock_router(move |req| {
            let path = req.path.split('?').next().unwrap_or("");
            if req.method == "GET" && path == DISCOVERY {
                return json_reply(200, &json!({"service": {"features": []}, "verbs": [entry("demo:act", "action")]}));
            }
            if req.method == "POST" && path.ends_with("/rollback") {
                if status == 409 {
                    return problem_reply(409, "no such version");
                }
                return (status, "content-type: text/html\r\n".to_string(), b"<html></html>".to_vec());
            }
            problem_reply(404, "none")
        })
        .await;
        let mut b = Bridge::start(&h.url);
        let r = b.call("rollback_verb", json!({"object": "demo", "verb": "act", "sha256": "sha-v1"}));
        assert!(refused(&r), "{r}");
        let got = b.notified.iter().any(|m| m == "notifications/tools/list_changed");
        assert_eq!(got, announced, "{status}: {:?}", b.notified);
    }
}
