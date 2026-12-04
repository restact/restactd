//! Invocation write scope in the client (ADR-0187, feature invocation-write-scope): `--write-scope` / `--write-scope-none`
//! on `call`, `put` and `rm` send the Restact-Write-Scope request header as an RFC 9651 List of Strings or the
//! Token `none`; members are validated locally with the host's rules; a host that does not advertise the
//! token is refused locally; a scoped response without the echo draws a warning. Drives the real binary
//! against a request-capturing mock host.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use restact::testing::{json_reply, mock_router, problem_reply, MockHost, Reply};
use serde_json::json;
use std::process::{Command, Stdio};

const TOKEN: &str = "invocation-write-scope";
const FIELD: &str = "restact-write-scope";

fn discovery(features: &[&str]) -> serde_json::Value {
    json!({"service": {"version": "0.9.0", "features": features}, "verbs": [
        {"route": "demo:shout", "verb": {"kind": "function", "name": "shout", "binding": "none",
            "sourceMediaType": "application/wasm"}},
        {"route": "demo:store", "verb": {"kind": "action", "name": "store", "binding": "none",
            "sourceMediaType": "application/wasm"}}
    ]})
}

/// Serves discovery with `features`; every other request is answered by `data`.
async fn host(
    features: &'static [&'static str],
    data: impl Fn(&restact::testing::CapturedRequest) -> Reply + Send + 'static,
) -> MockHost {
    let doc = discovery(features);
    mock_router(move |req| {
        if req.path.starts_with("/.well-known/restact") {
            json_reply(200, &doc)
        } else {
            data(req)
        }
    })
    .await
}

/// A host that advertises the token and echoes the scope it received, as a conforming host does.
async fn echoing_host() -> MockHost {
    host(&[TOKEN], |req| match req.header(FIELD) {
        Some(v) => (
            200,
            format!("content-type: application/json\r\n{FIELD}: {v}\r\n"),
            json!({"ok": true}).to_string().into_bytes(),
        ),
        None => json_reply(200, &json!({"ok": true})),
    })
    .await
}

struct Run {
    code: Option<i32>,
    stdout: String,
    stderr: String,
}

/// Off the test runtime thread, so the mock host keeps answering while the binary runs.
async fn restact(url: &str, args: &[&str]) -> Run {
    let url = url.to_string();
    let args: Vec<String> = args.iter().map(|a| a.to_string()).collect();
    tokio::task::spawn_blocking(move || restact_blocking(&url, &args)).await.unwrap()
}

fn restact_blocking(url: &str, args: &[String]) -> Run {
    let work = std::path::PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("restact-1847");
    std::fs::create_dir_all(&work).unwrap();
    std::fs::write(work.join("doc.json"), b"{\"a\":1}").unwrap();
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_restact"));
    cmd.env_clear()
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env("HOME", &work)
        .env("RESTACT_CONFIG", work.join("config.toml"))
        .env("RESTACT_TOKEN", "alice-token")
        .current_dir(&work)
        .arg(&args[0])
        .args(["--url", url])
        .args(args[1..].iter())
        .stdin(Stdio::null());
    let out = cmd.output().unwrap();
    Run {
        code: out.status.code(),
        stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
    }
}

fn data_requests(h: &MockHost) -> Vec<restact::testing::CapturedRequest> {
    h.requests()
        .into_iter()
        .filter(|r| !r.path.starts_with("/.well-known/restact"))
        .collect()
}

/// The one data request the run sent.
fn only_request(h: &MockHost, run: &Run) -> restact::testing::CapturedRequest {
    assert_eq!(run.code, Some(0), "stderr: {}", run.stderr);
    let mut reqs = data_requests(h);
    assert_eq!(reqs.len(), 1, "data requests: {reqs:?}");
    reqs.remove(0)
}

fn unknown_option(run: &Run) -> bool {
    run.stderr.contains("unexpected argument")
}

#[tokio::test]
async fn call_sends_a_list_of_strings_in_order() {
    let h = echoing_host().await;
    let run = restact(
        &h.url,
        &["call", "--write-scope", "ws/1", "--write-scope", "ws/2/a", "demo:shout"],
    ).await;
    let req = only_request(&h, &run);
    assert_eq!(req.method, "GET");
    assert_eq!(req.header(FIELD), Some("\"ws/1\", \"ws/2/a\""));
}

