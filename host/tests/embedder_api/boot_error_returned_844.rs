//! An embedder calling `restactd::run` gets a boot refusal back as `Err` and keeps its own process.
//! Each refusal runs in a re-exec'd child (the environment is process-global, and today the child
//! exits 1 inside the library, which is exactly what this pins as wrong). The child prints a marker
//! line only when `run` returned.

use std::process::{Command, Stdio};

use restactd::HostBuilder;

const MARKER: &str = "RUN_RETURNED_ERR:";

/// The child half: not a test unless `BOOT_ERR_CHILD=1`.
#[test]
fn boot_error_child() {
    if std::env::var("BOOT_ERR_CHILD").as_deref() != Ok("1") {
        return;
    }
    match restactd::run(HostBuilder::new().compile_child_exe(env!("CARGO_BIN_EXE_restactd"))) {
        Err(e) => println!("{MARKER}{e}"),
        Ok(()) => println!("RUN_RETURNED_OK"),
    }
}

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

fn run_child(env: &[(&str, &str)]) -> (Option<i32>, String, String) {
    let mut c = Command::new(std::env::current_exe().unwrap());
    c.args(["--exact", "boot_error_returned_844::boot_error_child", "--nocapture", "--test-threads=1"]);
    for v in SCRUB {
        c.env_remove(v);
    }
    c.env("BOOT_ERR_CHILD", "1");
    for (k, v) in env {
        c.env(k, v);
    }
    let out = c.stdin(Stdio::null()).output().unwrap();
    (
        out.status.code(),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

fn expect_returned(env: &[(&str, &str)], reason: &str) {
    let (code, out, err) = run_child(env);
    let line = out.lines().find(|l| l.starts_with(MARKER)).unwrap_or_else(|| {
        panic!("run() did not return an Err (child exit {code:?}); the library ended the process\nstdout: {out}\nstderr: {err}")
    });
    assert!(line.contains(reason), "the Err must name the reason {reason:?}: {line}");
    assert_eq!(code, Some(0), "the child returned normally after handling the Err");
}

fn non_loopback_bind_without_allowed_hosts_returns_err() {
    expect_returned(&[("RESTACT_BIND", "0.0.0.0:9791")], "RESTACT_ALLOWED_HOSTS");
}

fn unauthenticated_non_loopback_bind_returns_err() {
    expect_returned(
        &[("RESTACT_BIND", "0.0.0.0:9792"), ("RESTACT_ALLOWED_HOSTS", "example.test")],
        "no authentication is configured",
    );
}

fn egress_allowlist_without_a_secrets_mount_returns_err() {
    expect_returned(
        &[("RESTACT_BIND", "127.0.0.1:9793"), ("RESTACT_EGRESS_ALLOW", "example.com:443")],
        "no secrets mount is in service",
    );
}

#[test]
fn boot_error_returned_844_batch_01() {
    batch!(
        non_loopback_bind_without_allowed_hosts_returns_err,
        unauthenticated_non_loopback_bind_returns_err,
    );
}

#[test]
fn boot_error_returned_844_batch_02() {
    batch!(
        egress_allowlist_without_a_secrets_mount_returns_err,
    );
}
