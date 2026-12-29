//! `restact deploy --calls` joins its entries with a raw comma and percent-encodes each entry: the host
//! splits the list on a literal comma before it decodes (ADR-0043), so an encoded separator must not
//! reach it as a raw one, nor a raw one inside an entry.
//!
//! Drives the real binary against a request-capturing mock host and reads the raw query it sent.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use restact::testing::{json_reply, mock_router, MockHost};
use std::process::Command;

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

async fn raw_query(extra: &[&str]) -> String {
    // One directory per call: the tests in this file run as threads of one process.
    static N: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("restact-calls-enc-{}-{n}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let src = dir.join("v.js");
    std::fs::write(&src, b"function invoke(i) { return {}; }").unwrap();
    let h = host().await;
    let mut args = vec!["deploy", "--verb", "e2e:v", "--kind", "action"];
    args.extend_from_slice(extra);
    let src = src.to_str().unwrap().to_string();
    args.push(&src);
    let out = Command::new(env!("CARGO_BIN_EXE_restact"))
        .args(&args)
        .env_clear()
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env("HOME", &dir)
        .env("RESTACT_CONFIG", dir.join("none.toml"))
        .env("RESTACT_URL", &h.url)
        .output()
        .unwrap();
    assert!(out.status.success(), "deploy failed: {}", String::from_utf8_lossy(&out.stderr));
    let posts: Vec<_> =
        h.requests().into_iter().filter(|r| r.method == "POST" && r.path.starts_with("/act/modules")).collect();
    assert_eq!(posts.len(), 1, "{posts:?}");
    let _ = std::fs::remove_dir_all(&dir);
    posts[0].path.split_once('?').map_or("", |(_, q)| q).to_string()
}

fn calls_param(q: &str) -> &str {
    q.split('&').find_map(|p| p.strip_prefix("calls=")).unwrap_or_else(|| panic!("no calls in {q}"))
}

#[tokio::test(flavor = "multi_thread")]
async fn entries_are_encoded_one_by_one_and_joined_with_a_raw_comma() {
    let q = raw_query(&["--calls", "demo:greet", "--calls", "demo:wave"]).await;
    assert_eq!(calls_param(&q), "demo%3Agreet,demo%3Awave", "{q}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_comma_delimited_value_is_still_two_entries() {
    let q = raw_query(&["--calls", "demo:greet,demo:wave"]).await;
    assert_eq!(calls_param(&q), "demo%3Agreet,demo%3Awave", "{q}");
}
