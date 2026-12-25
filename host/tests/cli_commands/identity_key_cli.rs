//! ADR-0173 D3: `restactd identity-key create [--replace]`. Black-box: the real binary against a filesystem
//! data directory. Exit codes: 0 created or replaced, 3 a key is already present, 1 a key id is recorded but
//! the key is gone, 6 a server holds the data directory, 2 usage or no store.
//!
//! The `mode` subcommand (stored identity mode): 0 switched, 3 already that mode, 1 refused (pairwise with no
//! key), 6 busy, 2 usage or no store.
//!
//! Every refusal first runs a passing control, so a refusal is of the input and not of an unknown subcommand
//! (which also exits 2). Run: `cargo test -p restactd --test cli_commands -- identity_key_cli::`.

use crate::bound_port;
use crate::kill_on_drop::SpawnOwned;
use crate::private_tempdir;

use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::process::{Command, Stdio};

use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use base64::Engine;

struct Out {
    code: i32,
    stdout: String,
    stderr: String,
}

impl Out {
    fn dump(&self) -> String {
        format!("exit {}\nstdout: {:?}\nstderr: {:?}", self.code, self.stdout, self.stderr)
    }
}

fn run(args: &[&str], dir: Option<&Path>) -> Out {
    let mut c = Command::new(env!("CARGO_BIN_EXE_restactd"));
    c.args(args)
        .env_remove("RESTACT_DATA_DIR")
        .env_remove("RESTACT_DATABASE_URL")
        .env_remove("RESTACT_ISOLATION")
        .env_remove("RESTACT_IDENTITY_DISCLOSE_REAL")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(d) = dir {
        c.env("RESTACT_DATA_DIR", d);
    }
    let o = c.output().expect("run restactd");
    Out {
        code: o.status.code().unwrap_or(-1),
        stdout: String::from_utf8_lossy(&o.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&o.stderr).into_owned(),
    }
}

fn create(dir: &Path) -> Out {
    run(&["identity-key", "create"], Some(dir))
}

fn key_of(dir: &Path) -> Vec<u8> {
    std::fs::read(dir.join("identity.key")).expect("identity.key exists")
}

fn id_of(dir: &Path) -> Vec<u8> {
    std::fs::read(dir.join("store/identity.key-id")).expect("identity.key-id exists")
}

fn assert_no_key(out: &Out, key: &[u8]) {
    let hex: String = key.iter().map(|b| format!("{b:02x}")).collect();
    for enc in [hex, STANDARD.encode(key), URL_SAFE_NO_PAD.encode(key)] {
        assert!(
            !out.stdout.contains(&enc) && !out.stderr.contains(&enc),
            "the command must never print the key: {}",
            out.dump()
        );
    }
}

fn identity_key_create_exits_0_and_creates_a_0600_key_and_its_id_without_printing_the_key() {
    let t = private_tempdir::private_tempdir();
    let o = create(t.path());
    assert_eq!(o.code, 0, "{}", o.dump());
    let key = key_of(t.path());
    assert_eq!(key.len(), 32);
    assert_eq!(std::fs::metadata(t.path().join("identity.key")).unwrap().mode() & 0o777, 0o600);
    assert!(!id_of(t.path()).is_empty(), "the key id is recorded in the store");
    assert_no_key(&o, &key);
}

fn identity_key_create_exits_3_when_a_key_is_present_and_changes_nothing() {
    let t = private_tempdir::private_tempdir();
    assert_eq!(create(t.path()).code, 0, "control: the first run creates");
    let (key, id) = (key_of(t.path()), id_of(t.path()));
    let o = create(t.path());
    assert_eq!(o.code, 3, "{}", o.dump());
    assert_eq!(key_of(t.path()), key, "the key is unchanged");
    assert_eq!(id_of(t.path()), id, "the id is unchanged");
    assert_no_key(&o, &key);
}

fn identity_key_create_exits_1_when_an_id_is_recorded_but_the_key_is_gone_and_creates_nothing() {
    let t = private_tempdir::private_tempdir();
    assert_eq!(create(t.path()).code, 0, "control: the first run creates");
    let id = id_of(t.path());
    std::fs::remove_file(t.path().join("identity.key")).unwrap();
    let o = create(t.path());
    assert_eq!(o.code, 1, "{}", o.dump());
    assert!(o.stderr.contains("--replace"), "the refusal names the way out: {}", o.dump());
    assert!(!t.path().join("identity.key").exists(), "a refusal creates no key");
    assert_eq!(id_of(t.path()), id, "and leaves the id");
}

