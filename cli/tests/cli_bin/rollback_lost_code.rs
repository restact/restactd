//! `restact rollback` of a verb whose stored code is lost: there is no code tag to send, so it says so and sends
//! `If-Match: *`. Any other failed read of the code still stops it before a write.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::process::Command;

use restact::testing::{json_reply, mock_router};
use serde_json::{json, Value};

const DISCOVERY: &str = include_str!("../fixtures/discovery-real.json");
const OLD: &str = "aaaa22aaaa22aaaa22aaaa22aaaa22aaaa22aaaa22aaaa22aaaa22aaaa22aaaa";

struct Ran {
    code: i32,
    stderr: String,
    /// The `If-Match` of each rollback sent.
    sent: Vec<Option<String>>,
}

/// Run `restact <args>` against a host that answers `GET …:verb/code` with this problem and has a readable history.
async fn run(status: u16, code: &str, detail: &str, args: &'static [&'static str]) -> Ran {
    let mut doc: Value = serde_json::from_str(DISCOVERY).unwrap();
    doc["service"]["features"].as_array_mut().unwrap().push(json!("verb-history"));
    let problem =
        json!({"type": "about:blank", "title": "x", "status": status, "restact_code": code, "detail": detail});
    let history = json!({"sha256": "b".repeat(64), "history": [{"sha256": OLD, "supersededAtUnix": 1}]});
    let h = mock_router(move |req| {
        if req.path.starts_with("/.well-known/restact") {
            json_reply(200, &doc)
        } else if req.path.ends_with("/code") {
            (status, "content-type: application/problem+json\r\n".into(), problem.to_string().into_bytes())
        } else if req.path.ends_with("/history") {
            json_reply(200, &history)
        } else {
            (204, String::new(), Vec::new())
        }
    })
    .await;
    let url = h.url.clone();
    let out = tokio::task::spawn_blocking(move || {
        Command::new(env!("CARGO_BIN_EXE_restact"))
            .args(args)
            .env_clear()
            .env("PATH", std::env::var("PATH").unwrap_or_default())
            .env("HOME", "/nonexistent")
            .env("RESTACT_CONFIG", "/nonexistent/config.toml")
            .env("RESTACT_URL", url)
            .output()
            .unwrap()
    })
    .await
    .unwrap();
    let sent = h
        .requests()
        .iter()
        .filter(|r| r.method == "POST" && r.path.ends_with("/rollback"))
        .map(|r| r.header("if-match").map(str::to_string))
        .collect();
    Ran { code: out.status.code().unwrap_or(-1), stderr: String::from_utf8(out.stderr).unwrap(), sent }
}

const ROLLBACK: &[&str] = &["rollback", "docs:sum", "--to", "1", "--yes"];

#[tokio::test(flavor = "multi_thread")]
async fn a_rollback_over_lost_code_warns_and_matches_any_version() {
    for detail in ["no source stored", "no code stored"] {
        let r = run(404, "not-found", detail, ROLLBACK).await;
        assert_eq!(r.sent, [Some("*".to_string())], "{detail}: {}", r.stderr);
        assert_eq!(r.code, 0, "{detail}: {}", r.stderr);
        for want in ["stored code is lost", "cannot detect"] {
            assert!(r.stderr.contains(want), "{detail}: no {want:?} in {:?}", r.stderr);
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn any_other_failed_code_read_sends_no_rollback() {
    for (status, code, detail) in [
        (404, "not-found", "no verb deployed at 'docs:sum'"),
        (404, "not-found", "it says no code stored somewhere"),
        (404, "other", "no code stored"),
        (403, "forbidden", "no code stored"),
        (503, "unavailable", "no source stored"),
    ] {
        let r = run(status, code, detail, ROLLBACK).await;
        assert!(r.sent.is_empty(), "{status} {code} {detail:?} sent a rollback: {:?}", r.sent);
        assert_ne!(r.code, 0, "{status} {code} {detail:?}");
        assert!(!r.stderr.contains("stored code is lost"), "{status} {code} {detail:?}: {}", r.stderr);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_get_of_lost_code_does_not_blame_the_property_name() {
    const HINT: &str = "name verb properties differently";
    let lost = run(404, "not-found", "no source stored", &["get", "docs:sum/code"]).await;
    assert!(lost.code != 0 && lost.stderr.contains("no source stored"), "{}", lost.stderr);
    assert!(!lost.stderr.contains(HINT), "{}", lost.stderr);
    let absent = run(404, "not-found", "no verb deployed at 'docs:sum'", &["get", "docs:sum/code"]).await;
    assert!(absent.stderr.contains(HINT), "control: {}", absent.stderr);
}