#[tokio::test]
async fn call_of_an_action_posts_with_the_field() {
    let h = echoing_host().await;
    let run = restact(&h.url, &["call", "--write-scope", "ws/1", "demo:store"]).await;
    let req = only_request(&h, &run);
    assert_eq!(req.method, "POST");
    assert_eq!(req.header(FIELD), Some("\"ws/1\""));
}

#[tokio::test]
async fn none_is_the_bare_token() {
    let h = echoing_host().await;
    let run = restact(&h.url, &["call", "--write-scope-none", "demo:store"]).await;
    let req = only_request(&h, &run);
    assert_eq!(req.header(FIELD), Some("none"));
}

#[tokio::test]
async fn put_and_rm_carry_the_field() {
    let h = echoing_host().await;
    let run = restact(&h.url, &["put", "--write-scope", "ws/1", "ws/1/doc", "doc.json"]).await;
    let req = only_request(&h, &run);
    assert_eq!(req.method, "PUT");
    assert_eq!(req.header(FIELD), Some("\"ws/1\""));

    let h = echoing_host().await;
    let run = restact(&h.url, &["rm", "--yes", "--write-scope-none", "ws/1/doc"]).await;
    let req = only_request(&h, &run);
    assert_eq!(req.method, "DELETE");
    assert_eq!(req.header(FIELD), Some("none"));
}

#[tokio::test]
async fn no_option_sends_no_field() {
    let h = echoing_host().await;
    let run = restact(&h.url, &["call", "--write-scope", "ws/1", "demo:store"]).await;
    only_request(&h, &run);
    let h = echoing_host().await;
    let run = restact(&h.url, &["call", "demo:store"]).await;
    let req = only_request(&h, &run);
    assert_eq!(req.header(FIELD), None, "an unscoped call must stay unscoped");
    for args in [vec!["put", "ws/1/doc", "doc.json"], vec!["rm", "--yes", "ws/1/doc"]] {
        let h = echoing_host().await;
        let req = only_request(&h, &restact(&h.url, &args).await);
        assert_eq!(req.header(FIELD), None, "{args:?} must stay unscoped");
    }
}

#[tokio::test]
async fn sixteen_members_are_sent_seventeen_are_refused_before_any_request() {
    let h = echoing_host().await;
    let mut args = vec!["call"];
    let members: Vec<String> = (0..16).map(|i| format!("ws/{i}")).collect();
    for m in &members {
        args.push("--write-scope");
        args.push(m);
    }
    args.push("demo:store");
    let req = only_request(&h, &restact(&h.url, &args).await);
    assert_eq!(req.header(FIELD).unwrap().matches('"').count(), 32);

    let h = echoing_host().await;
    let seventeenth = "ws/16".to_string();
    let mut args = vec!["call"];
    for m in members.iter().chain(std::iter::once(&seventeenth)) {
        args.push("--write-scope");
        args.push(m);
    }
    args.push("demo:store");
    let run = restact(&h.url, &args).await;
    assert_eq!(run.code, Some(2), "stderr: {}", run.stderr);
    assert!(!unknown_option(&run), "the option must exist: {}", run.stderr);
    assert!(run.stderr.contains("16"), "names the cap: {}", run.stderr);
    assert!(data_requests(&h).is_empty());
}

#[tokio::test]
async fn none_and_a_path_are_exclusive() {
    let h = echoing_host().await;
    only_request(&h, &restact(&h.url, &["call", "--write-scope-none", "demo:store"]).await);
    let h = echoing_host().await;
    let run = restact(
        &h.url,
        &["call", "--write-scope", "ws/1", "--write-scope-none", "demo:store"],
    ).await;
    assert_eq!(run.code, Some(2), "stderr: {}", run.stderr);
    assert!(!unknown_option(&run), "{}", run.stderr);
    assert!(data_requests(&h).is_empty());
}

