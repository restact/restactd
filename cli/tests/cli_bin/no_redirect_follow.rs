//! A request carrying the caller's bearer follows no redirect (a verb can choose a 3xx and its
//! `Location`; replaying the request or its token there is a confused deputy). The 3xx reaches
//! the caller as an answer. The bridge renders 302 and 303 as success results carrying the
//! status and `Location`, and the other 3xx as errors.
//!
//! Two tiers: `HostCall` against a stub (the redirect target is never requested, no body is
//! re-sent), and the real `restact mcp` binary on stdio (the rendered `tools/call` result).
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use crate::kill_on_drop::SpawnOwned as _;
use std::io::{BufRead, BufReader, Write};
use std::process::{Command, Stdio};
use std::time::Duration;

use restact::discovery::VerbKind;
use restact::host::HostClient;
use restact::testing::{bounded, json_reply, mock_router, CapturedRequest, MockHost};
use serde_json::{json, Value};

const DISCOVERY: &str = include_str!("../fixtures/discovery-real.json");
const BEARER: &str = "bearer-that-must-not-travel";
const STATUSES: [u16; 5] = [301, 302, 303, 307, 308];
/// Same host, different path: the case a same-origin check would wave through.
const LANDING: &str = "/act/landing/elsewhere";

/// Answers discovery, redirects every other path to [`LANDING`], and serves a 200 at [`LANDING`]
/// so a followed redirect is visible as a request there.
async fn redirecting_host(status: u16) -> MockHost {
    mock_router(move |req: &CapturedRequest| {
        if req.path.starts_with("/.well-known/restact") {
            (200, "content-type: application/json\r\n".into(), DISCOVERY.as_bytes().to_vec())
        } else if req.path.starts_with("/openapi.") {
            json_reply(404, &json!({"status": 404}))
        } else if req.path.starts_with(LANDING) {
            json_reply(200, &json!({"landed": true}))
        } else {
            (status, format!("location: {LANDING}\r\n"), Vec::new())
        }
    })
    .await
}

/// Requests other than discovery and the bridge's OpenAPI probes (which this stub answers 404).
fn non_discovery(host: &MockHost) -> Vec<CapturedRequest> {
    host.requests()
        .into_iter()
        .filter(|r| !r.path.starts_with("/.well-known/") && !r.path.starts_with("/openapi."))
        .collect()
}

/// The redirect target was never requested, and the one request that was sent carried the bearer
/// (so a later change of route or header cannot turn this into a vacuous pass).
fn assert_not_followed(host: &MockHost, status: u16, what: &str) {
    let sent = non_discovery(host);
    assert!(
        sent.iter().all(|r| !r.path.starts_with(LANDING)),
        "{what} {status}: the redirect target was requested: {:?}",
        sent.iter().map(|r| (&r.method, &r.path)).collect::<Vec<_>>()
    );
    assert_eq!(sent.len(), 1, "{what} {status}: exactly the original request, got {}", sent.len());
    assert_eq!(
        sent[0].header("authorization"),
        Some(format!("Bearer {BEARER}").as_str()),
        "{what} {status}: the stub must see the bearer on the original request"
    );
}

fn client(host: &MockHost) -> HostClient {
    HostClient::new(&host.url, Some(BEARER.to_string())).unwrap()
}

#[tokio::test]
async fn a_put_is_not_replayed_to_the_redirect_target() {
    for status in STATUSES {
        let host = redirecting_host(status).await;
        let c = client(&host);
        let _ = bounded(c.with_bearer(None).put_object("things/a", &json!({"k": "secret-body"}))).await;
        assert_not_followed(&host, status, "PUT");
        assert_eq!(non_discovery(&host)[0].method, "PUT");
    }
}

#[tokio::test]
async fn a_post_action_is_not_replayed_to_the_redirect_target() {
    for status in STATUSES {
        let host = redirecting_host(status).await;
        let c = client(&host);
        let _ =
            bounded(c.with_bearer(None).invoke("demo:act", VerbKind::Action, Some(&json!({"k": "secret-body"})))).await;
        assert_not_followed(&host, status, "POST");
        assert_eq!(non_discovery(&host)[0].method, "POST");
    }
}

#[tokio::test]
async fn a_get_with_a_body_is_not_re_sent_to_the_redirect_target() {
    for status in STATUSES {
        let host = redirecting_host(status).await;
        let c = client(&host);
        let _ =
            bounded(c.with_bearer(None).invoke("demo:greet", VerbKind::Function, Some(&json!({"k": "secret-body"}))))
                .await;
        assert_not_followed(&host, status, "GET with body");
    }
}

