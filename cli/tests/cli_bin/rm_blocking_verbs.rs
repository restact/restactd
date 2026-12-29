//! A refused `restact rm` prints the verbs the host lists in `restact_blocking_verbs`, one per line.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::process::Command;

use restact::testing::{json_reply, mock_router};
use serde_json::{json, Value};

const DISCOVERY: &str = include_str!("../fixtures/discovery-real.json");

/// Run `restact <args>` against a host that refuses the DELETE with `verbs` as the list.
async fn rm(verbs: Value, args: &'static [&'static str]) -> (i32, String, String) {
    let doc: Value = serde_json::from_str(DISCOVERY).unwrap();
    let problem = json!({
        "type": "about:blank", "title": "Conflict", "status": 409, "restact_code": "object-binding",
        "detail": "object 'notes' was not deleted", "restact_blocking_verbs": verbs,
    });
    let h = mock_router(move |req| {
        if req.path.starts_with("/.well-known/restact") {
            json_reply(200, &doc)
        } else if req.method == "DELETE" {
            (409, "content-type: application/problem+json\r\n".into(), problem.to_string().into_bytes())
        } else {
            json_reply(200, &json!({"k": "v"}))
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
    assert!(h.requests().iter().any(|r| r.method == "DELETE"), "the DELETE was never sent");
    (out.status.code().unwrap_or(-1), String::from_utf8(out.stdout).unwrap(), String::from_utf8(out.stderr).unwrap())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_refused_rm_prints_each_blocking_verb_on_its_own_line() {
    let verbs = json!(["notes/{id}:archive", "notes:purge"]);
    let (code, stdout, stderr) = rm(verbs, &["rm", "--yes", "notes"]).await;
    assert_ne!(code, 0);
    assert_eq!(stdout, "", "{stderr:?}");
    for verb in ["notes/{id}:archive", "notes:purge"] {
        assert!(stderr.lines().any(|l| l.trim() == verb), "{verb} is not on a line of its own: {stderr:?}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_listed_path_cannot_drive_the_terminal() {
    let verbs = json!(["notes:a\u{1b}[31m\u{202e}\nforged: deleted", "notes:b"]);
    let (_, _, stderr) = rm(verbs, &["rm", "--yes", "notes"]).await;
    let bad = |c: char| (c.is_control() && c != '\n') || matches!(c, '\u{2028}' | '\u{2029}' | '\u{202e}');
    assert!(!stderr.chars().any(bad), "unsafe character on the terminal: {stderr:?}");
    assert!(!stderr.lines().any(|l| l.starts_with("forged")), "a listed path forged a line: {stderr:?}");
    assert!(stderr.lines().any(|l| l.trim() == "notes:b"), "the list is printed: {stderr:?}");
}
