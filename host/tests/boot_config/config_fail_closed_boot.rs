//! restact#415 - auth configuration that is set but unusable must REFUSE boot,
//! never degrade to a host with that auth off (which, with no other auth, is the
//! fully open anonymous-only M3 posture). Spawns the REAL `restactd` binary, like
//! `adr0109_delegation_switch_boot.rs`.
//!
//! Each refusal: non-zero exit before serving, stderr names the variable.
//! Positive control: the full valid OIDC set (https JWKS URL; the JWKS is
//! fetched lazily, so it need not be reachable) boots and binds.
//!
//! Run with `cargo test -p restactd --test boot_config -- config_fail_closed_boot::`.

use crate::kill_on_drop::{KillOnDrop, SpawnOwned};
use crate::private_tempdir;

use std::io::Read;
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::bound_port;
use bound_port::wait_for_bound_port;

type Log = Arc<Mutex<Vec<u8>>>;

// Every variable these refusals read; cleared from the inherited env so a
// developer's shell cannot change a verdict.
const AUTH_VARS: [&str; 16] = [
    "RESTACT_OIDC_ISSUER",
    "RESTACT_OIDC_JWKS_URL",
    "RESTACT_OIDC_AUDIENCE",
    "RESTACT_OIDC_JWT_HEADER",
    "RESTACT_OIDC_SUBJECT_CLAIM",
    "RESTACT_OIDC_ROLES_CLAIM",
    "RESTACT_OIDC_GROUPS_CLAIM",
    "RESTACT_OIDC_JWKS_TTL_SECS",
    "RESTACT_JWT_SECRET",
    "RESTACT_TRUSTED_IDENTITY_HEADER",
    "RESTACT_TRUSTED_ROLES_HEADER",
    "RESTACT_TRUSTED_SCOPES_HEADER",
    "RESTACT_TRUSTED_GROUPS_HEADER",
    "RESTACT_EGRESS_ALLOW",
    "RESTACT_EGRESS_ALLOW_LOOPBACK",
    "RESTACT_EGRESS_CONNECTOR_PREFIX",
];

