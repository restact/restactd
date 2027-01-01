//! `restact deploy --if-match <tag>` replaces a verb only while its deployment tag matches (ADR-0108 D15).
//!
//! Drives the real binary against a request-capturing mock host.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use restact::testing::{json_reply, mock_router, problem_reply, CapturedRequest, MockHost};
use serde_json::{json, Value};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicUsize, Ordering};

const DISCOVERY: &str = include_str!("../fixtures/discovery-real.json");
const TOKEN: &str = "verb-conditional-deployment";
const TAG: &str = "\"tag-1\"";

static NEXT: AtomicUsize = AtomicUsize::new(0);

/// A host that advertises the other conditional tokens, and the deployment one if `tagged`.
/// `write_status` is what `POST /act/modules` answers.
async fn host(tagged: bool, write_status: u16) -> MockHost {
    mock_router(move |req| {
        let path = req.path.split('?').next().unwrap_or("");
        if path.starts_with("/.well-known/restact") {
            let mut d: Value = serde_json::from_str(DISCOVERY).unwrap();
            let features = d["service"]["features"].as_array_mut().unwrap();
            features.push(json!("verb-conditional-requests"));
            if tagged {
                features.push(json!(TOKEN));
            }
            json_reply(200, &d)
        } else if req.method == "GET" {
            problem_reply(404, "no such verb")
        } else if write_status == 201 {
            json_reply(201, &json!({}))
        } else {
            problem_reply(write_status, "mock")
        }
    })
    .await
}

fn run_file(url: &str, extra: &[&str], name: &str) -> Output {
    let dir = std::env::temp_dir().join(format!(
        "restact-if-match-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let src = dir.join(name);
    std::fs::write(&src, b"function invoke(i) { return {}; }").unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_restact"))
        .args(["deploy", "--verb", "e2e:v"])
        .args(extra)
        .arg(&src)
        .env_clear()
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env("HOME", &dir)
        .env("RESTACT_CONFIG", dir.join("none.toml"))
        .env("RESTACT_URL", url)
        .output()
        .unwrap();
    let _ = std::fs::remove_dir_all(&dir);
    out
}

fn run(url: &str, extra: &[&str]) -> Output {
    run_file(url, extra, "v.js")
}

fn err(o: &Output) -> String {
    String::from_utf8_lossy(&o.stderr).into_owned()
}

fn writes(h: &MockHost) -> Vec<CapturedRequest> {
    h.requests().into_iter().filter(|r| r.method != "GET").collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn if_match_is_sent_as_given_on_the_deploy_post() {
    for tag in [TAG, "*"] {
        let h = host(true, 201).await;
        let out = run(&h.url, &["--kind", "action", "--if-match", tag]);
        assert!(out.status.success(), "{tag}: {}", err(&out));
        let w = writes(&h);
        assert_eq!(w.len(), 1, "{tag}: {w:?}");
        assert!(w[0].method == "POST" && w[0].path.starts_with("/act/modules"), "{w:?}");
        assert_eq!(w[0].header("if-match"), Some(tag));
        assert_eq!(w[0].header("if-none-match"), None);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_server_without_the_token_is_unsupported_and_nothing_is_sent() {
    // A component needs no discovery read of its own, so the flag has to ask for one.
    for file in ["v.js", "v.wasm"] {
        let h = host(false, 201).await;
        let out = run_file(&h.url, &["--kind", "action", "--if-match", TAG], file);
        assert_eq!(out.status.code(), Some(3), "{file}: {}", err(&out));
        assert!(err(&out).contains(TOKEN) && err(&out).contains("--if-match"), "{file}: {}", err(&out));
        let reqs = h.requests();
        assert!(!reqs.is_empty(), "discovery must have been read");
        assert!(reqs.iter().all(|r| r.path.starts_with("/.well-known/restact")), "{file}: {reqs:?}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn if_match_with_exec_create_only_or_update_is_a_usage_error_before_any_request() {
    let cases: [(&str, &[&str]); 3] = [
        ("--exec", &["--kind", "action", "--exec", "public"]),
        ("--create-only", &["--kind", "action", "--create-only"]),
        ("--update", &["--update"]),
    ];
    for (other, extra) in cases {
        let h = host(true, 201).await;
        let mut args = extra.to_vec();
        args.extend(["--if-match", TAG]);
        let out = run(&h.url, &args);
        let said = err(&out);
        assert_eq!(out.status.code(), Some(2), "{other}: {said}");
        assert!(!said.contains("unexpected argument"), "{other}: --if-match must be a known flag: {said}");
        assert!(said.contains("--if-match") && said.contains(other), "{other}: {said}");
        assert!(h.requests().is_empty(), "{other}: {:?}", h.requests());
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_412_exits_as_the_create_only_412_does() {
    let h = host(true, 412).await;
    let create = run(&h.url, &["--kind", "action", "--create-only"]);
    assert!(!create.status.success());

    let h = host(true, 412).await;
    let out = run(&h.url, &["--kind", "action", "--if-match", TAG]);
    let w = writes(&h);
    assert_eq!(w.len(), 1, "the conditional POST must have been sent, once: {}", err(&out));
    assert_eq!(w[0].header("if-match"), Some(TAG));
    assert_eq!(out.status.code(), create.status.code(), "{}", err(&out));
}

#[tokio::test(flavor = "multi_thread")]
async fn without_the_flag_there_is_no_header_and_no_extra_request() {
    let h = host(true, 201).await;
    let out = run(&h.url, &["--kind", "action"]);
    assert!(out.status.success(), "{}", err(&out));
    let reqs = h.requests();
    let seen: Vec<String> =
        reqs.iter().map(|r| format!("{} {}", r.method, r.path.split('?').next().unwrap_or(""))).collect();
    assert_eq!(seen, ["GET /.well-known/restact", "GET /act/e2e:v/meta", "POST /act/modules"], "{seen:?}");
    assert!(reqs.iter().all(|r| r.header("if-match").is_none()), "{reqs:?}");
}
