//! The boot event that carries the build information: one info event on `restact.boot` whose fields are
//! the parts of the `--version` line. The runner hashes are fields only on a build
//! that is stamped with them, as on the line itself.

use crate::adr0100_telemetry_boot::HostProc;
use std::process::{Command, Stdio};

/// The parts of the binary's own `--version` line, under the event's field names.
fn parts_of_version_line() -> (String, serde_json::Map<String, serde_json::Value>) {
    let o = Command::new(env!("CARGO_BIN_EXE_restactd"))
        .arg("--version")
        .stdin(Stdio::null())
        .output()
        .expect("restactd --version");
    let line = String::from_utf8(o.stdout).expect("utf-8").trim_end().to_string();
    let mut toks = line.split(' ');
    assert_eq!(toks.next(), Some("restactd"), "{line}");
    let mut want = serde_json::Map::new();
    want.insert("version".into(), toks.next().expect("a version").into());
    for t in toks {
        let (k, v) = t.split_once('=').unwrap_or_else(|| panic!("key=value in {line}"));
        // `target` is the name of the log target, so the field has the clearer name.
        let k = if k == "target" { "triple".to_string() } else { k.replace('-', "_") };
        want.insert(k, v.into());
    }
    (line, want)
}

fn build_events(stderr: &str) -> Vec<serde_json::Value> {
    stderr
        .lines()
        .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
        .filter(|v| v["fields"].get("triple").is_some())
        .collect()
}

fn the_boot_event_carries_the_parts_of_the_version_line() {
    let (line, want) = parts_of_version_line();
    let host = HostProc::start(None, &[("RESTACT_LOG_FORMAT", "json")]);
    host.settle();
    let stderr = host.stderr_text();
    let events = build_events(&stderr);
    assert_eq!(events.len(), 1, "exactly one build event; stderr:\n{stderr}");
    let e = &events[0];
    assert_eq!(e["target"], "restact.boot", "{e}");
    assert_eq!(e["level"], "INFO", "{e}");
    assert_eq!(e["fields"], serde_json::Value::Object(want), "the fields are the parts of {line:?}");
    assert_eq!(host.stdout_text().lines().next(), Some(line.as_str()), "the stdout line stays, and stays first");
}

fn the_text_line_names_the_build() {
    let (line, _) = parts_of_version_line();
    let want = format!("build: {}", line.strip_prefix("restactd ").expect("prefix"));
    let host = HostProc::start(None, &[]);
    host.settle();
    let stderr = host.stderr_text();
    assert_eq!(stderr.lines().filter(|l| *l == want).count(), 1, "one line {want:?}; stderr:\n{stderr}");
}

#[test]
fn build_info_event_batch_01() {
    batch!(the_boot_event_carries_the_parts_of_the_version_line, the_text_line_names_the_build,);
}
