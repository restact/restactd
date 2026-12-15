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
        "/restact/operations/7" | "/restact/v1/operations/7" => {
            json_reply(200, &json!({"name": "operations/7", "done": true}))
        }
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

/// A server that answers any path, so a request the client sends outside the prefix is recorded.
async fn any_path_server() -> MockHost {
    mock_router(|_| json_reply(200, &json!({"name": "operations/7", "done": true}))).await
}

async fn follow_under(host: &MockHost, base_path: &str, location: &str) -> anyhow::Result<Invocation> {
    let client = HostClient::new(&format!("{}{base_path}", host.url), Some("tok".into())).unwrap();
    let request_url = format!("{}{base_path}/v1/conf:run", host.url);
    client
        .with_bearer(Some("tok"))
        .follow_operation(&request_url, Some(location), &json!({"done": false}))
        .await
}

#[tokio::test]
async fn location_and_name_resolution_rules() {
    let cases: &[(&str, Option<&str>, Value, Option<&str>)] = &[
        (
            "root-relative location",
            Some("/restact/operations/7"),
            json!({"name": "operations/7", "done": false}),
            Some("/restact/operations/7"),
        ),
        (
            "relative location resolves against request_url",
            Some("../v1/operations/7"),
            json!({"name": "operations/7", "done": false}),
            Some("/restact/v1/operations/7"),
        ),
        (
            "location wins over disagreeing name",
            Some("/restact/operations/7"),
            json!({"name": "operations/other", "done": false}),
            Some("/restact/operations/7"),
        ),
        (
            "no location joins name to prefixed base as text",
            None,
            json!({"name": "operations/7", "done": false}),
            Some("/restact/operations/7"),
        ),
        (
            "statusUrl and callId never name operation",
            None,
            json!({"callId": "7", "statusUrl": "/restact/operations/7"}),
            None,
        ),
        (
            "statusUrl ignored when location present",
            Some("/restact/operations/7"),
            json!({"name": "operations/7", "statusUrl": "/elsewhere/operations/9", "callId": "9", "done": false}),
            Some("/restact/operations/7"),
        ),
    ];

    for (label, location, started, want_path) in cases {
        let host = server().await;
        let got = follow(&host, *location, started).await;
        match want_path {
            Some(p) => {
                let inv = got.unwrap_or_else(|e| panic!("{label}: unexpected err {e:?}"));
                assert!(matches!(inv, Invocation::Ok { status: 200, .. }), "{label}: expected Ok(200)");
                assert_eq!(paths(&host), vec![*p], "{label}: resolved path");
            }
            None => {
                assert!(got.is_err(), "{label}: expected err");
                assert!(paths(&host).is_empty(), "{label}: nothing requested: {:?}", paths(&host));
            }
        }
    }
}

#[tokio::test]
async fn hostile_operation_names_refused_or_strip_bearer() {
    // 1. Encoded/split/mixed-case dots are refused without making any request.
    let host = server().await;
    for name in [
        "operations/%2e%2e/%2e%2e/other-app/steal",
        "operations/.\t./.\t./other-app/steal",
        "operations/%2E%2E/%2E%2E/other-app/steal",
        "operations/.%2E/.%2e/other-app/steal",
    ] {
        let got = follow(&host, None, &json!({"name": name})).await;
        assert!(got.is_err(), "{name:?} must be refused");
    }
    assert!(paths(&host).is_empty(), "nothing is requested: {:?}", paths(&host));

    // 2. Encoded separators never carry the bearer to another app.
    let host = any_path_server().await;
    let client = HostClient::new(&format!("{}/restact", host.url), Some("tok".into())).unwrap();
    let request_url = format!("{}/restact/v1/conf:run", host.url);
    for name in [
        "operations/..%2F..%2Fother-app/x",
        "operations/..%2f..%2fother-app/x",
        "operations/..%5C..%5Cother-app/x",
    ] {
        let _ = client
            .with_bearer(Some("tok"))
            .follow_operation(&request_url, None, &json!({"name": name, "done": false}))
            .await;
    }
    for r in host.requests() {
        assert_eq!(r.header("authorization"), None, "{} reached with the bearer", r.path);
    }
}

#[tokio::test]
async fn bearer_scoping_across_origin_and_prefix_boundaries() {
    // 1. Same origin keeps bearer; another origin never gets bearer.
    {
        let home = server().await;
        let elsewhere = mock_router(|_| json_reply(200, &json!({"done": true}))).await;
        let started = json!({"name": "operations/7", "done": false});

        follow(&home, Some("/restact/operations/7"), &started).await.unwrap();
        let sent = home.requests();
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].header("authorization"), Some("Bearer tok"), "same origin keeps credential");

        let off_origin = format!("{}/restact/operations/7", elsewhere.url);
        let _ = follow(&home, Some(&off_origin), &started).await;
        let hit = elsewhere.requests();
        assert_eq!(hit.len(), 1, "off-origin reference was requested");
        assert_eq!(hit[0].header("authorization"), None, "credential never sent to another origin");
    }

    // 2. Locations inside the prefix keep the bearer.
    {
        let host = any_path_server().await;
        for location in ["/restact", "/restact/operations/7", "../operations/7"] {
            follow_under(&host, "/restact", location).await.unwrap();
        }
        let sent = host.requests();
        assert_eq!(sent.len(), 3, "every in-prefix reference was requested");
        for r in sent {
            assert_eq!(r.header("authorization"), Some("Bearer tok"), "{} is under the base", r.path);
        }
    }

    // 3. Same-origin locations outside the prefix drop the bearer.
    {
        let host = any_path_server().await;
        let absolute = format!("{}/other-app/collect", host.url);
        let cases = [
            "/other-app/collect",
            "/restactx/operations/7",
            "/restact/../other-app/collect",
            "/restact/%2e%2e/other-app/collect",
            "../../other-app/collect",
            "/",
            absolute.as_str(),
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
            assert_eq!(sent.len(), before + 1, "{location:?} is still requested");
            assert_eq!(
                sent[before].header("authorization"),
                None,
                "{location:?} resolves to {}, outside /restact",
                sent[before].path
            );
        }
    }

    // 4. With no prefix, a same-origin location keeps the bearer.
    {
        let host = any_path_server().await;
        follow_under(&host, "", "/anything/at/all").await.unwrap();
        let sent = host.requests();
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].header("authorization"), Some("Bearer tok"));
    }
}
