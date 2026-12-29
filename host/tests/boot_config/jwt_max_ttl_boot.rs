//! `RESTACT_JWT_MAX_TTL_SECS` is parsed at boot. A malformed value or one under the
//! one-hour floor refuses to start (exit 1, stderr naming the variable), with or without a secret;
//! `off` boots with a warning when a secret is configured; a valid value boots silently. Black-box
//! against the real `restactd` binary on a loopback port 0. Run with
//! `cargo test -p restactd --test boot_config -- jwt_max_ttl_boot::`.

use crate::drained;
use crate::kill_on_drop::{KillOnDrop, SpawnOwned};

use std::ffi::{OsStr, OsString};
use std::os::unix::ffi::OsStrExt;
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const VAR: &str = "RESTACT_JWT_MAX_TTL_SECS";
const SECRET: &str = "jwt-max-ttl-boot-secret-0123456789abcdef";

type Log = Arc<Mutex<Vec<u8>>>;

fn text(l: &Log) -> String {
    String::from_utf8_lossy(&l.lock().unwrap()).into_owned()
}

struct Proc {
    child: KillOnDrop,
    stdout: Log,
    stderr: Log,
    stdout_reader: Option<std::thread::JoinHandle<()>>,
    stderr_reader: Option<std::thread::JoinHandle<()>>,
}

impl Drop for Proc {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn spawn(env: &[(&str, OsString)]) -> Proc {
    let mut c = Command::new(env!("CARGO_BIN_EXE_restactd"));
    for (k, _) in std::env::vars() {
        if k.starts_with("RESTACT_") || k.starts_with("OTEL_") {
            c.env_remove(k);
        }
    }
    c.env("RESTACT_BIND", "127.0.0.1:0");
    for (k, v) in env {
        c.env(k, v);
    }
    let mut child =
        c.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn_owned().expect("spawn restactd");
    let (stdout, stdout_reader) = drained::spawn_reader(child.stdout.take().unwrap());
    let (stderr, stderr_reader) = drained::spawn_reader(child.stderr.take().unwrap());
    Proc { child, stdout, stderr, stdout_reader, stderr_reader }
}

enum Outcome {
    Exited(Option<i32>),
    Serving,
}

fn settle(p: &mut Proc) -> Outcome {
    let end = Instant::now() + Duration::from_secs(60);
    loop {
        if let Some(st) = p.child.try_wait().unwrap() {
            drained::finish(&mut p.stdout_reader, &p.stdout, "stdout");
            drained::finish(&mut p.stderr_reader, &p.stderr, "stderr");
            return Outcome::Exited(st.code());
        }
        if text(&p.stdout).contains("REST:ACT host on http://") {
            return Outcome::Serving;
        }
        assert!(Instant::now() < end, "restactd neither exited nor served in 60s\nstderr: {}", text(&p.stderr));
        std::thread::sleep(Duration::from_millis(30));
    }
}

fn os(s: &str) -> OsString {
    OsString::from(s)
}

fn refused(env: &[(&str, OsString)], why: &str) -> String {
    let mut p = spawn(env);
    match settle(&mut p) {
        Outcome::Exited(code) => assert_eq!(code, Some(1), "{why}: exit {code:?}\nstderr: {}", text(&p.stderr)),
        Outcome::Serving => panic!("{why}: booted and served\nstderr: {}", text(&p.stderr)),
    }
    assert!(!text(&p.stdout).contains("REST:ACT host on"), "{why}: printed the boot line before refusing");
    text(&p.stderr)
}

fn serves(env: &[(&str, OsString)], why: &str) -> String {
    let mut p = spawn(env);
    match settle(&mut p) {
        Outcome::Serving => {}
        Outcome::Exited(code) => panic!("{why}: exited {code:?}\nstderr: {}", text(&p.stderr)),
    }
    // The host writes its boot warnings before the boot line, but the stderr reader is a separate
    // thread, so read only once it has seen EOF.
    let _ = p.child.kill();
    let _ = p.child.wait();
    drained::finish(&mut p.stderr_reader, &p.stderr, "stderr");
    text(&p.stderr)
}

fn with_secret(v: OsString) -> Vec<(&'static str, OsString)> {
    vec![("RESTACT_JWT_SECRET", os(SECRET)), (VAR, v)]
}

/// The mistakes an operator makes with a duration: a unit suffix, a sign, an empty string
/// (compose turns an unset `${VAR}` into one), a float, a value under the floor, junk bytes.
fn a_malformed_or_sub_floor_value_refuses_to_boot_and_names_the_variable() {
    let cases: [(&str, OsString); 9] = [
        ("a unit suffix", os("7d")),
        ("a seconds suffix", os("3600s")),
        ("an empty string", os("")),
        ("a negative", os("-1")),
        ("a float", os("1e6")),
        ("under the floor", os("600")),
        ("one under the floor", os("3599")),
        ("an overflowing digit string", os(&"9".repeat(400))),
        ("non-Unicode", OsStr::from_bytes(b"\xff\xfe").to_os_string()),
    ];
    for (why, v) in cases {
        let err = refused(&with_secret(v), why);
        assert!(err.contains(VAR), "{why}: the refusal must name {VAR}\nstderr: {err}");
    }
}

fn the_floor_is_named_in_the_refusal() {
    let err = refused(&with_secret(os("600")), "under the floor");
    assert!(err.contains("3600"), "the refusal must name the floor\nstderr: {err}");
}

/// The value is parsed even when no secret is set, so a typo is caught before a secret is added.
fn a_malformed_value_refuses_without_a_secret_too() {
    let err = refused(&[(VAR, os("7d"))], "malformed, no secret");
    assert!(err.contains(VAR), "stderr: {err}");
}

/// `off` is an explicit downgrade on an authenticated host: it boots, and says so once.
fn off_boots_with_a_warning_naming_the_variable() {
    for v in ["off", "0"] {
        let err = serves(&with_secret(os(v)), &format!("{VAR}={v}"));
        let warnings: Vec<&str> = err.lines().filter(|l| l.starts_with("warning:") && l.contains(VAR)).collect();
        assert_eq!(warnings.len(), 1, "{VAR}={v}: exactly one warning naming the variable\nstderr: {err}");
    }
}

fn a_valid_cap_boots_silently() {
    for v in ["3600", " 86400 ", "604800"] {
        let err = serves(&with_secret(os(v)), &format!("{VAR}={v:?}"));
        assert!(!err.contains(VAR), "{VAR}={v:?}: a valid cap must not mention the variable\nstderr: {err}");
    }
}

/// Unset is the 7-day default: it boots and does not warn.
fn unset_boots_silently_with_a_secret() {
    let err = serves(&[("RESTACT_JWT_SECRET", os(SECRET))], "unset");
    assert!(!err.contains(VAR), "stderr: {err}");
}

#[test]
fn jwt_max_ttl_boot_batch_01() {
    batch!(
        a_malformed_or_sub_floor_value_refuses_to_boot_and_names_the_variable,
        the_floor_is_named_in_the_refusal,
        a_malformed_value_refuses_without_a_secret_too,
        off_boots_with_a_warning_naming_the_variable,
    );
}

#[test]
fn jwt_max_ttl_boot_batch_02() {
    batch!(a_valid_cap_boots_silently, unset_boots_silently_with_a_secret,);
}
