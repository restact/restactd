//! The webhook replay guard is a durable-store feature (ADR-0161 D1 and D21): the in-memory store
//! forgets every identity at a restart, so `RESTACT_WEBHOOK_VERIFICATION=on` there is refused at boot.
//! The two cap variables are validated on every boot, with the switch off too.
//!
//! Spawns the REAL `restactd` binary on `127.0.0.1:0`: a boot that serves reports the port the OS chose
//! off its own boot line, and a refusal exits before binding, so no test shares a port.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

#[path = "common/private_tempdir.rs"]
mod private_tempdir;

use std::io::Read;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

#[path = "support/bound_port.rs"]
mod bound_port;

const SWITCH: &str = "RESTACT_WEBHOOK_VERIFICATION";
const HOST_CAP: &str = "RESTACT_WEBHOOK_MAX_REPLAY_IDS";
const OWNER_CAP: &str = "RESTACT_WEBHOOK_MAX_REPLAY_IDS_PER_OWNER";
const BODY_CAP: &str = "RESTACT_WEBHOOK_MAX_BODY_BYTES";

const SCRUB: &[&str] = &[
    "RESTACT_DATA_DIR",
    "RESTACT_DATABASE_URL",
    "RESTACT_ISOLATION",
    "RESTACT_JWT_SECRET",
    "RESTACT_OIDC_ISSUER",
    "RESTACT_TRUSTED_IDENTITY_HEADER",
    "RESTACT_EGRESS_ALLOW",
    "RESTACT_SECRETS_URL",
    "RESTACT_SECRETS_MOUNT",
    "RESTACT_WORKER",
    "RESTACT_VERB_HTTP_HANDLERS",
    SWITCH,
    HOST_CAP,
    OWNER_CAP,
    BODY_CAP,
];

fn drain(mut s: impl Read + Send + 'static) -> Arc<Mutex<Vec<u8>>> {
    let buf = Arc::new(Mutex::new(Vec::new()));
    let b2 = buf.clone();
    std::thread::spawn(move || {
        let mut chunk = [0u8; 4096];
        while let Ok(n) = s.read(&mut chunk) {
            if n == 0 {
                break;
            }
            b2.lock().unwrap().extend_from_slice(&chunk[..n]);
        }
    });
    buf
}

fn text(b: &Arc<Mutex<Vec<u8>>>) -> String {
    String::from_utf8_lossy(&b.lock().unwrap()).into_owned()
}

type Log = Arc<Mutex<Vec<u8>>>;

fn spawn(env: &[(&str, &str)]) -> (std::process::Child, Log, Log) {
    let mut c = Command::new(env!("CARGO_BIN_EXE_restactd"));
    for v in SCRUB {
        c.env_remove(v);
    }
    c.env("RESTACT_BIND", "127.0.0.1:0");
    for (k, v) in env {
        c.env(k, v);
    }
    let mut child = c.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().expect("spawn restactd");
    let out = drain(child.stdout.take().unwrap());
    let err = drain(child.stderr.take().unwrap());
    (child, out, err)
}

