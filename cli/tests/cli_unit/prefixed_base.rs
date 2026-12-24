//! `HostClient` against a server whose base URL has a path prefix: discovery is at
//! `<base>/.well-known/restact` and every other request is the base followed by the path, joined
//! as text, with a trailing `/` on the base ignored.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use restact::host::HostClient;
use restact::testing::{json_reply, mock_router, problem_reply};
use serde_json::json;

#[tokio::test]
async fn discovery_and_object_reads_go_under_the_prefix() {
    let host = mock_router(|req| match req.path.as_str() {
        "/restact/.well-known/restact" => {
            json_reply(200, &json!({"service": {"version": "1", "features": []}, "verbs": []}))
        }
        "/restact/act/docs/a" => json_reply(200, &json!({"a": 1})),
        _ => problem_reply(404, "no such route"),
    })
    .await;
    let client = HostClient::new(&format!("{}/restact/", host.url), None).unwrap();
    assert!(client.base_url().ends_with("/restact"), "{}", client.base_url());
    client.with_bearer(None).discover().await.unwrap();
    client.with_bearer(None).read_object("docs/a").await.unwrap();
    let seen: Vec<String> = host.requests().into_iter().map(|r| r.path).collect();
    assert_eq!(seen, vec!["/restact/.well-known/restact", "/restact/act/docs/a"]);
}
