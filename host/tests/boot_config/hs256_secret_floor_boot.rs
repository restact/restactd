//! restact#433 - `RESTACT_JWT_SECRET` must be at least 32 bytes (the HS256 hash
//! output size, RFC 7518 section 3.2). A shorter secret refuses boot, counted in
//! bytes, with a message that names the variable and never prints the secret.
//! Spawns the REAL `restactd` binary, like `config_fail_closed_boot.rs`.
//!
//! Run with `cargo test -p restactd --test boot_config -- hs256_secret_floor_boot::`.

use crate::kill_on_drop::{KillOnDrop, SpawnOwned};
use crate::private_tempdir;

use std::io::Read;
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::bound_port;
use bound_port::wait_for_bound_port;

type Log = Arc<Mutex<Vec<u8>>>;

/// `process` boots under `RESTACT_ISOLATION=process`, else in-process.
fn spawn_on(data: &std::path::Path, secret: &str, process: bool) -> KillOnDrop {
    let mut c = Command::new(env!("CARGO_BIN_EXE_restactd"));
    c.env("RESTACT_JWT_SECRET", secret)
        .env("RESTACT_BIND", "127.0.0.1:0")
        .env("RESTACT_DATA_DIR", data)
        .env_remove("RESTACT_DATABASE_URL")
        .env_remove("RESTACT_TRUSTED_IDENTITY_HEADER")
        .env_remove("RESTACT_OIDC_ISSUER");
    if process {
        c.env("RESTACT_ISOLATION", "process");
    } else {
        c.env_remove("RESTACT_ISOLATION");
    }
    c.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn_owned().expect("spawn restactd")
}

fn drain(mut stream: impl Read + Send + 'static) -> (Log, std::thread::JoinHandle<()>) {
    let log: Log = Arc::new(Mutex::new(Vec::new()));
    let log2 = log.clone();
    let h = std::thread::spawn(move || {
        let mut buf = [0u8; 8192];
        loop {
            match stream.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => log2.lock().expect("log").extend_from_slice(&buf[..n]),
            }
        }
    });
    (log, h)
}

fn text(log: &Log) -> String {
    String::from_utf8_lossy(&log.lock().expect("log")).into_owned()
}

