//! Process-level pins for the `RESTACT_MCP_LISTEN` network-mode lock (hardening item 1).
//!
//! The pure address classification is unit-tested in `src/config.rs`; this file pins
//! what an operator actually sees: refusal at boot (non-zero exit, names the
//! acknowledgement variable, never starts serving), silence on loopback, and exactly
//! one `restact mcp: warning:` line on stderr when the acknowledgement is set.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::io::{BufRead, BufReader};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

const ACK: &str = "RESTACT_MCP_ALLOW_NONLOOPBACK";
const SERVING: &str = "serving MCP over Streamable HTTP";

struct Run {
    lines: Vec<String>,
    /// `Some(success)` if the process exited by itself, `None` if we had to kill it
    /// after it announced it was serving.
    exited: Option<bool>,
}

fn run(listen: &str, ack: bool) -> Run {
    run_with(listen, ack.then_some("1"))
}

fn run_with(listen: &str, ack: Option<&str>) -> Run {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_restact"));
    cmd.arg("mcp");
    cmd.env_clear()
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        // Unreachable host: startup tolerates it (lazy re-resolution) and nothing here
        // needs a host.
        .env("RESTACT_MCP_HOST_URL", "http://127.0.0.1:1")
        .env("RESTACT_MCP_LISTEN", listen)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    if let Some(value) = ack {
        cmd.env(ACK, value);
    }
    let mut child = cmd.spawn().expect("spawn restact mcp");
    let stderr = child.stderr.take().expect("stderr piped");
    let (tx, rx) = mpsc::channel::<String>();
    std::thread::spawn(move || {
        for line in BufReader::new(stderr).lines().map_while(Result::ok) {
            if tx.send(line).is_err() {
                break;
            }
        }
    });

    let deadline = Instant::now() + Duration::from_secs(20);
    let mut lines = Vec::new();
    let mut exited = None;
    loop {
        match rx.recv_timeout(Duration::from_millis(100)) {
            Ok(line) => {
                let serving = line.contains(SERVING);
                lines.push(line);
                if serving {
                    break;
                }
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                // stderr closed: the process is exiting.
                exited = child.wait().ok().map(|s| s.success());
                break;
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                if let Ok(Some(status)) = child.try_wait() {
                    exited = Some(status.success());
                    while let Ok(l) = rx.try_recv() {
                        lines.push(l);
                    }
                    break;
                }
                assert!(
                    Instant::now() < deadline,
                    "restact mcp neither served nor exited: {lines:?}"
                );
            }
        }
    }
    if exited.is_none() {
        let _ = child.kill();
        let _ = child.wait();
    }
    Run { lines, exited }
}

fn warnings(run: &Run) -> Vec<&String> {
    run.lines
        .iter()
        .filter(|l| l.starts_with("restact mcp: warning:"))
        .collect()
}

#[test]
fn non_loopback_listen_without_ack_refuses_to_start() {
    for listen in ["0.0.0.0:0", "[::]:0", "[::ffff:127.0.0.1]:0"] {
        let r = run(listen, false);
        assert_eq!(
            r.exited,
            Some(false),
            "{listen}: must exit non-zero: {:?}",
            r.lines
        );
        let all = r.lines.join("\n");
        assert!(
            all.contains(ACK),
            "{listen}: refusal must name {ACK}: {all}"
        );
        assert!(
            !all.contains(SERVING),
            "{listen}: must never start serving: {all}"
        );
    }
}

#[test]
fn non_loopback_listen_with_ack_boots_with_exactly_one_warning_line() {
    let r = run("0.0.0.0:0", true);
    assert_eq!(r.exited, None, "must boot and serve: {:?}", r.lines);
    let w = warnings(&r);
    assert_eq!(
        w.len(),
        1,
        "exactly one `restact mcp: warning:` line expected: {:?}",
        r.lines
    );
    assert!(
        w[0].contains(ACK),
        "the warning must name the override: {}",
        w[0]
    );
}

#[test]
fn loopback_listen_boots_silently_without_ack() {
    for listen in ["127.0.0.1:0", "127.0.0.2:0", "[::1]:0"] {
        let r = run(listen, false);
        assert_eq!(
            r.exited, None,
            "{listen}: must boot and serve: {:?}",
            r.lines
        );
        assert!(
            warnings(&r).is_empty(),
            "{listen}: loopback must be silent: {:?}",
            r.lines
        );
    }
}

#[test]
fn loopback_listen_with_ack_set_stays_silent() {
    // The warning means "you overrode a safety rule"; on loopback nothing was overridden.
    let r = run("127.0.0.1:0", true);
    assert_eq!(r.exited, None, "{:?}", r.lines);
    assert!(warnings(&r).is_empty(), "{:?}", r.lines);
}

#[test]
fn ack_true_boots_with_the_warning() {
    let r = run_with("0.0.0.0:0", Some("true"));
    assert_eq!(r.exited, None, "{:?}", r.lines);
    assert_eq!(warnings(&r).len(), 1, "{:?}", r.lines);
}

#[test]
fn ack_with_any_other_value_exits_2_naming_the_variable() {
    for listen in ["0.0.0.0:0", "127.0.0.1:0"] {
        for value in ["", "0", "false", "yes", "garbage"] {
            let r = run_with(listen, Some(value));
            assert_eq!(r.exited, Some(false), "{listen} {value:?}: {:?}", r.lines);
            let all = r.lines.join("\n");
            assert!(all.contains(ACK), "{listen} {value:?}: {all}");
            assert!(all.contains("1") && all.contains("true"), "{all}");
            assert!(!all.contains(SERVING), "{listen} {value:?}: {all}");
        }
    }
}

#[test]
fn ack_bad_value_exit_code_is_2() {
    let out = Command::new(env!("CARGO_BIN_EXE_restact"))
        .arg("mcp")
        .env_clear()
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env("RESTACT_MCP_HOST_URL", "http://127.0.0.1:1")
        .env("RESTACT_MCP_LISTEN", "0.0.0.0:0")
        .env(ACK, "0")
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2), "{}", String::from_utf8_lossy(&out.stderr));
}
