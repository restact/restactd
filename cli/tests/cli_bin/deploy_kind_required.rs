//! `restact deploy` states the verb's kind, which the host has no default for. Only `--update`, which replaces the
//! code of a deployed verb, goes without `--kind`.
//!
//! Drives the real binary against a request-capturing mock host.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use restact::testing::{json_reply, mock_router, MockHost};
use std::process::{Command, Output};

const DISCOVERY: &str = include_str!("../fixtures/discovery-real.json");

async fn host() -> MockHost {
    mock_router(|req| {
        if req.path.starts_with("/.well-known/restact") {
            json_reply(200, &serde_json::from_str(DISCOVERY).unwrap())
        } else {
            json_reply(201, &serde_json::json!({}))
        }
    })
    .await
}

/// Runs `restact deploy --verb e2e:v <extra> v.js` in a directory of its own.
async fn deploy(tag: &str, extra: &[&str]) -> (Output, MockHost) {
    let dir = std::env::temp_dir().join(format!("restact-kind-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let src = dir.join("v.js");
    std::fs::write(&src, b"function invoke(i) { return {}; }").unwrap();
    let h = host().await;
    let out = Command::new(env!("CARGO_BIN_EXE_restact"))
        .args(["deploy", "--verb", "e2e:v"])
        .args(extra)
        .arg(&src)
        .env_clear()
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env("HOME", &dir)
        .env("RESTACT_CONFIG", dir.join("none.toml"))
        .env("RESTACT_URL", &h.url)
        .output()
        .unwrap();
    let _ = std::fs::remove_dir_all(&dir);
    (out, h)
}

async fn assert_refused_unsent(tag: &str, extra: &[&str]) {
    let (out, h) = deploy(tag, extra).await;
    let err = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(2), "a deploy without --kind is a usage error: {err}");
    assert!(err.contains("--kind"), "the refusal names the flag: {err}");
    assert!(h.requests().is_empty(), "nothing may be sent: {:?}", h.requests());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_deploy_without_kind_is_refused_before_anything_is_sent() {
    assert_refused_unsent("plain", &[]).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_create_only_deploy_without_kind_is_refused_before_anything_is_sent() {
    assert_refused_unsent("create", &["--create-only"]).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_deploy_with_kind_sends_it() {
    for kind in ["function", "action"] {
        let (out, h) = deploy(kind, &["--kind", kind]).await;
        assert!(out.status.success(), "{kind}: {}", String::from_utf8_lossy(&out.stderr));
        let want = format!("kind={kind}");
        let sent = h.requests().iter().any(|r| r.method == "POST" && r.path.contains(&want));
        assert!(sent, "{kind}: {:?}", h.requests());
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn an_update_needs_no_kind() {
    let (out, h) = deploy("update", &["--update"]).await;
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let put = h.requests().iter().any(|r| r.method == "PUT" && r.path.ends_with("/code"));
    assert!(put, "{:?}", h.requests());
}
