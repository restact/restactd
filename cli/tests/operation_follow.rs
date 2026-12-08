//! Following an asynchronous operation against a server whose base URL has a path prefix.
//!
//! The operation is named by the `Location` header (a URI reference, resolved against the URL of the
//! request that started it) or, with no header, by the `name` member of the 202 body
//! (`operations/<id>`, a path joined to the base as text). Neither a `statusUrl` nor a `callId` in
//! the body names one. A bearer goes only to the base URL's own origin.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use restact::host::{HostClient, Invocation};
use restact::testing::{json_reply, mock_router, problem_reply, MockHost};
use serde_json::{json, Value};

async fn server() -> MockHost {
    mock_router(|req| match req.path.as_str() {
        "/restact/operations/7" | "/restact/v1/operations/7" => json_reply(200, &json!({"name": "operations/7", "done": true})),
        _ => problem_reply(404, "no such operation"),
    })
    .await
}

fn paths(host: &MockHost) -> Vec<String> {
    host.requests().into_iter().map(|r| r.path).collect()
}

async fn follow(host: &MockHost, location: Option<&str>, started: &Value) -> anyhow::Result<Invocation> {
    // A trailing slash on the base, as a root URL is often written.
    let client = HostClient::new(&format!("{}/restact/", host.url), Some("tok".into())).unwrap();
    let request_url = format!("{}/restact/v1/conf:run", host.url);
    client.with_bearer(Some("tok")).follow_operation(&request_url, location, started).await
}

#[tokio::test]
async fn a_root_relative_location_is_followed_as_the_server_wrote_it() {
    let host = server().await;
    let started = json!({"name": "operations/7", "done": false});
    let got = follow(&host, Some("/restact/operations/7"), &started).await.unwrap();
    assert!(matches!(got, Invocation::Ok { status: 200, .. }));
    assert_eq!(paths(&host), vec!["/restact/operations/7"], "the prefix is not dropped and not doubled");
}

#[tokio::test]
async fn a_relative_location_resolves_against_the_request_url() {
    let host = server().await;
    let started = json!({"name": "operations/7", "done": false});
    follow(&host, Some("../v1/operations/7"), &started).await.unwrap();
    assert_eq!(paths(&host), vec!["/restact/v1/operations/7"]);
}

#[tokio::test]
async fn location_wins_over_a_name_that_disagrees() {
    let host = server().await;
    let started = json!({"name": "operations/other", "done": false});
    follow(&host, Some("/restact/operations/7"), &started).await.unwrap();
    assert_eq!(paths(&host), vec!["/restact/operations/7"]);
}

#[tokio::test]
async fn with_no_location_the_name_is_joined_to_the_prefixed_base_as_text() {
    let host = server().await;
    let started = json!({"name": "operations/7", "done": false});
    follow(&host, None, &started).await.unwrap();
    assert_eq!(paths(&host), vec!["/restact/operations/7"], "a path joined by reference resolution would drop /restact");
}

#[tokio::test]
async fn a_status_url_or_call_id_never_names_the_operation() {
    let host = server().await;
    let started = json!({"callId": "7", "statusUrl": "/restact/operations/7"});
    let got = follow(&host, None, &started).await;
    assert!(got.is_err(), "no Location and no name: there is no operation to follow");
    assert!(paths(&host).is_empty(), "nothing is requested for a body the client does not read: {:?}", paths(&host));
}

#[tokio::test]
async fn a_status_url_is_ignored_when_a_location_is_present() {
    let host = server().await;
    let started = json!({"name": "operations/7", "statusUrl": "/elsewhere/operations/9", "callId": "9", "done": false});
    follow(&host, Some("/restact/operations/7"), &started).await.unwrap();
    assert_eq!(paths(&host), vec!["/restact/operations/7"]);
}

#[tokio::test]
async fn the_bearer_goes_to_the_base_origin_and_never_to_another() {
    let home = server().await;
    let elsewhere = mock_router(|_| json_reply(200, &json!({"done": true}))).await;
    let started = json!({"name": "operations/7", "done": false});

    follow(&home, Some("/restact/operations/7"), &started).await.unwrap();
    let sent = home.requests();
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].header("authorization"), Some("Bearer tok"), "same origin keeps the credential");

    let off_origin = format!("{}/restact/operations/7", elsewhere.url);
    let _ = follow(&home, Some(&off_origin), &started).await;
    let hit = elsewhere.requests();
    assert_eq!(hit.len(), 1, "the off-origin reference was resolved and requested, so the test is not vacuous");
    assert_eq!(hit[0].header("authorization"), None, "a credential is never sent to another origin");
}

