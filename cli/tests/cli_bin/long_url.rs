//! A request whose URL is over the 65,534-byte limit is a usage error that sends nothing, on every command,
//! not an opaque "cannot reach".
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use restact::testing::{json_reply, mock_router, CapturedRequest, MockHost};
use serde_json::json;
use std::process::{Command, Output};

const LIMIT: usize = 65_534;

async fn host() -> MockHost {
    let doc = json!({
        "service": {"version": "0.9.0", "features":
            ["object-listing", "object-listing-prefix", "object-query", "data-plane", "event-subscriptions"]},
        "verbs": [{"route": "demo:shout", "verb": {"kind": "function", "name": "shout", "binding": "none",
            "sourceMediaType": "application/wasm"}}]});
    mock_router(move |req| {
        if req.path.starts_with("/.well-known/restact") {
            json_reply(200, &doc)
        } else {
            json_reply(200, &json!({"objects": []}))
        }
    })
    .await
}

fn run(url: &str, args: &[&str]) -> Output {
    let home = std::path::PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("restact-1421");
    std::fs::create_dir_all(&home).unwrap();
    Command::new(env!("CARGO_BIN_EXE_restact"))
        .args(args)
        .env_clear()
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env("HOME", &home)
        .env("RESTACT_CONFIG", home.join("none.toml"))
        .env("RESTACT_URL", url)
        .output()
        .unwrap()
}

fn data_requests(h: &MockHost) -> Vec<CapturedRequest> {
    h.requests().into_iter().filter(|r| !r.path.starts_with("/.well-known/restact")).collect()
}

/// Exit 2 with the size message, never a value and never a transport error; only discovery reached the host.
fn assert_refused(what: &str, out: &Output, h: &MockHost, field: Option<&str>) {
    let err = String::from_utf8_lossy(&out.stderr);
    let shown: String = err.chars().take(400).collect();
    assert_eq!(out.status.code(), Some(2), "{what}: {shown}");
    assert!(err.contains("65534") || err.contains("65,534"), "{what}: names the limit: {shown}");
    assert!(err.contains("Nothing was sent"), "{what}: {shown}");
    assert!(!err.contains("cannot reach"), "{what}: {shown}");
    assert!(!err.contains(&"a".repeat(100)), "{what}: a value is never printed: {shown}");
    match field {
        Some(f) => assert!(err.contains(&format!("largest field is {f} (")), "{what}: names {f}: {shown}"),
        None => assert!(!err.contains("largest field"), "{what}: a path is no query field: {shown}"),
    }
    assert!(data_requests(h).is_empty(), "{what}: nothing may be sent: {} requests", data_requests(h).len());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_call_query_is_sent_at_the_limit_and_refused_one_byte_over() {
    let h = host().await;
    let fits = LIMIT - h.url.len() - "/act/demo:shout?input=".len();
    let out = run(&h.url, &["call", "demo:shout", "--query", &format!("input={}", "a".repeat(fits))]);
    assert_eq!(out.status.code(), Some(0), "{}", String::from_utf8_lossy(&out.stderr));
    let sent = data_requests(&h);
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].path.len(), LIMIT - h.url.len());

    let h = host().await;
    let fits = LIMIT - h.url.len() - "/act/demo:shout?input=".len();
    let out = run(&h.url, &["call", "demo:shout", "--query", &format!("input={}", "a".repeat(fits + 1))]);
    assert_refused("call --query", &out, &h, Some("input"));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_listing_with_an_over_long_prefix_or_filter_is_refused_naming_it() {
    let long = "a".repeat(70_000);
    let prefix = format!("{long}/");
    let filter = format!("title={long}");
    for (field, value) in [("prefix", &prefix), ("filter", &filter)] {
        let h = host().await;
        let flag = format!("--{field}");
        let out = run(&h.url, &["ls", "objects", &flag, value]);
        assert_refused(field, &out, &h, Some(field));
    }
}

/// The three ways a request leaves the client: an ordinary one, the unauthenticated route probe for a verb
/// discovery does not list, and an event stream.
#[tokio::test(flavor = "multi_thread")]
async fn an_over_long_path_is_refused_without_naming_a_field() {
    let object = format!("demo/{}", "a".repeat(70_000));
    let verb = format!("{object}:other");
    for args in [["get", &object].to_vec(), ["call", &verb].to_vec(), ["events", "tail", &object].to_vec()] {
        let h = host().await;
        let out = run(&h.url, &args);
        assert_refused(args[0], &out, &h, None);
    }
    // A short query beside the long route is not what to shorten.
    let h = host().await;
    let out = run(&h.url, &["call", &verb, "--get", "--query", "a=b"]);
    assert_refused("call --get --query", &out, &h, None);
}
