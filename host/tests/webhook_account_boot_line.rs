//! The boot summary's quota line names the webhook account's effective caps (ADR-0161 D20): with
//! `webhook-verification` on, it gains `webhook: calls=... fuel=... window=...s` and says which values are
//! defaults; with the switch off it is the line it has always been. Spawns the REAL `restactd` binary on
//! `127.0.0.1:0` over a filesystem store (the webhook feature needs a durable one) and a secrets mount.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

#[path = "common/private_tempdir.rs"]
mod private_tempdir;

use std::io::Read;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::Duration;

#[path = "support/bound_port.rs"]
mod bound_port;

const SWITCH: &str = "RESTACT_WEBHOOK_VERIFICATION";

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
    "RESTACT_QUOTA_FUEL",
    "RESTACT_QUOTA_CALLS",
    "RESTACT_QUOTA_WINDOW_SECS",
    "RESTACT_QUOTA_STORAGE_BYTES",
    "RESTACT_QUOTA_OBJECTS",
    SWITCH,
];

type Log = Arc<Mutex<Vec<u8>>>;

fn drain(mut s: impl Read + Send + 'static) -> Log {
    let buf: Log = Arc::new(Mutex::new(Vec::new()));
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

fn text(b: &Log) -> String {
    String::from_utf8_lossy(&b.lock().unwrap()).into_owned()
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

/// Boot with the switch `on` (or off) over a filesystem store and `extra` variables; the stderr once serving.
fn boot(switch: &str, extra: &[(&str, &str)]) -> String {
    let dir = private_tempdir::private_tempdir();
    let data = dir.path().join("data");
    std::fs::create_dir_all(&data).unwrap();
    let mut c = Command::new(env!("CARGO_BIN_EXE_restactd"));
    for v in SCRUB {
        c.env_remove(v);
    }
    c.env("RESTACT_BIND", "127.0.0.1:0").env("RESTACT_DATA_DIR", &data).env("RESTACT_VERB_HTTP_HANDLERS", "1").env(SWITCH, switch);
    for (k, v) in secrets(dir.path()).iter().map(|(k, v)| (k.as_str(), v.as_str())).chain(extra.iter().copied()) {
        c.env(k, v);
    }
    let mut child = c.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().expect("spawn restactd");
    let out = drain(child.stdout.take().unwrap());
    let err = drain(child.stderr.take().unwrap());
    bound_port::wait_for_bound_port(&mut child, &out, &err, Duration::from_secs(60));
    std::thread::sleep(Duration::from_millis(300));
    let _ = child.kill();
    let _ = child.wait();
    text(&err)
}

/// The one `quota:` line, or a failure that quotes the whole stderr.
fn quota_line(stderr: &str) -> String {
    let lines: Vec<&str> = stderr.lines().filter(|l| l.contains("quota:")).collect();
    assert_eq!(lines.len(), 1, "exactly one quota line; stderr:\n{stderr}");
    lines[0].to_string()
}

/// With the switch on and no `RESTACT_QUOTA_*` set, the line is still logged and names the account's defaults.
#[test]
fn the_boot_line_names_the_accounts_default_caps_and_says_they_are_defaults() {
    let line = quota_line(&boot("1", &[]));
    assert!(line.contains("webhook: calls=65536"), "{line}");
    assert!(line.contains("fuel=13107200000000"), "{line}");
    assert!(line.contains("window=86400s"), "{line}");
    assert!(line.to_ascii_lowercase().contains("default"), "it says which values are defaults: {line}");
}

/// Variables the operator sets are the account's values and are not called defaults; the unset one still is.
#[test]
fn the_boot_line_shows_the_operators_values_for_the_account() {
    let line = quota_line(&boot("1", &[("RESTACT_QUOTA_CALLS", "5"), ("RESTACT_QUOTA_WINDOW_SECS", "60")]));
    let webhook = &line[line.find("webhook:").unwrap_or_else(|| panic!("no webhook part: {line}"))..];
    assert!(webhook.contains("calls=5"), "{line}");
    assert!(webhook.contains("window=60s"), "{line}");
    assert!(!webhook.contains("calls=5 (default)") && !webhook.contains("window=60s (default)"), "an operator's value is not a default: {line}");
    assert!(webhook.contains("fuel=13107200000000 (default)"), "the unset fuel keeps its default and says so: {line}");
    assert!(!webhook.contains("calls=65536") && !webhook.contains("window=86400s"), "{line}");
    assert!(line.contains("calls=5"), "the principal part still shows the operator's cap: {line}");
}

/// With the switch off there is nothing about a webhook account, and with no quota set there is no quota line.
#[test]
fn with_the_switch_off_the_boot_line_has_no_webhook_part() {
    let err = boot("0", &[("RESTACT_QUOTA_CALLS", "5")]);
    let line = quota_line(&err);
    assert!(!line.contains("webhook"), "{line}");
    assert!(line.contains("calls=5"), "control: the line is there: {line}");
    let err = boot("0", &[]);
    assert!(!err.lines().any(|l| l.contains("webhook:")), "no webhook part anywhere; stderr:\n{err}");
}