/// Boot expecting a refusal: the exit code and the two streams. A host that binds instead is killed and fails the test.
fn refused(env: &[(&str, &str)]) -> (Option<i32>, String, String) {
    let (mut child, out, err) = spawn(env);
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        if let Some(st) = child.try_wait().unwrap() {
            std::thread::sleep(Duration::from_millis(100));
            return (st.code(), text(&out), text(&err));
        }
        if text(&out).contains("REST:ACT host on") || Instant::now() > deadline {
            let _ = child.kill();
            let _ = child.wait();
            panic!("a refusal was expected, but the host served or hung; stderr: {}", text(&err));
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Boot expecting to serve: the stderr once the boot line is out. A host that exits first fails the test.
fn serving(env: &[(&str, &str)]) -> String {
    let (mut child, out, err) = spawn(env);
    bound_port::wait_for_bound_port(&mut child, &out, &err, Duration::from_secs(60));
    let _ = child.kill();
    let _ = child.wait();
    std::thread::sleep(Duration::from_millis(100));
    let e = text(&err);
    assert!(!e.lines().any(|l| l.contains("fatal:")), "no fatal line while serving; stderr: {e}");
    e
}

/// A 0700 directory holding an empty 0600 secrets file, and the two variables that open it as a mount.
fn secrets(dir: &Path) -> Vec<(String, String)> {
    use std::os::unix::fs::PermissionsExt;
    let sec = dir.join("sec");
    std::fs::create_dir_all(&sec).unwrap();
    std::fs::set_permissions(&sec, std::fs::Permissions::from_mode(0o700)).unwrap();
    let f = sec.join("secrets.json");
    std::fs::write(&f, "{}").unwrap();
    std::fs::set_permissions(&f, std::fs::Permissions::from_mode(0o600)).unwrap();
    vec![
        ("RESTACT_SECRETS_URL".into(), format!("file:{}", f.display())),
        ("RESTACT_SECRETS_MOUNT".into(), "ws/{ws}/secrets/{name}".into()),
    ]
}

fn with<'a>(base: &'a [(String, String)], extra: &[(&'a str, &'a str)]) -> Vec<(&'a str, &'a str)> {
    base.iter().map(|(k, v)| (k.as_str(), v.as_str())).chain(extra.iter().copied()).collect()
}

/// The refusal in the shape every boot refusal has: exit 1, one `fatal:` line naming the variable, nothing announced.
fn assert_refused_for(env: &[(&str, &str)], var: &str) -> String {
    let (code, out, err) = refused(env);
    assert_eq!(code, Some(1), "exit code; stderr: {err}");
    let fatal: Vec<&str> = err.lines().filter(|l| l.contains("fatal:") && l.contains(var)).collect();
    assert_eq!(fatal.len(), 1, "exactly one fatal line naming {var}; stderr: {err}");
    assert!(!err.lines().any(|l| l.trim_start().starts_with("Error:")), "no second report; stderr: {err}");
    assert!(!out.contains("REST:ACT host on"), "nothing may be announced; stdout: {out}");
    fatal[0].to_string()
}

fn assert_names_the_durable_stores(line: &str) {
    assert!(line.contains("RESTACT_DATA_DIR"), "names the filesystem store's variable: {line}");
    assert!(line.to_ascii_lowercase().contains("postgres"), "names PostgreSQL: {line}");
}

/// The configuration that really constructs the webhook config: HTTP verbs on, the switch on, a secrets mount.
#[test]
fn webhook_verification_on_the_in_memory_store_refuses_boot() {
    let dir = private_tempdir::private_tempdir();
    let sec = secrets(dir.path());
    let line = assert_refused_for(&with(&sec, &[("RESTACT_VERB_HTTP_HANDLERS", "1"), (SWITCH, "1")]), SWITCH);
    assert_names_the_durable_stores(&line);
}

/// The switch off is not the durable-store rule's business: the in-memory store boots as it does today.
#[test]
fn webhook_verification_off_on_the_in_memory_store_boots() {
    serving(&[(SWITCH, "0")]);
}

/// The rule fires only where verification would be offered: with the switch off, the in-memory store boots
/// even with HTTP verbs on and a mount present.
#[test]
fn http_verbs_on_with_the_switch_off_boot_on_the_in_memory_store() {
    let dir = private_tempdir::private_tempdir();
    let sec = secrets(dir.path());
    serving(&with(&sec, &[("RESTACT_VERB_HTTP_HANDLERS", "1"), (SWITCH, "0")]));
}

/// With no mount nothing is offered, so there is nothing to refuse: the no-mount warning stands.
#[test]
fn the_switch_on_without_a_mount_boots_on_the_in_memory_store_with_the_no_mount_warning() {
    let err = serving(&[("RESTACT_VERB_HTTP_HANDLERS", "1"), (SWITCH, "1")]);
    let want = format!("warning: {SWITCH} is on but no secrets mount is configured, so webhook verification is not offered");
    assert!(err.lines().any(|l| l.contains(&want)), "{want}; stderr: {err}");
}

/// With HTTP verbs off the switch is inert, so the in-memory store boots and the inert warning is logged.
#[test]
fn the_switch_on_with_http_verbs_off_boots_on_the_in_memory_store_with_the_inert_warning() {
    let dir = private_tempdir::private_tempdir();
    let sec = secrets(dir.path());
    let err = serving(&with(&sec, &[(SWITCH, "1")]));
    let want = format!("warning: {SWITCH} has no effect while RESTACT_VERB_HTTP_HANDLERS is off");
    assert!(err.lines().any(|l| l.contains(&want)), "{want}; stderr: {err}");
}

#[test]
fn webhook_verification_on_the_filesystem_store_boots_and_the_caps_take_effect_silently() {
    let dir = private_tempdir::private_tempdir();
    let sec = secrets(dir.path());
    let data = dir.path().join("data");
    std::fs::create_dir_all(&data).unwrap();
    let err = serving(&with(
        &sec,
        &[
            ("RESTACT_DATA_DIR", data.to_str().unwrap()),
            ("RESTACT_VERB_HTTP_HANDLERS", "1"),
            (SWITCH, "1"),
            (HOST_CAP, "1000"),
            (OWNER_CAP, "100"),
        ],
    ));
    assert!(!err.contains("has no effect"), "a cap that is read draws no warning; stderr: {err}");
}

/// PostgreSQL keeps identities too. Skips without `RESTACT_DATABASE_URL` unless `RESTACT_TEST_REQUIRE_PG` is set.
#[cfg(feature = "postgres")]
#[test]
fn webhook_verification_on_postgres_boots() {
    let Some(url) = std::env::var("RESTACT_DATABASE_URL").ok().filter(|s| !s.is_empty()) else {
        assert!(std::env::var("RESTACT_TEST_REQUIRE_PG").is_err(), "RESTACT_TEST_REQUIRE_PG is set but RESTACT_DATABASE_URL is not");
        eprintln!("SKIP webhook_verification_on_postgres_boots: RESTACT_DATABASE_URL unset");
        return;
    };
    let dir = private_tempdir::private_tempdir();
    let sec = secrets(dir.path());
    serving(&with(&sec, &[("RESTACT_DATABASE_URL", &url), ("RESTACT_VERB_HTTP_HANDLERS", "1"), (SWITCH, "1")]));
}

#[test]
fn a_bad_cap_refuses_boot_with_the_switch_off() {
    for (var, bad, other) in [
        (HOST_CAP, "abc", None),
        (HOST_CAP, "0", None),
        (OWNER_CAP, "abc", None),
        (OWNER_CAP, "5", Some((HOST_CAP, "4"))),
    ] {
        let mut env = vec![(var, bad)];
        env.extend(other);
        assert_refused_for(&env, var);
    }
}

#[test]
fn a_valid_cap_with_the_switch_off_warns_that_it_has_no_effect() {
    let err = serving(&[(SWITCH, "off"), (HOST_CAP, "1000"), (OWNER_CAP, "100")]);
    for var in [HOST_CAP, OWNER_CAP] {
        let want = format!("warning: {var} has no effect while webhook verification is off");
        assert!(err.lines().any(|l| l.contains(&want)), "{want}; stderr: {err}");
    }
}

/// The switch on is not verification live: with no secrets mount the host offers none, so every sizing variable is
/// inert and says so. Holds whatever the readiness constant is.
#[test]
fn caps_warn_when_the_switch_is_on_but_verification_is_not_offered() {
    let err = serving(&[
        ("RESTACT_VERB_HTTP_HANDLERS", "1"),
        (SWITCH, "1"),
        (HOST_CAP, "1000"),
        (OWNER_CAP, "100"),
        (BODY_CAP, "4096"),
    ]);
    for var in [HOST_CAP, OWNER_CAP, BODY_CAP] {
        let want = format!("warning: {var} has no effect while webhook verification is off");
        assert!(err.lines().any(|l| l.contains(&want)), "{want}; stderr: {err}");
    }
}

#[test]
fn the_body_cap_with_verification_live_draws_no_warning() {
    let dir = private_tempdir::private_tempdir();
    let sec = secrets(dir.path());
    let data = dir.path().join("data");
    std::fs::create_dir_all(&data).unwrap();
    let err = serving(&with(
        &sec,
        &[("RESTACT_DATA_DIR", data.to_str().unwrap()), ("RESTACT_VERB_HTTP_HANDLERS", "1"), (SWITCH, "1"), (BODY_CAP, "4096")],
    ));
    assert!(!err.contains("has no effect"), "a cap that is read draws no warning; stderr: {err}");
}