fn identity_key_create_replace_exits_0_and_changes_the_key_and_its_id() {
    let t = private_tempdir::private_tempdir();
    assert_eq!(create(t.path()).code, 0, "control: the first run creates");
    let (key, id) = (key_of(t.path()), id_of(t.path()));
    let o = run(&["identity-key", "create", "--replace"], Some(t.path()));
    assert_eq!(o.code, 0, "{}", o.dump());
    assert_ne!(key_of(t.path()), key, "the key changed");
    assert_ne!(id_of(t.path()), id, "the id changed");
    assert_eq!(std::fs::metadata(t.path().join("identity.key")).unwrap().mode() & 0o777, 0o600);
    assert!(o.stderr.to_lowercase().contains("identifier"), "it says every identifier changes: {}", o.dump());
    assert_no_key(&o, &key_of(t.path()));
}

fn identity_key_create_replace_also_recovers_a_lost_key() {
    let t = private_tempdir::private_tempdir();
    assert_eq!(create(t.path()).code, 0, "control: the first run creates");
    std::fs::remove_file(t.path().join("identity.key")).unwrap();
    assert_eq!(create(t.path()).code, 1, "control: without --replace it refuses");
    let o = run(&["identity-key", "create", "--replace"], Some(t.path()));
    assert_eq!(o.code, 0, "{}", o.dump());
    assert!(o.stderr.contains("replaced"), "a lost key that is made anew is a replacement: {}", o.dump());
    assert_eq!(key_of(t.path()).len(), 32);
}

fn identity_key_create_exits_6_while_a_server_holds_the_data_directory() {
    let t = private_tempdir::private_tempdir();
    {
        let host = bound_port::BoundHost::start("127.0.0.1:0", &[("RESTACT_DATA_DIR", t.path().to_str().unwrap())]);
        let o = create(t.path());
        assert_eq!(o.code, 6, "{}", o.dump());
        assert!(o.stderr.contains("in use"), "the busy line is the lock's: {}", o.dump());
        drop(host);
    }
    // Control: with the server gone the command sees the directory the server made, so the 6 was the lock.
    let after = create(t.path());
    assert_eq!(after.code, 3, "control: the server's own boot made the key, so it is present: {}", after.dump());
}

fn identity_key_create_exits_2_with_no_store_and_on_a_bad_flag() {
    let t = private_tempdir::private_tempdir();
    assert_eq!(create(t.path()).code, 0, "control: a filesystem store works");
    let none = run(&["identity-key", "create"], None);
    assert_eq!(none.code, 2, "{}", none.dump());
    assert!(
        none.stderr.contains("RESTACT_DATA_DIR") || none.stderr.contains("in-memory"),
        "names the cause: {}",
        none.dump()
    );
    let bad = run(&["identity-key", "create", "--bogus"], Some(t.path()));
    assert_eq!(bad.code, 2, "{}", bad.dump());
}

fn identity_key_create_exits_1_when_the_lock_cannot_be_taken_and_creates_nothing() {
    let t = private_tempdir::private_tempdir();
    assert_eq!(create(t.path()).code, 0, "control: a normal directory works");
    std::fs::remove_file(t.path().join("identity.key")).unwrap();
    std::fs::remove_file(t.path().join("store/identity.key-id")).unwrap();
    std::fs::remove_dir_all(t.path().join("locks")).unwrap();
    std::fs::write(t.path().join("locks"), b"not a directory").unwrap();
    let o = create(t.path());
    assert_eq!(o.code, 1, "{}", o.dump());
    assert!(!t.path().join("identity.key").exists(), "a refusal creates no key");
}

// ---- `identity-key mode <pairwise|real>`: the stored identity mode --------------------------------

use std::io::{Read, Write};
use std::time::{Duration, Instant};

fn mode(dir: &Path, arg: &str) -> Out {
    run(&["identity-key", "mode", arg], Some(dir))
}

fn mode_file(dir: &Path) -> String {
    std::fs::read_to_string(dir.join("store/identity.mode")).expect("identity.mode exists").trim().to_string()
}

