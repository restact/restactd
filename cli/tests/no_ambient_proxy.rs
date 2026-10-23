//! restact#588 (T6 review fix, decision 1): `HostClient` never sends an `http://` request through
//! an ambient proxy (`HTTP_PROXY`, `http_proxy`, `ALL_PROXY`, `all_proxy`). The proxy would see
//! the bearer token in the clear, and the CLI and the MCP bridge both attach one.
//!
//! The environment is process-wide, so the tests here are serialised on one mutex.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use restact::host::HostClient;
use restact::testing::{bounded, json_reply, mock_router, MockHost};
use serde_json::json;
use std::sync::Mutex;

static ENV_LOCK: Mutex<()> = Mutex::new(());

const VARS: [&str; 4] = ["HTTP_PROXY", "http_proxy", "ALL_PROXY", "all_proxy"];

async fn host_that_answers_discovery() -> MockHost {
    mock_router(|_| {
        json_reply(
            200,
            &json!({"service": {"version": "1", "features": []}, "verbs": []}),
        )
    })
    .await
}

#[allow(clippy::await_holding_lock)] // the env is process-wide: the lock must span the request
async fn discover_with_proxy_var(var: &str) {
    discover_through_spelling(var, |u| u.to_string()).await;
}

/// `spell` rewrites the target's canonical `http://127.0.0.1:PORT` into another spelling that
/// WHATWG parsing (and so reqwest) still reads as the same `http://` URL.
#[allow(clippy::await_holding_lock)] // the env is process-wide: the lock must span the request
async fn discover_through_spelling(var: &str, spell: fn(&str) -> String) {
    let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let proxy = host_that_answers_discovery().await;
    let target = host_that_answers_discovery().await;
    for v in VARS {
        std::env::remove_var(v);
    }
    std::env::set_var(var, &proxy.url);
    // The client reads the proxy environment when it is built, so build it after the set.
    let client = HostClient::new(&spell(&target.url), None).unwrap();
    let result = bounded(client.with_bearer(Some("secret-bearer")).discover()).await;
    for v in VARS {
        std::env::remove_var(v);
    }
    assert!(
        result.is_ok(),
        "the direct request must succeed: {result:?}"
    );
    assert_eq!(
        proxy.requests().len(),
        0,
        "{var}: an http:// target must bypass the ambient proxy; the proxy saw {:?}",
        proxy
            .requests()
            .iter()
            .map(|r| (
                r.path.clone(),
                r.header("authorization").map(str::to_string)
            ))
            .collect::<Vec<_>>()
    );
    assert_eq!(
        target.requests().len(),
        1,
        "{var}: the request must reach the target directly (this also proves the target mock is the one under test)"
    );
}

#[tokio::test]
async fn http_target_ignores_http_proxy_upper() {
    discover_with_proxy_var("HTTP_PROXY").await;
}

#[tokio::test]
async fn http_target_ignores_http_proxy_lower() {
    discover_with_proxy_var("http_proxy").await;
}

#[tokio::test]
async fn http_target_ignores_all_proxy() {
    discover_with_proxy_var("ALL_PROXY").await;
}

// The proxy decision comes from the parsed URL. These spellings all parse as `http://127.0.0.1:P`,
// so a raw-text check for the `http://` prefix would keep the proxy and show it the bearer.
#[tokio::test]
async fn single_slash_spelling_ignores_the_proxy() {
    discover_through_spelling("HTTP_PROXY", |u| u.replacen("http://", "http:/", 1)).await;
}

#[tokio::test]
async fn no_slash_spelling_ignores_the_proxy() {
    discover_through_spelling("HTTP_PROXY", |u| u.replacen("http://", "http:", 1)).await;
}

#[tokio::test]
async fn backslash_spelling_ignores_the_proxy() {
    discover_through_spelling("HTTP_PROXY", |u| u.replacen("http://", "http:\\\\", 1)).await;
}

#[tokio::test]
async fn leading_control_character_ignores_the_proxy() {
    discover_through_spelling("HTTP_PROXY", |u| format!("\u{1}{u}")).await;
}

#[tokio::test]
async fn upper_case_scheme_ignores_the_proxy() {
    discover_through_spelling("HTTP_PROXY", |u| u.replacen("http://", "HTTP://", 1)).await;
}

// The helper behind the decision: only a URL that parses with an `https` scheme keeps the ambient
// proxy. Everything else, including text that does not parse, fails closed.
#[test]
fn only_a_parsed_https_url_keeps_the_proxy() {
    use restact::host::bypasses_ambient_proxy as bypass;
    for keeps in [
        "https://h.example",
        "HTTPS://h.example:8443/base",
        "https:/h.example",
    ] {
        assert!(!bypass(keeps), "{keeps:?} must keep the proxy");
    }
    for bypasses in [
        "http://h",
        "http:/h",
        "http:h",
        "http:\\\\h",
        "\u{1}http://h",
        " \thttp://h",
        "HTTP://h",
        "ftp://h",
        "not a url",
        "",
        "https://",
    ] {
        assert!(bypass(bypasses), "{bypasses:?} must bypass the proxy");
    }
}
