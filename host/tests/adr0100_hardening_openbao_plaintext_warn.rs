//! Part A of `.superpowers/sdd/observability-2026-09/brief-hardening-pins.md`
//! (Chris's ruling, 2026-09-25): `RESTACT_SECRETS_URL` selecting the OpenBao
//! backend over plaintext `http://` to a NON-loopback host must boot with
//! exactly one `warning:` stderr line (never refuse — OpenBao/Vault behind
//! a private, unencrypted network segment is a real, if discouraged,
//! deployment shape); loopback `http://` and any `https://` stay silent.
//! The warning must reuse the SAME loopback definition `jwks_url_is_secure`
//! (`host/src/lib.rs`) uses, parsed with `url::Url` — never a second
//! hand-rolled authority scan (that class of bug is exactly what let
//! `http://evil.invalid#@127.0.0.1/…`-shaped smuggling defeat a naive
//! `/`-splitting check for the JWKS rule before F1; this suite pins the
//! identical shape here).
//!
//! Also pins a related, already-partially-fixed finding: `parse_openbao_url`
//! (`secrets_openbao.rs`) and `open_openbao_backend` (`secrets.rs`) already
//! route every error/fatal line through `redact_url` (ADR-0100 ruling 9,
//! P-4, 2026-09-24) — which strips USERINFO only. None of those sites, nor
//! the new warning line this file pins, may EVER echo a QUERY string or the
//! configured mount path either. And: userinfo in `RESTACT_SECRETS_URL` is
//! today ACCEPTED (folded into `base_url` and dialed on every request, per
//! `parse_openbao_url`'s `format!("{scheme}{host}")` where `host` includes
//! any `user:pass@`) — this file's `sec_url_userinfo_...` pin is the new
//! ruling: userinfo must be REFUSED at boot, `fatal:`-named, never echoed.
//!
//! Two EXISTING tests in `adr0100_b6_c7a_secrets_bootstrap.rs` currently
//! rely on a userinfo-carrying `RESTACT_SECRETS_URL` reaching a live boot
//! (or a ping-failure fatal) — once userinfo is refused at boot, both need
//! reworking by the implementer; see `state-hardening.md`.
//!
//! Run: `RESTACT_REQUIRE_JS=1 cargo test -p restact-host --features openbao \
//! --test adr0100_hardening_openbao_plaintext_warn`.
#![cfg(feature = "openbao")]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

#[path = "support/c7a_host.rs"]
mod c7a_host;
#[path = "support/openbao_stub.rs"]
mod openbao_stub;

use std::time::Duration;

use c7a_host::{fatal_lines, free_port, spawn_expect_exit, HostProc};
use openbao_stub::{local_nonloopback_ipv4, OpenBaoStub};

const BOUNDED_WAIT: Duration = Duration::from_secs(15);

fn make_token_file() -> (tempfile::TempDir, String) {
    let dir = tempfile::tempdir().expect("tempdir");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).expect("chmod 0700");
    }
    let path = dir.path().join("token");
    std::fs::write(&path, b"s.hardening-dummy-token\n").expect("write token file");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).expect("chmod 0600");
    }
    (dir, path.display().to_string())
}

/// Every `warning:` line that names `RESTACT_SECRETS_URL` -- scoped so an
/// unrelated incidental warning (e.g. this dev checkout's missing demo-seed
/// wasm, which HostProc::start's boot path also warns about) can never be
/// mistaken for, or paper over the absence of, the OpenBao plaintext
/// warning under test.
fn warning_lines(stderr: &str) -> Vec<&str> {
    stderr
        .lines()
        .filter(|l| l.starts_with("warning:") && l.contains("RESTACT_SECRETS_URL"))
        .collect()
}

