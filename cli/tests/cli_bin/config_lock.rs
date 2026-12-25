//! The files beside `config.toml` change under one lock, and a context whose URL changes keeps no
//! earlier credential.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use crate::grant_support::*;
use restact::config::{load_credentials, origin_of, ConfigFile};
use restact::grant::{FileStore, GrantSession};
use std::collections::BTreeMap;
use std::fs::File;
use std::io::{Read as _, Write as _};
use std::os::unix::fs::{symlink, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
#[cfg(target_os = "linux")]
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const OLD: &str = "http://127.0.0.1:1";
const NEW: &str = "http://127.0.0.1:2";
const GIVEN: &str = "test-bearer-597";
const DEADLINE: Duration = Duration::from_secs(45);

/// A started command, killed if a failing test leaves it running.
pub(crate) struct Running {
    child: Child,
    status: Option<i32>,
}

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// `program` with the environment of one test directory and every stream piped.
fn command(program: &str, d: &Dir, config: &Path) -> Command {
    let mut c = Command::new(program);
    c.env_clear()
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env("HOME", &d.0)
        .env("RESTACT_CONFIG", config)
        .env("RESTACT_TEST_GRANT_STORE", "file")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    c
}

pub(crate) fn start(d: &Dir, config: &Path, stdin: &str, args: &[&str]) -> Running {
    let mut child = command(env!("CARGO_BIN_EXE_restact"), d, config).args(args).spawn().unwrap();
    // A command that reads nothing may exit before the write.
    let _ = child.stdin.take().unwrap().write_all(stdin.as_bytes());
    Running { child, status: None }
}

/// Never shows a credential, so it is safe in an assertion message.
fn redact(s: &str) -> String {
    [GIVEN, USER_TOKEN, SECRET0].iter().fold(s.to_string(), |s, v| s.replace(v, "[redacted]"))
}

impl Running {
    fn exited(&mut self) -> bool {
        if self.status.is_none() {
            self.status = self.child.try_wait().unwrap().map(|s| s.code().unwrap_or(-1));
        }
        self.status.is_some()
    }

    /// The exit code and everything the command printed, unredacted.
    pub(crate) fn finish(&mut self) -> (i32, String) {
        until("the command to finish", || self.exited());
        let mut said = String::new();
        self.child.stdout.take().unwrap().read_to_string(&mut said).unwrap();
        self.child.stderr.take().unwrap().read_to_string(&mut said).unwrap();
        (self.status.unwrap(), said)
    }

    fn succeeds(&mut self) -> String {
        let (code, said) = self.finish();
        assert_eq!(code, 0, "{}", redact(&said));
        said
    }

    /// Whether the command has `file` open. Without `/proc`, a pause stands in.
    fn has_open(&self, file: &Path) -> bool {
        let Ok(fds) = std::fs::read_dir(format!("/proc/{}/fd", self.child.id())) else {
            if cfg!(target_os = "linux") {
                return false;
            }
            std::thread::sleep(Duration::from_secs(1));
            return true;
        };
        let Ok(want) = std::fs::canonicalize(file) else {
            return false;
        };
        fds.filter_map(Result::ok).any(|e| std::fs::read_link(e.path()).is_ok_and(|p| p == want))
    }

    /// Returns once the command is waiting for the lock `file`, and fails if it finishes instead.
    pub(crate) fn waits_for(&mut self, file: &Path) {
        until("the command to reach the lock", || {
            assert!(!self.exited(), "the command finished while {} was held", name_of(file));
            self.has_open(file)
        });
    }
}

fn name_of(p: &Path) -> String {
    p.file_name().unwrap().to_string_lossy().into_owned()
}

fn until(what: &str, mut done: impl FnMut() -> bool) {
    let end = Instant::now() + DEADLINE;
    while !done() {
        assert!(Instant::now() < end, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// The lock on `path`, held until the returned file is dropped.
pub(crate) fn hold(path: &Path) -> File {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let f = File::options().read(true).write(true).create(true).truncate(false).open(path).unwrap();
    f.lock().unwrap();
    f
}

fn is_free(path: &Path) -> bool {
    !path.exists() || File::options().read(true).write(true).open(path).unwrap().try_lock().is_ok()
}

fn config_lock(d: &Dir) -> PathBuf {
    d.0.join("config.lock")
}

/// Every file under `dir` except the lock files, with its bytes.
fn files(dir: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    let mut found = BTreeMap::new();
    for e in std::fs::read_dir(dir).unwrap() {
        let p = e.unwrap().path();
        if p.is_dir() {
            found.extend(files(&p));
        } else if p.extension().is_none_or(|x| x != "lock") {
            let bytes = std::fs::read(&p).unwrap();
            found.insert(p, bytes);
        }
    }
    found
}

/// The names of the files that differ, so that no contents reach a message.
fn changed(before: &BTreeMap<PathBuf, Vec<u8>>, after: &BTreeMap<PathBuf, Vec<u8>>) -> Vec<String> {
    let names: std::collections::BTreeSet<&PathBuf> = before.keys().chain(after.keys()).collect();
    names.into_iter().filter(|p| before.get(*p) != after.get(*p)).map(|p| name_of(p)).collect()
}

fn private(path: &Path, text: &str) {
    std::fs::write(path, text).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).unwrap();
}

fn entry(name: &str, url: &str) -> String {
    format!("[contexts.{name}]\nurl = \"{url}\"\n")
}

fn credential(name: &str, value: &str) -> String {
    format!("[contexts.{name}]\ntoken = \"{value}\"\n")
}

fn append(path: &Path, text: &str) {
    let old = std::fs::read_to_string(path).unwrap_or_default();
    private(path, &format!("{old}{text}"));
}

fn config(path: &Path) -> ConfigFile {
    ConfigFile::parse(&std::fs::read_to_string(path).unwrap()).unwrap()
}

fn has_credential(d: &Dir, name: &str) -> bool {
    load_credentials(&d.0.join("credentials.toml")).unwrap().token(name).is_some()
}

fn credential_is(d: &Dir, name: &str, value: &str) -> bool {
    load_credentials(&d.0.join("credentials.toml")).unwrap().token(name) == Some(value)
}

/// Contexts `x` and `y` on `OLD`, `x` with a stored token.
fn two_contexts(tag: &str) -> Dir {
    let d = Dir::new(tag);
    private(&d.config(), &format!("{}{}", entry("x", OLD), entry("y", OLD)));
    private(&d.0.join("credentials.toml"), &credential("x", USER_TOKEN));
    d
}

/// Context `x` on `OLD` holding both a stored token and a grant record.
fn both_credentials(tag: &str) -> Dir {
    let d = two_contexts(tag);
    write_grant_file(&d, "x", &record_toml_for(OLD, SECRET0, GRANT_ID));
    d
}

// ---- the config lock ------------------------------------------------------------------------------

/// Runs `args` against a held config lock and changes both files while the command waits.
fn changes_made_during_the_wait_are_kept(d: &Dir, stdin: &str, args: &[&str]) {
    let held = hold(&config_lock(d));
    let mut cmd = start(d, &d.config(), stdin, args);
    cmd.waits_for(&config_lock(d));
    append(&d.config(), &entry("late", OLD));
    append(&d.0.join("credentials.toml"), &credential("late", GIVEN));
    drop(held);
    cmd.succeeds();
    assert!(config(&d.config()).contexts.contains_key("late"), "a context added during the wait was lost");
    assert!(credential_is(d, "late", GIVEN), "a credential stored during the wait was lost");
}

#[test]
fn context_use_keeps_a_change_made_while_it_waited_for_the_config_lock() {
    let d = two_contexts("lock-use");
    changes_made_during_the_wait_are_kept(&d, "", &["context", "use", "y"]);
    assert_eq!(config(&d.config()).current_context.as_deref(), Some("y"));
}

#[test]
fn context_add_keeps_a_change_made_while_it_waited_for_the_config_lock() {
    let d = two_contexts("lock-add");
    let args = ["context", "add", "z", "--url", NEW, "--token-stdin"];
    changes_made_during_the_wait_are_kept(&d, &format!("{GIVEN}\n"), &args);
    assert!(config(&d.config()).contexts.contains_key("z") && credential_is(&d, "z", GIVEN));
}

#[test]
fn context_rm_keeps_a_change_made_while_it_waited_for_the_config_lock() {
    let d = two_contexts("lock-rm");
    changes_made_during_the_wait_are_kept(&d, "", &["context", "rm", "x"]);
    assert!(!config(&d.config()).contexts.contains_key("x") && !has_credential(&d, "x"));
}

#[test]
fn the_config_lock_is_taken_before_a_grant_lock() {
    let d = both_credentials("lock-order");
    let grant_lock = d.grants().join("x.lock");
    let held = hold(&config_lock(&d));
    let mut cmd = start(&d, &d.config(), "", &["context", "rm", "x"]);
    cmd.waits_for(&config_lock(&d));
    assert!(is_free(&grant_lock), "a grant lock is held while waiting for the config lock");
    assert!(d.grant_file("x").exists(), "the grant record went before the config lock was taken");
    drop(held);
    cmd.succeeds();
    assert!(!d.grant_file("x").exists());
}

#[test]
fn concurrent_context_changes_both_persist() {
    let d = both_credentials("lock-both");
    let grant_lock = d.grants().join("x.lock");
    let held = hold(&grant_lock);
    let mut first = start(&d, &d.config(), "", &["context", "rm", "x"]);
    first.waits_for(&grant_lock);
    let args = ["context", "add", "y", "--url", NEW, "--token-stdin"];
    let mut second = start(&d, &d.config(), &format!("{GIVEN}\n"), &args);
    until("the second command to finish or wait", || second.exited() || second.has_open(&config_lock(&d)));
    assert!(!first.exited(), "the first command did not overlap the second");
    drop(held);
    first.succeeds();
    second.succeeds();
    let cfg = config(&d.config());
    assert!(!cfg.contexts.contains_key("x"), "the removal was lost");
    assert_eq!(origin_of(&cfg.contexts["y"].url), origin_of(NEW), "the new URL was lost");
    assert!(credential_is(&d, "y", GIVEN) && !has_credential(&d, "x"));
}

// ---- a lock that never frees ----------------------------------------------------------------------

#[test]
fn a_config_lock_that_stays_held_is_a_usage_error_that_changes_nothing() {
    let d = both_credentials("lock-stuck");
    let before = files(&d.0);
    let _held = hold(&config_lock(&d));
    let given = format!("{GIVEN}\n");
    let mut all = [
        start(&d, &d.config(), "", &["context", "use", "y"]),
        start(&d, &d.config(), &given, &["context", "add", "x", "--url", NEW, "--token-stdin"]),
        start(&d, &d.config(), "", &["context", "rm", "x"]),
    ];
    for cmd in &mut all {
        let (code, said) = cmd.finish();
        assert_eq!(code, 2, "{}", redact(&said));
        assert!(said.contains("config.lock"), "{}", redact(&said));
    }
    assert_eq!(changed(&before, &files(&d.0)), Vec::<String>::new());
}

#[test]
fn a_read_only_config_directory_without_a_lock_file_refuses_every_change() {
    let d = both_credentials("read-only-dir");
    if is_root(&d) {
        eprintln!("skipped: root ignores directory permissions");
        return;
    }
    let before = files(&d.0);
    let _ro = ReadOnly::new(&d.0);
    for args in [&["context", "use", "y"][..], &["context", "add", "z", "--url", NEW], &["context", "rm", "x"]] {
        let (code, said) = start(&d, &d.config(), "", args).finish();
        assert_eq!(code, 2, "{args:?}: {}", redact(&said));
        assert!(said.contains("config.lock"), "{args:?}: {}", redact(&said));
        assert_eq!(changed(&before, &files(&d.0)), Vec::<String>::new(), "{args:?}");
        assert!(!config_lock(&d).exists(), "{args:?}");
    }
}

fn a_held_grant_lock_stops_without_a_change(tag: &str, args: &[&str]) {
    let d = both_credentials(tag);
    let before = files(&d.0);
    let _held = hold(&d.grants().join("x.lock"));
    let (code, said) = start(&d, &d.config(), "", args).finish();
    assert_eq!(code, 2, "{}", redact(&said));
    assert!(said.contains("x.lock"), "{}", redact(&said));
    assert_eq!(changed(&before, &files(&d.0)), Vec::<String>::new());
}

#[test]
fn a_grant_lock_that_stays_held_stops_context_rm_without_a_change() {
    a_held_grant_lock_stops_without_a_change("grant-stuck-rm", &["context", "rm", "x"]);
}

#[test]
fn a_grant_lock_that_stays_held_stops_a_change_of_origin_without_a_change() {
    a_held_grant_lock_stops_without_a_change("grant-stuck-add", &["context", "add", "x", "--url", NEW]);
}

// ---- a changed origin -----------------------------------------------------------------------------

fn add(d: &Dir, url: &str, given: Option<&str>) -> String {
    let mut args = vec!["context", "add", "x", "--url", url];
    if given.is_some() {
        args.push("--token-stdin");
    }
    start(d, &d.config(), &given.map(|v| format!("{v}\n")).unwrap_or_default(), &args).succeeds()
}

#[test]
fn a_context_whose_origin_changes_keeps_no_earlier_credential() {
    let d = both_credentials("origin-changed");
    let said = add(&d, NEW, None);
    assert!(!has_credential(&d, "x"), "the stored token was kept");
    assert!(!d.grant_file("x").exists(), "the grant record was kept");
    assert!(said.contains("stays live on the host"), "{}", redact(&said));
}

#[test]
fn a_context_whose_origin_changes_with_a_new_token_holds_only_that_token() {
    let d = both_credentials("origin-token");
    let said = add(&d, NEW, Some(GIVEN));
    assert!(said.contains("removed the token stored for context x"), "{}", redact(&said));
    assert!(credential_is(&d, "x", GIVEN), "the new token is not stored");
    assert!(!d.grant_file("x").exists(), "the grant record was kept");
    assert!(said.contains("stays live on the host"), "{}", redact(&said));
}

#[test]
fn a_context_whose_origin_stays_keeps_its_credentials() {
    let d = both_credentials("origin-same");
    add(&d, &format!("{OLD}/api"), None);
    assert!(credential_is(&d, "x", USER_TOKEN), "the stored token changed");
    assert!(d.grant_file("x").exists(), "the grant record was removed");
    add(&d, OLD, Some(GIVEN));
    assert!(credential_is(&d, "x", GIVEN), "the token was not replaced");
    assert!(d.grant_file("x").exists(), "the grant record was removed");
}

#[test]
fn a_grant_record_is_removed_only_under_its_grant_lock() {
    let d = both_credentials("origin-grant-lock");
    let grant_lock = d.grants().join("x.lock");
    let held = hold(&grant_lock);
    let mut cmd = start(&d, &d.config(), "", &["context", "add", "x", "--url", NEW]);
    cmd.waits_for(&grant_lock);
    assert!(d.grant_file("x").exists(), "the record went while its lock was held");
    assert_eq!(temp_files(&d), Vec::<String>::new(), "the config was staged before the wait");
    drop(held);
    cmd.succeeds();
    assert!(!d.grant_file("x").exists());
}

fn temp_files(d: &Dir) -> Vec<String> {
    files(&d.0).keys().map(|p| name_of(p)).filter(|n| n.ends_with(".tmp")).collect()
}

#[test]
fn context_rm_stages_the_config_only_under_the_grant_lock() {
    let d = both_credentials("rm-stage");
    let grant_lock = d.grants().join("x.lock");
    let held = hold(&grant_lock);
    let mut cmd = start(&d, &d.config(), "", &["context", "rm", "x"]);
    cmd.waits_for(&grant_lock);
    assert_eq!(temp_files(&d), Vec::<String>::new(), "the config was staged before the wait");
    drop(held);
    cmd.succeeds();
}

#[test]
fn a_record_that_cannot_be_removed_after_the_token_says_the_token_is_gone() {
    let d = both_credentials("rm-late-record");
    if is_root(&d) {
        eprintln!("skipped: root ignores directory permissions");
        return;
    }
    drop(hold(&d.grants().join("x.lock")));
    let _ro = ReadOnly::new(&d.grants());
    let (code, said) = start(&d, &d.config(), "", &["context", "rm", "x"]).finish();
    assert_eq!(code, 2, "{}", redact(&said));
    assert!(!has_credential(&d, "x"));
    assert!(d.grant_file("x").exists());
    assert!(said.contains("token stored for context x was already removed"), "{}", redact(&said));
}

#[test]
fn a_new_context_does_not_pick_up_a_leftover_credential() {
    let d = Dir::new("leftover");
    private(&d.config(), &entry("y", OLD));
    private(&d.0.join("credentials.toml"), &credential("x", USER_TOKEN));
    write_grant_file(&d, "x", &record_toml_for(OLD, SECRET0, GRANT_ID));
    add(&d, NEW, None);
    assert!(!has_credential(&d, "x"), "a leftover token was picked up");
    assert!(!d.grant_file("x").exists(), "a leftover grant record was picked up");
}

/// Makes a directory read-only until dropped.
struct ReadOnly(PathBuf);

impl ReadOnly {
    fn new(p: &Path) -> ReadOnly {
        std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o500)).unwrap();
        ReadOnly(p.to_path_buf())
    }
}

impl Drop for ReadOnly {
    fn drop(&mut self) {
        let _ = std::fs::set_permissions(&self.0, std::fs::Permissions::from_mode(0o700));
    }
}

/// `cfg/config.toml` links to `dot/real.toml`, and the lock and grants directory already exist.
fn linked(tag: &str) -> (Dir, PathBuf, PathBuf) {
    let d = Dir::new(tag);
    let (cfg, dot) = (d.0.join("cfg"), d.0.join("dot"));
    std::fs::create_dir_all(cfg.join("grants")).unwrap();
    std::fs::create_dir_all(&dot).unwrap();
    private(&dot.join("real.toml"), &entry("x", OLD));
    private(&cfg.join("config.lock"), "");
    symlink(dot.join("real.toml"), cfg.join("config.toml")).unwrap();
    (d, cfg, dot)
}

fn is_root(d: &Dir) -> bool {
    std::fs::metadata(&d.0).unwrap().uid() == 0
}

#[test]
fn a_token_that_cannot_be_stored_leaves_the_new_url_with_no_token_and_says_so() {
    let (d, cfg, dot) = linked("late-failure");
    if is_root(&d) {
        eprintln!("skipped: root ignores directory permissions");
        return;
    }
    let link = cfg.join("config.toml");
    // The linked config can still be saved; nothing can be created beside the link.
    let _ro = ReadOnly::new(&cfg);
    let args = ["context", "add", "x", "--url", NEW, "--token-stdin"];
    let (code, said) = start(&d, &link, &format!("{GIVEN}\n"), &args).finish();
    assert_ne!(code, 0, "{}", redact(&said));
    assert!(!said.contains(GIVEN), "the message shows the token");
    assert_eq!(origin_of(&config(&dot.join("real.toml")).contexts["x"].url), origin_of(NEW), "{said}");
    assert!(!cfg.join("credentials.toml").exists(), "a token was stored");
    assert!(said.contains("no token") && said.contains("--token-stdin"), "{said}");
}

#[test]
fn a_refused_config_save_leaves_every_credential_as_it_was() {
    let (d, cfg, dot) = linked("refused-save");
    if is_root(&d) {
        eprintln!("skipped: root ignores directory permissions");
        return;
    }
    let link = cfg.join("config.toml");
    private(&cfg.join("credentials.toml"), &credential("x", USER_TOKEN));
    private(&cfg.join("grants").join("x.toml"), &record_toml_for(OLD, SECRET0, GRANT_ID));
    let before = files(&d.0);
    let _ro = ReadOnly::new(&dot);
    for extra in [&[][..], &["--token-stdin"][..]] {
        let args = [&["context", "add", "x", "--url", NEW][..], extra].concat();
        let (code, said) = start(&d, &link, &format!("{GIVEN}\n"), &args).finish();
        assert_ne!(code, 0, "{}", redact(&said));
        assert_eq!(changed(&before, &files(&d.0)), Vec::<String>::new(), "{extra:?}");
    }
}

#[test]
fn a_config_directory_that_takes_no_new_file_costs_no_credential() {
    let d = Dir::new("no-new-file");
    private(&d.config(), &entry("x", OLD));
    private(&config_lock(&d), "");
    write_grant_file(&d, "x", &record_toml_for(OLD, SECRET0, GRANT_ID));
    if is_root(&d) {
        eprintln!("skipped: root ignores directory permissions");
        return;
    }
    let before = files(&d.0);
    // `grants/` stays writable, so only a refused config save keeps the record.
    let _ro = ReadOnly::new(&d.0);
    for args in [&["context", "add", "x", "--url", NEW][..], &["context", "rm", "x"]] {
        let (code, said) = start(&d, &d.config(), "", args).finish();
        assert_ne!(code, 0, "{args:?}: {}", redact(&said));
        assert_eq!(changed(&before, &files(&d.0)), Vec::<String>::new(), "{args:?}");
    }
}

#[test]
fn a_grant_record_stays_while_the_stored_token_cannot_be_removed() {
    let (d, cfg, _dot) = linked("token-first");
    if is_root(&d) {
        eprintln!("skipped: root ignores directory permissions");
        return;
    }
    let link = cfg.join("config.toml");
    private(&cfg.join("credentials.toml"), &credential("x", USER_TOKEN));
    private(&cfg.join("grants").join("x.toml"), &record_toml_for(OLD, SECRET0, GRANT_ID));
    let before = files(&d.0);
    let _ro = ReadOnly::new(&cfg);
    for args in [&["context", "add", "x", "--url", NEW][..], &["context", "rm", "x"]] {
        let (code, said) = start(&d, &link, "", args).finish();
        assert_ne!(code, 0, "{args:?}: {}", redact(&said));
        assert_eq!(changed(&before, &files(&d.0)), Vec::<String>::new(), "{args:?}");
    }
}

// ---- grant commands -------------------------------------------------------------------------------

/// The user's own context `main` with a stored token, against `url`.
fn user(d: &Dir, url: &str) {
    private(&d.config(), &entry("main", url));
    private(&d.0.join("credentials.toml"), &credential("main", USER_TOKEN));
}

#[tokio::test(flavor = "multi_thread")]
async fn grant_create_saves_its_context_under_the_config_lock() {
    let h = grant_host(900).await;
    let d = Dir::new("lock-create");
    user(&d, &h.url());
    append(&d.config(), &entry("agent", &h.url()));
    append(&d.0.join("credentials.toml"), &credential("agent", GIVEN));
    let held = hold(&config_lock(&d));
    let args = ["--context", "main", "grant", "create", "agent", "--force"];
    let mut cmd = start(&d, &d.config(), "", &args);
    cmd.waits_for(&config_lock(&d));
    assert!(is_free(&d.grants().join("agent.lock")), "a grant lock is held while waiting for the config lock");
    append(&d.config(), &entry("late", OLD));
    append(&d.0.join("credentials.toml"), &credential("late", GIVEN));
    drop(held);
    cmd.succeeds();
    let cfg = config(&d.config());
    assert!(cfg.contexts.contains_key("late"), "a context added during the wait was lost");
    assert!(cfg.contexts.contains_key("agent") && d.grant_file("agent").exists());
    assert!(credential_is(&d, "late", GIVEN), "a credential stored during the wait was lost");
    assert!(!has_credential(&d, "agent"), "the replaced context's token was kept");
}

/// `main` plus a grant context `agent`.
fn user_and_agent(d: &Dir, h: &GrantHost) {
    user(d, &h.url());
    append(&d.config(), &entry("agent", &h.url()));
    write_grant_file(d, "agent", &record_toml_for(&h.url(), SECRET0, &h.id()));
}

const GRANT_RM: [&str; 6] = ["--context", "main", "grant", "rm", "--yes", "agent"];

#[tokio::test(flavor = "multi_thread")]
async fn grant_create_does_not_replace_a_context_added_while_it_waited() {
    let h = grant_host(900).await;
    let d = Dir::new("create-taken");
    user(&d, &h.url());
    let held = hold(&config_lock(&d));
    let args = ["--context", "main", "grant", "create", "agent"];
    let mut cmd = start(&d, &d.config(), "", &args);
    cmd.waits_for(&config_lock(&d));
    append(&d.config(), &entry("agent", OLD));
    append(&d.0.join("credentials.toml"), &credential("agent", GIVEN));
    drop(held);
    let (code, said) = cmd.finish();
    assert_eq!(code, 2, "{}", redact(&said));
    assert_eq!(config(&d.config()).contexts["agent"].url, OLD, "the added context was replaced");
    assert!(credential_is(&d, "agent", GIVEN) && !d.grant_file("agent").exists());
    assert!(h.with(|s| s.revoked), "the unused grant was not revoked");
}

#[tokio::test(flavor = "multi_thread")]
async fn grant_rm_changes_the_config_under_the_config_lock() {
    let h = grant_host(900).await;
    let d = Dir::new("lock-grant-rm");
    user_and_agent(&d, &h);
    let held = hold(&config_lock(&d));
    let mut cmd = start(&d, &d.config(), "", &GRANT_RM);
    cmd.waits_for(&config_lock(&d));
    append(&d.config(), &entry("late", OLD));
    drop(held);
    cmd.succeeds();
    let cfg = config(&d.config());
    assert!(cfg.contexts.contains_key("late"), "a context added during the wait was lost");
    assert!(!cfg.contexts.contains_key("agent"));
}

#[tokio::test(flavor = "multi_thread")]
async fn grant_rm_leaves_a_context_that_holds_a_grant_again() {
    let h = grant_host(900).await;
    let d = Dir::new("grant-rm-again");
    user_and_agent(&d, &h);
    let newer = record_toml_for(&h.url(), SECRET0, "g-test-2");
    let held = hold(&config_lock(&d));
    let mut cmd = start(&d, &d.config(), "", &GRANT_RM);
    cmd.waits_for(&config_lock(&d));
    assert!(d.grant_file("agent").exists(), "the record went before the config lock was taken");
    assert!(is_free(&d.grants().join("agent.lock")), "a grant lock is held while waiting for the config lock");
    write_grant_file(&d, "agent", &newer);
    drop(held);
    let said = cmd.succeeds();
    assert!(config(&d.config()).contexts.contains_key("agent"), "the context of the newer grant was removed");
    let kept = std::fs::read(d.grant_file("agent")).ok();
    assert!(kept.as_deref() == Some(newer.as_bytes()), "the newer record was removed or changed");
    assert!(!said.contains("removed context"), "{}", redact(&said));
}

#[tokio::test(flavor = "multi_thread")]
async fn grant_rm_removes_only_the_record_of_the_grant_it_revoked() {
    let h = grant_host(900).await;
    let d = Dir::new("grant-rm-newer");
    user_and_agent(&d, &h);
    let newer = record_toml_for(&h.url(), SECRET0, "g-test-2");
    let config_before = std::fs::read(d.config()).unwrap();
    let (replaced, replacement) = mpsc::channel();
    let (record, text) = (d.grant_file("agent"), newer.clone());
    h.with(|s| {
        s.delete_hook = Some(Box::new(move || {
            private(&record, &text);
            replaced.send(()).unwrap();
        }));
    });
    let said = start(&d, &d.config(), "", &GRANT_RM).succeeds();
    replacement.try_recv().expect("the record was not replaced during the revoke");
    assert_eq!(h.to("DELETE", &format!("/act/tokens/grants/{GRANT_ID}")).len(), 1);
    let kept = std::fs::read(d.grant_file("agent")).ok();
    assert!(kept.as_deref() == Some(newer.as_bytes()), "the newer record was removed or changed");
    assert!(std::fs::read(d.config()).unwrap() == config_before, "the context entry changed");
    assert!(said.contains(&format!("revoked grant {GRANT_ID}")), "{}", redact(&said));
    assert!(!said.contains("removed context"), "{}", redact(&said));
}

#[tokio::test(flavor = "multi_thread")]
async fn grant_rm_leaves_a_plain_context_that_has_taken_the_name() {
    let h = grant_host(900).await;
    let d = Dir::new("grant-rm-plain");
    user_and_agent(&d, &h);
    let (record, cfg, creds) = (d.grant_file("agent"), d.config(), d.0.join("credentials.toml"));
    let cfg_text = format!("{}{}", entry("main", &h.url()), entry("agent", OLD));
    let creds_text = format!("{}{}", credential("main", USER_TOKEN), credential("agent", GIVEN));
    let (replaced, replacement) = mpsc::channel();
    h.with(|s| {
        s.delete_hook = Some(Box::new(move || {
            std::fs::remove_file(&record).unwrap();
            private(&cfg, &cfg_text);
            private(&creds, &creds_text);
            replaced.send(()).unwrap();
        }));
    });
    let said = start(&d, &d.config(), "", &GRANT_RM).succeeds();
    replacement.try_recv().expect("the context was not replaced during the revoke");
    let kept = config(&d.config()).contexts.get("agent").map(|c| c.url.clone());
    assert_eq!(kept.as_deref(), Some(OLD), "the plain context was removed or changed");
    assert!(credential_is(&d, "agent", GIVEN), "the plain context lost its token");
    assert!(said.contains(&format!("revoked grant {GRANT_ID}")), "{}", redact(&said));
    assert!(!said.contains("removed context"), "{}", redact(&said));
}

#[tokio::test(flavor = "multi_thread")]
async fn grant_rm_removes_a_stored_token_with_the_grant_context() {
    let h = grant_host(900).await;
    let d = Dir::new("grant-rm-token");
    user_and_agent(&d, &h);
    append(&d.0.join("credentials.toml"), &credential("agent", GIVEN));
    start(&d, &d.config(), "", &GRANT_RM).succeeds();
    assert!(!has_credential(&d, "agent"), "the token of the removed context was kept");
    assert!(credential_is(&d, "main", USER_TOKEN), "another context's token changed");
    assert!(!d.grant_file("agent").exists() && !config(&d.config()).contexts.contains_key("agent"));
}

/// A second `grant rm`, against a host that no longer knows the grant, finishes the clean-up.
fn a_rerun_cleans_up(h: &GrantHost, d: &Dir) {
    h.with(|s| s.delete_status = 404);
    let said = start(d, &d.config(), "", &GRANT_RM).succeeds();
    assert!(said.contains("already gone"), "{}", redact(&said));
    assert!(!d.grant_file("agent").exists(), "the grant record is still there");
    assert!(!config(&d.config()).contexts.contains_key("agent"), "the context is still there");
}

#[tokio::test(flavor = "multi_thread")]
async fn grant_rm_keeps_the_local_copy_while_the_config_lock_stays_held() {
    let h = grant_host(900).await;
    let d = Dir::new("grant-rm-stuck-config");
    user_and_agent(&d, &h);
    let before = files(&d.0);
    let held = hold(&config_lock(&d));
    let (code, said) = start(&d, &d.config(), "", &GRANT_RM).finish();
    assert_ne!(code, 0, "{}", redact(&said));
    assert!(said.contains("local copy"), "{}", redact(&said));
    assert_eq!(changed(&before, &files(&d.0)), Vec::<String>::new());
    drop(held);
    a_rerun_cleans_up(&h, &d);
}

#[tokio::test(flavor = "multi_thread")]
async fn grant_rm_keeps_the_local_copy_while_the_grant_lock_stays_held() {
    let h = grant_host(900).await;
    let d = Dir::new("grant-rm-stuck-grant");
    user_and_agent(&d, &h);
    let before = files(&d.0);
    let grant_lock = d.grants().join("agent.lock");
    let held = hold(&grant_lock);
    let mut cmd = start(&d, &d.config(), "", &GRANT_RM);
    cmd.waits_for(&grant_lock);
    assert!(!is_free(&config_lock(&d)), "the clean-up does not hold the config lock");
    let (code, said) = cmd.finish();
    assert_ne!(code, 0, "{}", redact(&said));
    assert!(said.contains("local copy"), "{}", redact(&said));
    assert_eq!(changed(&before, &files(&d.0)), Vec::<String>::new());
    drop(held);
    a_rerun_cleans_up(&h, &d);
}

#[tokio::test(flavor = "multi_thread")]
async fn grant_rm_forgets_a_grant_the_config_does_not_name_without_saving_the_config() {
    let h = grant_host(900).await;
    let d = Dir::new("grant-rm-no-entry");
    if is_root(&d) {
        eprintln!("skipped: root ignores directory permissions");
        return;
    }
    user(&d, &h.url());
    write_grant_file(&d, "agent", &record_toml_for(&h.url(), SECRET0, GRANT_ID));
    let elsewhere = d.0.join("elsewhere");
    std::fs::create_dir(&elsewhere).unwrap();
    std::fs::rename(d.config(), elsewhere.join("real.toml")).unwrap();
    symlink(elsewhere.join("real.toml"), d.config()).unwrap();
    let _ro = ReadOnly::new(&elsewhere);
    start(&d, &d.config(), "", &GRANT_RM).succeeds();
    assert!(!d.grant_file("agent").exists(), "the record of the revoked grant was kept");
}

#[tokio::test(flavor = "multi_thread")]
async fn grant_set_leaves_the_record_of_another_grant_unchanged() {
    let h = grant_host(900).await;
    let d = Dir::new("grant-set-newer");
    user_and_agent(&d, &h);
    let newer = record_toml_for(&h.url(), SECRET0, "g-test-2");
    let (replaced, replacement) = mpsc::channel();
    let (record, text) = (d.grant_file("agent"), newer.clone());
    h.with(|s| {
        s.patch_hook = Some(Box::new(move || {
            private(&record, &text);
            replaced.send(()).unwrap();
        }));
    });
    let args = ["--context", "main", "--json", "grant", "set", "agent", "--label", "renamed"];
    let said = start(&d, &d.config(), "", &args).succeeds();
    let dense: String = said.chars().filter(|c| !c.is_whitespace()).collect();
    assert!(!dense.contains("\"context\":\"agent\""), "a context that holds another grant is named");
    replacement.try_recv().expect("the record was not replaced during the change");
    assert_eq!(h.to("PATCH", &format!("/act/tokens/grants/{GRANT_ID}")).len(), 1);
    let kept = std::fs::read(d.grant_file("agent")).ok();
    assert!(kept.as_deref() == Some(newer.as_bytes()), "the newer record was removed or changed");
}

#[tokio::test(flavor = "multi_thread")]
async fn grant_create_revokes_the_grant_while_the_config_lock_stays_held() {
    let h = grant_host(900).await;
    let d = Dir::new("create-stuck");
    user(&d, &h.url());
    let before = files(&d.0);
    let _held = hold(&config_lock(&d));
    let args = ["--context", "main", "grant", "create", "agent"];
    let (code, said) = start(&d, &d.config(), "", &args).finish();
    assert_eq!(code, 2, "{}", redact(&said));
    assert!(said.contains("config.lock"), "{}", redact(&said));
    assert_eq!(changed(&before, &files(&d.0)), Vec::<String>::new());
    assert_eq!(h.to("DELETE", &format!("/act/tokens/grants/{GRANT_ID}")).len(), 1);
    assert!(h.with(|s| s.revoked), "the unused grant was not revoked");
}

// ---- at the confirmation prompt -------------------------------------------------------------------

/// `grant rm agent` on a terminal of its own, made by util-linux `script`, held at its confirmation.
#[cfg(target_os = "linux")]
struct Prompted {
    running: Running,
    stdin: std::process::ChildStdin,
    said: Arc<Mutex<Vec<u8>>>,
    reader: std::thread::JoinHandle<()>,
}

#[cfg(target_os = "linux")]
impl Prompted {
    fn grant_rm(d: &Dir) -> Prompted {
        let line = [env!("CARGO_BIN_EXE_restact"), "--context", "main", "grant", "rm", "agent"]
            .map(|a| format!("'{a}'"))
            .join(" ");
        let mut child = command("script", d, &d.config()).args(["-qec", &line, "/dev/null"]).spawn().unwrap();
        let stdin = child.stdin.take().unwrap();
        let mut out = child.stdout.take().unwrap();
        let said = Arc::new(Mutex::new(Vec::new()));
        let sink = said.clone();
        let reader = std::thread::spawn(move || {
            let mut chunk = [0u8; 1024];
            while let Ok(n @ 1..) = out.read(&mut chunk) {
                sink.lock().unwrap().extend_from_slice(&chunk[..n]);
            }
        });
        let mut p = Prompted { running: Running { child, status: None }, stdin, said, reader };
        until("the confirmation prompt", || {
            assert!(!p.running.exited(), "the command finished before asking");
            String::from_utf8_lossy(&p.said.lock().unwrap()).contains("[y/N]")
        });
        p
    }

    fn confirm(mut self) -> (i32, String) {
        self.stdin.write_all(b"y\n").unwrap();
        until("the command to finish", || self.running.exited());
        self.reader.join().unwrap();
        let said = String::from_utf8_lossy(&self.said.lock().unwrap()).into_owned();
        (self.running.status.unwrap(), said)
    }
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread")]
async fn grant_rm_revokes_only_the_grant_it_asked_about() {
    let h = grant_host(900).await;
    let other = grant_host(900).await;
    let d = Dir::new("grant-rm-asked");
    user_and_agent(&d, &h);
    let newer = record_toml_for(&other.url(), SECRET0, "g-test-2");
    let prompt = Prompted::grant_rm(&d);
    write_grant_file(&d, "agent", &newer);
    let (code, said) = prompt.confirm();
    assert_eq!(other.requests().len(), 0, "another host got a request: {}", redact(&said));
    assert_eq!(h.to("DELETE", &format!("/act/tokens/grants/{GRANT_ID}")).len(), 1, "{}", redact(&said));
    assert_eq!(code, 0, "{}", redact(&said));
    let kept = std::fs::read(d.grant_file("agent")).ok();
    assert!(kept.as_deref() == Some(newer.as_bytes()), "the newer record was removed or changed");
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread")]
async fn a_grant_command_refuses_a_stored_token_once_its_context_has_changed() {
    let h = grant_host(900).await;
    let d = Dir::new("grant-reader");
    user_and_agent(&d, &h);
    let prompt = Prompted::grant_rm(&d);
    private(&d.config(), &format!("{}{}", entry("main", NEW), entry("agent", &h.url())));
    private(&d.0.join("credentials.toml"), &credential("main", GIVEN));
    let before = files(&d.0);
    let (code, said) = prompt.confirm();
    assert_eq!(code, 2, "{}", redact(&said));
    assert!(said.contains("changed while this command started"), "{}", redact(&said));
    assert_eq!(h.requests().len(), 0, "a request was sent");
    assert_eq!(changed(&before, &files(&d.0)), Vec::<String>::new());
}

// ---- a grant refresh and a context change ---------------------------------------------------------

/// Every grant secret the mock host issues or was seeded with starts like this.
const GRANT_SECRET_PREFIX: &[u8] = b"grant-secret-";

fn holding_a_grant_secret(d: &Dir) -> Vec<String> {
    files(&d.0)
        .into_iter()
        .filter(|(_, bytes)| bytes.windows(GRANT_SECRET_PREFIX.len()).any(|w| w == GRANT_SECRET_PREFIX))
        .map(|(p, _)| name_of(&p))
        .collect()
}

/// Runs `change` while a refresh of context `agent` is waiting for the host's answer.
fn change_during_a_refresh(h: &GrantHost, d: &Dir, change: &[&str]) {
    let (arrived, arrival) = mpsc::channel();
    let (answer, gate) = mpsc::channel::<()>();
    h.with(|s| {
        s.exchange_hook = Some(Box::new(move || {
            arrived.send(()).unwrap();
            let _ = gate.recv_timeout(DEADLINE);
        }));
    });
    let grant_lock = d.grants().join("agent.lock");
    // The mock's state stays locked while it holds the reply: no `h.with` until it is answered.
    let mut refresh = start(d, &d.config(), "", &["--context", "agent", "get", "x"]);
    arrival.recv_timeout(DEADLINE).expect("the refresh never reached the host");
    let mut other = start(d, &d.config(), "", change);
    until("the change to finish or wait", || other.exited() || other.has_open(&grant_lock));
    assert!(!refresh.exited(), "the refresh did not overlap the change");
    answer.send(()).unwrap();
    other.succeeds();
    refresh.finish();
    assert_eq!(h.exchange_requests().len(), 1, "the refresh was not the request that was held");
}

/// A refresh by a session made before the change sends nothing, writes nothing and fails.
async fn a_later_refresh_is_refused(h: &GrantHost, d: &Dir, session: &GrantSession<FileStore>) {
    let (before, sent) = (files(&d.0), h.exchange_requests().len());
    assert!(session.refresh().await.is_err(), "the refresh succeeded");
    assert_eq!(h.exchange_requests().len(), sent, "the grant secret was sent");
    assert_eq!(changed(&before, &files(&d.0)), Vec::<String>::new());
}

const RM_AGENT: [&str; 3] = ["context", "rm", "agent"];
const MOVE_AGENT: [&str; 5] = ["context", "add", "agent", "--url", NEW];

async fn refresh_overlapping(tag: &str, change: &[&str]) {
    let h = grant_host(900).await;
    let d = Dir::new(tag);
    user_and_agent(&d, &h);
    change_during_a_refresh(&h, &d, change);
    assert!(!d.grant_file("agent").exists(), "the grant record is still there");
    assert_eq!(holding_a_grant_secret(&d), Vec::<String>::new());
}

async fn refresh_following(tag: &str, change: &[&str]) {
    let h = grant_host(900).await;
    let d = Dir::new(tag);
    user_and_agent(&d, &h);
    let session = GrantSession::new(FileStore::new(&d.config()), "agent", &h.url(), false);
    start(&d, &d.config(), "", change).succeeds();
    a_later_refresh_is_refused(&h, &d, &session).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_refresh_in_flight_while_its_context_is_removed_leaves_no_credential() {
    refresh_overlapping("refresh-rm", &RM_AGENT).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_refresh_in_flight_while_its_context_changes_origin_leaves_no_credential() {
    refresh_overlapping("refresh-move", &MOVE_AGENT).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_refresh_after_its_context_is_removed_writes_nothing_and_fails() {
    refresh_following("after-rm", &RM_AGENT).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_refresh_after_its_context_changes_origin_writes_nothing_and_fails() {
    refresh_following("after-move", &MOVE_AGENT).await;
}
