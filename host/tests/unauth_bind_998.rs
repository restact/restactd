//! restactd#998: a host with no authentication configured refuses a non-loopback bind unless
//! `RESTACT_ALLOW_UNAUTHENTICATED_BIND` turns the refusal off. Black-box against the real
//! `restactd` binary, in-process and with process isolation.
//!
//! The Host allowlist (`RESTACT_ALLOWED_HOSTS`) is set in every case, so the older refusal for a
//! non-loopback bind without an allowlist never fires first. Every case binds port 0, so no case
//! needs a fixed port. Run with `cargo test -p restactd --test unauth_bind_998`.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

#[path = "common/private_tempdir.rs"]
mod private_tempdir;

use std::io::Read;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const SECRET: &str = "unauth-bind-998-secret-0123456789abcdef";
const OVERRIDE: &str = "RESTACT_ALLOW_UNAUTHENTICATED_BIND";

type Log = Arc<Mutex<Vec<u8>>>;

fn drain(mut s: impl Read + Send + 'static) -> Log {
    let log: Log = Arc::new(Mutex::new(Vec::new()));
    let l2 = log.clone();
    std::thread::spawn(move || {
        let mut buf = [0u8; 8192];
        loop {
            match s.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => l2.lock().unwrap().extend_from_slice(&buf[..n]),
            }
        }
    });
    log
}

fn text(l: &Log) -> String {
    String::from_utf8_lossy(&l.lock().unwrap()).into_owned()
}

struct Proc {
    child: Child,
    stdout: Log,
    stderr: Log,
    _data: Option<tempfile::TempDir>,
}