/// Positive case: a REAL, reachable OpenBao stub, dialed over plain `http://`
/// at the box's own LAN IP (textually non-loopback, per the SAME
/// `url::Url`-based host check `jwks_url_is_secure` uses) — the host must
/// still boot all the way to healthy, with exactly one `warning:` line.
#[test]
fn sec_url_plaintext_http_to_lan_ip_warns_once_and_still_boots() {
    let ip = local_nonloopback_ipv4();
    let stub = OpenBaoStub::start("0.0.0.0:0");
    let port = stub.port;
    let (_dir, token_file) = make_token_file();
    let host = HostProc::start(&[
        ("RESTACT_SECRETS_URL", &format!("http://{ip}:{port}/secret")),
        ("RESTACT_SECRETS_MOUNT", "ws/{ws}/secrets/{name}"),
        ("RESTACT_SECRETS_TOKEN_FILE", &token_file),
    ]);
    let stderr = host.stderr_text();
    let warnings = warning_lines(&stderr);
    assert_eq!(
        warnings.len(),
        1,
        "expected exactly one `warning:` line for a plaintext http OpenBao URL to a \
         non-loopback host; stderr:\n{stderr}"
    );
    let w = warnings[0];
    assert!(w.contains("RESTACT_SECRETS_URL"), "warning must name RESTACT_SECRETS_URL: {w:?}");
    assert!(w.contains("http"), "warning must name the scheme http: {w:?}");
    assert!(w.contains(&ip.to_string()), "warning must name the host {ip}: {w:?}");
    stub.stop_and_join();
}

/// F1 smuggling shape: `http://evil.invalid#@127.0.0.1/secret` — a naive
/// `/`-splitting host check reads this as loopback (the literal text after
/// the LAST `@` before the first `/`); the real RFC 3986 authority, and the
/// address `ureq`/`url::Url` actually dial, is `evil.invalid` (everything
/// from `#` on is a FRAGMENT, not part of the authority). The warning must
/// fire — "because the real host is not loopback" (the brief's own words).
/// `evil.invalid` is an RFC 2606 reserved, guaranteed-unresolvable TLD, so
/// this never actually reaches a live boot — only presence-of-warning is
/// asserted; the connect failure is a separate, uninteresting fatal.
#[test]
fn sec_url_smuggled_fragment_authority_still_warns_because_the_real_host_is_not_loopback() {
    let (_dir, token_file) = make_token_file();
    let (stderr, _status) = spawn_expect_exit(
        &[
            ("RESTACT_SECRETS_URL", "http://evil.invalid#@127.0.0.1/secret"),
            ("RESTACT_SECRETS_MOUNT", "ws/{ws}/secrets/{name}"),
            ("RESTACT_SECRETS_TOKEN_FILE", &token_file),
        ],
        BOUNDED_WAIT,
    );
    let warnings = warning_lines(&stderr);
    assert_eq!(
        warnings.len(),
        1,
        "the smuggled-fragment shape must warn exactly once (the REAL host, evil.invalid, is \
         not loopback); stderr:\n{stderr}"
    );
    assert!(
        warnings[0].contains("evil.invalid"),
        "the warning must name the REAL parsed host (evil.invalid), not the smuggled \
         127.0.0.1 text: {:?}",
        warnings[0]
    );
}

/// Loopback (127.0.0.1) plaintext http is silent — no `warning:` line at
/// all, regardless of whether the boot otherwise succeeds or fails (this
/// dials a reserved-but-unbound port, so it fails on connection refused;
/// that failure is not what's under test here).
#[test]
fn sec_url_plaintext_http_loopback_ipv4_is_silent() {
    let (_dir, token_file) = make_token_file();
    let closed = free_port();
    let (stderr, _status) = spawn_expect_exit(
        &[
            ("RESTACT_SECRETS_URL", &format!("http://127.0.0.1:{closed}/secret")),
            ("RESTACT_SECRETS_MOUNT", "ws/{ws}/secrets/{name}"),
            ("RESTACT_SECRETS_TOKEN_FILE", &token_file),
        ],
        BOUNDED_WAIT,
    );
    assert!(
        warning_lines(&stderr).is_empty(),
        "a loopback http OpenBao URL must never warn; stderr:\n{stderr}"
    );
}

