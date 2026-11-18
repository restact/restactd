//! ADR-0139: a verb the caller may not read or invoke is absent from their discovery, so absence
//! says nothing about whether it is deployed. `restact call` with no `--get`/`--post` then asks the
//! host with a credential-free OPTIONS. A deployed route is invoked with the caller's token (the
//! host's own 401/403 maps to exit 4); a 404 is a not-found failure (exit 1); no usable `Allow`
//! keeps the usage error (exit 2); an explicit flag skips the probe. Drives the real binary.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use restact::testing::{json_reply, mock_router, problem_reply, MockHost};
use serde_json::json;
use std::process::{Command, Stdio};

/// Discovery lists nothing; OPTIONS answers `options`; any other method answers `other`.
async fn host(options: (u16, &'static str), other: u16) -> MockHost {
    mock_router(move |req| {
        if req.path.starts_with("/.well-known/restact") {
            json_reply(200, &json!({"service": {"version": "0.9.0", "features": []}, "verbs": []}))
        } else if req.method == "OPTIONS" {
            (options.0, options.1.to_string(), Vec::new())
        } else if other == 200 {
            json_reply(200, &json!({"ok": true}))
        } else {
            problem_reply(other, "not yours")
        }
    })
    .await
}

fn call(url: &str, extra: &[&str]) -> (Option<i32>, String) {
    // One reused dir under target/, so runs leave nothing behind in the system temp dir.
    let work = std::path::PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("restact-139");
    std::fs::create_dir_all(&work).unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_restact"))
        .env_clear()
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env("HOME", &work)
        .env("RESTACT_CONFIG", work.join("config.toml"))
        .env("RESTACT_TOKEN", "bob-token")
        .args(["call", "--url", url])
        .args(extra)
        .arg("demo:priv")
        .stdin(Stdio::null())
        .output()
        .unwrap();
    (out.status.code(), String::from_utf8_lossy(&out.stderr).into_owned())
}

fn data_requests(h: &MockHost) -> Vec<(String, bool)> {
    h.requests()
        .into_iter()
        .filter(|r| !r.path.starts_with("/.well-known/restact"))
        .map(|r| (r.method.clone(), r.header("authorization").is_some()))
        .collect()
}

async fn run(h: &MockHost, extra: &'static [&'static str]) -> (Option<i32>, String) {
    let url = h.url.clone();
    tokio::task::spawn_blocking(move || call(&url, extra)).await.unwrap()
}

#[tokio::test]
async fn an_unlisted_deployed_action_is_invoked_and_the_hosts_401_is_exit_4() {
    let h = host((200, "allow: POST, OPTIONS\r\n"), 401).await;
    let (code, err) = run(&h, &["--input", "x"]).await;
    assert_eq!(code, Some(4), "stderr: {err}");
    let sent = data_requests(&h);
    assert_eq!(sent[0], ("OPTIONS".to_string(), false), "the probe carries no credential: {sent:?}");
    assert_eq!(sent[1], ("POST".to_string(), true), "the call carries the token: {sent:?}");
}

#[tokio::test]
async fn an_unlisted_deployed_function_is_a_get() {
    let h = host((200, "allow: GET, HEAD, OPTIONS\r\n"), 200).await;
    let (code, err) = run(&h, &[]).await;
    assert_eq!(code, Some(0), "stderr: {err}");
    assert_eq!(data_requests(&h)[1].0, "GET");
}

#[tokio::test]
async fn an_options_404_is_a_not_found_failure_and_sends_nothing_else() {
    let h = host((404, ""), 200).await;
    let (code, err) = run(&h, &[]).await;
    assert_eq!(code, Some(1), "stderr: {err}");
    assert!(err.contains("demo:priv") && err.contains("404"), "{err}");
    assert_eq!(data_requests(&h).len(), 1, "only the probe");
}

#[tokio::test]
async fn an_options_405_keeps_the_usage_error_and_names_the_flags() {
    let h = host((405, ""), 200).await;
    let (code, err) = run(&h, &[]).await;
    assert_eq!(code, Some(2), "stderr: {err}");
    assert!(err.contains("--get") && err.contains("--post"), "{err}");
    assert_eq!(data_requests(&h).len(), 1, "only the probe");
}

#[tokio::test]
async fn an_explicit_flag_skips_the_probe() {
    let h = host((404, ""), 200).await;
    let (code, err) = run(&h, &["--post"]).await;
    assert_eq!(code, Some(0), "stderr: {err}");
    assert_eq!(data_requests(&h), vec![("POST".to_string(), true)]);
}