fn spawn<V: AsRef<std::ffi::OsStr>>(data: &std::path::Path, env: &[(&str, V)]) -> KillOnDrop {
    let mut c = Command::new(env!("CARGO_BIN_EXE_restactd"));
    for v in AUTH_VARS {
        c.env_remove(v);
    }
    c.env("RESTACT_BIND", "127.0.0.1:0").env("RESTACT_DATA_DIR", data).env_remove("RESTACT_DATABASE_URL");
    for (k, v) in env {
        c.env(k, v);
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

/// Boot with `env`; assert it exits non-zero by itself and names `var` on stderr.
fn assert_refuses_boot<V: AsRef<std::ffi::OsStr> + std::fmt::Debug>(env: &[(&str, V)], var: &str) {
    let data = private_tempdir::private_tempdir();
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

fn a_non_https_oidc_jwks_url_refuses_boot() {
    assert_refuses_boot(
        &[ISSUER, ("RESTACT_OIDC_JWKS_URL", "http://issuer.invalid/jwks.json"), AUD],
        "RESTACT_OIDC_JWKS_URL",
    );
}

fn an_invalid_oidc_jwt_header_refuses_boot() {
    assert_refuses_boot(&[ISSUER, JWKS, AUD, ("RESTACT_OIDC_JWT_HEADER", "not a header\n")], "RESTACT_OIDC_JWT_HEADER");
}

fn a_partial_oidc_set_refuses_boot() {
    // Each of the three required variables set alone, and each pair.
    let all = [ISSUER, JWKS, AUD];
    for mask in 1u8..7 {
        let env: Vec<(&str, &str)> =
            all.iter().enumerate().filter(|(i, _)| mask & (1 << i) != 0).map(|(_, kv)| *kv).collect();
        let missing = all.iter().enumerate().find(|(i, _)| mask & (1 << i) == 0).map(|(_, kv)| kv.0).unwrap();
        // The message must name the variable that is missing or the OIDC set.
        let data = private_tempdir::private_tempdir();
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

fn the_full_valid_oidc_set_boots() {
    let data = private_tempdir::private_tempdir();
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
fn an_empty_jwt_secret_refuses_boot() {
    assert_refuses_boot(&[("RESTACT_JWT_SECRET", "")], "RESTACT_JWT_SECRET");
}

/// Same for a blank trusted-identity header name (`env_opt` drops it to "off").
fn a_blank_trusted_identity_header_refuses_boot() {
    assert_refuses_boot(&[("RESTACT_TRUSTED_IDENTITY_HEADER", "")], "RESTACT_TRUSTED_IDENTITY_HEADER");
}

// ---- restact#415 review round: set-but-unusable configs that still booted open ----

/// An empty or whitespace `RESTACT_JWT_SECRET` is a mistake, not "unset".
fn a_whitespace_jwt_secret_refuses_boot() {
    assert_refuses_boot(&[("RESTACT_JWT_SECRET", "   ")], "RESTACT_JWT_SECRET");
}

/// An empty OIDC trio is still an intent to configure OIDC: it names what is missing.
fn an_empty_oidc_trio_refuses_boot() {
    assert_refuses_boot(
        &[("RESTACT_OIDC_ISSUER", ""), ("RESTACT_OIDC_JWKS_URL", ""), ("RESTACT_OIDC_AUDIENCE", "")],
        "RESTACT_OIDC_ISSUER",
    );
    assert_refuses_boot(&[("RESTACT_OIDC_AUDIENCE", "  ")], "RESTACT_OIDC_AUDIENCE");
    // Valid trio, but one member blank.
    assert_refuses_boot(&[ISSUER, JWKS, ("RESTACT_OIDC_AUDIENCE", "")], "RESTACT_OIDC_AUDIENCE");
}

/// A lone optional sibling is an intent too (it must not boot with OIDC silently off).
fn a_lone_oidc_sibling_refuses_boot() {
    assert_refuses_boot(&[("RESTACT_OIDC_JWT_HEADER", "X-Id-Token")], "RESTACT_OIDC_ISSUER");
    assert_refuses_boot(&[("RESTACT_OIDC_SUBJECT_CLAIM", "email")], "RESTACT_OIDC_ISSUER");
    assert_refuses_boot(&[("RESTACT_OIDC_JWKS_TTL_SECS", "60")], "RESTACT_OIDC_ISSUER");
}

fn a_garbage_oidc_jwks_ttl_refuses_boot() {
    for v in ["abc", "", "-1", "1.5"] {
        assert_refuses_boot(&[ISSUER, JWKS, AUD, ("RESTACT_OIDC_JWKS_TTL_SECS", v)], "RESTACT_OIDC_JWKS_TTL_SECS");
    }
}

/// A trusted roles/scopes/groups header does nothing without the subject header;
/// set alone it would leave the operator believing a proxy gate is on.
fn a_trusted_sibling_header_without_the_identity_header_refuses_boot() {
    for var in ["RESTACT_TRUSTED_ROLES_HEADER", "RESTACT_TRUSTED_SCOPES_HEADER", "RESTACT_TRUSTED_GROUPS_HEADER"] {
        assert_refuses_boot(&[(var, "X-Forwarded-Roles")], var);
        assert_refuses_boot(&[(var, "")], var);
    }
}

fn a_trusted_sibling_header_with_the_identity_header_boots() {
    let data = private_tempdir::private_tempdir();
    let mut child = spawn(
        data.path(),
        &[
            ("RESTACT_TRUSTED_IDENTITY_HEADER", "X-User"),
            ("RESTACT_TRUSTED_ROLES_HEADER", "X-Roles"),
            ("RESTACT_TRUSTED_SCOPES_HEADER", "X-Scopes"),
            ("RESTACT_TRUSTED_GROUPS_HEADER", "X-Groups"),
        ],
    );
    let (stdout, r1) = drain(child.stdout.take().expect("stdout"));
    let (stderr, r2) = drain(child.stderr.take().expect("stderr"));
    let _port = wait_for_bound_port(&mut child, &stdout, &stderr, Duration::from_secs(30));
    let _ = child.kill();
    let _ = child.wait();
    let _ = r1.join();
    let _ = r2.join();
}

/// Non-UTF-8 values were read through `.ok()` and silently dropped to "unset".
#[cfg(unix)]
fn a_non_utf8_auth_variable_refuses_boot() {
    use std::os::unix::ffi::OsStrExt;
    let bad = || std::ffi::OsStr::from_bytes(&[0xff, 0xfe, 0x80]).to_os_string();
    for var in [
        "RESTACT_JWT_SECRET",
        "RESTACT_TRUSTED_IDENTITY_HEADER",
        "RESTACT_OIDC_ISSUER",
        "RESTACT_OIDC_JWT_HEADER",
        "RESTACT_OIDC_ROLES_CLAIM",
        "RESTACT_OIDC_GROUPS_CLAIM",
        "RESTACT_OIDC_JWKS_TTL_SECS",
    ] {
        assert_refuses_boot(&[(var, bad())], var);
    }
}

/// restact#432: `RESTACT_EGRESS_ALLOW_LOOPBACK` is a parsed switch, not "is present".
fn a_garbage_egress_loopback_switch_refuses_boot() {
    for v in ["maybe", "", "2"] {
        assert_refuses_boot(&[("RESTACT_EGRESS_ALLOW_LOOPBACK", v)], "RESTACT_EGRESS_ALLOW_LOOPBACK");
    }
}

/// `=0` is falsy: a loopback allowlist entry without the acknowledgement stays fatal.
#[cfg(unix)]
fn a_falsy_egress_loopback_switch_does_not_acknowledge() {
    use std::os::unix::fs::PermissionsExt as _;
    // The ADR-0094 D8 interlock needs secrets in service before it reaches the loopback rule.
    let dir = private_tempdir::private_tempdir();
    std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).expect("chmod 700");
    let file = dir.path().join("secrets.json");
    std::fs::write(&file, b"{}").expect("secrets file");
    std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o600)).expect("chmod 600");
    let url = format!("file:{}", file.display());
    assert_refuses_boot(
        &[
            ("RESTACT_SECRETS_URL", url.as_str()),
            ("RESTACT_EGRESS_ALLOW", "127.0.0.1:9099"),
            ("RESTACT_EGRESS_CONNECTOR_PREFIX", "ws/{ws}/connectors"),
            ("RESTACT_EGRESS_ALLOW_LOOPBACK", "0"),
        ],
        "RESTACT_EGRESS_ALLOW_LOOPBACK",
    );
}

// ---- restact#291 / ADR-0071 A4: the page-token key file ---------------------------

/// A `page-token.key` the server would not have created (mode 0644: readable by
/// others) refuses boot, exits 1 with a `fatal:` line naming the page-token key, and
/// never serves.
fn a_loose_page_token_key_file_refuses_boot() {
    use std::os::unix::fs::PermissionsExt;
    let data = private_tempdir::private_tempdir();
    std::fs::create_dir_all(data.path().join("store")).expect("mkdir store");
    let key = data.path().join("store").join("page-token.key");
    std::fs::write(&key, [0x42u8; 32]).expect("write key");
    std::fs::set_permissions(&key, std::fs::Permissions::from_mode(0o644)).expect("chmod");

    let mut child = spawn(data.path(), &[] as &[(&str, &str)]);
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
    let status = status.unwrap_or_else(|| panic!("a bad page-token key must refuse boot, not serve; stderr:\n{err}"));
    assert_eq!(status.code(), Some(1), "exit code 1; stderr:\n{err}");
    let fatal = err
        .lines()
        .find(|l| l.contains("fatal:") && l.contains("page-token"))
        .unwrap_or_else(|| panic!("a `fatal:` line naming the page-token key; stderr:\n{err}"));
    assert!(!fatal.contains("4242424242"), "the fatal line must not carry key bytes: {fatal}");
}

/// A clean data dir boots, creates a 0600 32-byte key, and neither stream carries the
/// key (hex or base64) at any log level the boot uses.
fn a_clean_boot_creates_the_page_token_key_and_never_logs_it() {
    use base64::Engine;
    use std::os::unix::fs::MetadataExt;
    let data = private_tempdir::private_tempdir();
    let mut child = spawn(data.path(), &[("RESTACT_LOG", "trace")]);
    let (stdout, r1) = drain(child.stdout.take().expect("stdout"));
    let (stderr, r2) = drain(child.stderr.take().expect("stderr"));
    let _port = wait_for_bound_port(&mut child, &stdout, &stderr, Duration::from_secs(30));
    let _ = child.kill();
    let _ = child.wait();
    let _ = r1.join();
    let _ = r2.join();

    let path = data.path().join("store").join("page-token.key");
    let md = std::fs::metadata(&path).expect("the server creates page-token.key at first boot");
    assert_eq!(md.len(), 32, "exactly 32 bytes");
    assert_eq!(md.mode() & 0o777, 0o600, "mode 0600");
    let key = std::fs::read(&path).unwrap();
    let hex: String = key.iter().map(|b| format!("{b:02x}")).collect();
    let b64s = base64::engine::general_purpose::STANDARD.encode(&key);
    let b64u = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(&key);
    let all = format!("{}\n{}", text(&stdout), text(&stderr));
    for n in [&hex, &b64s, &b64u] {
        assert!(!all.contains(n.as_str()), "boot output carries the page-token key ({n})");
    }
}

#[test]
fn config_fail_closed_boot_batch_01() {
    batch!(
        a_non_https_oidc_jwks_url_refuses_boot,
        an_invalid_oidc_jwt_header_refuses_boot,
        a_partial_oidc_set_refuses_boot,
        the_full_valid_oidc_set_boots,
    );
}

const CLAIM_VARS: [&str; 2] = ["RESTACT_OIDC_ROLES_CLAIM", "RESTACT_OIDC_GROUPS_CLAIM"];

fn a_claim_name_that_cannot_work_refuses_boot() {
    for var in CLAIM_VARS {
        for v in ["", "  ", "zq7roles ", "zq7\troles", "/zq7~2", "/zq7//b", "sub", "/scope/zq7inner"] {
            assert_refuses_boot(&[ISSUER, JWKS, AUD, (var, v)], var);
        }
        assert_refuses_boot(&[ISSUER, JWKS, AUD, ("RESTACT_OIDC_SUBJECT_CLAIM", "email"), (var, "email")], var);
    }
}

fn a_claim_variable_without_oidc_refuses_boot() {
    for var in CLAIM_VARS {
        assert_refuses_boot(&[(var, "/realm_access/roles")], "RESTACT_OIDC_ISSUER");
    }
}

/// Boot with `env` and return what the host printed up to the point it serves.
fn boot_output(env: &[(&str, &str)]) -> String {
    let data = private_tempdir::private_tempdir();
    let mut child = spawn(data.path(), env);
    let (stdout, r1) = drain(child.stdout.take().expect("stdout"));
    let (stderr, r2) = drain(child.stderr.take().expect("stderr"));
    let _port = wait_for_bound_port(&mut child, &stdout, &stderr, Duration::from_secs(30));
    let _ = child.kill();
    let _ = child.wait();
    let _ = r1.join();
    let _ = r2.join();
    format!("{}\n{}", text(&stdout), text(&stderr))
}

/// A dotted name is a legal top-level claim name, not a mistake the host can see.
fn the_boot_line_names_both_claims() {
    let set = [("RESTACT_OIDC_ROLES_CLAIM", "realm_access.roles"), ("RESTACT_OIDC_GROUPS_CLAIM", "/zq7org/teams")];
    let cases = [
        (&set[..0], ["roles claim 'roles'", "groups claim 'groups'"]),
        (&set[..], ["roles claim 'realm_access.roles'", "groups claim '/zq7org/teams'"]),
    ];
    for (extra, named) in cases {
        let mut env = vec![ISSUER, JWKS, AUD];
        env.extend_from_slice(extra);
        let out = boot_output(&env);
        assert!(
            out.lines().any(|l| l.contains("OIDC") && named.iter().all(|n| l.contains(n))),
            "one OIDC boot line must name {named:?}; output:\n{out}"
        );
    }
}

#[test]
fn config_fail_closed_boot_claim_refusals() {
    batch!(a_claim_name_that_cannot_work_refuses_boot,);
}

#[test]
fn config_fail_closed_boot_claim_without_oidc() {
    batch!(a_claim_variable_without_oidc_refuses_boot,);
}

#[test]
fn config_fail_closed_boot_claim_line() {
    batch!(the_boot_line_names_both_claims,);
}

#[test]
fn config_fail_closed_boot_batch_02() {
    batch!(
        an_empty_jwt_secret_refuses_boot,
        a_blank_trusted_identity_header_refuses_boot,
        a_whitespace_jwt_secret_refuses_boot,
        an_empty_oidc_trio_refuses_boot,
    );
}

#[test]
fn config_fail_closed_boot_batch_03() {
    batch!(
        a_lone_oidc_sibling_refuses_boot,
        a_garbage_oidc_jwks_ttl_refuses_boot,
        a_trusted_sibling_header_without_the_identity_header_refuses_boot,
        a_trusted_sibling_header_with_the_identity_header_boots,
    );
}

#[test]
fn config_fail_closed_boot_batch_04() {
    batch!(
        a_garbage_egress_loopback_switch_refuses_boot,
        a_loose_page_token_key_file_refuses_boot,
        a_clean_boot_creates_the_page_token_key_and_never_logs_it,
    );
}

#[cfg(unix)]
#[test]
fn config_fail_closed_boot_batch_05() {
    batch!(a_non_utf8_auth_variable_refuses_boot, a_falsy_egress_loopback_switch_does_not_acknowledge,);
}
