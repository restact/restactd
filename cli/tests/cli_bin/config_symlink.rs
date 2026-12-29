//! Saving a symlinked `config.toml` (dotfile managers) writes the link's target and keeps the link.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use crate::grant_support::Dir;
use crate::kill_on_drop::SpawnOwned as _;
use restact::config::{
    load_config, save_config, save_credentials, stage_config, ConfigFile, ContextEntry, Credentials, LoadedConfig,
};
use std::os::unix::fs::{symlink, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

const URL: &str = "http://127.0.0.1:1";
const SEED: &str = "[contexts.old]\nurl = \"http://127.0.0.1:2\"\n";

fn restact(d: &Dir, config: &Path, stdin: &str, args: &[&str]) -> Output {
    use std::io::Write as _;
    let mut child = Command::new(env!("CARGO_BIN_EXE_restact"))
        .env_clear()
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env("HOME", &d.0)
        .env("RESTACT_CONFIG", config)
        .env("RESTACT_TEST_GRANT_STORE", "file")
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn_owned()
        .unwrap();
    // A command that reads no token may exit before the write.
    let _ = child.stdin.take().unwrap().write_all(stdin.as_bytes());
    child.wait_with_output().unwrap()
}

fn said(o: &Output) -> String {
    format!("{}{}", String::from_utf8_lossy(&o.stdout), String::from_utf8_lossy(&o.stderr))
}

/// `cfg/` holds the link, `dot/` the real file.
struct Tree {
    d: Dir,
    cfg: PathBuf,
    dot: PathBuf,
    link: PathBuf,
    real: PathBuf,
}

fn tree(tag: &str) -> Tree {
    let d = Dir::new(tag);
    let (cfg, dot) = (d.0.join("cfg"), d.0.join("dot"));
    std::fs::create_dir_all(&cfg).unwrap();
    std::fs::create_dir_all(&dot).unwrap();
    let (link, real) = (cfg.join("config.toml"), dot.join("real.toml"));
    Tree { d, cfg, dot, link, real }
}

fn seed(path: &Path) {
    std::fs::write(path, SEED).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).unwrap();
}

fn names(dir: &Path) -> Vec<String> {
    let mut v: Vec<String> =
        std::fs::read_dir(dir).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
    // The lock file stays by design; every other name still counts.
    v.retain(|n| n != "config.lock");
    v.sort();
    v
}

fn parsed(path: &Path) -> ConfigFile {
    ConfigFile::parse(&std::fs::read_to_string(path).unwrap()).unwrap()
}

/// `add`, `use` and `rm` through `t.link`: `hops` stay the links they were, `t.real` changes.
fn writes_through(t: &Tree, hops: &[&Path]) {
    let texts: Vec<PathBuf> = hops.iter().map(|h| std::fs::read_link(h).unwrap()).collect();
    let (cfg_names, dot_names) = (names(&t.cfg), names(&t.dot));
    let check = |step: &str, o: Output| {
        assert!(o.status.success(), "{step}: {}", said(&o));
        for (hop, text) in hops.iter().zip(&texts) {
            assert_eq!(
                std::fs::read_link(hop).ok().as_ref(),
                Some(text),
                "{step}: {} is no longer a link",
                hop.display()
            );
        }
        assert_eq!(names(&t.cfg), cfg_names, "{step}: files left beside the link");
        assert_eq!(names(&t.dot), dot_names, "{step}: files left beside the target");
    };
    check("add", restact(&t.d, &t.link, "", &["context", "add", "new", "--url", URL]));
    assert!(parsed(&t.real).contexts.contains_key("new"), "add did not reach the target");
    check("use", restact(&t.d, &t.link, "", &["context", "use", "new"]));
    assert_eq!(parsed(&t.real).current_context.as_deref(), Some("new"), "use did not reach the target");
    check("rm", restact(&t.d, &t.link, "", &["context", "rm", "new"]));
    let end = parsed(&t.real);
    assert!(!end.contexts.contains_key("new") && end.contexts.contains_key("old"), "rm did not reach the target");
    assert_eq!(std::fs::metadata(&t.real).unwrap().mode() & 0o022, 0, "others can write the target");
}

#[test]
fn a_relative_config_link_is_written_through() {
    let t = tree("link-rel");
    seed(&t.real);
    symlink("../dot/real.toml", &t.link).unwrap();
    writes_through(&t, &[&t.link]);
}

#[test]
fn an_absolute_config_link_is_written_through() {
    let t = tree("link-abs");
    seed(&t.real);
    symlink(&t.real, &t.link).unwrap();
    writes_through(&t, &[&t.link]);
}