impl Drop for Proc {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[derive(Clone, Copy, Debug)]
enum Backend {
    InProcess,
    Process,
}

/// Start restactd with `env` on top of a scrubbed environment: no inherited bind, allowlist,
/// isolation, store or authentication setting reaches it.
fn spawn(backend: Backend, env: &[(&str, &str)]) -> Proc {
    let mut c = Command::new(env!("CARGO_BIN_EXE_restactd"));
    for v in [
        "RESTACT_DATA_DIR",
        "RESTACT_DATABASE_URL",
        "RESTACT_ISOLATION",
        "RESTACT_BIND",
        "RESTACT_ALLOWED_HOSTS",
        "RESTACT_JWT_SECRET",
        "RESTACT_OIDC_ISSUER",
        "RESTACT_OIDC_JWKS_URL",
        "RESTACT_OIDC_AUDIENCE",
        "RESTACT_TRUSTED_IDENTITY_HEADER",
        OVERRIDE,
    ] {
        c.env_remove(v);
    }
    let data = match backend {
        Backend::InProcess => None,
        Backend::Process => {
            let d = private_tempdir::private_tempdir();
            c.env("RESTACT_ISOLATION", "process").env("RESTACT_DATA_DIR", d.path());
            Some(d)
        }
    };
    for (k, v) in env {
        c.env(k, v);
    }
    let mut child = c.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().expect("spawn restactd");
    let stdout = drain(child.stdout.take().unwrap());
    let stderr = drain(child.stderr.take().unwrap());
    Proc { child, stdout, stderr, _data: data }
}

enum Outcome {
    Exited(Option<i32>),
    Serving,
}

/// Wait until the host exits or prints its boot line (then it is serving).
fn settle(p: &mut Proc) -> Outcome {
    let end = Instant::now() + Duration::from_secs(60);
    loop {
        if let Some(st) = p.child.try_wait().unwrap() {
            std::thread::sleep(Duration::from_millis(100));
            return Outcome::Exited(st.code());
        }
        if text(&p.stdout).contains("REST:ACT host on http://") {
            return Outcome::Serving;
        }
        assert!(Instant::now() < end, "restactd neither exited nor served in 60s\nstderr: {}", text(&p.stderr));
        std::thread::sleep(Duration::from_millis(30));
    }
}

fn open(bind: &'static str) -> Vec<(&'static str, &'static str)> {
    vec![("RESTACT_BIND", bind), ("RESTACT_ALLOWED_HOSTS", "localhost")]
}

fn refused(backend: Backend, env: &[(&str, &str)], why: &str) -> String {
    let mut p = spawn(backend, env);
    match settle(&mut p) {
        Outcome::Exited(code) => assert_eq!(code, Some(1), "{backend:?} {why}: exit {code:?}\nstderr: {}", text(&p.stderr)),
        Outcome::Serving => panic!("{backend:?} {why}: booted and served\nstdout: {}\nstderr: {}", text(&p.stdout), text(&p.stderr)),
    }
    assert!(!text(&p.stdout).contains("REST:ACT host on"), "{backend:?} {why}: printed the boot line before refusing");
    text(&p.stderr)
}

fn serves(backend: Backend, env: &[(&str, &str)], why: &str) -> String {
    let mut p = spawn(backend, env);
    match settle(&mut p) {
        Outcome::Serving => {}
        Outcome::Exited(code) => panic!("{backend:?} {why}: exited {code:?}\nstderr: {}", text(&p.stderr)),
    }
    text(&p.stderr)
}

const BACKENDS: [Backend; 2] = [Backend::InProcess, Backend::Process];

#[test]
fn an_unauthenticated_non_loopback_bind_is_refused_and_names_the_override() {
    for b in BACKENDS {
        for bind in ["0.0.0.0:0", "[::]:0"] {
            let err = refused(b, &open(bind), &format!("{bind} with no authentication"));
            assert!(err.contains(OVERRIDE), "{b:?} {bind}: the refusal must name {OVERRIDE}\nstderr: {err}");
            assert!(err.contains("RESTACT_JWT_SECRET"), "{b:?} {bind}: the refusal must say how to turn authentication on\nstderr: {err}");
            assert_eq!(err.matches(OVERRIDE).count(), 1, "{b:?} {bind}: one refusal line, not two\nstderr: {err}");
        }
    }
}

#[test]
fn the_override_boots_an_unauthenticated_non_loopback_bind_with_a_warning() {
    for b in BACKENDS {
        let mut env = open("0.0.0.0:0");
        env.push((OVERRIDE, "1"));
        let err = serves(b, &env, "the override set");
        assert!(err.contains(OVERRIDE), "{b:?}: booting on the override must warn and name it\nstderr: {err}");
    }
}

#[test]
fn an_override_that_is_not_a_boolean_is_refused() {
    for b in BACKENDS {
        let mut env = open("0.0.0.0:0");
        env.push((OVERRIDE, "please"));
        let err = refused(b, &env, "a bad override value");
        assert!(err.contains(OVERRIDE) && err.contains("boolean"), "{b:?}: {err}");
    }
}

#[test]
fn an_override_set_to_false_still_refuses() {
    let mut env = open("0.0.0.0:0");
    env.push((OVERRIDE, "0"));
    refused(Backend::InProcess, &env, "the override set to 0");
}

#[test]
fn authentication_on_boots_a_non_loopback_bind_without_the_override() {
    for b in BACKENDS {
        let mut jwt = open("0.0.0.0:0");
        jwt.push(("RESTACT_JWT_SECRET", SECRET));
        let err = serves(b, &jwt, "a JWT secret");
        assert!(!err.contains(OVERRIDE), "{b:?}: an authenticated host must not mention the override\nstderr: {err}");

        let mut trusted = open("0.0.0.0:0");
        trusted.push(("RESTACT_TRUSTED_IDENTITY_HEADER", "X-Restact-User"));
        serves(b, &trusted, "a trusted identity header");
    }
}

#[test]
fn a_loopback_bind_with_no_authentication_is_unchanged() {
    for b in BACKENDS {
        for bind in ["127.0.0.1:0", "[::1]:0"] {
            let err = serves(b, &[("RESTACT_BIND", bind)], &format!("{bind} with no authentication"));
            assert!(!err.contains(OVERRIDE), "{b:?} {bind}: a loopback host must not mention the override\nstderr: {err}");
        }
    }
}

#[test]
fn a_partial_oidc_set_gets_its_own_refusal_not_the_override() {
    let mut env = open("0.0.0.0:0");
    env.push(("RESTACT_OIDC_JWKS_URL", "http://127.0.0.1:9/jwks"));
    let err = refused(Backend::InProcess, &env, "a partial OIDC set");
    assert!(err.contains("missing RESTACT_OIDC_ISSUER"), "the OIDC refusal must win\nstderr: {err}");
    assert!(!err.contains(OVERRIDE), "a partial OIDC set is a configuration error, not an unauthenticated bind\nstderr: {err}");
}
