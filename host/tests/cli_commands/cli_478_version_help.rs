//! restact#478: `restactd --version` / `--help`, the argument contract, and the boot
//! version line. Black-box against the built binary (see docs/start/install.md).
//!
//! Every one-shot spawn sets `RESTACT_BIND=not-an-address` and a data dir that must not be
//! created: if the binary ever booted it would exit 1 on the bind refusal (never hang), so
//! exit 0 or 2 proves it did not boot.

use crate::private_tempdir;

use crate::bound_port;

use std::path::Path;
use std::process::{Command, Output, Stdio};

fn run(args: &[&str], data: &Path) -> Output {
    Command::new(env!("CARGO_BIN_EXE_restactd"))
        .args(args)
        .env("RESTACT_BIND", "not-an-address")
        .env("RESTACT_DATA_DIR", data.join("must-not-exist"))
        .stdin(Stdio::null())
        .output()
        .expect("spawn restactd")
}

fn out(o: &Output) -> String {
    String::from_utf8_lossy(&o.stdout).into_owned()
}
fn err(o: &Output) -> String {
    String::from_utf8_lossy(&o.stderr).into_owned()
}

fn version_line_of_binary() -> String {
    let d = private_tempdir::private_tempdir();
    let o = run(&["--version"], d.path());
    assert_eq!(o.status.code(), Some(0), "--version must exit 0; stderr: {}", err(&o));
    out(&o)
}

fn version_flag_prints_the_build_line() {
    for flag in ["--version", "-V"] {
        let d = private_tempdir::private_tempdir();
        let o = run(&[flag], d.path());
        assert_eq!(o.status.code(), Some(0), "{flag}: exit 0; stderr: {}", err(&o));
        let stdout = out(&o);
        assert!(stdout.ends_with('\n'), "{flag}: newline-terminated: {stdout:?}");
        assert_eq!(stdout.lines().count(), 1, "{flag}: exactly one line: {stdout:?}");
        assert_eq!(err(&o), "", "{flag}: stderr empty");

        let toks: Vec<&str> = stdout.trim_end().split(' ').collect();
        assert_eq!(toks.len(), 6, "{flag}: six space-separated tokens: {stdout:?}");
        assert_eq!(toks[0], "restactd", "{flag}: {stdout:?}");
        assert_eq!(toks[1], "dev", "{flag}: a source build reports dev, not the package version: {stdout:?}");

        let commit = toks[2].strip_prefix("commit=").unwrap_or_else(|| panic!("commit= in {stdout:?}"));
        let hex = commit.strip_suffix("-dirty").unwrap_or(commit);
        if in_git_checkout() {
            assert!(
                (7..=12).contains(&hex.len()) && hex.chars().all(|c| matches!(c, '0'..='9' | 'a'..='f')),
                "{flag}: commit is lowercase hex (+ -dirty), never unknown, in a git checkout: {commit:?}"
            );
        }
        let target = toks[3].strip_prefix("target=").unwrap_or_else(|| panic!("target= in {stdout:?}"));
        assert!(target.contains('-'), "{flag}: target triple: {target:?}");
        let profile = toks[4].strip_prefix("profile=").unwrap_or_else(|| panic!("profile= in {stdout:?}"));
        assert!(profile == "release" || profile == "debug", "{flag}: profile: {profile:?}");
        let feats = toks[5].strip_prefix("features=").unwrap_or_else(|| panic!("features= in {stdout:?}"));
        let listed: Vec<&str> = if feats == "none" { vec![] } else { feats.split(',').collect() };
        let mut sorted = listed.clone();
        sorted.sort_unstable();
        assert_eq!(listed, sorted, "{flag}: features sorted: {feats:?}");
        assert!(!listed.contains(&"default"), "{flag}: default excluded: {feats:?}");
        for (name, on) in [
            ("otel", cfg!(feature = "otel")),
            ("openbao", cfg!(feature = "openbao")),
            ("postgres", cfg!(feature = "postgres")),
        ] {
            assert_eq!(listed.contains(&name), on, "{flag}: feature {name} listed iff enabled: {feats:?}");
        }
    }
}

