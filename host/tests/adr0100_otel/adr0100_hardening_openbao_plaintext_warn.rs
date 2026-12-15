//! Plaintext-URL warning (Chris's ruling, 2026-09-25): `RESTACT_SECRETS_URL` selecting the OpenBao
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
//! Also pins a related finding, since FIXED: `parse_openbao_url`
//! (`secrets_openbao.rs`) and `open_openbao_backend` (`secrets.rs`) route
//! every error/fatal line through `redact_secrets_url` (ADR-0100 D10), which strips userinfo AND (since hardening fix
//! round 1's I-1, 2026-09-28) a query string or fragment — none of those
//! sites, nor the warning line this file pins, ever echo either. Userinfo
//! and a query/fragment in `RESTACT_SECRETS_URL` are both REFUSED at boot
//! now (`fatal:`-named, never echoed) — A2 (userinfo) and I-1
//! (query/fragment) — this file's `sec_url_userinfo_...`,
//! `sec_url_query_token_...` and `sec_url_fragment_...` pins cover each.
//!
//! Two tests in `adr0100_b6_c7a_secrets_bootstrap.rs` originally relied on a
//! userinfo-carrying `RESTACT_SECRETS_URL` reaching a live boot (or a
//! ping-failure fatal) — reworked, once userinfo refused at boot, to assert
//! the A2 refusal instead (see their own doc comments there for the
//! supersession rationale).
//!
//! Run: `RESTACT_REQUIRE_JS=1 cargo test -p restactd --features openbao \
//! --test adr0100_otel -- adr0100_hardening_openbao_plaintext_warn::`.

#![cfg(feature = "openbao")]
use crate::c7a_host;
use crate::openbao_stub;

use crate::private_tempdir;

use std::time::Duration;

use c7a_host::{closed_port, fatal_lines, spawn_expect_exit, HostProc};
use openbao_stub::{local_nonloopback_ipv4, OpenBaoStub};

const BOUNDED_WAIT: Duration = Duration::from_secs(15);

