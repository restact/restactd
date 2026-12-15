//! restact#646: under `--json` a usage error is one document on stdout whose `message` carries the
//! WHOLE clap error (the missing argument is named on a later line), not only its first line.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::process::Command;

fn run(args: &[&str]) -> (i32, String, String) {
    let o = Command::new(env!("CARGO_BIN_EXE_restact"))
        .args(args)
        .env_remove("RESTACT_URL")
        .output()
        .unwrap();
    (
        o.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&o.stdout).into_owned(),
        String::from_utf8_lossy(&o.stderr).into_owned(),
    )
}

/// The error message text out of the stdout document, wherever the envelope nests it.
fn message_of(stdout: &str) -> String {
    let v: serde_json::Value =
        serde_json::from_str(stdout.trim()).unwrap_or_else(|e| panic!("stdout not JSON ({e}): {stdout}"));
    fn find(v: &serde_json::Value) -> Option<String> {
        match v {
            serde_json::Value::Object(m) => {
                if let Some(s) = m.get("message").and_then(|s| s.as_str()) {
                    return Some(s.to_string());
                }
                m.values().find_map(find)
            }
            _ => None,
        }
    }
    find(&v).unwrap_or_else(|| panic!("no message in {stdout}"))
}

#[test]
fn json_call_without_a_route_names_the_missing_argument() {
    let (code, out, _err) = run(&["--json", "call"]);
    assert_ne!(code, 0);
    let msg = message_of(&out);
    // Which argument is missing is on the line AFTER "the following required arguments were not
    // provided:", so the first line alone fails this.
    assert!(
        msg.to_uppercase().contains("ROUTE"),
        "the message must name the missing argument, got: {msg:?}"
    );
}

#[test]
fn json_usage_message_has_no_error_prefix_or_help_hint() {
    let (_c, out, _e) = run(&["--json", "call"]);
    let msg = message_of(&out);
    assert!(!msg.starts_with("error:"), "{msg:?}");
    assert!(!msg.contains("For more information"), "help hint must be trimmed: {msg:?}");
}

#[test]
fn json_usage_error_stays_one_document_on_stdout() {
    let (_c, out, err) = run(&["--json", "call"]);
    assert!(!out.trim().is_empty());
    serde_json::from_str::<serde_json::Value>(out.trim()).expect("one JSON document");
    assert!(err.trim().is_empty(), "nothing on stderr under --json: {err:?}");
}

#[test]
fn json_usage_message_has_no_usage_block() {
    for args in [&["--json", "call"][..], &["--json", "--bogus"], &["--json", "--timeout", "abc", "discover"]] {
        let (c, out, err) = run(args);
        assert_ne!(c, 0);
        let msg = message_of(&out);
        assert!(!msg.contains("Usage:"), "{args:?}: {msg:?}");
        assert!(!msg.contains("For more information"), "{args:?}: {msg:?}");
        assert!(err.trim().is_empty(), "{args:?}: {err:?}");
    }
}

#[test]
fn json_unknown_flag_and_bad_value_name_the_offender() {
    let (_c, out, _e) = run(&["--json", "--bogus-flag"]);
    assert!(message_of(&out).contains("--bogus-flag"), "{out}");
    let (_c, out, _e) = run(&["--json", "--timeout", "abc", "discover"]);
    let m = message_of(&out);
    assert!(m.contains("abc"), "{m}");
}

#[test]
fn json_hostile_value_is_escaped_and_stays_one_document() {
    // A value with quotes, a newline, "Usage:" and ESC must not cut the message or break the JSON.
    let bad = "a\"b\nUsage: x\n\nUsage: y\u{1b}[31m";
    let (_c, out, err) = run(&["--json", "--timeout", bad, "discover"]);
    assert!(err.trim().is_empty(), "{err:?}");
    assert!(!out.trim().is_empty());
    let msg = message_of(&out);
    assert!(!out.contains('\u{1b}'), "raw ESC on stdout: {out:?}");
    assert!(msg.contains("Usage: y") || msg.contains("Usage: x"), "user text was cut: {msg:?}");
    assert!(msg.contains("--timeout"), "the flag must be named: {msg:?}");
    assert!(msg.contains("invalid value"), "the reason must be kept: {msg:?}");
}

#[test]
fn json_value_ending_in_a_usage_line_keeps_flag_and_reason() {
    let (_c, out, err) = run(&["--json", "--timeout", "p\n\nUsage: q", "discover"]);
    assert!(err.trim().is_empty(), "{err:?}");
    let msg = message_of(&out);
    assert!(msg.contains("Usage: q"), "user text was cut: {msg:?}");
    assert!(msg.contains("--timeout"), "the flag must be named: {msg:?}");
    assert!(msg.contains("invalid value"), "the reason must be kept: {msg:?}");
}

#[test]
fn json_missing_subcommand_says_what_is_missing() {
    let (_c, out, _e) = run(&["--json", "context"]);
    let m = message_of(&out);
    assert!(m.contains("subcommand") || m.contains("ls") || m.contains("use"), "{m}");
    assert!(m.len() > 30, "{m}");
}

#[test]
fn json_missing_subcommand_with_extra_args_says_the_same() {
    let (_c, out, _e) = run(&["--json", "context", "--json"]);
    let m = message_of(&out);
    assert!(m.starts_with("`restact context` requires a subcommand: add, use"), "{m}");
    assert!(!m.contains("help"), "{m}");
}