#[tokio::test]
async fn a_read_and_a_delete_do_not_follow_either() {
    for status in STATUSES {
        let host = redirecting_host(status).await;
        let c = client(&host);
        let _ = bounded(c.with_bearer(None).read_object("things/a")).await;
        assert_not_followed(&host, status, "GET");

        let host = redirecting_host(status).await;
        let c = client(&host);
        let _ = bounded(c.with_bearer(None).delete_object("things/a")).await;
        assert_not_followed(&host, status, "DELETE");
    }
}

#[tokio::test]
async fn no_body_reaches_any_other_path() {
    for status in STATUSES {
        let host = redirecting_host(status).await;
        let c = client(&host);
        let _ = bounded(c.with_bearer(None).put_object("things/a", &json!({"k": "secret-body"}))).await;
        let leaked = host
            .requests()
            .iter()
            .filter(|r| r.path.starts_with(LANDING))
            .any(|r| !r.body.is_empty() || r.header("authorization").is_some());
        assert!(!leaked, "{status}: a body or credential reached the redirect target");
    }
}

// ---- the rendered tools/call result -------------------------------------------------------

/// Runs `restact mcp` against `host` with the bearer set, sends `calls` and returns each result.
fn bridge_calls(host: &MockHost, calls: Vec<Value>) -> Vec<Value> {
    let mut child = Command::new(env!("CARGO_BIN_EXE_restact"))
        .arg("mcp")
        .env_clear()
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env("RESTACT_MCP_HOST_URL", &host.url)
        .env("RESTACT_MCP_BEARER", BEARER)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn_owned()
        .expect("spawn restact mcp");
    let mut stdin = child.stdin.take().unwrap();
    let stdout = BufReader::new(child.stdout.take().unwrap());
    let (tx, rx) = std::sync::mpsc::channel::<Value>();
    std::thread::spawn(move || {
        for line in stdout.lines().map_while(Result::ok) {
            if let Ok(v) = serde_json::from_str::<Value>(&line) {
                if tx.send(v).is_err() {
                    break;
                }
            }
        }
    });
    let meta = json!({
        "io.modelcontextprotocol/protocolVersion": "2026-07-28",
        "io.modelcontextprotocol/clientInfo": {"name": "t", "version": "0"},
        "io.modelcontextprotocol/clientCapabilities": {}});
    let mut out = Vec::new();
    for (i, (name, arguments)) in calls.iter().map(|c| (c["name"].clone(), c["arguments"].clone())).enumerate() {
        let id = i as u64 + 1;
        let req = json!({"jsonrpc":"2.0","id":id,"method":"tools/call",
            "params":{"name":name,"arguments":arguments,"_meta":meta}});
        writeln!(stdin, "{req}").unwrap();
        stdin.flush().unwrap();
        loop {
            let v = rx.recv_timeout(Duration::from_secs(30)).expect("no tools/call answer");
            if v["id"].as_u64() == Some(id) {
                out.push(v);
                break;
            }
        }
    }
    drop(stdin);
    let _ = child.kill();
    let _ = child.wait();
    out
}

fn call_greet() -> Value {
    json!({"name": "call_function", "arguments": {"route": "demo:greet", "input": {"name": "x"}}})
}

#[test]
fn a_302_or_303_renders_as_a_success_with_status_and_location() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    for status in [302u16, 303] {
        let host = rt.block_on(redirecting_host(status));
        let r = bridge_calls(&host, vec![call_greet()]).remove(0);
        let result = &r["result"];
        assert_eq!(result["isError"], json!(false), "{status}: {r}");
        assert_eq!(result["structuredContent"]["status"], json!(status), "{status}: {r}");
        assert_eq!(result["structuredContent"]["location"], json!(LANDING), "{status}: {r}");
        let text = result["content"].to_string();
        assert!(text.contains(&format!("HTTP {status}")), "{status}: one `HTTP <status>` line: {r}");
        assert!(!text.contains("resource_link"), "{status}: no resource_link: {r}");
        assert_not_followed(&host, status, "bridge call_function");
    }
}

#[test]
fn a_301_307_or_308_renders_as_an_error_that_names_status_and_location() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    for status in [301u16, 307, 308] {
        let host = rt.block_on(redirecting_host(status));
        let r = bridge_calls(&host, vec![call_greet()]).remove(0);
        assert_eq!(r["result"]["isError"], json!(true), "{status}: {r}");
        let all = r["result"].to_string();
        assert!(all.contains(&status.to_string()) && all.contains(LANDING), "{status}: {r}");
        assert_not_followed(&host, status, "bridge call_function");
    }
}

#[test]
fn the_data_tools_do_not_follow_a_redirect_either() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    for status in STATUSES {
        let host = rt.block_on(redirecting_host(status));
        let _ = bridge_calls(
            &host,
            vec![
                json!({"name": "get_object", "arguments": {"path": "things/a"}}),
                json!({"name": "put_object", "arguments": {"path": "things/b", "value": {"k": "secret-body"}}}),
            ],
        );
        let sent = non_discovery(&host);
        assert!(
            sent.iter().all(|r| !r.path.starts_with(LANDING)),
            "{status}: a data tool followed the redirect: {:?}",
            sent.iter().map(|r| (&r.method, &r.path)).collect::<Vec<_>>()
        );
        assert!(sent.iter().any(|r| r.method == "PUT"), "{status}: the PUT must have been sent");
    }
}

