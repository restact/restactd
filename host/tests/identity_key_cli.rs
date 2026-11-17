//! ADR-0173 D3: `restactd identity-key create [--replace]`. Black-box: the real binary against a filesystem
//! data directory. Exit codes: 0 created or replaced, 3 a key is already present, 1 a key id is recorded but
//! the key is gone, 6 a server holds the data directory, 2 usage or no store.
//!
//! Every refusal first runs a passing control, so a refusal is of the input and not of an unknown subcommand
//! (which also exits 2). Run: `cargo test -p restactd --test identity_key_cli`.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic, dead_code)]

#[path = "common/private_tempdir.rs"]
mod private_tempdir;
#[path = "support/bound_port.rs"]
mod bound_port;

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
    std::fs::read(dir.join("store/identity.key")).expect("identity.key exists")
}

fn id_of(dir: &Path) -> Vec<u8> {
    std::fs::read(dir.join("store/identity.key-id")).expect("identity.key-id exists")
}

fn assert_no_key(out: &Out, key: &[u8]) {
    let hex: String = key.iter().map(|b| format!("{b:02x}")).collect();
    for enc in [hex, STANDARD.encode(key), URL_SAFE_NO_PAD.encode(key)] {
        assert!(!out.stdout.contains(&enc) && !out.stderr.contains(&enc), "the command must never print the key: {}", out.dump());
    }
}

#[test]
fn identity_key_create_exits_0_and_creates_a_0600_key_and_its_id_without_printing_the_key() {
    let t = private_tempdir::private_tempdir();
    let o = create(t.path());
    assert_eq!(o.code, 0, "{}", o.dump());
    let key = key_of(t.path());
    assert_eq!(key.len(), 32);
    assert_eq!(std::fs::metadata(t.path().join("store/identity.key")).unwrap().mode() & 0o777, 0o600);
    assert!(!id_of(t.path()).is_empty(), "the key id is recorded beside it");
    assert_no_key(&o, &key);
}

#[test]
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

#[test]
fn identity_key_create_exits_1_when_an_id_is_recorded_but_the_key_is_gone_and_creates_nothing() {
    let t = private_tempdir::private_tempdir();
    assert_eq!(create(t.path()).code, 0, "control: the first run creates");
    let id = id_of(t.path());
    std::fs::remove_file(t.path().join("store/identity.key")).unwrap();
    let o = create(t.path());
    assert_eq!(o.code, 1, "{}", o.dump());
    assert!(o.stderr.contains("--replace"), "the refusal names the way out: {}", o.dump());
    assert!(!t.path().join("store/identity.key").exists(), "a refusal creates no key");
    assert_eq!(id_of(t.path()), id, "and leaves the id");
}

#[test]
fn identity_key_create_replace_exits_0_and_changes_the_key_and_its_id() {
    let t = private_tempdir::private_tempdir();
    assert_eq!(create(t.path()).code, 0, "control: the first run creates");
    let (key, id) = (key_of(t.path()), id_of(t.path()));
    let o = run(&["identity-key", "create", "--replace"], Some(t.path()));
    assert_eq!(o.code, 0, "{}", o.dump());
    assert_ne!(key_of(t.path()), key, "the key changed");
    assert_ne!(id_of(t.path()), id, "the id changed");
    assert_eq!(std::fs::metadata(t.path().join("store/identity.key")).unwrap().mode() & 0o777, 0o600);
    assert!(o.stderr.to_lowercase().contains("identifier"), "it says every identifier changes: {}", o.dump());
    assert_no_key(&o, &key_of(t.path()));
}

#[test]
fn identity_key_create_replace_also_recovers_a_lost_key() {
    let t = private_tempdir::private_tempdir();
    assert_eq!(create(t.path()).code, 0, "control: the first run creates");
    std::fs::remove_file(t.path().join("store/identity.key")).unwrap();
    assert_eq!(create(t.path()).code, 1, "control: without --replace it refuses");
    let o = run(&["identity-key", "create", "--replace"], Some(t.path()));
    assert_eq!(o.code, 0, "{}", o.dump());
    assert!(o.stderr.contains("replaced"), "a lost key that is made anew is a replacement: {}", o.dump());
    assert_eq!(key_of(t.path()).len(), 32);
}

#[test]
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

#[test]
fn identity_key_create_exits_2_with_no_store_and_on_a_bad_flag() {
    let t = private_tempdir::private_tempdir();
    assert_eq!(create(t.path()).code, 0, "control: a filesystem store works");
    let none = run(&["identity-key", "create"], None);
    assert_eq!(none.code, 2, "{}", none.dump());
    assert!(none.stderr.contains("RESTACT_DATA_DIR") || none.stderr.contains("in-memory"), "names the cause: {}", none.dump());
    let bad = run(&["identity-key", "create", "--bogus"], Some(t.path()));
    assert_eq!(bad.code, 2, "{}", bad.dump());
}

#[test]
fn identity_key_create_exits_1_when_the_lock_cannot_be_taken_and_creates_nothing() {
    let t = private_tempdir::private_tempdir();
    assert_eq!(create(t.path()).code, 0, "control: a normal directory works");
    std::fs::remove_file(t.path().join("store/identity.key")).unwrap();
    std::fs::remove_file(t.path().join("store/identity.key-id")).unwrap();
    std::fs::remove_dir_all(t.path().join("locks")).unwrap();
    std::fs::write(t.path().join("locks"), b"not a directory").unwrap();
    let o = create(t.path());
    assert_eq!(o.code, 1, "{}", o.dump());
    assert!(!t.path().join("store/identity.key").exists(), "a refusal creates no key");
}
