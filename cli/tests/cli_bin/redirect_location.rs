//! The sentence for a redirect the command does not follow names the target without the parts that
//! carry credentials: userinfo, query and fragment.
//!
//! Drives the real binary against a stub host.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::process::Command;

use restact::problem::SYNTHESIZED_DETAIL_LIMIT;
use restact::testing::{json_reply, mock_router, CapturedRequest, MockHost};
use serde_json::{json, Value};

const DISCOVERY: &str = include_str!("../fixtures/discovery-real.json");
/// In every userinfo, query and fragment below; none of it may reach the terminal.
const SECRET: &str = "zz-secret";
const WITH_SECRETS: &str = "http://zz-secret-user:zz-secret-pw@other.example/land?sig=zz-secret-q#zz-secret-frag";
const STRIPPED: &str = "http://other.example/land";

/// Discovery lists an action that may not redirect and one that may; every other request answers
/// `status` with `location`.
async fn host(status: u16, location: Option<String>) -> MockHost {
    let mut doc: Value = serde_json::from_str(DISCOVERY).unwrap();
    let features = doc["service"]["features"].as_array_mut().unwrap();
    features.push(json!("verb-http-handler"));
    features.push(json!("event-subscriptions"));
    let entry = |route: &str, redirects: &str| {
        let name = route.rsplit(':').next().unwrap();
        let http = json!({"requestHeaders": [], "produces": ["application/json"], "redirects": redirects});
        let verb = json!({"name": name, "kind": "action", "binding": "none",
            "sourceMediaType": "application/wasm", "httpVerb": http});
        json!({"route": route, "verb": verb})
    };
    doc["verbs"] = json!([entry("hv:stay", "none"), entry("hv:go", "same-origin")]);
    mock_router(move |req: &CapturedRequest| {
        if req.path.starts_with("/.well-known/restact") {
            json_reply(200, &doc)
        } else {
            let head = location.as_ref().map(|l| format!("location: {l}\r\n")).unwrap_or_default();
            (status, head, Vec::new())
        }
    })
    .await
}

struct Run {
    code: Option<i32>,
    stdout: String,
    stderr: String,
}

/// Runs `restact args` against `h` and checks that the request under test reached it.
async fn run(h: &MockHost, args: &'static [&'static str]) -> Run {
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
    assert!(h.requests().iter().any(|r| r.path.starts_with("/act/")), "the redirected request was never sent");
    Run {
        code: out.status.code(),
        stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
    }
}

fn sentence(status: u16, to: Option<&str>) -> String {
    let to = to.map(|t| format!(" to {t}")).unwrap_or_default();
    format!("the server answered {status} and redirects{to}; restact does not follow redirects")
}

/// Messages here are fixed text: a failure must not echo what it is checking for.
fn assert_plain(r: &Run, status: u16, to: Option<&str>) {
    assert!(!r.stderr.contains(SECRET) && !r.stdout.contains(SECRET), "part of the Location was printed");
    assert_eq!(r.code, Some(1), "exit code");
    assert!(r.stderr == format!("restact: {}\n", sentence(status, to)), "stderr is not the expected sentence");
}

fn assert_envelope(r: &Run, status: u16, to: Option<&str>) {
    assert!(!r.stderr.contains(SECRET) && !r.stdout.contains(SECRET), "part of the Location was printed");
    assert_eq!(r.code, Some(1), "exit code");
    let Ok(got) = serde_json::from_str::<Value>(&r.stdout) else { panic!("stdout is not one JSON document") };
    let want = json!({"error": {"exit": 1, "status": status, "message": sentence(status, to)}});
    assert!(got == want, "the error envelope is not the expected one");
}

// ---- an answer that is not the verb's own, read by every command ----

#[tokio::test]
async fn a_command_names_the_target_without_userinfo_query_or_fragment() {
    let h = host(307, Some(WITH_SECRETS.into())).await;
    assert_plain(&run(&h, &["get", "things/a"]).await, 307, Some(STRIPPED));
}