/// Boot with `secret`; wait for it to exit by itself and return its status, stderr and stdout.
fn boot_and_exit(secret: &str, process: bool) -> (std::process::ExitStatus, String, String) {
    let data = private_tempdir::private_tempdir();
    let mut child = spawn_on(data.path(), secret, process);
    let (stdout, r1) = drain(child.stdout.take().expect("piped stdout"));
    let (stderr, r2) = drain(child.stderr.take().expect("piped stderr"));
    let deadline = Instant::now() + Duration::from_secs(20);
    let mut status = None;
    while Instant::now() < deadline {
        if let Ok(Some(st)) = child.try_wait() {
            status = Some(st);
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    if status.is_none() {
        let _ = child.kill();
    }
    let _ = child.wait();
    let _ = r1.join();
    let _ = r2.join();
    let (err, out) = (text(&stderr), text(&stdout));
    let status =
        status.unwrap_or_else(|| panic!("a {}-byte secret must refuse boot, not serve; stderr:\n{err}", secret.len()));
    (status, err, out)
}

/// Boot with `secret`; assert it exits non-zero by itself, names the variable and
/// leaks neither the secret nor any slice of it on stderr or stdout.
fn assert_refused(secret: &str) {
    let (status, err, out) = boot_and_exit(secret, false);
    assert!(!status.success(), "must exit non-zero; stderr:\n{err}");
    assert!(err.contains("RESTACT_JWT_SECRET"), "stderr names the variable:\n{err}");
    assert!(err.contains("32"), "stderr states the 32-byte minimum:\n{err}");
    assert!(!err.contains(secret) && !out.contains(secret), "the secret must never be printed:\n{err}\n{out}");
}

/// Boot with `secret`; assert it binds and serves, then stop it.
fn assert_boots(secret: &str) {
    assert_boots_on(secret, false);
}

fn assert_boots_on(secret: &str, process: bool) {
    let data = private_tempdir::private_tempdir();
    let mut child = spawn_on(data.path(), secret, process);
    let (stdout, r1) = drain(child.stdout.take().expect("piped stdout"));
    let (stderr, r2) = drain(child.stderr.take().expect("piped stderr"));
    let _port = wait_for_bound_port(&mut child, &stdout, &stderr, Duration::from_secs(30));
    let _ = child.kill();
    let _ = child.wait();
    let _ = r1.join();
    let _ = r2.join();
}

fn a_31_byte_jwt_secret_refuses_boot() {
    let secret = "q".repeat(31);
    let secret = secret.as_str();
    assert_eq!(secret.len(), 31);
    assert_refused(secret);
}

fn a_short_dev_style_jwt_secret_refuses_boot() {
    assert_refused("dev-secret");
}

fn a_32_byte_jwt_secret_boots() {
    let secret = "q".repeat(32);
    let secret = secret.as_str();
    assert_eq!(secret.len(), 32);
    assert_boots(secret);
}

fn the_floor_counts_bytes_not_characters() {
    // 16 two-byte characters: 32 bytes, 16 chars. Counted in bytes it boots.
    let wide = "\u{e9}".repeat(16);
    assert_eq!((wide.len(), wide.chars().count()), (32, 16));
    assert_boots(&wide);
    // 15 two-byte characters + one ASCII byte: 31 bytes, refused.
    let short = format!("{}a", "\u{e9}".repeat(15));
    assert_eq!(short.len(), 31);
    assert_refused(&short);
}

/// The public example value from the docs: it passes the length floor, so only an exact match refuses it.
const PLACEHOLDER: &str = "replace-with-at-least-32-random-bytes";

/// A placeholder-length secret that is not the placeholder.
const SAME_LENGTH_REAL: &str = "rEaL-secret-0123456789-abcdefghijklmn";

fn assert_placeholder_refused(secret: &str, process: bool) {
    let (status, err, out) = boot_and_exit(secret, process);
    assert_eq!(status.code(), Some(1), "process={process}: must exit 1; stderr:\n{err}");
    assert!(err.contains("RESTACT_JWT_SECRET"), "process={process}: names the variable:\n{err}");
    assert!(err.contains("openssl rand"), "process={process}: says how to generate one:\n{err}");
    assert!(!out.contains("REST:ACT host on"), "process={process}: printed the boot line before refusing:\n{out}");
}

fn the_documented_placeholder_secret_refuses_boot() {
    assert_placeholder_refused(PLACEHOLDER, false);
    assert_placeholder_refused(PLACEHOLDER, true);
}

fn a_whitespace_padded_placeholder_refuses_boot() {
    assert_placeholder_refused(&format!(" {PLACEHOLDER}\t"), false);
}

fn a_same_length_random_secret_still_boots() {
    assert_eq!(SAME_LENGTH_REAL.len(), PLACEHOLDER.len(), "the control must pass the same length floor");
    assert_boots_on(SAME_LENGTH_REAL, false);
    assert_boots_on(SAME_LENGTH_REAL, true);
}

#[test]
fn hs256_secret_floor_boot_batch_01() {
    batch!(
        a_31_byte_jwt_secret_refuses_boot,
        a_short_dev_style_jwt_secret_refuses_boot,
        a_32_byte_jwt_secret_boots,
        the_floor_counts_bytes_not_characters,
    );
}

#[test]
fn hs256_secret_floor_boot_batch_02() {
    batch!(
        the_documented_placeholder_secret_refuses_boot,
        a_whitespace_padded_placeholder_refuses_boot,
        a_same_length_random_secret_still_boots,
    );
}
