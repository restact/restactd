//! Re-running one test of this binary in a child process, for tests that mutate process-global
//! state (environment, the tracing subscriber, the rustls provider) which sibling tests in the same
//! binary must never see.
//!
//! A child started with `--exact <path>` that matches no test exits 0, so `ran_one` and
//! `run_in_fresh_process` insist the child reports exactly one test run and passed.
#![allow(dead_code)]

use std::process::Command;

const CHILD_MARKER: &str = "RESTACT_FRESH_PROCESS_CHILD";

/// True when libtest's output says one test ran (`running 1 test`).
pub fn ran_one(stdout: &str) -> bool {
    stdout.lines().any(|l| l.trim() == "running 1 test")
}

/// Panics unless a re-exec'd child's stdout shows its one test ran.
pub fn assert_ran_one(test_path: &str, stdout: &str) {
    assert!(ran_one(stdout), "the child `--exact {test_path}` ran no test (a wrong path passes vacuously):\n{stdout}");
}

/// Runs `body` in a fresh process: the parent re-execs this binary for the test at `test_path`
/// (`module::fn`, the calling test itself) and the child, seeing the marker, runs `body`.
pub fn run_in_fresh_process(test_path: &str, body: impl FnOnce()) {
    if std::env::var_os(CHILD_MARKER).is_some() {
        body();
        return;
    }
    // no-first-compile-lock: the child only runs the in-process body, it never compiles a component
    let exe = std::env::current_exe().expect("current_exe");
    let out = Command::new(exe)
        .args(["--exact", test_path, "--nocapture", "--test-threads=1"])
        .env(CHILD_MARKER, "1")
        .output()
        .expect("re-exec test binary");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success(),
        "fresh-process child {test_path} failed ({:?}):\nstdout:\n{stdout}\nstderr:\n{}",
        out.status,
        String::from_utf8_lossy(&out.stderr),
    );
    assert_ran_one(test_path, &stdout);
    assert!(
        stdout.contains("1 passed; 0 failed"),
        "fresh-process child {test_path} did not report 1 passed:\n{stdout}"
    );
}