#[test]
fn a_chain_of_config_links_is_written_through_to_its_end() {
    let t = tree("link-chain");
    seed(&t.real);
    let mid = t.dot.join("mid.toml");
    symlink("real.toml", &mid).unwrap();
    symlink("../dot/mid.toml", &t.link).unwrap();
    writes_through(&t, &[&t.link, &mid]);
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

fn is_root(d: &Dir) -> bool {
    std::fs::metadata(&d.0).unwrap().uid() == 0
}

#[test]
fn the_temp_file_is_made_in_the_targets_directory() {
    let t = tree("link-tmpdir");
    if is_root(&t.d) {
        eprintln!("skipped: root ignores directory permissions");
        return;
    }
    seed(&t.real);
    symlink(&t.real, &t.link).unwrap();
    // Nothing can be created beside the link once the lock file exists, so the save works only from
    // the target's directory.
    std::fs::write(t.cfg.join("config.lock"), "").unwrap();
    let _ro = ReadOnly::new(&t.cfg);
    let o = restact(&t.d, &t.link, "", &["context", "add", "new", "--url", URL]);
    assert!(o.status.success(), "{}", said(&o));
    assert!(parsed(&t.real).contexts.contains_key("new"));
}

#[test]
fn an_unwritable_target_directory_is_refused_and_nothing_changes() {
    let t = tree("link-ro");
    if is_root(&t.d) {
        eprintln!("skipped: root ignores directory permissions");
        return;
    }
    seed(&t.real);
    symlink(&t.real, &t.link).unwrap();
    let _ro = ReadOnly::new(&t.dot);
    for args in [&["context", "add", "new", "--url", URL][..], &["context", "use", "old"], &["context", "rm", "old"]] {
        let o = restact(&t.d, &t.link, "", args);
        assert!(!o.status.success(), "{args:?} saved: {}", said(&o));
        assert!(said(&o).contains("dotfiles"), "{args:?} does not say where to edit: {}", said(&o));
        assert_eq!(std::fs::read_link(&t.link).ok(), Some(t.real.clone()), "{args:?}: the link was replaced");
        assert_eq!(std::fs::read_to_string(&t.real).unwrap(), SEED, "{args:?}: the target changed");
    }
    assert_eq!(names(&t.cfg), ["config.toml"]);
    assert_eq!(names(&t.dot), ["real.toml"]);
}

#[test]
fn a_refused_link_stores_no_token() {
    let t = tree("link-ro-token");
    if is_root(&t.d) {
        eprintln!("skipped: root ignores directory permissions");
        return;
    }
    seed(&t.real);
    symlink(&t.real, &t.link).unwrap();
    let _ro = ReadOnly::new(&t.dot);
    let o = restact(&t.d, &t.link, "test-bearer-597\n", &["context", "add", "new", "--url", URL, "--token-stdin"]);
    assert!(!o.status.success(), "{}", said(&o));
    assert_eq!(names(&t.cfg), ["config.toml"], "something was written beside the link");
}

#[test]
fn a_dangling_config_link_is_refused_and_nothing_is_written() {
    let t = tree("link-dangling");
    symlink("../dot/real.toml", &t.link).unwrap();
    let o = restact(&t.d, &t.link, "", &["context", "add", "new", "--url", URL]);
    assert!(!o.status.success(), "a dangling link was saved over: {}", said(&o));
    assert_eq!(std::fs::read_link(&t.link).ok(), Some(PathBuf::from("../dot/real.toml")));
    assert_eq!(names(&t.cfg), ["config.toml"]);
    assert!(names(&t.dot).is_empty(), "{:?}", names(&t.dot));
}

fn one_context() -> ConfigFile {
    let mut c = ConfigFile::default();
    c.contexts.insert("new".into(), ContextEntry { url: URL.into(), allow_plaintext: false });
    c
}

/// The save itself refuses, not only the read before it.
fn save_is_refused(t: &Tree, to: &Path) {
    symlink(to, &t.link).unwrap();
    let dot = names(&t.dot);
    let r = save_config(&t.link, &LoadedConfig::unread(one_context()));
    assert!(r.is_err(), "saved over a link to {}", to.display());
    assert_eq!(std::fs::read_link(&t.link).ok().as_deref(), Some(to), "the link was replaced");
    assert_eq!(names(&t.cfg), ["config.toml"]);
    assert_eq!(names(&t.dot), dot);
}

#[test]
fn saving_over_a_dangling_link_is_refused() {
    let t = tree("save-dangling");
    save_is_refused(&t, &t.real);
}

#[test]
fn saving_over_a_link_to_a_directory_is_refused() {
    let t = tree("save-dir");
    let sub = t.dot.join("sub");
    std::fs::create_dir(&sub).unwrap();
    save_is_refused(&t, &sub);
    assert!(names(&sub).is_empty());
}

#[test]
fn saving_over_a_link_to_a_socket_is_refused() {
    let t = tree("save-sock");
    let sock = t.dot.join("s");
    let _listener = std::os::unix::net::UnixListener::bind(&sock).unwrap();
    save_is_refused(&t, &sock);
}

#[test]
fn saving_over_a_link_loop_is_refused() {
    let t = tree("save-loop");
    let back = t.dot.join("back.toml");
    symlink(&t.link, &back).unwrap();
    save_is_refused(&t, &back);
}

#[test]
fn a_regular_config_saves_with_mode_0600() {
    let t = tree("regular");
    seed(&t.link);
    std::fs::set_permissions(&t.link, std::fs::Permissions::from_mode(0o644)).unwrap();
    save_config(&t.link, &LoadedConfig::unread(one_context())).unwrap();
    let meta = std::fs::symlink_metadata(&t.link).unwrap();
    assert!(meta.is_file());
    assert_eq!(meta.mode() & 0o777, 0o600);
    assert!(parsed(&t.link).contexts.contains_key("new"));
    assert_eq!(names(&t.cfg), ["config.toml"]);
}

// ---- a save through a link writes the file that was read ------------------------------------------

fn add_new(c: &mut ConfigFile) {
    c.contexts.insert("new".into(), ContextEntry { url: URL.into(), allow_plaintext: false });
}

/// A second file beside the target, and what it holds.
fn other_file(t: &Tree) -> (PathBuf, &'static str) {
    let other = t.dot.join("other.toml");
    let text = "current-context = \"kept\"\n";
    std::fs::write(&other, text).unwrap();
    (other, text)
}

fn assert_not_the_file_read<T>(r: anyhow::Result<T>) {
    let e = r.err().expect("saved over a file that was not read").to_string();
    assert!(e.contains("not the file this command read") && !e.contains("dotfiles"), "{e}");
}

#[test]
fn a_link_moved_since_the_read_is_not_written() {
    let t = tree("moved");
    seed(&t.real);
    symlink(&t.real, &t.link).unwrap();
    let mut c = load_config(&t.link).unwrap();
    add_new(&mut c);
    let (other, text) = other_file(&t);
    std::fs::remove_file(&t.link).unwrap();
    symlink(&other, &t.link).unwrap();
    assert_not_the_file_read(save_config(&t.link, &c));
    assert_eq!(std::fs::read_to_string(&other).unwrap(), text);
    assert_eq!(std::fs::read_to_string(&t.real).unwrap(), SEED);
    assert_eq!(names(&t.dot), ["other.toml", "real.toml"]);
}

#[test]
fn a_link_made_since_nothing_was_read_is_not_written() {
    let t = tree("appeared");
    let mut c = load_config(&t.link).unwrap();
    add_new(&mut c);
    seed(&t.real);
    symlink(&t.real, &t.link).unwrap();
    assert_not_the_file_read(save_config(&t.link, &c));
    assert_eq!(std::fs::read_to_string(&t.real).unwrap(), SEED);
}

#[test]
fn a_target_replaced_since_the_read_is_not_written() {
    let t = tree("replaced");
    seed(&t.real);
    symlink(&t.real, &t.link).unwrap();
    let mut c = load_config(&t.link).unwrap();
    add_new(&mut c);
    let (other, text) = other_file(&t);
    std::fs::rename(&other, &t.real).unwrap();
    assert_not_the_file_read(save_config(&t.link, &c));
    assert_eq!(std::fs::read_to_string(&t.real).unwrap(), text);
}

#[test]
fn a_target_replaced_since_staging_is_not_written() {
    let t = tree("replaced-late");
    seed(&t.real);
    symlink(&t.real, &t.link).unwrap();
    let mut c = load_config(&t.link).unwrap();
    add_new(&mut c);
    let staged = stage_config(&t.link, &c).unwrap();
    let (other, text) = other_file(&t);
    std::fs::rename(&other, &t.real).unwrap();
    assert_not_the_file_read(staged.commit());
    assert_eq!(std::fs::read_to_string(&t.real).unwrap(), text);
    assert_eq!(names(&t.dot), ["real.toml"]);
}

// ---- what a refused save says and leaves ----------------------------------------------------------

#[test]
fn a_refused_link_names_its_target_once() {
    let t = tree("once");
    if is_root(&t.d) {
        eprintln!("skipped: root ignores directory permissions");
        return;
    }
    seed(&t.real);
    symlink(&t.real, &t.link).unwrap();
    let _ro = ReadOnly::new(&t.dot);
    let o = restact(&t.d, &t.link, "", &["context", "add", "new", "--url", URL]);
    assert_eq!(said(&o).matches("real.toml").count(), 1, "{}", said(&o));
}

const TOKENS: &str = "[contexts.old]\ntoken = \"test-bearer-597\"\n[contexts.agent]\ntoken = \"test-bearer-597\"\n";

fn store_tokens(t: &Tree) -> PathBuf {
    let creds = t.cfg.join("credentials.toml");
    std::fs::write(&creds, TOKENS).unwrap();
    std::fs::set_permissions(&creds, std::fs::Permissions::from_mode(0o600)).unwrap();
    creds
}

#[test]
fn a_refused_link_does_not_say_the_token_was_removed() {
    let t = tree("origin");
    if is_root(&t.d) {
        eprintln!("skipped: root ignores directory permissions");
        return;
    }
    seed(&t.real);
    symlink(&t.real, &t.link).unwrap();
    let creds = store_tokens(&t);
    let _ro = ReadOnly::new(&t.dot);
    // `URL` is another origin than the seeded context's.
    let o = restact(&t.d, &t.link, "", &["context", "add", "old", "--url", URL]);
    assert!(!o.status.success(), "{}", said(&o));
    assert!(!said(&o).contains("removed"), "{}", said(&o));
    assert_eq!(std::fs::read_to_string(&creds).unwrap(), TOKENS);
}

#[test]
fn a_refused_link_leaves_a_grant_contexts_record_and_token() {
    use restact::grant::FileStore;
    let t = tree("grant-rm");
    if is_root(&t.d) {
        eprintln!("skipped: root ignores directory permissions");
        return;
    }
    std::fs::write(&t.real, format!("{SEED}[contexts.agent]\nurl = \"{URL}\"\n")).unwrap();
    symlink(&t.real, &t.link).unwrap();
    let creds = store_tokens(&t);
    let record = FileStore::new(&t.link).path("agent").unwrap();
    std::fs::create_dir_all(record.parent().unwrap()).unwrap();
    let text = crate::grant_support::record_toml(URL, crate::grant_support::SECRET0);
    std::fs::write(&record, &text).unwrap();
    std::fs::set_permissions(&record, std::fs::Permissions::from_mode(0o600)).unwrap();
    let _ro = ReadOnly::new(&t.dot);
    let o = restact(&t.d, &t.link, "", &["context", "rm", "agent"]);
    assert!(!o.status.success() && said(&o).contains("dotfiles"), "{}", said(&o));
    assert_eq!(std::fs::read_to_string(&record).unwrap(), text);
    assert_eq!(std::fs::read_to_string(&creds).unwrap(), TOKENS);
}

// ---- credentials and grant files are never written through a link ------------------------------------

const KEPT: &str = "# elsewhere\n";

fn linked_credentials(t: &Tree) -> PathBuf {
    seed(&t.link);
    std::fs::write(&t.real, KEPT).unwrap();
    std::fs::set_permissions(&t.real, std::fs::Permissions::from_mode(0o600)).unwrap();
    let creds = t.cfg.join("credentials.toml");
    symlink(&t.real, &creds).unwrap();
    creds
}

#[test]
fn a_symlinked_credentials_file_stays_refused() {
    let t = tree("creds-cmd");
    let creds = linked_credentials(&t);
    for args in [&["context", "add", "new", "--url", URL, "--token-stdin"][..], &["context", "rm", "old"]] {
        let o = restact(&t.d, &t.link, "test-bearer-597\n", args);
        assert!(!o.status.success(), "{args:?}: {}", said(&o));
        assert!(said(&o).contains("symlink"), "{args:?}: {}", said(&o));
        assert!(!said(&o).contains("test-bearer-597"));
        assert_eq!(std::fs::read_to_string(&t.real).unwrap(), KEPT, "{args:?}: the target changed");
        assert_eq!(std::fs::read_link(&creds).ok(), Some(t.real.clone()));
    }
}

#[test]
fn saving_credentials_never_writes_through_a_link() {
    let t = tree("creds-save");
    let creds = linked_credentials(&t);
    let mut c = Credentials::default();
    c.set("new", "test-bearer-597");
    // Refusing and replacing the link are both acceptable; reaching the target is not.
    let _ = save_credentials(&creds, &c);
    assert_eq!(std::fs::read_to_string(&t.real).unwrap(), KEPT);
}

#[test]
fn saving_a_grant_never_writes_through_a_link() {
    use restact::grant::{FileStore, SecretStore as _};
    let t = tree("grant-save");
    let store = FileStore::new(&t.link);
    let path = store.path("agent").unwrap();
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&t.real, KEPT).unwrap();
    symlink(&t.real, &path).unwrap();
    let text = crate::grant_support::record_toml(URL, crate::grant_support::SECRET0);
    let _ = store.save("agent", &restact::grant::GrantRecord::parse(&text).unwrap());
    assert_eq!(std::fs::read_to_string(&t.real).unwrap(), KEPT);
}
