//! restact#630: `restact call` must not let discovery's listing order decide the HTTP method.
//! When the same exact route is listed twice with different kinds, the call is refused (exit 2),
//! naming both entries and the `--get` / `--post` escape; entries that agree still resolve, and an
//! explicit flag still works. Drives the real binary against a mock host.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use restact::testing::{json_reply, mock_router, MockHost};
use serde_json::{json, Value};
use std::process::{Command, Stdio};

fn verb(route: &str, kind: &str) -> Value {
    json!({"route": route, "verb": {"kind": kind, "name": "shout", "binding": "none",
        "sourceMediaType": "application/wasm"}})
}

fn discovery(verbs: Vec<Value>) -> Value {
    json!({"service": {"version": "0.9.0", "features": []}, "verbs": verbs})
}

async fn host(verbs: Vec<Value>) -> MockHost {
    let doc = discovery(verbs);
    mock_router(move |req| {
        if req.path.starts_with("/.well-known/restact") {
            json_reply(200, &doc)
        } else {
            json_reply(200, &json!({"ok": true}))
        }
    })
    .await
}

fn call(url: &str, extra: &[&str]) -> (Option<i32>, String, String) {
    // One reused dir under target/, so runs leave nothing behind in the system temp dir.
    let work = std::path::PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("restact-630");
    std::fs::create_dir_all(&work).unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_restact"))
        .env_clear()
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env("HOME", &work)
        .env("RESTACT_CONFIG", work.join("config.toml"))
        .args(["call", "--url", url])
        .args(extra)
        .arg("demo:shout")
        .stdin(Stdio::null())
        .output()
        .unwrap();
    (
        out.status.code(),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

fn data_requests(h: &MockHost) -> Vec<String> {
    h.requests()
        .into_iter()
        .filter(|r| !r.path.starts_with("/.well-known/restact"))
        .map(|r| format!("{} {}", r.method, r.path))
        .collect()
}

#[tokio::test]
async fn exact_routes_that_disagree_on_kind_refuse_in_either_listing_order() {
    for order in [["function", "action"], ["action", "function"]] {
        let h = host(vec![
            verb("demo:shout", order[0]),
            verb("demo:shout", order[1]),
        ])
        .await;
        let url = h.url.clone();
        let (code, _out, err) = tokio::task::spawn_blocking(move || call(&url, &[]))
            .await
            .unwrap();
        assert_eq!(code, Some(2), "{order:?}: wanted exit 2; stderr: {err}");
        assert!(
            err.contains("demo:shout"),
            "{order:?}: the refusal must name the route: {err}"
        );
        assert!(
            err.contains("--get") && err.contains("--post"),
            "{order:?}: the refusal must name the flags: {err}"
        );
        assert!(
            err.contains("function") && err.contains("action"),
            "{order:?}: the refusal must name both entries' kinds: {err}"
        );
        assert!(
            h.requests()
                .iter()
                .any(|r| r.path.starts_with("/.well-known/restact")),
            "{order:?}: discovery was never fetched, so the refusal came from somewhere else"
        );
        assert!(
            data_requests(&h).is_empty(),
            "{order:?}: a refused call must send nothing to the route: {:?}",
            data_requests(&h)
        );
    }
}

#[tokio::test]
async fn an_explicit_flag_still_resolves_a_kind_conflict() {
    let h = host(vec![
        verb("demo:shout", "function"),
        verb("demo:shout", "action"),
    ])
    .await;
    let url = h.url.clone();
    let (code, _o, err) = tokio::task::spawn_blocking(move || call(&url, &["--post"]))
        .await
        .unwrap();
    assert_eq!(code, Some(0), "stderr: {err}");
    assert_eq!(data_requests(&h), vec!["POST /v1/demo:shout".to_string()]);
}

#[tokio::test]
async fn exact_routes_that_agree_on_kind_still_resolve() {
    let h = host(vec![
        verb("demo:shout", "action"),
        verb("demo:shout", "action"),
    ])
    .await;
    let url = h.url.clone();
    let (code, _o, err) = tokio::task::spawn_blocking(move || call(&url, &[]))
        .await
        .unwrap();
    assert_eq!(code, Some(0), "stderr: {err}");
    assert_eq!(data_requests(&h), vec!["POST /v1/demo:shout".to_string()]);
}