#[tokio::test]
async fn the_json_envelope_of_that_error_is_stripped_too() {
    let h = host(307, Some(WITH_SECRETS.into())).await;
    assert_envelope(&run(&h, &["--json", "get", "things/a"]).await, 307, Some(STRIPPED));
}

#[tokio::test]
async fn the_event_stream_error_names_the_stripped_target() {
    let h = host(307, Some(WITH_SECRETS.into())).await;
    assert_plain(&run(&h, &["events", "tail", "things/a"]).await, 307, Some(STRIPPED));
}

#[tokio::test]
async fn the_event_stream_json_envelope_is_stripped_too() {
    let h = host(307, Some(WITH_SECRETS.into())).await;
    assert_envelope(&run(&h, &["--json", "events", "tail", "things/a"]).await, 307, Some(STRIPPED));
}

// ---- a 303 the verb's discovery entry does not admit ----

#[tokio::test]
async fn an_unadmitted_303_names_the_stripped_target() {
    let h = host(303, Some(WITH_SECRETS.into())).await;
    assert_plain(&run(&h, &["call", "hv:stay", "--post"]).await, 303, Some(STRIPPED));
}

#[tokio::test]
async fn an_unadmitted_303_has_a_stripped_json_envelope() {
    let h = host(303, Some(WITH_SECRETS.into())).await;
    assert_envelope(&run(&h, &["--json", "call", "hv:stay", "--post"]).await, 303, Some(STRIPPED));
}

// ---- what the target resolves to ----

#[tokio::test]
async fn a_relative_location_is_resolved_against_the_url_that_answered() {
    for (status, args) in
        [(307, &["get", "things/a"] as &'static [&'static str]), (303, &["call", "hv:stay", "--post"])]
    {
        let h = host(status, Some("elsewhere?sig=zz-secret#zz-secret".into())).await;
        let r = run(&h, args).await;
        let answered = h.requests().into_iter().find(|r| r.path.starts_with("/act/")).unwrap().path;
        let parent = answered.split('?').next().unwrap().rsplit_once('/').unwrap().0;
        assert_plain(&r, status, Some(&format!("{}{parent}/elsewhere", h.url)));
    }
}

#[tokio::test]
async fn a_target_sent_as_raw_utf_8_is_named() {
    let h = host(307, Some("http://other.example/caf\u{e9}?sig=zz-secret".into())).await;
    assert_plain(&run(&h, &["get", "things/a"]).await, 307, Some("http://other.example/caf%C3%A9"));
}

#[tokio::test]
async fn a_long_target_is_cut() {
    let long = format!("http://other.example/{}", "a".repeat(SYNTHESIZED_DETAIL_LIMIT * 2));
    let h = host(307, Some(long.clone())).await;
    assert_plain(&run(&h, &["get", "things/a"]).await, 307, Some(&long[..SYNTHESIZED_DETAIL_LIMIT]));
}

#[tokio::test]
async fn a_missing_location_gives_the_sentence_without_a_target() {
    let h = host(307, None).await;
    assert_plain(&run(&h, &["get", "things/a"]).await, 307, None);
    let h = host(303, None).await;
    assert_plain(&run(&h, &["call", "hv:stay", "--post"]).await, 303, None);
}

#[tokio::test]
async fn a_location_that_is_not_an_http_url_is_not_named() {
    for location in ["javascript:alert('zz-secret')", "mailto:zz-secret@other.example", "http://[zz-secret"] {
        let h = host(307, Some(location.into())).await;
        assert_plain(&run(&h, &["get", "things/a"]).await, 307, None);
        let h = host(303, Some(location.into())).await;
        assert_plain(&run(&h, &["call", "hv:stay", "--post"]).await, 303, None);
    }
}

// ---- control: a redirect that is the verb's own answer ----

#[tokio::test]
async fn an_admitted_303_prints_its_location_as_sent() {
    let h = host(303, Some(WITH_SECRETS.into())).await;
    let r = run(&h, &["call", "hv:go", "--post"]).await;
    assert_eq!(r.code, Some(0), "exit code");
    assert!(r.stderr == format!("Location: {WITH_SECRETS}\n"), "stderr is not the Location line as sent");
}