/// A source tarball has no `.git`; the commit may legitimately be `unknown` there.
fn in_git_checkout() -> bool {
    std::process::Command::new("git")
        .arg("-C")
        .arg(env!("CARGO_MANIFEST_DIR"))
        .args(["rev-parse", "--show-toplevel"])
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

/// A plain (non-release) build prints `restactd dev commit=<hex>`; git is read in every profile.
fn source_build_prints_dev_and_a_real_commit() {
    let line = version_line_of_binary();
    assert!(line.starts_with("restactd dev commit="), "dev token and commit first: {line:?}");
    if in_git_checkout() {
        assert!(!line.contains("commit=unknown"), "built from a git checkout, the commit is known: {line:?}");
    }
}

fn version_and_help_have_no_side_effects() {
    for flag in ["--version", "--help"] {
        let d = private_tempdir::private_tempdir();
        let o = run(&[flag], d.path());
        assert_eq!(o.status.code(), Some(0), "{flag}: exit 0; stderr: {}", err(&o));
        assert!(!d.path().join("must-not-exist").exists(), "{flag}: data dir must not be created");
        assert_eq!(err(&o), "", "{flag}: stderr empty (telemetry init never ran)");
        assert!(!out(&o).is_empty(), "{flag}: prints something on stdout");
    }
}

fn help_flag_prints_usage() {
    for flag in ["--help", "-h"] {
        let d = private_tempdir::private_tempdir();
        let o = run(&[flag], d.path());
        assert_eq!(o.status.code(), Some(0), "{flag}: exit 0; stderr: {}", err(&o));
        let stdout = out(&o);
        for needle in ["Usage: restactd", "RESTACT_", "docs/configuration.md"] {
            assert!(stdout.contains(needle), "{flag}: help mentions {needle:?}: {stdout}");
        }
        assert_eq!(err(&o), "", "{flag}: stderr empty");
    }
}

fn unknown_arguments_are_usage_errors() {
    for arg in ["--bogus", "-x", "serve", "bogus"] {
        let d = private_tempdir::private_tempdir();
        let o = run(&[arg], d.path());
        assert_eq!(
            o.status.code(),
            Some(2),
            "{arg}: usage error exit 2 (1 would mean it booted); stdout: {} stderr: {}",
            out(&o),
            err(&o)
        );
        assert_eq!(out(&o), "", "{arg}: stdout empty");
        let e = err(&o);
        assert!(e.contains("Usage: restactd"), "{arg}: usage on stderr: {e}");
        assert!(e.contains(arg), "{arg}: names the offending argument: {e}");
        assert!(!d.path().join("must-not-exist").exists(), "{arg}: nothing started");
    }
}

fn assert_version_line_precedes_banner(extra_env: &[(&str, &str)], label: &str) {
    let want = version_line_of_binary();
    let want = want.trim_end();
    let host = bound_port::BoundHost::start("127.0.0.1:0", extra_env);
    let stdout = host.stdout_text();
    let lines: Vec<&str> = stdout.lines().collect();
    let matches: Vec<usize> = lines.iter().enumerate().filter(|(_, l)| **l == want).map(|(i, _)| i).collect();
    assert_eq!(matches.len(), 1, "{label}: exactly one line equal to --version output {want:?}; stdout:\n{stdout}");
    let banner = lines
        .iter()
        .position(|l| l.starts_with("REST:ACT host on http://"))
        .unwrap_or_else(|| panic!("{label}: banner missing; stdout:\n{stdout}"));
    assert!(matches[0] < banner, "{label}: version line comes before the banner; stdout:\n{stdout}");
    assert_eq!(matches[0], 0, "{label}: version line is the FIRST stdout line; stdout:\n{stdout}");
    assert!(!lines[banner].contains("restactd "), "{label}: never appended to the banner line: {:?}", lines[banner]);
}

fn boot_prints_the_version_line_before_the_banner() {
    assert_version_line_precedes_banner(&[], "default executor");
}

fn boot_prints_the_version_line_before_the_banner_process_isolation() {
    assert_version_line_precedes_banner(&[("RESTACT_ISOLATION", "process")], "process isolation");
}

/// Bare `restactd` still serves (no argv is the unchanged path).
fn bare_restactd_still_serves() {
    let host = bound_port::BoundHost::start("127.0.0.1:0", &[]);
    assert!(host.port.is_some(), "bare restactd bound a port: {}", host.boot_line);
    let lock = host.data_dir().join("locks/data-dir.lock");
    assert!(lock.exists(), "a running host's data directory is still there: {}", lock.display());
}

#[test]
fn cli_478_version_help_batch_01() {
    batch!(
        version_flag_prints_the_build_line,
        source_build_prints_dev_and_a_real_commit,
        version_and_help_have_no_side_effects,
        help_flag_prints_usage,
    );
}

#[test]
fn cli_478_version_help_batch_02() {
    batch!(
        unknown_arguments_are_usage_errors,
        boot_prints_the_version_line_before_the_banner,
        boot_prints_the_version_line_before_the_banner_process_isolation,
        bare_restactd_still_serves,
    );
}
