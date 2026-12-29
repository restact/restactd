//! restactd#998: a host with no authentication configured refuses a non-loopback bind unless
//! `RESTACT_ALLOW_UNAUTHENTICATED_BIND` turns the refusal off. Black-box against the real
//! `restactd` binary, in-process and with process isolation.
//!
//! The Host allowlist (`RESTACT_ALLOWED_HOSTS`) is set in every case but the one that tests the
//! allowlist refusal after the bind, so elsewhere that older refusal never fires first. Every case
//! binds port 0, so no case needs a fixed port. An IP literal is refused by the early check, before
//! bootstrap; a host name only by the checks after the bind, which the cases drive through this
//! machine's host name and through `0`, which resolves to `0.0.0.0` everywhere. Run with
//! `cargo test -p restactd --test boot_config -- unauth_bind_998::`.

use crate::drained;
use crate::kill_on_drop::{KillOnDrop, SpawnOwned};
use crate::private_tempdir;

use std::net::ToSocketAddrs;
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const SECRET: &str = "unauth-bind-998-secret-0123456789abcdef";
const OVERRIDE: &str = "RESTACT_ALLOW_UNAUTHENTICATED_BIND";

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

/// Start restactd with `env` on top of a scrubbed environment: no RESTACT_*/OTEL_* variable from
/// the surrounding shell reaches it.
fn spawn(backend: Backend, env: &[(&str, &str)]) -> Proc {
    let mut c = Command::new(env!("CARGO_BIN_EXE_restactd"));
    for (k, _) in std::env::vars() {
        if k.starts_with("RESTACT_") || k.starts_with("OTEL_") {
            c.env_remove(k);
        }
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
    let mut child =
        c.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn_owned().expect("spawn restactd");
    let (stdout, stdout_reader) = drained::spawn_reader(child.stdout.take().unwrap());
    let (stderr, stderr_reader) = drained::spawn_reader(child.stderr.take().unwrap());
    Proc { child, stdout, stderr, stdout_reader, stderr_reader, _data: data }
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

fn open(bind: &'static str) -> Vec<(&'static str, &'static str)> {
    vec![("RESTACT_BIND", bind), ("RESTACT_ALLOWED_HOSTS", "localhost")]
}

fn refused(backend: Backend, env: &[(&str, &str)], why: &str) -> String {
    let mut p = spawn(backend, env);
    match settle(&mut p) {
        Outcome::Exited(code) => {
            assert_eq!(code, Some(1), "{backend:?} {why}: exit {code:?}\nstderr: {}", text(&p.stderr))
        }
        Outcome::Serving => {
            panic!("{backend:?} {why}: booted and served\nstdout: {}\nstderr: {}", text(&p.stdout), text(&p.stderr))
        }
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
    // The host writes its boot warnings before the boot line, but the stderr reader is a separate
    // thread, so read only once it has seen EOF.
    let _ = p.child.kill();
    let _ = p.child.wait();
    drained::finish(&mut p.stderr_reader, &p.stderr, "stderr");
    text(&p.stderr)
}

const BACKENDS: [Backend; 2] = [Backend::InProcess, Backend::Process];

fn an_unauthenticated_non_loopback_bind_is_refused_and_names_the_override() {
    for b in BACKENDS {
        for bind in ["0.0.0.0:0", "[::]:0"] {
            let err = refused(b, &open(bind), &format!("{bind} with no authentication"));
            assert!(err.contains(OVERRIDE), "{b:?} {bind}: the refusal must name {OVERRIDE}\nstderr: {err}");
            assert!(
                err.contains("RESTACT_JWT_SECRET"),
                "{b:?} {bind}: the refusal must say how to turn authentication on\nstderr: {err}"
            );
            assert_eq!(err.matches(OVERRIDE).count(), 1, "{b:?} {bind}: one refusal line, not two\nstderr: {err}");
        }
    }
}

fn the_override_boots_an_unauthenticated_non_loopback_bind_with_a_warning() {
    for b in BACKENDS {
        let mut env = open("0.0.0.0:0");
        env.push((OVERRIDE, "1"));
        let err = serves(b, &env, "the override set");
        assert!(err.contains(OVERRIDE), "{b:?}: booting on the override must warn and name it\nstderr: {err}");
    }
}

fn an_override_that_is_not_a_boolean_is_refused() {
    for b in BACKENDS {
        let mut env = open("0.0.0.0:0");
        env.push((OVERRIDE, "please"));
        let err = refused(b, &env, "a bad override value");
        assert!(err.contains(OVERRIDE) && err.contains("boolean"), "{b:?}: {err}");
    }
}

fn an_override_set_to_false_still_refuses() {
    let mut env = open("0.0.0.0:0");
    env.push((OVERRIDE, "0"));
    refused(Backend::InProcess, &env, "the override set to 0");
}

fn authentication_on_boots_a_non_loopback_bind_without_the_override() {
    for b in BACKENDS {
        let mut jwt = open("0.0.0.0:0");
        jwt.push(("RESTACT_JWT_SECRET", SECRET));
        let err = serves(b, &jwt, "a JWT secret");
        assert!(!err.contains(OVERRIDE), "{b:?}: an authenticated host must not mention the override\nstderr: {err}");

        let mut trusted = open("0.0.0.0:0");
        trusted.push(("RESTACT_TRUSTED_IDENTITY_HEADER", "X-Restact-User"));
        serves(b, &trusted, "a trusted identity header");

        let mut oidc = open("0.0.0.0:0");
        oidc.extend([
            ("RESTACT_OIDC_ISSUER", "http://127.0.0.1:9"),
            ("RESTACT_OIDC_JWKS_URL", "http://127.0.0.1:9/jwks"),
            ("RESTACT_OIDC_AUDIENCE", "unauth-bind-998"),
        ]);
        serves(b, &oidc, "an OIDC set");
    }
}

/// `RESTACT_JWT_MAX_TTL_SECS` configures no authentication, so setting it alone must not satisfy
/// the unauthenticated-bind check.
fn the_jwt_lifetime_cap_alone_is_not_authentication() {
    for b in BACKENDS {
        let mut env = open("0.0.0.0:0");
        env.push(("RESTACT_JWT_MAX_TTL_SECS", "3600"));
        let err = refused(b, &env, "only the JWT lifetime cap set");
        assert!(err.contains(OVERRIDE), "{b:?}: still refused as unauthenticated\nstderr: {err}");
    }
}

fn a_loopback_bind_with_no_authentication_is_unchanged() {
    for b in BACKENDS {
        for bind in ["127.0.0.1:0", "[::1]:0"] {
            let err = serves(b, &[("RESTACT_BIND", bind)], &format!("{bind} with no authentication"));
            assert!(
                !err.contains(OVERRIDE),
                "{b:?} {bind}: a loopback host must not mention the override\nstderr: {err}"
            );
        }
    }
}

fn a_partial_oidc_set_gets_its_own_refusal_not_the_override() {
    let mut env = open("0.0.0.0:0");
    env.push(("RESTACT_OIDC_JWKS_URL", "http://127.0.0.1:9/jwks"));
    let err = refused(Backend::InProcess, &env, "a partial OIDC set");
    assert!(err.contains("missing RESTACT_OIDC_ISSUER"), "the OIDC refusal must win\nstderr: {err}");
    assert!(
        !err.contains(OVERRIDE),
        "a partial OIDC set is a configuration error, not an unauthenticated bind\nstderr: {err}"
    );
}

fn an_empty_jwt_secret_gets_its_own_refusal_not_the_override() {
    // Compose turns an unset `${RESTACT_JWT_SECRET}` into an empty value.
    let mut env = open("0.0.0.0:0");
    env.push(("RESTACT_JWT_SECRET", ""));
    let err = refused(Backend::InProcess, &env, "an empty JWT secret");
    assert!(err.contains("RESTACT_JWT_SECRET"), "{err}");
    assert!(
        !err.contains(OVERRIDE),
        "an empty secret is a configuration error, not an unauthenticated bind\nstderr: {err}"
    );
}

/// This machine's host name, when it resolves to exactly one address and that address is not
/// loopback. A name that resolves to several is refused for its own reason (restact#555).
fn single_non_loopback_hostname() -> Option<String> {
    let name = std::fs::read_to_string("/proc/sys/kernel/hostname").ok()?.trim().to_string();
    let addrs: Vec<_> = (name.as_str(), 0).to_socket_addrs().ok()?.collect();
    match addrs.as_slice() {
        [a] if !a.ip().to_canonical().is_loopback() => Some(name),
        _ => None,
    }
}

fn a_host_name_bind_is_refused_after_the_bind() {
    let Some(name) = single_non_loopback_hostname() else {
        eprintln!("skipped: this machine's host name does not resolve to exactly one non-loopback address");
        return;
    };
    let bind = format!("{name}:0");
    for b in BACKENDS {
        let env = [("RESTACT_BIND", bind.as_str()), ("RESTACT_ALLOWED_HOSTS", "localhost")];
        let err = refused(b, &env, &format!("{bind} with no authentication"));
        assert!(err.contains(OVERRIDE), "{b:?} {bind}: {err}");
        let mut ok = env.to_vec();
        ok.push(("RESTACT_JWT_SECRET", SECRET));
        serves(b, &ok, &format!("{bind} with a JWT secret"));
    }
}

/// `0` is not a socket-address literal, so the early check skips it, and the resolver turns it into `0.0.0.0`: the one
/// name that reaches the after-the-bind Host-allowlist check (ADR-0117 D2) on any machine, whatever its host name.
/// Authentication is on, so only the allowlist refusal can stop it.
fn a_name_resolving_to_a_non_loopback_address_needs_an_allowlist_after_the_bind() {
    let resolved: Vec<_> = ("0", 0).to_socket_addrs().expect("the resolver reads the numeric name `0`").collect();
    assert_eq!(resolved.len(), 1, "`0` resolves to one address: {resolved:?}");
    assert!(
        resolved[0].ip().is_unspecified() && !resolved[0].ip().is_loopback(),
        "`0` is a non-loopback address: {resolved:?}"
    );
    for b in BACKENDS {
        let env = [("RESTACT_BIND", "0:0"), ("RESTACT_JWT_SECRET", SECRET)];
        let err = refused(b, &env, "a name bind with authentication and no allowlist");
        assert!(err.contains("set RESTACT_ALLOWED_HOSTS") && err.contains("is not a loopback address"), "{b:?}: {err}");
        assert!(!err.contains(OVERRIDE), "{b:?}: the allowlist refusal, not the authentication one: {err}");
        let mut ok = env.to_vec();
        ok.push(("RESTACT_ALLOWED_HOSTS", "localhost"));
        serves(b, &ok, "a name bind with an allowlist");
    }
}

#[test]
fn unauth_bind_998_batch_01() {
    batch!(
        an_unauthenticated_non_loopback_bind_is_refused_and_names_the_override,
        the_override_boots_an_unauthenticated_non_loopback_bind_with_a_warning,
        an_override_that_is_not_a_boolean_is_refused,
        an_override_set_to_false_still_refuses,
    );
}

#[test]
fn unauth_bind_998_batch_02() {
    batch!(
        authentication_on_boots_a_non_loopback_bind_without_the_override,
        the_jwt_lifetime_cap_alone_is_not_authentication,
        a_loopback_bind_with_no_authentication_is_unchanged,
        a_partial_oidc_set_gets_its_own_refusal_not_the_override,
    );
}

#[test]
fn unauth_bind_998_batch_03() {
    batch!(
        an_empty_jwt_secret_gets_its_own_refusal_not_the_override,
        a_host_name_bind_is_refused_after_the_bind,
        a_name_resolving_to_a_non_loopback_address_needs_an_allowlist_after_the_bind,
    );
}