#[tokio::test]
async fn a_name_that_climbs_out_by_encoded_or_split_dots_is_refused() {
    let host = server().await;
    for name in ["operations/%2e%2e/%2e%2e/other-app/steal", "operations/.\t./.\t./other-app/steal"] {
        let got = follow(&host, None, &json!({"name": name})).await;
        assert!(got.is_err(), "{name:?} must be refused");
    }
    assert!(paths(&host).is_empty(), "nothing is requested: {:?}", paths(&host));
}

#[tokio::test]
async fn a_mixed_case_encoded_dot_name_is_refused() {
    let host = server().await;
    for name in ["operations/%2E%2E/%2E%2E/other-app/steal", "operations/.%2E/.%2e/other-app/steal"] {
        let got = follow(&host, None, &json!({"name": name})).await;
        assert!(got.is_err(), "{name:?} must be refused");
    }
    assert!(paths(&host).is_empty(), "nothing is requested: {:?}", paths(&host));
}

/// A server that answers any path, so a request the client sends outside the prefix is recorded.
async fn any_path_server() -> MockHost {
    mock_router(|_| json_reply(200, &json!({"name": "operations/7", "done": true}))).await
}

async fn follow_under(host: &MockHost, base_path: &str, location: &str) -> anyhow::Result<Invocation> {
    let client = HostClient::new(&format!("{}{base_path}", host.url), Some("tok".into())).unwrap();
    let request_url = format!("{}{base_path}/v1/conf:run", host.url);
    client.with_bearer(Some("tok")).follow_operation(&request_url, Some(location), &json!({"done": false})).await
}

#[tokio::test]
async fn a_location_inside_the_prefix_carries_the_bearer() {
    let host = any_path_server().await;
    for location in ["/restact", "/restact/operations/7", "../operations/7"] {
        follow_under(&host, "/restact", location).await.unwrap();
    }
    let sent = host.requests();
    assert_eq!(sent.len(), 3, "every reference was requested");
    for r in sent {
        assert_eq!(r.header("authorization"), Some("Bearer tok"), "{} is under the base", r.path);
    }
}

#[tokio::test]
async fn a_same_origin_location_outside_the_prefix_carries_no_bearer() {
    let host = any_path_server().await;
    let absolute = format!("{}/other-app/collect", host.url);
    // A sibling that merely starts with the prefix, a dot-segment climb and an encoded one are outside too.
    let cases = [
        "/other-app/collect",
        "/restactx/operations/7",
        "/restact/../other-app/collect",
        "/restact/%2e%2e/other-app/collect",
        "../../other-app/collect",
        "/",
        absolute.as_str(),
        // Common proxies decode an encoded separator and route it to another application.
        "/restact/..%2Fother-app/collect",
        "/restact/..%2fother-app/collect",
        "/restact/%2e%2e%2fother-app/collect",
        "/restact%2F..%2Fother-app/collect",
        "/restact/..%5Cother-app/collect",
        "/restact/%2E%2E/other-app/collect",
        "/restact/.%2E/other-app/collect",
    ];
    for location in cases {
        let before = host.requests().len();
        follow_under(&host, "/restact", location).await.unwrap();
        let sent = host.requests();
        assert_eq!(sent.len(), before + 1, "{location:?} is still requested, so the test is not vacuous");
        assert_eq!(sent[before].header("authorization"), None, "{location:?} resolves to {}, outside /restact", sent[before].path);
    }
}

#[tokio::test]
async fn a_name_with_an_encoded_separator_never_carries_the_bearer_to_another_app() {
    let host = any_path_server().await;
    let client = HostClient::new(&format!("{}/restact", host.url), Some("tok".into())).unwrap();
    let request_url = format!("{}/restact/v1/conf:run", host.url);
    for name in ["operations/..%2F..%2Fother-app/x", "operations/..%2f..%2fother-app/x", "operations/..%5C..%5Cother-app/x"] {
        let _ = client.with_bearer(Some("tok")).follow_operation(&request_url, None, &json!({"name": name, "done": false})).await;
    }
    // A refused name sends nothing; a sent request must carry no credential. Either way the other app sees no bearer.
    for r in host.requests() {
        assert_eq!(r.header("authorization"), None, "{} reached with the bearer", r.path);
    }
}

#[tokio::test]
async fn with_no_prefix_a_same_origin_location_keeps_the_bearer() {
    let host = any_path_server().await;
    follow_under(&host, "", "/anything/at/all").await.unwrap();
    let sent = host.requests();
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].header("authorization"), Some("Bearer tok"));
}
