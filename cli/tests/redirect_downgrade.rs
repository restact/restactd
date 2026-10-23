//! restact#588 (T6 review round 2, decision 2): `HostClient` never follows a redirect from `https`
//! down to `http`. The redirect would carry the request, and the bearer the caller attached, over
//! a cleartext hop. The 3xx is surfaced as the response instead.
//!
//! The policy is a pure function so it can be checked without a TLS fixture:
//! `restact::host::redirect_allowed(from, to) -> bool`, where `from` is the URL just requested and
//! `to` is the redirect target.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use reqwest::Url;
use restact::host::redirect_allowed;
use restact::host::HostClient;
use restact::testing::{bounded, mock_router, MockHost};

fn u(s: &str) -> Url {
    Url::parse(s).unwrap()
}

#[test]
fn https_to_http_is_refused() {
    assert!(!redirect_allowed(
        &u("https://a.example/x"),
        &u("http://a.example/y")
    ));
    assert!(!redirect_allowed(
        &u("https://a.example/x"),
        &u("http://b.example/y")
    ));
    assert!(!redirect_allowed(
        &u("HTTPS://a.example/x"),
        &u("HTTP://127.0.0.1:9/y")
    ));
}

#[test]
fn other_hops_are_allowed() {
    assert!(redirect_allowed(
        &u("https://a.example/x"),
        &u("https://b.example/y")
    ));
    assert!(redirect_allowed(
        &u("http://a.example/x"),
        &u("https://a.example/y")
    ));
    assert!(redirect_allowed(
        &u("http://a.example/x"),
        &u("http://a.example/y")
    ));
}

// Behaviour through the client: an http -> http redirect is still followed (the policy refuses
// only the downgrade), so the guard above is not a "never follow" in disguise.
#[tokio::test]
async fn http_to_http_redirects_are_still_followed() {
    let landing: MockHost = mock_router(|_| {
        restact::testing::json_reply(
            200,
            &serde_json::json!({"service": {"version": "1", "features": []}, "verbs": []}),
        )
    })
    .await;
    let target = landing.url.clone();
    let origin: MockHost = mock_router(move |_| {
        (
            302,
            format!("location: {target}/.well-known/restact\r\n"),
            Vec::new(),
        )
    })
    .await;
    let client = HostClient::new(&origin.url, None).unwrap();
    let result = bounded(client.with_bearer(None).discover()).await;
    assert!(result.is_ok(), "{result:?}");
    assert_eq!(origin.requests().len(), 1);
    assert_eq!(landing.requests().len(), 1);
}
