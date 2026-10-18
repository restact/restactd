//! restact#415 - auth configuration that is set but unusable must REFUSE boot,
//! never degrade to a host with that auth off (which, with no other auth, is the
//! fully open anonymous-only M3 posture). Spawns the REAL `restactd` binary, like
//! `adr0109_delegation_switch_boot.rs`.
//!
//! Each refusal: non-zero exit before serving, stderr names the variable.
//! Positive control: the full valid OIDC set (https JWKS URL; the JWKS is
//! fetched lazily, so it need not be reachable) boots and binds.
//!
//! Run with `umask 022 && cargo test -p restactd --test config_fail_closed_boot`.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::io::Read;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

#[path = "support/bound_port.rs"]
mod bound_port;
use bound_port::wait_for_bound_port;

type Log = Arc<Mutex<Vec<u8>>>;

const AUTH_VARS: [&str; 6] = [
    "RESTACT_OIDC_ISSUER",
    "RESTACT_OIDC_JWKS_URL",
    "RESTACT_OIDC_AUDIENCE",
    "RESTACT_OIDC_JWT_HEADER",
    "RESTACT_JWT_SECRET",
    "RESTACT_TRUSTED_IDENTITY_HEADER",
];

fn spawn(data: &std::path::Path, env: &[(&str, &str)]) -> Child {
    let mut c = Command::new(env!("CARGO_BIN_EXE_restactd"));
    for v in AUTH_VARS {
        c.env_remove(v);
    }
    c.env("RESTACT_BIND", "127.0.0.1:0")
        .env("RESTACT_DATA_DIR", data)
        .env_remove("RESTACT_DATABASE_URL");
    for (k, v) in env {
        c.env(k, v);
    }
    c.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn restactd")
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

/// Boot with `env`; assert it exits non-zero by itself and names `var` on stderr.
fn assert_refuses_boot(env: &[(&str, &str)], var: &str) {
    let data = tempfile::tempdir().expect("data dir");
    let mut child = spawn(data.path(), env);
    let (_stdout, r1) = drain(child.stdout.take().expect("piped stdout"));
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
    let err = text(&stderr);
    let status = status.unwrap_or_else(|| panic!("{env:?} must refuse boot, not serve; stderr:\n{err}"));
    assert!(!status.success(), "{env:?} must exit non-zero; stderr:\n{err}");
    assert!(err.contains(var), "stderr must name {var}; stderr:\n{err}");
}

const ISSUER: (&str, &str) = ("RESTACT_OIDC_ISSUER", "https://issuer.invalid");
const JWKS: (&str, &str) = ("RESTACT_OIDC_JWKS_URL", "https://issuer.invalid/jwks.json");
const AUD: (&str, &str) = ("RESTACT_OIDC_AUDIENCE", "restact-test");

#[test]
fn a_non_https_oidc_jwks_url_refuses_boot() {
    assert_refuses_boot(
        &[ISSUER, ("RESTACT_OIDC_JWKS_URL", "http://issuer.invalid/jwks.json"), AUD],
        "RESTACT_OIDC_JWKS_URL",
    );
}

#[test]
fn an_invalid_oidc_jwt_header_refuses_boot() {
    assert_refuses_boot(&[ISSUER, JWKS, AUD, ("RESTACT_OIDC_JWT_HEADER", "not a header\n")], "RESTACT_OIDC_JWT_HEADER");
}

#[test]
fn a_partial_oidc_set_refuses_boot() {
    // Each of the three required variables set alone, and each pair.
    let all = [ISSUER, JWKS, AUD];
    for mask in 1u8..7 {
        let env: Vec<(&str, &str)> =
            all.iter().enumerate().filter(|(i, _)| mask & (1 << i) != 0).map(|(_, kv)| *kv).collect();
        let missing = all.iter().enumerate().find(|(i, _)| mask & (1 << i) == 0).map(|(_, kv)| kv.0).unwrap();
        // The message must name the variable that is missing or the OIDC set.
        let data = tempfile::tempdir().expect("data dir");
        let mut child = spawn(data.path(), &env);
        let (_o, r1) = drain(child.stdout.take().expect("stdout"));
        let (stderr, r2) = drain(child.stderr.take().expect("stderr"));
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
        let err = text(&stderr);
        let st = status.unwrap_or_else(|| panic!("partial OIDC {env:?} must refuse boot; stderr:\n{err}"));
        assert!(!st.success(), "partial OIDC {env:?} must exit non-zero; stderr:\n{err}");
        assert!(err.contains(missing), "stderr must name the missing {missing}; stderr:\n{err}");
    }
}

#[test]
fn the_full_valid_oidc_set_boots() {
    let data = tempfile::tempdir().expect("data dir");
    let mut child = spawn(data.path(), &[ISSUER, JWKS, AUD]);
    let (stdout, r1) = drain(child.stdout.take().expect("stdout"));
    let (stderr, r2) = drain(child.stderr.take().expect("stderr"));
    let _port = wait_for_bound_port(&mut child, &stdout, &stderr, Duration::from_secs(30));
    let _ = child.kill();
    let _ = child.wait();
    let _ = r1.join();
    let _ = r2.join();
}

/// A set-but-empty `RESTACT_JWT_SECRET` is today filtered to "unset" and the host
/// boots anonymous-only (open). An operator who set the variable meant auth on.
#[test]
fn an_empty_jwt_secret_refuses_boot() {
    assert_refuses_boot(&[("RESTACT_JWT_SECRET", "")], "RESTACT_JWT_SECRET");
}

/// Same for a blank trusted-identity header name (`env_opt` drops it to "off").
#[test]
fn a_blank_trusted_identity_header_refuses_boot() {
    assert_refuses_boot(&[("RESTACT_TRUSTED_IDENTITY_HEADER", "")], "RESTACT_TRUSTED_IDENTITY_HEADER");
}
