//! The webhook replay guard is a durable-store feature (ADR-0161 D1 and D21): the in-memory store
//! forgets every identity at a restart, so an explicit `RESTACT_WEBHOOK_VERIFICATION=on` there is refused at
//! boot, while the unset default boots without the token and says why.
//! The two cap variables are validated on every boot, with the switch off too.
//!
//! Spawns the REAL `restactd` binary on `127.0.0.1:0`: a boot that serves reports the port the OS chose
//! off its own boot line, and a refusal exits before binding, so no test shares a port.

use crate::drained;
use crate::private_tempdir;

use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::bound_port;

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

fn text(b: &Arc<Mutex<Vec<u8>>>) -> String {
    String::from_utf8_lossy(&b.lock().unwrap()).into_owned()
}

type Log = Arc<Mutex<Vec<u8>>>;
type Reader = Option<std::thread::JoinHandle<()>>;

fn spawn(env: &[(&str, &str)]) -> (std::process::Child, Log, Log, Reader, Reader) {
    let mut c = Command::new(env!("CARGO_BIN_EXE_restactd"));
    for v in SCRUB {
        c.env_remove(v);
    }
    c.env("RESTACT_BIND", "127.0.0.1:0");
    for (k, v) in env {
        c.env(k, v);
    }
    let mut child =
        c.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().expect("spawn restactd");
    let (out, out_reader) = drained::spawn_reader(child.stdout.take().unwrap());
    let (err, err_reader) = drained::spawn_reader(child.stderr.take().unwrap());
    (child, out, err, out_reader, err_reader)
}