#[tokio::test]
async fn members_the_host_would_refuse_are_refused_locally() {
    let bad = [
        "", "/ws/1", "ws//a", "ws/./a", "ws/../a", "ws/{id}", "ws/*", "demo:store", "ws/a:b",
        "ws\\a", "ws/a\tb", "ws/%41", "ws/%2e%2e", "ws/1/", "ws/1//", "ws/@a", "ws/@", " ws/1",
        "ws/1 ",
    ];
    for member in bad {
        // The same call with a valid member reaches the host, so a refusal below is the member's.
        let h = echoing_host().await;
        only_request(&h, &restact(&h.url, &["call", "--write-scope", "ws/1", "demo:store"]).await);

        let h = echoing_host().await;
        let run = restact(&h.url, &["call", "--write-scope", member, "demo:store"]).await;
        assert_eq!(run.code, Some(2), "member {member:?}; stderr: {}", run.stderr);
        assert!(!unknown_option(&run), "member {member:?}: {}", run.stderr);
        assert!(data_requests(&h).is_empty(), "member {member:?} reached the host");
    }
}

#[tokio::test]
async fn a_host_without_the_token_is_refused_locally() {
    for args in [
        vec!["call", "--write-scope", "ws/1", "demo:store"],
        vec!["call", "--write-scope-none", "demo:store"],
        vec!["put", "--write-scope", "ws/1", "ws/1/doc", "doc.json"],
        vec!["rm", "--yes", "--write-scope", "ws/1", "ws/1/doc"],
    ] {
        let h = host(&[], |_| json_reply(200, &json!({"ok": true}))).await;
        let run = restact(&h.url, &args).await;
        assert_eq!(run.code, Some(3), "{args:?}; stderr: {}", run.stderr);
        assert!(!unknown_option(&run), "{args:?}: {}", run.stderr);
        assert!(run.stderr.contains(TOKEN), "names the feature: {}", run.stderr);
        assert!(
            data_requests(&h).is_empty(),
            "{args:?} sent a request a refusing client must not send"
        );
    }
}

#[tokio::test]
async fn the_host_refusing_a_write_is_exit_4_and_the_body_is_shown() {
    let h = host(&[TOKEN], |_| problem_reply(403, "outside the write scope")).await;
    let run = restact(&h.url, &["call", "--write-scope", "ws/1", "demo:store"]).await;
    let reqs = data_requests(&h);
    assert_eq!(reqs.len(), 1, "stderr: {}", run.stderr);
    assert_eq!(reqs[0].header(FIELD), Some("\"ws/1\""));
    assert_eq!(run.code, Some(4));
    assert!(run.stderr.contains("outside the write scope"), "{}", run.stderr);
}

#[tokio::test]
async fn a_scoped_response_without_the_echo_warns_on_stderr() {
    let h = host(&[TOKEN], |_| json_reply(200, &json!({"ok": true}))).await;
    let run = restact(&h.url, &["call", "--write-scope", "ws/1", "demo:store"]).await;
    assert_eq!(run.code, Some(0), "stderr: {}", run.stderr);
    assert_eq!(data_requests(&h).len(), 1);
    let low = run.stderr.to_ascii_lowercase();
    assert!(low.contains("warning") && low.contains(FIELD), "stderr: {}", run.stderr);
    assert!(run.stdout.contains("\"ok\""), "the result is still printed");
}

#[tokio::test]
async fn an_echoed_response_draws_no_warning() {
    let h = echoing_host().await;
    let run = restact(&h.url, &["call", "--write-scope", "ws/1", "demo:store"]).await;
    only_request(&h, &run);
    assert!(
        !run.stderr.to_ascii_lowercase().contains(FIELD),
        "stderr: {}",
        run.stderr
    );
}

#[tokio::test]
async fn an_unscoped_call_never_warns_about_the_echo() {
    let h = host(&[TOKEN], |_| json_reply(200, &json!({"ok": true}))).await;
    let run = restact(&h.url, &["call", "demo:store"]).await;
    only_request(&h, &run);
    assert!(!run.stderr.to_ascii_lowercase().contains(FIELD), "{}", run.stderr);
}