/// The literal domain `localhost` is silent, same as `jwks_url_is_secure`'s
/// own definition of loopback.
#[test]
fn sec_url_plaintext_http_localhost_literal_is_silent() {
    let (_dir, token_file) = make_token_file();
    let closed = free_port();
    let (stderr, _status) = spawn_expect_exit(
        &[
            ("RESTACT_SECRETS_URL", &format!("http://localhost:{closed}/secret")),
            ("RESTACT_SECRETS_MOUNT", "ws/{ws}/secrets/{name}"),
            ("RESTACT_SECRETS_TOKEN_FILE", &token_file),
        ],
        BOUNDED_WAIT,
    );
    assert!(
        warning_lines(&stderr).is_empty(),
        "http://localhost must never warn; stderr:\n{stderr}"
    );
}

/// IPv6 loopback (`::1`) is silent too.
#[test]
fn sec_url_plaintext_http_loopback_ipv6_is_silent() {
    let (_dir, token_file) = make_token_file();
    let closed = free_port();
    let (stderr, _status) = spawn_expect_exit(
        &[
            ("RESTACT_SECRETS_URL", &format!("http://[::1]:{closed}/secret")),
            ("RESTACT_SECRETS_MOUNT", "ws/{ws}/secrets/{name}"),
            ("RESTACT_SECRETS_TOKEN_FILE", &token_file),
        ],
        BOUNDED_WAIT,
    );
    assert!(
        warning_lines(&stderr).is_empty(),
        "http://[::1] must never warn; stderr:\n{stderr}"
    );
}

/// `https://` to a non-loopback host is silent — TLS covers the wire, so no
/// warning applies regardless of host.
#[test]
fn sec_url_https_to_nonloopback_host_is_silent() {
    let (_dir, token_file) = make_token_file();
    let ip = local_nonloopback_ipv4();
    let closed = free_port();
    let (stderr, _status) = spawn_expect_exit(
        &[
            ("RESTACT_SECRETS_URL", &format!("https://{ip}:{closed}/secret")),
            ("RESTACT_SECRETS_MOUNT", "ws/{ws}/secrets/{name}"),
            ("RESTACT_SECRETS_TOKEN_FILE", &token_file),
        ],
        BOUNDED_WAIT,
    );
    assert!(
        warning_lines(&stderr).is_empty(),
        "https:// must never warn, regardless of host; stderr:\n{stderr}"
    );
}

/// The related finding: the warning line itself must never carry a query
/// string (a token) or the configured KV v2 mount path — only
/// `RESTACT_SECRETS_URL`, the scheme, and the host.
#[test]
fn sec_url_warning_line_never_leaks_the_query_token_or_mount_path() {
    let ip = local_nonloopback_ipv4();
    let stub = OpenBaoStub::start("0.0.0.0:0");
    let port = stub.port;
    let (_dir, token_file) = make_token_file();
    let host = HostProc::start(&[
        (
            "RESTACT_SECRETS_URL",
            &format!("http://{ip}:{port}/OPENBAOMOUNTSENTINEL?tok=OPENBAOQSENTINEL"),
        ),
        ("RESTACT_SECRETS_MOUNT", "ws/{ws}/secrets/{name}"),
        ("RESTACT_SECRETS_TOKEN_FILE", &token_file),
    ]);
    let stderr = host.stderr_text();
    let warnings = warning_lines(&stderr);
    assert_eq!(warnings.len(), 1, "expected exactly one warning; stderr:\n{stderr}");
    assert!(
        !warnings[0].contains("OPENBAOQSENTINEL"),
        "the warning line must never echo the query string: {:?}",
        warnings[0]
    );
    assert!(
        !warnings[0].contains("OPENBAOMOUNTSENTINEL"),
        "the warning line must never echo the KV v2 mount path: {:?}",
        warnings[0]
    );
    stub.stop_and_join();
}