/// Boot expecting a refusal: the exit code and the two streams. A host that binds instead is killed and fails the test.
fn refused(env: &[(&str, &str)]) -> (Option<i32>, String, String) {
    let (mut child, out, err, mut out_reader, mut err_reader) = spawn(env);
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        if let Some(st) = child.try_wait().unwrap() {
            drained::finish(&mut out_reader, &out, "stdout");
            drained::finish(&mut err_reader, &err, "stderr");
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
    let (mut child, out, err, _out_reader, mut err_reader) = spawn(env);
    bound_port::wait_for_bound_port(&mut child, &out, &err, Duration::from_secs(60));
    let _ = child.kill();
    let _ = child.wait();
    drained::finish(&mut err_reader, &err, "stderr");
    let e = text(&err);
    assert!(!e.lines().any(|l| l.contains("fatal:")), "no fatal line while serving; stderr: {e}");
    e
}

/// Kills the host when a panicking `f` unwinds, so a failed case leaks no child.
struct KillOnDrop(std::process::Child);

impl Drop for KillOnDrop {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Boot expecting to serve, run `f` against the bound port, and return the stderr with `f`'s result.
fn serving_with<T>(env: &[(&str, &str)], f: impl FnOnce(u16) -> T) -> (String, T) {
    let (child, out, err, _out_reader, mut err_reader) = spawn(env);
    let mut host = KillOnDrop(child);
    let port = bound_port::wait_for_bound_port(&mut host.0, &out, &err, Duration::from_secs(60));
    let got = f(port);
    let _ = host.0.kill();
    let _ = host.0.wait();
    drained::finish(&mut err_reader, &err, "stderr");
    (text(&err), got)
}

fn http() -> ureq::Agent {
    ureq::Agent::config_builder().http_status_as_error(false).proxy(None).build().into()
}

fn features(port: u16) -> Vec<String> {
    let body = http()
        .get(&format!("http://127.0.0.1:{port}/.well-known/restact"))
        .call()
        .expect("discovery")
        .body_mut()
        .read_to_string()
        .expect("body");
    let v: serde_json::Value = serde_json::from_str(&body).expect("json");
    v["service"]["features"].as_array().expect("features").iter().filter_map(|f| f.as_str().map(String::from)).collect()
}

const NO_STORE_WARNING: &str = "warning: webhook verification needs a durable store, so it is not offered: set RESTACT_DATA_DIR or RESTACT_DATABASE_URL (PostgreSQL)";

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

/// Explicitly on, on the in-memory store with a mount: refused, and the line names both ways out.
fn webhook_verification_explicitly_on_the_in_memory_store_refuses_boot() {
    let dir = private_tempdir::private_tempdir();
    let sec = secrets(dir.path());
    for extra in [&[(SWITCH, "1")][..], &[("RESTACT_VERB_HTTP_HANDLERS", "1"), (SWITCH, "on")][..]] {
        let line = assert_refused_for(&with(&sec, extra), SWITCH);
        assert_names_the_durable_stores(&line);
        assert!(line.contains("RESTACT_WEBHOOK_VERIFICATION=off"), "names the off switch: {line}");
        assert!(line.contains("RESTACT_DATABASE_URL"), "names the database variable: {line}");
    }
}

/// Unset, on the in-memory store with a mount: the host boots without the token, says so once, and refuses a `verify` deploy
/// as any host without the token does.
fn webhook_verification_unset_on_the_in_memory_store_boots_without_the_token_and_warns() {
    let dir = private_tempdir::private_tempdir();
    let sec = secrets(dir.path());
    let (err, (feats, status, body)) = serving_with(&with(&sec, &[]), |port| {
        let r = http()
            .post(&format!("http://127.0.0.1:{port}/act/modules?verb=t%2Fx:y&kind=action&http=true&verify=github"))
            .header("content-type", "application/wasm")
            .send(&b"\0asm"[..])
            .expect("deploy");
        let status = r.status().as_u16();
        let body = r.into_body().read_to_string().unwrap_or_default();
        (features(port), status, body)
    });
    assert!(!feats.iter().any(|f| f == "webhook-verification"), "no webhook-verification token: {feats:?}");
    assert!(feats.iter().any(|f| f == "verb-http-handler"), "HTTP verbs are still offered: {feats:?}");
    assert_eq!(err.lines().filter(|l| l.contains(NO_STORE_WARNING)).count(), 1, "exactly one warning; stderr: {err}");
    assert_eq!(status, 400, "{body}");
    assert!(body.contains("verify") && body.contains("webhook-verification"), "{body}");
}

/// Explicitly off is no business of the rule: no token and no line.
fn webhook_verification_explicitly_off_on_the_in_memory_store_boots_silently() {
    let dir = private_tempdir::private_tempdir();
    let sec = secrets(dir.path());
    let (err, feats) = serving_with(&with(&sec, &[(SWITCH, "off")]), features);
    assert!(!feats.iter().any(|f| f == "webhook-verification"), "{feats:?}");
    assert!(!err.contains("durable store"), "no durable-store line; stderr: {err}");
}

/// Unset with a durable store: offered, with no warning.
fn webhook_verification_unset_on_the_filesystem_store_is_offered_without_a_warning() {
    let dir = private_tempdir::private_tempdir();
    let sec = secrets(dir.path());
    let data = dir.path().join("data");
    std::fs::create_dir_all(&data).unwrap();
    let (err, feats) = serving_with(&with(&sec, &[("RESTACT_DATA_DIR", data.to_str().unwrap())]), features);
    assert!(feats.iter().any(|f| f == "webhook-verification"), "{feats:?}");
    assert!(!err.contains("durable store"), "no warning; stderr: {err}");
}

/// The switch off is not the durable-store rule's business: the in-memory store boots as it does today.
fn webhook_verification_off_on_the_in_memory_store_boots() {
    serving(&[(SWITCH, "0")]);
}

/// The rule fires only where verification would be offered: with the switch off, the in-memory store boots
/// even with HTTP verbs on and a mount present.
fn http_verbs_on_with_the_switch_off_boot_on_the_in_memory_store() {
    let dir = private_tempdir::private_tempdir();
    let sec = secrets(dir.path());
    serving(&with(&sec, &[("RESTACT_VERB_HTTP_HANDLERS", "1"), (SWITCH, "0")]));
}

/// With no mount nothing is offered, so there is nothing to refuse: the no-mount warning stands.
fn the_switch_on_without_a_mount_boots_on_the_in_memory_store_with_the_no_mount_warning() {
    let err = serving(&[("RESTACT_VERB_HTTP_HANDLERS", "1"), (SWITCH, "1")]);
    let want =
        format!("warning: {SWITCH} is on but no secrets mount is configured, so webhook verification is not offered");
    assert!(err.lines().any(|l| l.contains(&want)), "{want}; stderr: {err}");
}

/// With HTTP verbs off the switch is inert, so the in-memory store boots and the inert warning is logged.
fn the_switch_on_with_http_verbs_off_boots_on_the_in_memory_store_with_the_inert_warning() {
    let dir = private_tempdir::private_tempdir();
    let sec = secrets(dir.path());
    let err = serving(&with(&sec, &[("RESTACT_VERB_HTTP_HANDLERS", "0"), (SWITCH, "1")]));
    let want = format!("warning: {SWITCH} has no effect while RESTACT_VERB_HTTP_HANDLERS is off");
    assert!(err.lines().any(|l| l.contains(&want)), "{want}; stderr: {err}");
}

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
        assert!(
            std::env::var("RESTACT_TEST_REQUIRE_PG").is_err(),
            "RESTACT_TEST_REQUIRE_PG is set but RESTACT_DATABASE_URL is not"
        );
        eprintln!("SKIP webhook_verification_on_postgres_boots: RESTACT_DATABASE_URL unset");
        return;
    };
    let dir = private_tempdir::private_tempdir();
    let sec = secrets(dir.path());
    serving(&with(&sec, &[("RESTACT_DATABASE_URL", &url), ("RESTACT_VERB_HTTP_HANDLERS", "1"), (SWITCH, "1")]));
}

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