fn call_verb_tool() -> Value {
    json!({"name": "demo__greet", "arguments": {"name": "x"}})
}

#[test]
fn a_verbs_own_tool_renders_302_as_success_and_does_not_follow() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    for status in [302u16, 303] {
        let host = rt.block_on(redirecting_host(status));
        let r = bridge_calls(&host, vec![call_verb_tool()]).remove(0);
        assert_eq!(r["result"]["isError"], json!(false), "{status}: {r}");
        assert_eq!(r["result"]["structuredContent"]["status"], json!(status), "{r}");
        assert_eq!(r["result"]["structuredContent"]["location"], json!(LANDING), "{r}");
        assert_not_followed(&host, status, "verb tool");
    }
    for status in [301u16, 307, 308] {
        let host = rt.block_on(redirecting_host(status));
        let r = bridge_calls(&host, vec![call_verb_tool()]).remove(0);
        assert_eq!(r["result"]["isError"], json!(true), "{status}: {r}");
        assert_not_followed(&host, status, "verb tool");
    }
}

/// Discovery answers with `status` and `Location`; `/moved/...` is the target.
async fn redirecting_discovery_host(status: u16) -> MockHost {
    mock_router(move |req: &CapturedRequest| {
        if req.path.starts_with("/moved/") {
            (200, "content-type: application/json\r\n".into(), DISCOVERY.as_bytes().to_vec())
        } else {
            (status, "location: /moved/.well-known/restact\r\n".into(), Vec::new())
        }
    })
    .await
}

#[test]
fn discovery_with_a_bearer_follows_no_redirect() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    for status in [301u16, 302, 307, 308] {
        let host = rt.block_on(redirecting_discovery_host(status));
        let _ = bridge_calls(&host, vec![call_greet()]);
        let moved: Vec<_> = host.requests().into_iter().filter(|r| r.path.starts_with("/moved/")).collect();
        assert!(
            moved.iter().all(|r| r.header("authorization").is_none()),
            "{status}: the bearer reached the redirect target: {moved:?}"
        );
        assert!(
            host.requests().iter().any(|r| r.header("authorization").is_some()),
            "{status}: the bearer request must have been sent"
        );
    }
}

#[test]
fn an_advertised_openapi_document_that_redirects_is_not_followed_with_the_bearer() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    let mut doc: Value = serde_json::from_str(DISCOVERY).unwrap();
    doc["service"]["openapi"] = json!("/doc/openapi.json");
    let body = doc.to_string();
    let host = rt.block_on(mock_router(move |req: &CapturedRequest| {
        if req.path.starts_with("/.well-known/restact") {
            (200, "content-type: application/json\r\n".into(), body.as_bytes().to_vec())
        } else if req.path.starts_with(LANDING) {
            json_reply(200, &json!({"openapi": "3.1.0", "paths": {}}))
        } else if req.path.starts_with("/doc/openapi.json") {
            (302, format!("location: {LANDING}\r\n"), Vec::new())
        } else {
            json_reply(200, &json!({"ok": true}))
        }
    }));
    let _ = bridge_calls(&host, vec![call_verb_tool()]);
    let reqs = host.requests();
    assert!(
        reqs.iter().any(|r| r.path.starts_with("/doc/openapi.json") && r.header("authorization").is_some()),
        "the caller's document fetch must carry the bearer: {reqs:?}"
    );
    assert!(
        reqs.iter().all(|r| !(r.path.starts_with(LANDING) && r.header("authorization").is_some())),
        "the bearer reached the redirect target: {reqs:?}"
    );
}

#[test]
fn the_get_object_hint_appears_only_for_a_path_get_object_accepts() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    let cases = [
        ("/act/landing/elsewhere", true),
        ("/act/../admin", false),
        ("/act/reports:latest", false),
        ("/act/a%2Fb?x=1", false),
        ("https://other.example/act/x", false),
        ("/other/act/x", false),
    ];
    for (location, hinted) in cases {
        let host = rt.block_on(mock_router(move |req: &CapturedRequest| {
            if req.path.starts_with("/.well-known/restact") {
                (200, "content-type: application/json\r\n".into(), DISCOVERY.as_bytes().to_vec())
            } else {
                (302, format!("location: {location}\r\n"), Vec::new())
            }
        }));
        let r = bridge_calls(&host, vec![call_greet()]).remove(0);
        let text = r["result"]["content"].to_string();
        assert_eq!(text.contains("get_object"), hinted, "{location}: {r}");
        assert_eq!(r["result"]["isError"], json!(false), "{location}: {r}");
    }
}
