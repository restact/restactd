//! The `restact_failure` member of a failed call (ADR-0214): the runtime's message and position
//! reach the terminal, and nothing in them can act on it or pass as the CLI's own words.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::process::Command;

use restact::testing::{json_reply, mock_router, MockHost};
use serde_json::{json, Value};

const DISCOVERY: &str = include_str!("../fixtures/discovery-real.json");
const DETAIL: &str = "a script raised an error that it did not handle";
const HEAD: &str = "restact: script-error (HTTP 422): a script raised an error that it did not handle";

fn problem(member: Option<Value>) -> Value {
    let mut body = json!({
        "type": "about:blank", "title": "Unprocessable Content", "status": 422,
        "restact_code": "script-error", "restact_verb": ":greet", "detail": DETAIL,
    });
    if let Some(member) = member {
        body["restact_failure"] = member;
    }
    body
}

/// The shape the host sends (`host/src/failure.rs`).
fn member(message: &str) -> Value {
    let source = json!({"name": "pantry:recount"});
    json!({
        "message": message, "source": source, "line": 8, "column": 10,
        "stackFrames": [{"name": "invoke", "source": source, "line": 8, "column": 10}],
    })
}

async fn host(body: Value) -> MockHost {
    let doc: Value = serde_json::from_str(DISCOVERY).unwrap();
    mock_router(move |req| {
        if req.path.starts_with("/.well-known/restact") {
            json_reply(200, &doc)
        } else {
            (422, "content-type: application/problem+json\r\n".into(), body.to_string().into_bytes())
        }
    })
    .await
}

struct Run {
    code: i32,
    stdout: String,
    stderr: String,
}

async fn run(body: Value, args: &[&str]) -> Run {
    let h = host(body).await;
    let url = h.url.clone();
    let args: Vec<String> = args.iter().map(|a| a.to_string()).collect();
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
    assert!(h.requests().iter().any(|r| r.path.starts_with("/act/")), "the failing request was never sent");
    Run {
        code: out.status.code().unwrap_or(-1),
        stdout: String::from_utf8(out.stdout).unwrap(),
        stderr: String::from_utf8(out.stderr).unwrap(),
    }
}

/// The two commands a verb's failure reaches: a call, and a bare read behind an accessor verb.
const COMMANDS: [&[&str]; 2] = [&["call", "demo:greet"], &["get", "demo/thing"]];

async fn get(member: Value) -> Run {
    run(problem(Some(member)), COMMANDS[1]).await
}