fn a_valid_cap_with_the_switch_off_warns_that_it_has_no_effect() {
    let err = serving(&[(SWITCH, "off"), (HOST_CAP, "1000"), (OWNER_CAP, "100")]);
    for var in [HOST_CAP, OWNER_CAP] {
        let want = format!("warning: {var} has no effect while webhook verification is off");
        assert!(err.lines().any(|l| l.contains(&want)), "{want}; stderr: {err}");
    }
}

/// The switch on is not verification live: with no secrets mount the host offers none, so every sizing variable is
/// inert and says so.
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

fn the_body_cap_with_verification_live_draws_no_warning() {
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
            (BODY_CAP, "4096"),
        ],
    ));
    assert!(!err.contains("has no effect"), "a cap that is read draws no warning; stderr: {err}");
}

#[test]
fn webhook_durable_store_boot_batch_01() {
    batch!(
        webhook_verification_explicitly_on_the_in_memory_store_refuses_boot,
        webhook_verification_unset_on_the_in_memory_store_boots_without_the_token_and_warns,
        webhook_verification_explicitly_off_on_the_in_memory_store_boots_silently,
        webhook_verification_unset_on_the_filesystem_store_is_offered_without_a_warning,
    );
}

#[test]
fn webhook_durable_store_boot_batch_02() {
    batch!(
        webhook_verification_off_on_the_in_memory_store_boots,
        http_verbs_on_with_the_switch_off_boot_on_the_in_memory_store,
        the_switch_on_without_a_mount_boots_on_the_in_memory_store_with_the_no_mount_warning,
        the_switch_on_with_http_verbs_off_boots_on_the_in_memory_store_with_the_inert_warning,
    );
}

#[test]
fn webhook_durable_store_boot_batch_03() {
    batch!(
        webhook_verification_on_the_filesystem_store_boots_and_the_caps_take_effect_silently,
        a_bad_cap_refuses_boot_with_the_switch_off,
        a_valid_cap_with_the_switch_off_warns_that_it_has_no_effect,
        caps_warn_when_the_switch_is_on_but_verification_is_not_offered,
    );
}

#[test]
fn webhook_durable_store_boot_batch_04() {
    batch!(the_body_cap_with_verification_live_draws_no_warning,);
}