#[tokio::test]
async fn members_go_out_in_the_plain_form_percent_encoded_like_put() {
    for (member, wire) in [
        ("my docs/a", "\"my%20docs/a\""),
        ("caf\u{e9}/1", "\"caf%C3%A9/1\""),
        ("ws/a\"q", "\"ws/a%22q\""),
        ("a,b/1", "\"a%2Cb/1\""),
    ] {
        let h = echoing_host().await;
        let run = restact(&h.url, &["call", "--write-scope", member, "demo:store"]).await;
        let req = only_request(&h, &run);
        assert_eq!(req.header(FIELD), Some(wire), "member {member:?}");
        assert!(req.header(FIELD).unwrap().is_ascii());
    }
}

#[tokio::test]
async fn a_trailing_slash_is_refused_naming_the_form_without_it() {
    let h = echoing_host().await;
    let run = restact(&h.url, &["call", "--write-scope", "ws/1/", "demo:store"]).await;
    assert_eq!(run.code, Some(2), "stderr: {}", run.stderr);
    assert!(run.stderr.contains("\"ws/1\""), "suggests the plain form: {}", run.stderr);
    assert!(data_requests(&h).is_empty());
}

#[tokio::test]
async fn a_member_of_1024_bytes_is_sent_and_one_more_is_refused() {
    let ok = format!("{}/{}", "a".repeat(511), "b".repeat(512));
    assert_eq!(ok.len(), 1024);
    let h = echoing_host().await;
    let req = only_request(&h, &restact(&h.url, &["call", "--write-scope", &ok, "demo:store"]).await);
    assert_eq!(req.header(FIELD), Some(format!("\"{ok}\"").as_str()));

    let over = format!("{ok}c");
    let h = echoing_host().await;
    let run = restact(&h.url, &["call", "--write-scope", &over, "demo:store"]).await;
    assert_eq!(run.code, Some(2), "stderr: {}", run.stderr);
    assert!(run.stderr.contains("1024"), "{}", run.stderr);
    assert!(data_requests(&h).is_empty());
}

#[tokio::test]
async fn a_verb_route_refuses_the_scope_on_put_and_rm_and_sends_nothing() {
    for args in [
        vec!["put", "--write-scope", "ws/1", "demo:store", "doc.json"],
        vec!["put", "--write-scope-none", "demo:store/policy", "doc.json"],
        vec!["rm", "--yes", "--write-scope", "ws/1", "demo:store"],
        vec!["rm", "--yes", "--write-scope-none", "demo:store"],
    ] {
        let h = echoing_host().await;
        let run = restact(&h.url, &args).await;
        assert_eq!(run.code, Some(2), "{args:?}; stderr: {}", run.stderr);
        assert!(!unknown_option(&run), "{args:?}: {}", run.stderr);
        assert!(data_requests(&h).is_empty(), "{args:?} reached the host");
    }
}

#[tokio::test]
async fn the_header_option_cannot_set_the_scope_field() {
    for (name, extra) in [("Restact-Write-Scope", "x"), ("restact-write-scope", "none")] {
        let h = echoing_host().await;
        let kv = format!("{name}={extra}");
        let run = restact(&h.url, &["call", "--header", &kv, "demo:store"]).await;
        assert_eq!(run.code, Some(2), "stderr: {}", run.stderr);
        assert!(run.stderr.contains("--write-scope"), "{}", run.stderr);
        assert!(data_requests(&h).is_empty());
    }
}

#[tokio::test]
async fn discovery_is_read_once_for_a_scoped_call() {
    let h = echoing_host().await;
    let run = restact(&h.url, &["call", "--write-scope", "ws/1", "demo:store"]).await;
    only_request(&h, &run);
    let reads = h.requests().iter().filter(|r| r.path.starts_with("/.well-known/restact")).count();
    assert_eq!(reads, 1);
}

#[tokio::test]
async fn a_different_echo_warns_naming_the_applied_scope() {
    let h = host(&[TOKEN], |_| {
        (
            200,
            format!("content-type: application/json\r\n{FIELD}: \"other/1\"\r\n"),
            json!({"ok": true}).to_string().into_bytes(),
        )
    })
    .await;
    let run = restact(&h.url, &["call", "--write-scope", "ws/1", "demo:store"]).await;
    assert_eq!(run.code, Some(0), "stderr: {}", run.stderr);
    assert!(run.stderr.contains("warning") && run.stderr.contains("other/1"), "{}", run.stderr);
}
