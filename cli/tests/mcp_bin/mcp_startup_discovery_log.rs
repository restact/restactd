//! What the bridge says on stderr when its startup discovery fails.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use restact::testing::{bounded, json_reply, mock_router, MockHost, Reply};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

const BEARER: &str = "sekrit-bearer";

/// Start `restact mcp` on stdio against `url` with no client, and return all it wrote to stderr.
/// With a bearer, discovery follows no redirect; without one it does.
async fn stderr_of(url: String, timeout_secs: &'static str, bearer: Option<&'static str>) -> String {
    tokio::task::spawn_blocking(move || {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_restact"));
        if let Some(token) = bearer {
            cmd.env_clear().env("RESTACT_MCP_BEARER", token);
        } else {
            cmd.env_clear();
        }
        let mut child = cmd
            .arg("mcp")
            .env("PATH", std::env::var("PATH").unwrap_or_default())
            .env("RESTACT_MCP_HOST_URL", url)
            .env("RESTACT_MCP_REQUEST_TIMEOUT_SECS", timeout_secs)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        while child.try_wait().unwrap().is_none() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(50));
        }
        let _ = child.kill();
        let out = child.wait_with_output().unwrap();
        String::from_utf8_lossy(&out.stderr).into_owned()
    })
    .await
    .unwrap()
}

/// A host whose discovery answers `reply`.
async fn host(reply: Reply) -> MockHost {
    mock_router(move |req| {
        if req.path == "/.well-known/restact" {
            reply.clone()
        } else {
            json_reply(404, &serde_json::json!({}))
        }
    })
    .await
}

/// The bridge's line about the OpenAPI source, with the checks every failure shares.
fn source_line(stderr: &str) -> String {
    let line = stderr
        .lines()
        .find(|l| l.contains("OpenAPI document source"))
        .expect("no line about the OpenAPI source")
        .to_string();
    assert!(line.contains("retry"), "the retry note stays");
    assert!(stderr.contains("bridging ["), "the failure is not fatal");
    for (part, secret) in ["pw-secret", "q-secret", "SECRET-BODY", BEARER].into_iter().enumerate() {
        assert!(!stderr.contains(secret), "the log holds part {part} that must stay out");
    }
    line
}

async fn line_for(status: u16, headers: &str, body: &str) -> String {
    let h = host((status, headers.to_string(), body.as_bytes().to_vec())).await;
    let stderr = bounded(stderr_of(h.url.clone(), "30", Some(BEARER))).await;
    assert!(h.requests().iter().any(|r| r.path == "/.well-known/restact"), "discovery was not asked");
    source_line(&stderr)
}

fn assert_names(line: &str, wanted: &[&str]) {
    assert!(!line.contains("unreachable"), "the host answered, so it is not unreachable");
    for want in wanted {
        assert!(line.contains(want), "the line does not name {want:?}");
    }
}

#[tokio::test]
async fn a_redirect_names_its_status_and_location_without_userinfo_or_query() {
    let line = line_for(300, "location: http://u:pw-secret@other.example/where?k=q-secret\r\n", "").await;
    assert_names(&line, &["300", "other.example", "/where"]);
}

#[tokio::test]
async fn a_relative_redirect_names_its_path_without_the_query() {
    let line = line_for(300, "location: /login?k=q-secret\r\n", "").await;
    assert_names(&line, &["300", "/login"]);
}

#[tokio::test]
async fn a_redirect_to_https_names_the_target() {
    let line = line_for(302, "location: https://u:pw-secret@upgrade.example/p?k=q-secret\r\n", "").await;
    assert_names(&line, &["302", "upgrade.example"]);
}

// Followed by the anonymous fetch until the policy refuses the https hop, so there is no status.
#[tokio::test]
async fn an_anonymous_redirect_to_https_names_the_target() {
    let h = host((302, "location: https://u:pw-secret@upgrade.example/p?k=q-secret\r\n".into(), Vec::new())).await;
    let stderr = bounded(stderr_of(h.url.clone(), "30", None)).await;
    assert_names(&source_line(&stderr), &["upgrade.example"]);
}

#[tokio::test]
async fn a_redirect_without_a_location_names_its_status() {
    let line = line_for(302, "", "").await;
    assert_names(&line, &["302"]);
}

#[tokio::test]
async fn an_http_error_status_is_named_without_its_body() {
    for status in [401u16, 503] {
        let line = line_for(status, "content-type: text/plain\r\n", "SECRET-BODY").await;
        assert_names(&line, &[&status.to_string()]);
    }
}

#[tokio::test]
async fn a_bad_document_is_called_one_and_not_quoted() {
    // The second body is one a JSON decoder's error message quotes.
    for body in ["<html>SECRET-BODY</html>", r#"{"service": "SECRET-BODY"}"#] {
        let line = line_for(200, "content-type: application/json\r\n", body).await;
        assert_names(&line, &["discovery"]);
        let lower = line.to_lowercase();
        assert!(
            ["not valid", "invalid", "malformed", "parse"].iter().any(|w| lower.contains(w)),
            "the line does not call it a bad document"
        );
    }
}

// The relative `Location` is the second answer's, so it resolves against that answer's URL.
#[tokio::test]
async fn a_relative_redirect_after_a_followed_one_resolves_against_the_url_that_answered() {
    let h = mock_router(|req| match req.path.as_str() {
        "/.well-known/restact" => (302, "location: /a/b\r\n".into(), Vec::new()),
        "/a/b" => (300, "location: c\r\n".into(), Vec::new()),
        _ => json_reply(404, &serde_json::json!({})),
    })
    .await;
    let stderr = bounded(stderr_of(h.url.clone(), "30", None)).await;
    assert_names(&source_line(&stderr), &["300", &format!("{}/a/c", h.url)]);
}

// Control: a refused connection is "unreachable".
#[tokio::test]
async fn a_refused_connection_is_unreachable() {
    let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    let stderr = bounded(stderr_of(format!("http://127.0.0.1:{port}"), "30", Some(BEARER))).await;
    assert!(source_line(&stderr).contains("unreachable"), "the line does not say unreachable");
}

// Control: so is a host that never answers. The listener accepts into its backlog and stays silent.
#[tokio::test]
async fn a_timeout_is_unreachable() {
    let silent = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", silent.local_addr().unwrap());
    let stderr = bounded(stderr_of(url, "1", Some(BEARER))).await;
    assert!(source_line(&stderr).contains("unreachable"), "the line does not say unreachable");
}

// Control: a redirect the anonymous fetch follows is not a failure.
#[tokio::test]
async fn a_followed_redirect_is_not_reported() {
    let h = mock_router(|req| match req.path.as_str() {
        "/.well-known/restact" => (302, "location: /moved\r\n".into(), Vec::new()),
        "/moved" => json_reply(200, &serde_json::json!({"service": {"features": []}, "verbs": []})),
        _ => json_reply(404, &serde_json::json!({})),
    })
    .await;
    let stderr = bounded(stderr_of(h.url.clone(), "30", None)).await;
    assert!(h.requests().iter().any(|r| r.path == "/moved"), "the redirect was not followed");
    assert!(stderr.contains("OpenAPI document source: none (no discovery"), "the followed redirect was reported");
}