/// The new ruling: userinfo in `RESTACT_SECRETS_URL` must be REFUSED at
/// boot (`fatal:`, naming the variable, never the value) — not silently
/// accepted and dialed. Proven against a LIVE, otherwise-working stub: if
/// userinfo were merely tolerated, this boot would succeed today (as
/// `adr0100_b6_c7a_secrets_bootstrap.rs`'s `sec_b1_...` test currently
/// demonstrates against an identically-shaped URL).
#[test]
fn sec_url_userinfo_is_refused_at_boot_never_silently_accepted() {
    let stub = OpenBaoStub::start("127.0.0.1:0");
    let port = stub.port;
    let (_dir, token_file) = make_token_file();
    let (stderr, status) = spawn_expect_exit(
        &[
            (
                "RESTACT_SECRETS_URL",
                &format!("http://HARDENUSER:HARDENPASS@127.0.0.1:{port}/secret"),
            ),
            ("RESTACT_SECRETS_MOUNT", "ws/{ws}/secrets/{name}"),
            ("RESTACT_SECRETS_TOKEN_FILE", &token_file),
        ],
        BOUNDED_WAIT,
    );
    let Some(status) = status else {
        panic!(
            "the host BOOTED with a userinfo-carrying RESTACT_SECRETS_URL against a live, \
             working backend; it must refuse instead. stderr:\n{stderr}"
        );
    };
    assert!(!status.success(), "a userinfo refusal must exit non-zero; stderr:\n{stderr}");
    let fatals = fatal_lines(&stderr);
    assert!(
        fatals.iter().any(|l| l.contains("RESTACT_SECRETS_URL")),
        "no fatal: line names RESTACT_SECRETS_URL; fatal lines were {fatals:?}; full stderr:\n{stderr}"
    );
    assert!(
        !stderr.contains("HARDENUSER") && !stderr.contains("HARDENPASS"),
        "the userinfo must never reach stderr, raw or encoded; full stderr:\n{stderr}"
    );
    stub.stop_and_join();
}

/// The unknown-scheme fatal (`secrets.rs`'s `FatalUnknownScheme` arm)
/// already redacts userinfo via `redact_url`, but that leaves a query
/// string untouched — pin that it never leaks one either.
#[test]
fn sec_url_unknown_scheme_fatal_never_leaks_a_query_token() {
    let (_dir, token_file) = make_token_file();
    let (stderr, status) = spawn_expect_exit(
        &[
            ("RESTACT_SECRETS_URL", "ftp://vault.internal/secret?tok=OPENBAOQSENTINEL"),
            ("RESTACT_SECRETS_MOUNT", "ws/{ws}/secrets/{name}"),
            ("RESTACT_SECRETS_TOKEN_FILE", &token_file),
        ],
        BOUNDED_WAIT,
    );
    assert!(status.is_some() && !status.unwrap().success(), "an unknown scheme must refuse boot; stderr:\n{stderr}");
    assert!(
        fatal_lines(&stderr).iter().any(|l| l.contains("RESTACT_SECRETS_URL")),
        "no fatal: line names RESTACT_SECRETS_URL; full stderr:\n{stderr}"
    );
    assert!(
        !stderr.contains("OPENBAOQSENTINEL"),
        "the query token must never reach stderr; full stderr:\n{stderr}"
    );
}

/// `parse_openbao_url`'s "must include a host and mount path" fatal
/// (`secrets_openbao.rs`) also echoes `redacted` (userinfo-only stripped) —
/// pin that a query string riding on a mount-less URL never leaks either.
#[test]
fn sec_url_missing_mount_fatal_never_leaks_a_query_token() {
    let (_dir, token_file) = make_token_file();
    let (stderr, status) = spawn_expect_exit(
        &[
            ("RESTACT_SECRETS_URL", "http://vault.internal:8200?tok=OPENBAOQSENTINEL"),
            ("RESTACT_SECRETS_MOUNT", "ws/{ws}/secrets/{name}"),
            ("RESTACT_SECRETS_TOKEN_FILE", &token_file),
        ],
        BOUNDED_WAIT,
    );
    assert!(status.is_some() && !status.unwrap().success(), "a mount-less URL must refuse boot; stderr:\n{stderr}");
    assert!(
        fatal_lines(&stderr).iter().any(|l| l.contains("RESTACT_SECRETS_URL")),
        "no fatal: line names RESTACT_SECRETS_URL; full stderr:\n{stderr}"
    );
    assert!(
        !stderr.contains("OPENBAOQSENTINEL"),
        "the query token must never reach stderr; full stderr:\n{stderr}"
    );
}
