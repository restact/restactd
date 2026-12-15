//! restact#588 (T6 review round 3, decision 3): the bridge's OpenAPI document fetch builds its
//! client for the target URL, so an `http://` document is never fetched through an ambient proxy
//! (`HTTP_PROXY`), which would see any bearer in the clear. The fetch function is private to a
//! bin crate, so this drives the real binary: `RESTACT_MCP_OPENAPI` names the document URL and
//! the bridge fetches it at startup.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use restact::testing::{bounded, json_reply, mock_router, MockHost};
use serde_json::json;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

const DISCOVERY: &str = include_str!("../fixtures/discovery-real.json");

/// Answers discovery and `/openapi.json`; anything else is 404.
async fn host() -> MockHost {
    mock_router(|req| {
        if req.path.starts_with("/.well-known/restact") {
            (
                200,
                "content-type: application/json\r\n".to_string(),
                DISCOVERY.as_bytes().to_vec(),
            )
        } else if req.path.starts_with("/openapi.json") {
            json_reply(
                200,
                &json!({"openapi": "3.1.0", "info": {"title": "t", "version": "1"}, "paths": {}}),
            )
        } else {
            json_reply(404, &json!({}))
        }
    })
    .await
}

fn openapi_hits(h: &MockHost) -> usize {
    h.requests()
        .iter()
        // A proxied request line carries the absolute URL, so match anywhere in the target.
        .filter(|r| r.path.contains("/openapi.json"))
        .count()
}

async fn run_bridge(with_proxy: bool) -> (MockHost, MockHost) {
    let target = host().await;
    let proxy = host().await;
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_restact"));
    cmd.arg("mcp");
    cmd.env_clear()
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env("RESTACT_MCP_HOST_URL", &target.url)
        .env("RESTACT_MCP_OPENAPI", format!("{}/openapi.json", target.url))
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    if with_proxy {
        cmd.env("HTTP_PROXY", &proxy.url);
    }
    let mut child = cmd.spawn().expect("spawn restact-mcp");
    // Wait until the document fetch lands somewhere: on the target (direct) or the proxy.
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline && openapi_hits(&target) + openapi_hits(&proxy) == 0 {
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let _ = child.kill();
    let _ = child.wait();
    (target, proxy)
}

// Guard: without a proxy the fetch reaches the target, so the harness sees the fetch at all.
#[tokio::test]
async fn the_document_fetch_reaches_the_target_without_a_proxy() {
    let (target, _proxy) = bounded(run_bridge(false)).await;
    assert_eq!(openapi_hits(&target), 1, "the bridge must fetch the document at startup");
}

#[tokio::test]
async fn an_http_document_url_ignores_http_proxy() {
    let (target, proxy) = bounded(run_bridge(true)).await;
    assert_eq!(
        proxy.requests().len(),
        0,
        "an http:// OpenAPI fetch must bypass the ambient proxy; it saw {:?}",
        proxy.requests().iter().map(|r| r.path.clone()).collect::<Vec<_>>()
    );
    assert_eq!(
        openapi_hits(&target),
        1,
        "the document fetch must reach the target directly (this proves the intercept can fire)"
    );
}
