//! `restact rollback` of a verb whose stored code is lost: there is no code tag to send, so it says so and sends
//! `If-Match: *`. Any other failed read of the code still stops it before a write.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};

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

/// The answers of the scripted host that a case changes.
struct Host {
    /// How many `GET …:verb/code` get the problem; a later one gets code with the tag `"live"`.
    failed_reads: usize,
    history: u16,
    rollback: u16,
}

const LOST: Host = Host { failed_reads: usize::MAX, history: 200, rollback: 204 };

/// Run `restact <args>` against a host that answers `GET …:verb/code` with this problem and has a readable history.
async fn run(status: u16, code: &str, detail: &str, args: &'static [&'static str]) -> Ran {
    run_on(LOST, status, code, detail, args).await
}

async fn run_on(host: Host, status: u16, code: &str, detail: &str, args: &'static [&'static str]) -> Ran {
    let mut doc: Value = serde_json::from_str(DISCOVERY).unwrap();
    doc["service"]["features"].as_array_mut().unwrap().push(json!("verb-history"));
    let problem =
        json!({"type": "about:blank", "title": "x", "status": status, "restact_code": code, "detail": detail});
    let history = json!({"sha256": "b".repeat(64), "history": [{"sha256": OLD, "supersededAtUnix": 1}]});
    let reads = AtomicUsize::new(0);
    let h = mock_router(move |req| {
        if req.path.starts_with("/.well-known/restact") {
            json_reply(200, &doc)
        } else if req.path.ends_with("/code") && reads.fetch_add(1, Ordering::SeqCst) >= host.failed_reads {
            (200, "content-type: text/javascript\r\netag: \"live\"\r\n".into(), b"code".to_vec())
        } else if req.path.ends_with("/code") {
            (status, "content-type: application/problem+json\r\n".into(), problem.to_string().into_bytes())
        } else if req.path.ends_with("/history") {
            json_reply(host.history, &history)
        } else {
            (host.rollback, String::new(), Vec::new())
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

/// The warning is no afterthought: it is there when the rollback itself fails.
#[tokio::test(flavor = "multi_thread")]
async fn the_warning_does_not_wait_for_the_rollback_to_succeed() {
    let r = run_on(Host { rollback: 500, ..LOST }, 404, "not-found", "no code stored", ROLLBACK).await;
    assert_eq!(r.sent, [Some("*".to_string())], "{}", r.stderr);
    assert_ne!(r.code, 0, "{}", r.stderr);
    assert!(r.stderr.contains("stored code is lost"), "{}", r.stderr);
}

/// A native verb answers the code read as lost code does, but it has no history: nothing was lost.
#[tokio::test(flavor = "multi_thread")]
async fn a_verb_without_a_history_is_not_said_to_have_lost_its_code() {
    let r = run_on(Host { history: 404, ..LOST }, 404, "not-found", "no code stored", ROLLBACK).await;
    assert!(r.sent.is_empty() && r.code != 0, "{:?}: {}", r.sent, r.stderr);
    assert!(!r.stderr.contains("stored code is lost"), "{}", r.stderr);
}

/// A read that meets a replacement can miss the code once; the next read has the tag.
#[tokio::test(flavor = "multi_thread")]
async fn a_code_read_that_fails_once_keeps_the_race_check() {
    let r = run_on(Host { failed_reads: 1, ..LOST }, 404, "not-found", "no code stored", ROLLBACK).await;
    assert_eq!(r.sent, [Some("\"live\"".to_string())], "{}", r.stderr);
    assert_eq!(r.code, 0, "{}", r.stderr);
    assert!(!r.stderr.contains("stored code is lost"), "{}", r.stderr);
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
