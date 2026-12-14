//! The `restactd` binary on a boot refusal: exit 1, exactly one log line carrying the refusal
//! text, no second `Error:` line from `main` (a refusal is reported once). The texts are the ones
//! the shell suites match. Ports 9796-9798 are only named in the refused config; nothing binds.

use std::process::{Command, Stdio};

const SCRUB: &[&str] = &[
    "RESTACT_DATA_DIR",
    "RESTACT_DATABASE_URL",
    "RESTACT_ISOLATION",
    "RESTACT_ALLOWED_HOSTS",
    "RESTACT_ALLOW_UNAUTHENTICATED_BIND",
    "RESTACT_JWT_SECRET",
    "RESTACT_OIDC_ISSUER",
    "RESTACT_TRUSTED_IDENTITY_HEADER",
    "RESTACT_EGRESS_ALLOW",
    "RESTACT_EGRESS_ALLOW_LOOPBACK",
    "RESTACT_EGRESS_CONNECTOR_PREFIX",
    "RESTACT_SECRETS_URL",
    "RESTACT_SECRETS_MOUNT",
    "RESTACT_WORKER",
];

fn refused(env: &[(&str, &str)], text: &str) {
    let mut c = Command::new(env!("CARGO_BIN_EXE_restactd"));
    for v in SCRUB {
        c.env_remove(v);
    }
    for (k, v) in env {
        c.env(k, v);
    }
    let out = c.stdin(Stdio::null()).output().unwrap();
    let err = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "exit code; stderr: {err}");
    let hits: Vec<&str> = err.lines().filter(|l| l.contains(text)).collect();
    assert_eq!(hits.len(), 1, "exactly one line with {text:?}; stderr: {err}");
    assert!(!err.lines().any(|l| l.trim_start().starts_with("Error:")), "no second report; stderr: {err}");
    assert!(!String::from_utf8_lossy(&out.stdout).contains("REST:ACT host on"), "nothing may be announced");
}

fn non_loopback_bind_without_allowed_hosts() {
    refused(
        &[("RESTACT_BIND", "0.0.0.0:9796")],
        "fatal: RESTACT_BIND=0.0.0.0:9796 is not a loopback address; set RESTACT_ALLOWED_HOSTS to the host names clients use (comma-separated), or * to accept any Host",
    );
}

fn unauthenticated_non_loopback_bind() {
    refused(
        &[("RESTACT_BIND", "0.0.0.0:9797"), ("RESTACT_ALLOWED_HOSTS", "example.test")],
        "fatal: RESTACT_BIND=0.0.0.0:9797 is not a loopback address and no authentication is configured",
    );
}

/// The egress interlock logs `error:` (not `fatal:`) today; the exit is 1 all the same.
fn egress_allowlist_without_a_secrets_mount() {
    refused(
        &[("RESTACT_BIND", "127.0.0.1:9798"), ("RESTACT_EGRESS_ALLOW", "example.com:443")],
        "error: RESTACT_EGRESS_ALLOW is set but no secrets mount is in service",
    );
}

#[test]
fn boot_refusal_binary_844_batch_01() {
    batch!(
        non_loopback_bind_without_allowed_hosts,
        unauthenticated_non_loopback_bind,
        egress_allowlist_without_a_secrets_mount,
    );
}