fn make_token_file() -> (tempfile::TempDir, String) {
    let dir = private_tempdir::private_tempdir();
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
fn sec_url_plaintext_http_to_lan_ip_warns_once_and_still_boots() {
    let ip = local_nonloopback_ipv4();
    // hardening fix round 1 (m-5, 2026-09-28): bind the discovered LAN IP
    // specifically, not every interface — `0.0.0.0` exposed this stub on
    // every interface for the whole test when only `ip` is ever dialed.
    let stub = OpenBaoStub::start(&format!("{ip}:0"));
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
/// from `#` on is a FRAGMENT, not part of the authority).
///
/// ADR-0100 hardening fix round 1's I-1 ruling (2026-09-28)
/// SUPERSEDES
/// this test's original mechanism: a `#` anywhere in `RESTACT_SECRETS_URL`
/// is now refused OUTRIGHT at boot (I-1), before A1's loopback check below
/// this refusal in `open_openbao_backend` ever runs — so this shape no
/// longer reaches "warns because the real host isn't loopback" at all; it
/// refuses on I-1's own static fatal line instead. The original intent (a
/// naive `/`-splitting host scan smuggling a loopback host past the check
/// via a fragment) is now moot BY CONSTRUCTION: there is no longer a host
/// check to smuggle past, because a fragment can no longer reach one.
/// Renamed and reworked to assert the refusal; kept in this file (not
/// deleted) because it is still the sharpest proof that I-1 fires before
/// A1, not merely instead of it in this one case.
fn sec_url_smuggled_fragment_authority_is_refused_because_a_fragment_is_refused_outright() {
    let (_dir, token_file) = make_token_file();
    let (stderr, status) = spawn_expect_exit(
        &[
            ("RESTACT_SECRETS_URL", "http://evil.invalid#@127.0.0.1/secret"),
            ("RESTACT_SECRETS_MOUNT", "ws/{ws}/secrets/{name}"),
            ("RESTACT_SECRETS_TOKEN_FILE", &token_file),
        ],
        BOUNDED_WAIT,
    );
    assert!(
        status.is_some_and(|s| !s.success()),
        "a fragment must refuse boot outright (I-1); stderr:\n{stderr}"
    );
    assert!(
        warning_lines(&stderr).is_empty(),
        "I-1's refusal must fire before A1's loopback warning check ever runs; stderr:\n{stderr}"
    );
    let fatals = fatal_lines(&stderr);
    assert!(
        fatals.iter().any(|l| l.contains("RESTACT_SECRETS_URL")
            && l.contains("query string or fragment")),
        "no fatal: line names the query/fragment refusal; fatal lines were {fatals:?}; full \
         stderr:\n{stderr}"
    );
    assert!(
        !stderr.contains("evil.invalid"),
        "the I-1 fatal line is static and must never echo the (real or smuggled) host: \
         stderr:\n{stderr}"
    );
}

/// The new I-1 ruling (2026-09-28): a query string in
/// `RESTACT_SECRETS_URL` must be REFUSED at boot — proven against a LIVE,
/// otherwise-working stub (the same proof style as
/// `sec_url_userinfo_is_refused_at_boot_never_silently_accepted` above), so
/// the refusal is unconditional, never a side effect of an unreachable
/// backend.
fn sec_url_query_token_is_refused_at_boot_never_silently_accepted() {
    let stub = OpenBaoStub::start("127.0.0.1:0");
    let port = stub.port;
    let (_dir, token_file) = make_token_file();
    let (stderr, status) = spawn_expect_exit(
        &[
            ("RESTACT_SECRETS_URL", &format!("http://127.0.0.1:{port}/secret?tok=QSENTINEL")),
            ("RESTACT_SECRETS_MOUNT", "ws/{ws}/secrets/{name}"),
            ("RESTACT_SECRETS_TOKEN_FILE", &token_file),
        ],
        BOUNDED_WAIT,
    );
    let Some(status) = status else {
        panic!(
            "the host BOOTED with a query-carrying RESTACT_SECRETS_URL against a live, working \
             backend; it must refuse instead. stderr:\n{stderr}"
        );
    };
    assert!(!status.success(), "a query refusal must exit non-zero; stderr:\n{stderr}");
    let fatals = fatal_lines(&stderr);
    assert!(
        fatals.iter().any(|l| l.contains("RESTACT_SECRETS_URL")),
        "no fatal: line names RESTACT_SECRETS_URL; fatal lines were {fatals:?}; full stderr:\n{stderr}"
    );
    assert!(
        !stderr.contains("QSENTINEL"),
        "the query token must never reach stderr, raw or encoded; full stderr:\n{stderr}"
    );
    stub.stop_and_join();
}

/// Sibling of the query pin above: a bare fragment (no `?` at all) must
/// also refuse.
fn sec_url_fragment_is_refused_at_boot_never_silently_accepted() {
    let stub = OpenBaoStub::start("127.0.0.1:0");
    let port = stub.port;
    let (_dir, token_file) = make_token_file();
    let (stderr, status) = spawn_expect_exit(
        &[
            ("RESTACT_SECRETS_URL", &format!("http://127.0.0.1:{port}/secret#QSENTINEL")),
            ("RESTACT_SECRETS_MOUNT", "ws/{ws}/secrets/{name}"),
            ("RESTACT_SECRETS_TOKEN_FILE", &token_file),
        ],
        BOUNDED_WAIT,
    );
    let Some(status) = status else {
        panic!(
            "the host BOOTED with a fragment-carrying RESTACT_SECRETS_URL against a live, \
             working backend; it must refuse instead. stderr:\n{stderr}"
        );
    };
    assert!(!status.success(), "a fragment refusal must exit non-zero; stderr:\n{stderr}");
    let fatals = fatal_lines(&stderr);
    assert!(
        fatals.iter().any(|l| l.contains("RESTACT_SECRETS_URL")),
        "no fatal: line names RESTACT_SECRETS_URL; fatal lines were {fatals:?}; full stderr:\n{stderr}"
    );
    assert!(
        !stderr.contains("QSENTINEL"),
        "the fragment must never reach stderr, raw or encoded; full stderr:\n{stderr}"
    );
    stub.stop_and_join();
}

/// Loopback (127.0.0.1) plaintext http is silent — no `warning:` line at
/// all, regardless of whether the boot otherwise succeeds or fails (this
/// dials a held-closed port, so it fails on connection refused;
/// that failure is not what's under test here).
fn sec_url_plaintext_http_loopback_ipv4_is_silent() {
    let (_dir, token_file) = make_token_file();
    let closed = closed_port();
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
    // Presence control (hardening fix round 1, m-6, 2026-09-28): prove the
    // OpenBao path actually ran PAST A1's decision point (not merely that
    // some unrelated early exit happened to leave no warning either).
    assert!(
        fatal_lines(&stderr).iter().any(|l| l.contains("OpenBao backend failed its boot check")),
        "presence control: the boot never reached the OpenBao ping/A1 decision point at all; \
         full stderr:\n{stderr}"
    );
}

/// The literal domain `localhost` is silent, same as `jwks_url_is_secure`'s
/// own definition of loopback.
fn sec_url_plaintext_http_localhost_literal_is_silent() {
    let (_dir, token_file) = make_token_file();
    let closed = closed_port();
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
    // Presence control (m-6): same rationale as the ipv4 sibling above.
    assert!(
        fatal_lines(&stderr).iter().any(|l| l.contains("OpenBao backend failed its boot check")),
        "presence control: the boot never reached the OpenBao ping/A1 decision point at all; \
         full stderr:\n{stderr}"
    );
}

/// IPv6 loopback (`::1`) is silent too.
fn sec_url_plaintext_http_loopback_ipv6_is_silent() {
    let (_dir, token_file) = make_token_file();
    let closed = closed_port();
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
    // Presence control (m-6): same rationale as the ipv4 sibling above.
    assert!(
        fatal_lines(&stderr).iter().any(|l| l.contains("OpenBao backend failed its boot check")),
        "presence control: the boot never reached the OpenBao ping/A1 decision point at all; \
         full stderr:\n{stderr}"
    );
}

/// `https://` to a non-loopback host is silent — TLS covers the wire, so no
/// warning applies regardless of host.
fn sec_url_https_to_nonloopback_host_is_silent() {
    let (_dir, token_file) = make_token_file();
    let ip = local_nonloopback_ipv4();
    let closed = closed_port();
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
    // Presence control (m-6): same rationale as the ipv4 sibling above.
    assert!(
        fatal_lines(&stderr).iter().any(|l| l.contains("OpenBao backend failed its boot check")),
        "presence control: the boot never reached the OpenBao ping/A1 decision point at all; \
         full stderr:\n{stderr}"
    );
}

/// The related finding: no path touching `RESTACT_SECRETS_URL` may ever
/// echo a query string (a token) or the configured KV v2 mount path.
///
/// ADR-0100 hardening fix round 1's I-1 ruling (2026-09-28)
/// SUPERSEDES this test's original mechanism: a query
/// string is now refused OUTRIGHT at boot (I-1), before A1's warning check
/// ever runs — so a query-carrying URL can no longer reach a live boot AND
/// a warning line in the same run at all; there is no longer a successful
/// warning line to assert about for this shape. The original intent (no
/// echo of the query token or mount path anywhere `RESTACT_SECRETS_URL`
/// touches) is preserved via the stronger, earlier guarantee, proven here
/// against a LIVE, otherwise-reachable stub (so the refusal is
/// unconditional, not a side effect of an unreachable backend): I-1's own
/// process-level pins, `sec_url_query_token_is_refused_at_boot_...` and
/// `sec_url_fragment_is_refused_at_boot_...` above, plus the DIRECT unit
/// pins on the redaction functions themselves (`redact_secrets_url`,
/// `redact_secrets_url_in`, `map_ureq_err`'s Transport arm — I-2,
/// `telemetry.rs`/`secrets_openbao.rs`'s own `mod tests`) guard the surfaces
/// this test could no longer reach once a live query-carrying boot became
/// impossible.
fn sec_url_query_and_mount_never_leak_when_a_query_string_is_present() {
    let ip = local_nonloopback_ipv4();
    // hardening fix round 1 (m-5, 2026-09-28): bind the discovered LAN IP
    // specifically, not every interface.
    let stub = OpenBaoStub::start(&format!("{ip}:0"));
    let port = stub.port;
    let (_dir, token_file) = make_token_file();
    let (stderr, status) = spawn_expect_exit(
        &[
            (
                "RESTACT_SECRETS_URL",
                &format!("http://{ip}:{port}/OPENBAOMOUNTSENTINEL?tok=OPENBAOQSENTINEL"),
            ),
            ("RESTACT_SECRETS_MOUNT", "ws/{ws}/secrets/{name}"),
            ("RESTACT_SECRETS_TOKEN_FILE", &token_file),
        ],
        BOUNDED_WAIT,
    );
    assert!(
        status.is_some_and(|s| !s.success()),
        "a query string must refuse boot outright (I-1), even against a live, reachable \
         backend; stderr:\n{stderr}"
    );
    assert!(
        warning_lines(&stderr).is_empty(),
        "I-1's refusal must fire before A1's warning check ever runs; stderr:\n{stderr}"
    );
    let fatals = fatal_lines(&stderr);
    assert!(
        fatals.iter().any(|l| l.contains("RESTACT_SECRETS_URL")),
        "no fatal: line names RESTACT_SECRETS_URL; fatal lines were {fatals:?}; full stderr:\n{stderr}"
    );
    assert!(
        !stderr.contains("OPENBAOQSENTINEL"),
        "the query string must never echo anywhere in stderr: {stderr:?}"
    );
    assert!(
        !stderr.contains("OPENBAOMOUNTSENTINEL"),
        "the KV v2 mount path must never echo anywhere in stderr: {stderr:?}"
    );
    stub.stop_and_join();
}

/// The new ruling: userinfo in `RESTACT_SECRETS_URL` must be REFUSED at
/// boot (`fatal:`, naming the variable, never the value) — not silently
/// accepted and dialed. Proven against a LIVE, otherwise-working stub: if
/// userinfo were merely tolerated, this boot would succeed today (as
/// `adr0100_b6_c7a_secrets_bootstrap.rs`'s `sec_b1_...` test currently
/// demonstrates against an identically-shaped URL).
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

#[test]
fn adr0100_hardening_openbao_plaintext_warn_batch_01() {
    batch!(
        sec_url_plaintext_http_to_lan_ip_warns_once_and_still_boots,
        sec_url_smuggled_fragment_authority_is_refused_because_a_fragment_is_refused_outright,
        sec_url_query_token_is_refused_at_boot_never_silently_accepted,
        sec_url_fragment_is_refused_at_boot_never_silently_accepted,
    );
}

#[test]
fn adr0100_hardening_openbao_plaintext_warn_batch_02() {
    batch!(
        sec_url_plaintext_http_loopback_ipv4_is_silent,
        sec_url_plaintext_http_localhost_literal_is_silent,
        sec_url_plaintext_http_loopback_ipv6_is_silent,
        sec_url_https_to_nonloopback_host_is_silent,
    );
}

#[test]
fn adr0100_hardening_openbao_plaintext_warn_batch_03() {
    batch!(
        sec_url_query_and_mount_never_leak_when_a_query_string_is_present,
        sec_url_userinfo_is_refused_at_boot_never_silently_accepted,
        sec_url_unknown_scheme_fatal_never_leaks_a_query_token,
        sec_url_missing_mount_fatal_never_leaks_a_query_token,
    );
}
