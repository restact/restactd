//! `restact call --input` on a function: a function takes its input as `?input=` or as a GET body (docs/http-api.md,
//! "Run a function"), never both. `--input` goes in the query, `--input-file` and stdin in the body, an explicit
//! `--query input=...` beside any of them is a usage error, and nothing tells the user to use `--post` on a function.
//!
//! Drives the real binary against a request-capturing mock host.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use crate::kill_on_drop::SpawnOwned as _;
use restact::testing::{json_reply, mock_router, MockHost};
use serde_json::{json, Value};
use std::io::Write;
use std::process::{Command, Output, Stdio};

fn discovery(kind: &str) -> Value {
    json!({"service": {"version": "0.9.0", "features": []}, "verbs": [
        {"route": "demo:shout", "verb": {"kind": kind, "name": "shout", "binding": "none",
            "sourceMediaType": "application/wasm"}}]})
}

async fn host(kind: &str) -> MockHost {
    let doc = discovery(kind);
    mock_router(move |req| {
        if req.path.starts_with("/.well-known/restact") {
            json_reply(200, &doc)
        } else {
            json_reply(200, &json!({"ok": true}))
        }
    })
    .await
}

fn work() -> std::path::PathBuf {
    let dir = std::path::PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("restact-2197");
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// Runs `restact call --url URL demo:shout ARGS` with `stdin` piped in.
fn call(url: &str, args: &[&str], stdin: &[u8]) -> Output {
    let w = work();
    let mut child = Command::new(env!("CARGO_BIN_EXE_restact"))
        .env_clear()
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env("HOME", &w)
        .env("RESTACT_CONFIG", w.join("config.toml"))
        .args(["call", "--url", url, "demo:shout"])
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn_owned()
        .unwrap();
    let mut sink = child.stdin.take().unwrap();
    let _ = sink.write_all(stdin);
    drop(sink);
    child.wait_with_output().unwrap()
}

fn data_requests(h: &MockHost) -> Vec<restact::testing::CapturedRequest> {
    h.requests().into_iter().filter(|r| !r.path.starts_with("/.well-known/restact")).collect()
}

fn stderr(o: &Output) -> String {
    String::from_utf8_lossy(&o.stderr).into_owned()
}

fn sent_nothing(h: &MockHost) {
    assert!(
        h.requests().iter().any(|r| r.path.starts_with("/.well-known/restact")),
        "discovery was never fetched, so a refusal came from somewhere else"
    );
    assert!(data_requests(h).is_empty(), "nothing may reach the route: {:?}", data_requests(h));
}

#[tokio::test(flavor = "multi_thread")]
async fn input_on_a_function_is_the_encoded_input_query_with_no_body() {
    let h = host("function").await;
    let url = h.url.clone();
    let out = tokio::task::spawn_blocking(move || call(&url, &["--input", "a b&c=d"], b"")).await.unwrap();
    assert_eq!(out.status.code(), Some(0), "stderr: {}", stderr(&out));
    let sent = data_requests(&h);
    assert_eq!(sent.len(), 1, "{sent:?}");
    assert_eq!(sent[0].method, "GET");
    assert_eq!(sent[0].path, "/act/demo:shout?input=a%20b%26c%3Dd");
    assert!(sent[0].body.is_empty(), "the input is in the query, so the body is empty: {:?}", sent[0].body);
}

#[tokio::test(flavor = "multi_thread")]
async fn input_file_on_a_function_is_the_get_body_with_the_files_content_type() {
    let f = work().join("input.json");
    std::fs::write(&f, br#"{"n":1}"#).unwrap();
    let h = host("function").await;
    let url = h.url.clone();
    let path = f.to_str().unwrap().to_string();
    let out = tokio::task::spawn_blocking(move || call(&url, &["--input-file", &path], b"")).await.unwrap();
    assert_eq!(out.status.code(), Some(0), "stderr: {}", stderr(&out));
    let sent = data_requests(&h);
    assert_eq!(sent.len(), 1, "{sent:?}");
    assert_eq!(sent[0].method, "GET");
    assert_eq!(sent[0].path, "/act/demo:shout", "a body input sends no ?input=");
    assert_eq!(sent[0].body, br#"{"n":1}"#);
    assert_eq!(sent[0].header("content-type"), Some("application/json"));
}

#[tokio::test(flavor = "multi_thread")]
async fn stdin_on_a_function_is_the_get_body_typed_from_its_content() {
    for (bytes, ct) in [(&b"plain words"[..], "text/plain"), (&br#"{"n":2}"#[..], "application/json")] {
        let h = host("function").await;
        let url = h.url.clone();
        let out = tokio::task::spawn_blocking(move || call(&url, &["-"], bytes)).await.unwrap();
        assert_eq!(out.status.code(), Some(0), "stderr: {}", stderr(&out));
        let sent = data_requests(&h);
        assert_eq!(sent.len(), 1, "{sent:?}");
        assert_eq!(sent[0].method, "GET");
        assert_eq!(sent[0].path, "/act/demo:shout");
        assert_eq!(sent[0].body, bytes);
        assert_eq!(sent[0].header("content-type"), Some(ct));
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn an_explicit_input_query_beside_any_input_flag_is_a_usage_error_naming_both() {
    let f = work().join("conflict.txt");
    std::fs::write(&f, b"x").unwrap();
    let file = f.to_str().unwrap().to_string();
    let cases: Vec<(Vec<String>, &str)> = vec![
        (vec!["--query".into(), "input=x".into(), "--input".into(), "y".into()], "--input"),
        (vec!["--query".into(), "input=x".into(), "--input-file".into(), file], "--input-file"),
        (vec!["--query".into(), "input=x".into(), "-".into()], "stdin"),
    ];
    for (args, flag) in cases {
        let h = host("function").await;
        let url = h.url.clone();
        let a = args.clone();
        let out = tokio::task::spawn_blocking(move || {
            let refs: Vec<&str> = a.iter().map(String::as_str).collect();
            call(&url, &refs, b"stdin")
        })
        .await
        .unwrap();
        let err = stderr(&out);
        assert_eq!(out.status.code(), Some(2), "{args:?}: stderr: {err}");
        assert!(err.contains("--query") && err.contains(flag), "{args:?}: the refusal must name both: {err}");
        assert!(!err.contains("--post"), "{args:?}: a function is never pointed at --post: {err}");
        sent_nothing(&h);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn no_message_for_a_function_suggests_post() {
    let f = work().join("nopost.txt");
    std::fs::write(&f, b"x").unwrap();
    let file = f.to_str().unwrap().to_string();
    for args in [vec!["--input", "x"], vec!["--input-file", file.as_str()], vec!["-"]] {
        let h = host("function").await;
        let url = h.url.clone();
        let owned: Vec<String> = args.iter().map(|s| s.to_string()).collect();
        let out = tokio::task::spawn_blocking(move || {
            let refs: Vec<&str> = owned.iter().map(String::as_str).collect();
            call(&url, &refs, b"x")
        })
        .await
        .unwrap();
        let all = format!("{}{}", stderr(&out), String::from_utf8_lossy(&out.stdout));
        assert!(!all.contains("--post"), "{args:?}: {all}");
        assert_eq!(out.status.code(), Some(0), "{args:?}: {all}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn an_action_still_posts_its_input_as_the_body() {
    let h = host("action").await;
    let url = h.url.clone();
    let out = tokio::task::spawn_blocking(move || call(&url, &["--input", r#"{"t":1}"#], b"")).await.unwrap();
    assert_eq!(out.status.code(), Some(0), "stderr: {}", stderr(&out));
    let sent = data_requests(&h);
    assert_eq!(sent.len(), 1, "{sent:?}");
    assert_eq!(sent[0].method, "POST");
    assert_eq!(sent[0].path, "/act/demo:shout", "an action's input is never a query parameter");
    assert_eq!(sent[0].body, br#"{"t":1}"#);
    assert_eq!(sent[0].header("content-type"), Some("application/json"));
}

#[tokio::test(flavor = "multi_thread")]
async fn an_input_query_alone_on_a_function_still_works() {
    let h = host("function").await;
    let url = h.url.clone();
    let out = tokio::task::spawn_blocking(move || call(&url, &["--query", "input=x"], b"")).await.unwrap();
    assert_eq!(out.status.code(), Some(0), "stderr: {}", stderr(&out));
    let sent = data_requests(&h);
    assert_eq!(sent.len(), 1, "{sent:?}");
    assert_eq!(sent[0].method, "GET");
    assert_eq!(sent[0].path, "/act/demo:shout?input=x");
    assert!(sent[0].body.is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn an_input_too_long_for_the_request_target_points_at_input_file() {
    let h = host("function").await;
    let url = h.url.clone();
    let big = "a".repeat(70_000);
    let out = tokio::task::spawn_blocking(move || call(&url, &["--input", &big], b"")).await.unwrap();
    let err = stderr(&out);
    assert_eq!(out.status.code(), Some(2), "stderr: {}", &err[..err.len().min(400)]);
    assert!(err.contains("--input-file"), "{}", &err[..err.len().min(400)]);
    sent_nothing(&h);
}