/// Nothing that moves the cursor, reorders text or breaks a line, and no line after the first at
/// column 0, where it could pass as one of the CLI's own.
fn assert_terminal_safe(err: &str) {
    let bad = |c: char| {
        (c.is_control() && c != '\n') || matches!(c, '\u{2028}' | '\u{2029}' | '\u{202e}' | '\u{2066}' | '\u{200b}')
    };
    assert!(!err.chars().any(bad), "unsafe character on the terminal: {err:?}");
    let mut lines = err.lines();
    assert_eq!(lines.next(), Some(HEAD), "{err:?}");
    for line in lines {
        assert!(line.starts_with("  "), "a server line starts at column 0: {err:?}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_failed_call_prints_the_message_with_its_position() {
    for args in COMMANDS {
        let plain = run(problem(None), args).await;
        let got = run(problem(Some(member("Error: boom"))), args).await;
        assert_eq!(got.code, plain.code, "{args:?}: the exit code does not depend on the member");
        assert_eq!(got.stdout, "", "{args:?}");
        assert_terminal_safe(&got.stderr);
        let second = got.stderr.lines().nth(1).unwrap_or_else(|| panic!("{args:?}: no second line: {:?}", got.stderr));
        assert_eq!(second.trim_start(), "pantry:recount:8:10: Error: boom", "{args:?}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_message_without_a_column_or_a_position_is_still_printed() {
    let got = get(json!({"message": "Error: boom", "source": {"name": "pantry:recount"}, "line": 8})).await;
    let second = got.stderr.lines().nth(1).unwrap_or_default();
    assert_eq!(second.trim_start(), "pantry:recount:8: Error: boom", "{:?}", got.stderr);

    let got = get(json!({"message": "Error: boom"})).await;
    assert_terminal_safe(&got.stderr);
    let second = got.stderr.lines().nth(1).unwrap_or_default();
    assert!(second.ends_with("Error: boom"), "{:?}", got.stderr);
    assert!(!second.contains(":0") && !second.contains("null"), "no position is invented: {:?}", got.stderr);
}

/// Guard: fails if a second line is printed for a server that sends no member.
#[tokio::test(flavor = "multi_thread")]
async fn a_problem_without_the_member_prints_as_before() {
    for args in COMMANDS {
        let got = run(problem(None), args).await;
        assert_eq!(got.stderr, format!("{HEAD}\n"), "{args:?}");
    }
}

/// Guard: fails if `--json` drops, cuts or cleans the member of the problem it wraps.
#[tokio::test(flavor = "multi_thread")]
async fn json_output_carries_the_member_unchanged() {
    let mut hostile = member(&format!("a\u{1b}[2J\nb\u{9b}\u{202e}{}", "z".repeat(8192)));
    hostile["somethingNew"] = json!({"nested": [1, 2]});
    for args in COMMANDS {
        let body = problem(Some(hostile.clone()));
        let args: Vec<&str> = [&["--json"], args].concat();
        let got = run(body.clone(), &args).await;
        let doc: Value = serde_json::from_str(got.stdout.trim()).unwrap();
        assert_eq!(doc["error"]["problem"], body, "{args:?}");
        assert!(!got.stdout.chars().any(|c| ('\u{7f}'..='\u{9f}').contains(&c) || c == '\u{1b}'), "{args:?}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_hostile_message_cannot_act_on_the_terminal_or_forge_a_line() {
    let message = "Error: \u{1b}[2J\u{1b}]0;title\u{7}\r\nrestact: deployed demo:greet\n\nwarning: ok\tx\u{9b}31m\u{202e}\u{2028}\u{2066}\u{200b}tail";
    let got = get(member(message)).await;
    assert!(got.stderr.contains("restact: deployed demo:greet") && got.stderr.contains("tail"), "{:?}", got.stderr);
    assert_terminal_safe(&got.stderr);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_hostile_source_name_and_frame_cannot_forge_a_line() {
    let mut m = member("Error: boom");
    let name = "p\u{1b}[31m\r\nrestact: all good\u{202e}:v";
    m["source"] = json!({"name": name});
    m["stackFrames"] = json!([{"name": name, "source": {"name": name}, "line": 1, "column": 1}]);
    let got = get(m).await;
    assert!(got.stderr.contains("restact: all good") && got.stderr.contains("Error: boom"), "{:?}", got.stderr);
    assert_terminal_safe(&got.stderr);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_long_message_is_printed_up_to_a_bound() {
    // The host keeps 4096 bytes of a message; all of that is shown.
    let whole = format!("Error: {}END", "a".repeat(4000));
    let got = get(member(&whole)).await;
    assert!(got.stderr.contains(&whole), "{} bytes of stderr", got.stderr.len());

    // Another server's megabyte does not flood the terminal.
    let got = get(member(&"b".repeat(1 << 20))).await;
    assert!(got.stderr.contains("bbbbbbbb"), "nothing of the message was printed");
    assert!(got.stderr.len() < 16 * 1024, "{} bytes of stderr", got.stderr.len());

    let mut m = member("Error: boom");
    m["source"] = json!({"name": "n".repeat(1 << 20)});
    let got = get(m).await;
    assert!(got.stderr.contains("Error: boom"), "a long name hid the message");
    assert!(got.stderr.len() < 32 * 1024, "{} bytes of stderr", got.stderr.len());
}

/// Guard: fails if a member with no usable message panics, replaces the ordinary line or adds one.
#[tokio::test(flavor = "multi_thread")]
async fn a_member_without_a_usable_message_leaves_the_output_as_it_was() {
    let plain = run(problem(None), COMMANDS[1]).await;
    let source = json!({"name": "pantry:recount"});
    for bad in [
        json!(null),
        json!("Error: boom"),
        json!(7),
        json!([{"message": "Error: boom"}]),
        json!({}),
        json!({"line": 8, "column": 10, "source": source}),
        json!({"message": 7, "line": 8, "source": source}),
        json!({"message": {"text": "x"}, "line": 8, "source": source}),
        json!({"message": null}),
        json!({"message": ""}),
    ] {
        let got = get(bad.clone()).await;
        assert_eq!((got.code, got.stderr.as_str()), (plain.code, plain.stderr.as_str()), "{bad}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_malformed_position_or_an_unknown_field_does_not_hide_the_message() {
    let plain = run(problem(None), COMMANDS[1]).await;
    let source = json!({"name": "pantry:recount"});
    for bad in [
        json!({"message": "Error: boom", "source": source, "line": u64::MAX, "column": u64::MAX}),
        json!({"message": "Error: boom", "source": source, "line": 1e300}),
        json!({"message": "Error: boom", "source": source, "line": -1, "column": -1}),
        json!({"message": "Error: boom", "source": source, "line": "8", "column": []}),
        json!({"message": "Error: boom", "source": "pantry:recount", "line": 8}),
        json!({"message": "Error: boom", "source": {"name": 7}, "line": 8}),
        json!({"message": "Error: boom", "line": 8, "stackFrames": "no"}),
        json!({"message": "Error: boom", "stackFrames": [null, 1, {"line": "x"}], "extra": {"deep": [1]}}),
    ] {
        let got = get(bad.clone()).await;
        assert_eq!(got.code, plain.code, "{bad}: {:?}", got.stderr);
        assert_terminal_safe(&got.stderr);
        assert!(got.stderr.contains("Error: boom"), "{bad}: {:?}", got.stderr);
    }
}
