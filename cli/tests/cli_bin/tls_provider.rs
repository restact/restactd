//! The client builds its HTTP clients without a process-wide rustls provider having been set up by
//! the caller, and a plain-http target never depends on a trust store.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::process::{Command, Stdio};

/// No test binds port 1, while a dropped ephemeral port can be held again by a parallel test or a forked child.
const CLOSED_PORT: u16 = 1;

fn restact(args: &[&str], env: &[(&str, &str)]) -> (i32, String, String) {
    let mut c = Command::new(env!("CARGO_BIN_EXE_restact"));
    c.args(args)
        .env_remove("RESTACT_URL")
        .env_remove("RESTACT_TOKEN")
        .stdin(Stdio::null());
    for (k, v) in env {
        c.env(k, v);
    }
    let o = c.output().unwrap();
    (
        o.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&o.stdout).into_owned(),
        String::from_utf8_lossy(&o.stderr).into_owned(),
    )
}

const NO_STORE: [(&str, &str); 2] = [("SSL_CERT_FILE", ""), ("SSL_CERT_DIR", "")];

#[test]
fn discover_on_a_closed_port_is_a_transport_error_not_a_panic() {
    let url = format!("http://127.0.0.1:{}", CLOSED_PORT);
    let (code, _out, err) = restact(&["--url", &url, "discover"], &[]);
    assert!(!err.contains("panicked"), "{err}");
    assert!(!err.contains("crypto provider"), "{err}");
    assert_eq!(code, 5, "{err}");
}

#[test]
fn json_discover_on_a_closed_port_is_one_document_and_quiet_stderr() {
    let url = format!("http://127.0.0.1:{}", CLOSED_PORT);
    let (code, out, err) = restact(&["--json", "--url", &url, "discover"], &[]);
    assert_eq!(code, 5, "{err}");
    serde_json::from_str::<serde_json::Value>(out.trim()).unwrap_or_else(|e| panic!("{e}: {out}"));
    assert!(err.trim().is_empty(), "{err:?}");
}

#[test]
fn a_plain_http_target_needs_no_trust_store() {
    let url = format!("http://127.0.0.1:{}", CLOSED_PORT);
    let (code, _o, err) = restact(&["--url", &url, "discover"], &NO_STORE);
    assert_eq!(code, 5, "{err}");
    assert!(!err.contains("CA certificates"), "{err}");
    assert!(!err.contains("panicked"), "{err}");
}

#[test]
fn the_mcp_bridge_on_a_plain_http_host_needs_no_trust_store() {
    let mut c = Command::new(env!("CARGO_BIN_EXE_restact"));
    c.arg("mcp")
        .env_clear()
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env("RESTACT_MCP_HOST_URL", "http://127.0.0.1:1")
        .env("SSL_CERT_FILE", "")
        .env("SSL_CERT_DIR", "")
        .stdin(Stdio::null());
    let o = c.output().unwrap();
    let err = String::from_utf8_lossy(&o.stderr);
    assert!(!err.contains("CA certificates"), "{err}");
    assert!(!err.contains("panicked"), "{err}");
}

// Linux only: macOS's platform verifier ignores SSL_CERT_FILE and SSL_CERT_DIR (ADR-0133 D4).
#[cfg(target_os = "linux")]
#[test]
fn an_https_client_without_roots_names_the_store_and_the_fix() {
    let (code, _o, err) = restact(
        &["--url", "https://127.0.0.1:1", "discover"],
        &[("SSL_CERT_FILE", "/nonexistent/ca.pem"), ("SSL_CERT_DIR", "/nonexistent/certs")],
    );
    assert_ne!(code, 0);
    assert!(!err.contains("panicked"), "{err}");
    assert!(err.contains("SSL_CERT_FILE"), "must name the fix: {err}");
    assert!(err.contains("ca-certificates"), "must name the package: {err}");
}