/// PUT one object to a running host, so the store holds data (a mode flip is refused only over data).
fn put_object(port: u16) {
    let body = br#"{"k":"v"}"#;
    let mut c = std::net::TcpStream::connect(("127.0.0.1", port)).expect("connect");
    c.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    write!(
        c,
        "PUT /act/things/1 HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    )
    .unwrap();
    c.write_all(body).unwrap();
    let mut resp = String::new();
    let _ = c.read_to_string(&mut resp);
    assert!(resp.starts_with("HTTP/1.1 2"), "the seed PUT must succeed: {resp}");
}

/// A directory holding data, a key and a recorded pairwise mode: a host booted once, given one object.
fn seeded() -> tempfile::TempDir {
    let t = private_tempdir::private_tempdir();
    let host = bound_port::BoundHost::start("127.0.0.1:0", &[("RESTACT_DATA_DIR", t.path().to_str().unwrap())]);
    put_object(host.port.expect("a bound port"));
    drop(host);
    assert_eq!(key_of(t.path()).len(), 32, "the seed boot made the key");
    t
}

/// Boot over `dir`, disclosing or not: `Ok` once it prints its boot line, `Err` with its stderr if it exits first.
fn try_boot(dir: &Path, disclose: bool) -> Result<(), String> {
    let scratch = private_tempdir::private_tempdir();
    let (out, err) = (scratch.path().join("out"), scratch.path().join("err"));
    let mut c = Command::new(env!("CARGO_BIN_EXE_restactd"));
    c.env("RESTACT_DATA_DIR", dir)
        .env("RESTACT_BIND", "127.0.0.1:0")
        .env_remove("RESTACT_DATABASE_URL")
        .env_remove("RESTACT_ISOLATION")
        .env_remove("RESTACT_IDENTITY_DISCLOSE_REAL")
        .stdin(Stdio::null())
        .stdout(std::fs::File::create(&out).unwrap())
        .stderr(std::fs::File::create(&err).unwrap());
    if disclose {
        c.env("RESTACT_IDENTITY_DISCLOSE_REAL", "1");
    }
    let mut child = c.spawn_owned().expect("spawn restactd");
    let deadline = Instant::now() + Duration::from_secs(30);
    let r = loop {
        if std::fs::read_to_string(&out).unwrap_or_default().contains("REST:ACT host on http://") {
            break Ok(());
        }
        if let Ok(Some(_)) = child.try_wait() {
            break Err(std::fs::read_to_string(&err).unwrap_or_default());
        }
        assert!(Instant::now() < deadline, "the host neither booted nor exited");
        std::thread::sleep(Duration::from_millis(20));
    };
    let _ = child.kill();
    let _ = child.wait();
    r
}

fn identity_key_mode_real_switches_a_pairwise_store_and_a_disclosing_boot_then_runs() {
    let t = seeded();
    try_boot(t.path(), false).expect("control: a pairwise boot over the seeded store runs");
    let refused = try_boot(t.path(), true).expect_err("control: a disclosing boot over a pairwise store refuses");
    assert!(refused.contains("identity-key mode"), "the refusal names the command: {refused}");
    let key = key_of(t.path());

    let o = mode(t.path(), "real");
    assert_eq!(o.code, 0, "{}", o.dump());
    assert!(
        o.stderr.to_lowercase().contains("identifier"),
        "it says every identifier verbs read changes: {}",
        o.dump()
    );
    assert_eq!(mode_file(t.path()), "real", "the record holds the new mode");
    assert_eq!(key_of(t.path()), key, "the key is untouched");
    assert_no_key(&o, &key);

    try_boot(t.path(), true).expect("after `mode real`, a disclosing boot runs");
    let e = try_boot(t.path(), false).expect_err("after `mode real`, a pairwise boot refuses");
    assert!(
        e.contains("RESTACT_IDENTITY_DISCLOSE_REAL") && e.contains("identity-key mode"),
        "naming the variable and the command: {e}"
    );
}

fn identity_key_mode_pairwise_switches_a_disclosing_store_back_and_a_pairwise_boot_then_runs() {
    let t = seeded();
    assert_eq!(mode(t.path(), "real").code, 0, "control: the switch to real works");
    try_boot(t.path(), true).expect("control: a disclosing boot runs");

    let o = mode(t.path(), "pairwise");
    assert_eq!(o.code, 0, "{}", o.dump());
    assert_eq!(mode_file(t.path()), "pairwise");
    try_boot(t.path(), false).expect("after `mode pairwise`, a pairwise boot runs");
    assert!(try_boot(t.path(), true).is_err(), "and a disclosing boot refuses");
}

fn identity_key_mode_exits_3_when_the_store_is_already_that_mode_and_changes_nothing() {
    let t = seeded();
    assert_eq!(mode_file(t.path()), "pairwise", "precondition: the seed boot recorded pairwise");
    let o = mode(t.path(), "pairwise");
    assert_eq!(o.code, 3, "{}", o.dump());
    assert_eq!(mode_file(t.path()), "pairwise");
    assert_eq!(mode(t.path(), "real").code, 0, "control: the other mode is a switch");
    assert_eq!(mode(t.path(), "real").code, 3, "and so is its repeat");
}

fn identity_key_mode_pairwise_exits_1_when_the_store_holds_no_key_and_changes_nothing() {
    let t = seeded();
    std::fs::remove_file(t.path().join("identity.key")).unwrap();
    std::fs::remove_file(t.path().join("store/identity.key-id")).unwrap();
    assert_eq!(mode(t.path(), "real").code, 0, "control: switching to real needs no key");
    let o = mode(t.path(), "pairwise");
    assert_eq!(o.code, 1, "{}", o.dump());
    assert!(o.stderr.contains("identity-key create"), "the refusal says to create a key first: {}", o.dump());
    assert_eq!(mode_file(t.path()), "real", "a refusal leaves the mode");
    assert!(!t.path().join("identity.key").exists(), "and creates no key");
}

fn identity_key_mode_exits_6_while_a_server_holds_the_data_directory() {
    let t = seeded();
    {
        let host = bound_port::BoundHost::start("127.0.0.1:0", &[("RESTACT_DATA_DIR", t.path().to_str().unwrap())]);
        let o = mode(t.path(), "real");
        assert_eq!(o.code, 6, "{}", o.dump());
        assert!(o.stderr.contains("in use"), "the busy line is the lock's: {}", o.dump());
        assert_eq!(mode_file(t.path()), "pairwise", "a busy refusal changes nothing");
        drop(host);
    }
    assert_eq!(mode(t.path(), "real").code, 0, "control: with the server gone the switch works, so the 6 was the lock");
}

fn identity_key_mode_exits_2_with_no_store_and_on_a_bad_or_missing_mode() {
    let t = seeded();
    assert_eq!(mode(t.path(), "real").code, 0, "control: a valid call on a filesystem store works");
    let none = run(&["identity-key", "mode", "real"], None);
    assert_eq!(none.code, 2, "{}", none.dump());
    assert!(
        none.stderr.contains("RESTACT_DATA_DIR") || none.stderr.contains("in-memory"),
        "names the cause: {}",
        none.dump()
    );
    for args in [
        &["identity-key", "mode", "sideways"][..],
        &["identity-key", "mode"][..],
        &["identity-key", "mode", "real", "extra"][..],
    ] {
        let o = run(args, Some(t.path()));
        assert_eq!(o.code, 2, "{args:?}: {}", o.dump());
    }
    assert_eq!(mode_file(t.path()), "real", "a usage error changes nothing");
}

fn identity_key_mode_repairs_a_malformed_record_that_refuses_boot_and_leaves_an_unreadable_one() {
    let t = seeded();
    let file = t.path().join("store/identity.mode");
    std::fs::write(&file, b"sideways").unwrap();
    let refused = try_boot(t.path(), false).expect_err("a malformed record refuses boot");
    assert!(refused.contains("identity-key mode"), "the refusal names the repair: {refused}");

    let o = mode(t.path(), "pairwise");
    assert_eq!(o.code, 0, "a record that fails to parse is overwritten: {}", o.dump());
    assert_eq!(mode_file(t.path()), "pairwise");
    try_boot(t.path(), false).expect("after the repair, the boot runs");

    // A record that cannot be read at all (here a directory) is not overwritten: the command exits 1.
    std::fs::remove_file(&file).unwrap();
    std::fs::create_dir(&file).unwrap();
    let o = mode(t.path(), "real");
    assert_eq!(o.code, 1, "{}", o.dump());
    assert!(file.is_dir(), "an unreadable record is left as found");
}

fn identity_key_mode_success_line_names_the_setting_to_run_under() {
    let t = seeded();
    let o = mode(t.path(), "real");
    assert_eq!(o.code, 0, "{}", o.dump());
    assert!(o.stderr.contains("RESTACT_IDENTITY_DISCLOSE_REAL=1"), "real: {}", o.dump());
    let o = mode(t.path(), "pairwise");
    assert_eq!(o.code, 0, "{}", o.dump());
    assert!(
        o.stderr.contains("RESTACT_IDENTITY_DISCLOSE_REAL") && o.stderr.contains("unset"),
        "pairwise: {}",
        o.dump()
    );
}

/// The commands install no server logging, yet the line naming the record must reach the operator.
fn identity_key_names_a_record_with_an_unknown_kind_on_stderr_outside_the_error() {
    const ROUTE: &str = "zzkindcli:go";
    const VALUE: &str = "zzactoin";
    let refused = |kind: &str, sha: &str| {
        let t = private_tempdir::private_tempdir();
        assert_eq!(create(t.path()).code, 0, "control: the store is made");
        let manifest = format!(
            r#"[{{"route":"{ROUTE}","kind":"{kind}","sha256":{sha},"fuel":1,"memory_bytes":1,"wall_clock_ms":1}}]"#
        );
        std::fs::write(t.path().join("store/deployments.json"), manifest).expect("seed deployments.json");
        run(&["identity-key", "create", "--replace"], Some(t.path()))
    };
    let other = refused("action", "5");
    assert_eq!(other.code, 1, "control: {}", other.dump());
    let o = refused(VALUE, "\"z\"");
    assert_eq!((o.code, &o.stdout), (other.code, &other.stdout), "{}", o.dump());
    let naming: Vec<&str> = o.stderr.lines().filter(|l| l.contains(ROUTE) || l.contains(VALUE)).collect();
    assert_eq!(naming.len(), 1, "one line names the record: {}", o.dump());
    assert!(naming[0].contains(&format!("route '{ROUTE}', field kind, value '{VALUE}'")), "{}", o.dump());
    let error: Vec<&str> = o.stderr.lines().filter(|l| l.contains("cannot open the store")).collect();
    assert_eq!(error.len(), 1, "{}", o.dump());
    assert_ne!(error[0], naming[0], "the error itself holds the record: {}", o.dump());
    assert!(error[0].contains("restact.guest.wasm"), "the error names the log target: {}", o.dump());
}

#[test]
fn identity_key_cli_unknown_verb_kind() {
    batch!(identity_key_names_a_record_with_an_unknown_kind_on_stderr_outside_the_error,);
}

#[test]
fn identity_key_cli_batch_01() {
    batch!(
        identity_key_create_exits_0_and_creates_a_0600_key_and_its_id_without_printing_the_key,
        identity_key_create_exits_3_when_a_key_is_present_and_changes_nothing,
        identity_key_create_exits_1_when_an_id_is_recorded_but_the_key_is_gone_and_creates_nothing,
        identity_key_create_replace_exits_0_and_changes_the_key_and_its_id,
    );
}

#[test]
fn identity_key_cli_batch_02() {
    batch!(
        identity_key_create_replace_also_recovers_a_lost_key,
        identity_key_create_exits_6_while_a_server_holds_the_data_directory,
        identity_key_create_exits_2_with_no_store_and_on_a_bad_flag,
        identity_key_create_exits_1_when_the_lock_cannot_be_taken_and_creates_nothing,
    );
}

#[test]
fn identity_key_cli_batch_03() {
    batch!(
        identity_key_mode_real_switches_a_pairwise_store_and_a_disclosing_boot_then_runs,
        identity_key_mode_pairwise_switches_a_disclosing_store_back_and_a_pairwise_boot_then_runs,
        identity_key_mode_exits_3_when_the_store_is_already_that_mode_and_changes_nothing,
        identity_key_mode_pairwise_exits_1_when_the_store_holds_no_key_and_changes_nothing,
    );
}

#[test]
fn identity_key_cli_batch_04() {
    batch!(
        identity_key_mode_exits_6_while_a_server_holds_the_data_directory,
        identity_key_mode_exits_2_with_no_store_and_on_a_bad_or_missing_mode,
        identity_key_mode_repairs_a_malformed_record_that_refuses_boot_and_leaves_an_unreadable_one,
        identity_key_mode_success_line_names_the_setting_to_run_under,
    );
}
