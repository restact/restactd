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
