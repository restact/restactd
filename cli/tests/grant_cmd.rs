//! The `restact grant` commands and grant contexts, through the binary against a mock host.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod grant_support;

use grant_support::*;
use restact::grant::GrantRecord;
use std::io::Write as _;
use std::os::unix::fs::PermissionsExt;
use std::process::{Command, Stdio};

struct Out {
    code: i32,
    out: String,
    err: String,
}

impl Out {
    fn all(&self) -> String {
        format!("{}\n{}", self.out, self.err)
    }
}

fn restact(d: &Dir, env: &[(&str, &str)], stdin: Option<&str>, args: &[&str]) -> Out {
    let mut c = Command::new(env!("CARGO_BIN_EXE_restact"));
    c.env_clear()
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env("HOME", &d.0)
        .env("RESTACT_CONFIG", d.config())
        .env("RESTACT_TEST_GRANT_STORE", "file")
        .envs(env.iter().copied())
        .args(args)
        .stdin(if stdin.is_some() { Stdio::piped() } else { Stdio::null() })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = c.spawn().unwrap();
    if let Some(s) = stdin {
        child.stdin.take().unwrap().write_all(s.as_bytes()).unwrap();
    }
    let o = child.wait_with_output().unwrap();
    Out {
        code: o.status.code().unwrap_or(-1),
        out: String::from_utf8_lossy(&o.stdout).into_owned(),
        err: String::from_utf8_lossy(&o.stderr).into_owned(),
    }
}

/// `main`: the user's own context with a stored token.
fn user_setup(d: &Dir, url: &str, with_token: bool) {
    std::fs::write(d.config(), format!("[contexts.main]\nurl = \"{url}\"\n")).unwrap();
    if with_token {
        let p = d.0.join("credentials.toml");
        std::fs::write(&p, format!("[contexts.main]\ntoken = \"{USER_TOKEN}\"\n")).unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o600)).unwrap();
    }
}

/// Makes a directory read-only until dropped, so a failing test still leaves a removable tree.
struct ReadOnly(std::path::PathBuf);

impl ReadOnly {
    fn new(p: &std::path::Path) -> ReadOnly {
        std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o500)).unwrap();
        ReadOnly(p.to_path_buf())
    }
}

impl Drop for ReadOnly {
    fn drop(&mut self) {
        let _ = std::fs::set_permissions(&self.0, std::fs::Permissions::from_mode(0o700));
    }
}

/// `main` plus a grant context `agent`.
fn both(d: &Dir, h: &GrantHost) {
    let url = h.url();
    user_setup(d, &url, true);
    let mut cfg = std::fs::read_to_string(d.config()).unwrap();
    cfg.push_str(&format!("\n[contexts.agent]\nurl = \"{url}\"\n"));
    std::fs::write(d.config(), cfg).unwrap();
    write_grant_file(d, "agent", &record_toml_for(&url, SECRET0, &h.id()));
}

fn grants_requests(h: &GrantHost) -> usize {
    h.requests().iter().filter(|r| r.path.starts_with("/v1/tokens/grants")).count()
}

// ---- create -----------------------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread")]
async fn create_stores_the_secret_privately_and_adds_an_ordinary_context() {
    let h = grant_host(900).await;
    let id = h.id();
    let d = Dir::new("create");
    user_setup(&d, &h.url(), true);
    let o = restact(&d, &[], None, &["--context", "main", "grant", "create", "agent", "--label", "my agent"]);
    assert_eq!(o.code, 0, "{}", o.all());
    let text = std::fs::read_to_string(d.grant_file("agent")).unwrap();
    assert!(text.contains(id.as_str()) && text.contains(ACTOR), "{text}");
    assert!(text.contains(SECRET0), "{text}");
    let fm = std::fs::metadata(d.grant_file("agent")).unwrap().permissions().mode() & 0o777;
    let dm = std::fs::metadata(d.grants()).unwrap().permissions().mode() & 0o777;
    assert_eq!((fm, dm), (0o600, 0o700));
    let cfg = restact::config::ConfigFile::parse(&std::fs::read_to_string(d.config()).unwrap()).unwrap();
    assert_eq!(cfg.contexts["agent"].url, h.url());
    assert!(cfg.contexts.contains_key("main"));
    let raw = std::fs::read_to_string(d.config()).unwrap();
    assert!(!raw.contains(SECRET0) && !raw.contains("secret"), "config.toml stays an ordinary config: {raw}");
    let creds = std::fs::read_to_string(d.0.join("credentials.toml")).unwrap();
    assert!(!creds.contains("agent") && !creds.contains(SECRET0), "{creds}");
    assert_eq!(h.errors(), Vec::<String>::new());
}

#[tokio::test(flavor = "multi_thread")]
async fn create_reports_the_grant_and_warns_that_the_agents_tools_may_read_the_file() {
    let h = grant_host(900).await;
    let id = h.id();
    let d = Dir::new("report");
    user_setup(&d, &h.url(), true);
    let o = restact(&d, &[], None, &["--context", "main", "grant", "create", "agent"]);
    assert_eq!(o.code, 0, "{}", o.all());
    for want in [id.as_str(), ACTOR, "read-only"] {
        assert!(o.out.contains(want), "stdout lacks {want}: {}", o.out);
    }
    assert!(o.err.contains("may be able to read"), "the storage warning goes to stderr: {}", o.err);
    for leak in [SECRET0, USER_TOKEN] {
        assert!(!o.all().contains(leak), "output shows a secret: {}", o.all());
    }
    let o = restact(&d, &[], None, &["--context", "main", "--json", "grant", "create", "again", "--write"]);
    assert_eq!(o.code, 0, "{}", o.all());
    let v: serde_json::Value = serde_json::from_str(&o.out).unwrap();
    assert!(v.to_string().contains(id.as_str()) && !v.to_string().contains(SECRET0), "{v}");
    assert!(!o.out.contains("read-only"), "a --write grant is not described as read-only: {}", o.out);
}

#[tokio::test(flavor = "multi_thread")]
async fn create_refuses_an_existing_agent_without_force_and_changes_nothing() {
    let h = grant_host(900).await;
    let d = Dir::new("force");
    both(&d, &h);
    let before = std::fs::read_to_string(d.grant_file("agent")).unwrap();
    let o = restact(&d, &[], None, &["--context", "main", "grant", "create", "agent"]);
    assert_eq!(o.code, 2, "{}", o.all());
    assert!(o.err.contains("--force"), "{}", o.err);
    assert_eq!(std::fs::read_to_string(d.grant_file("agent")).unwrap(), before);
    assert_eq!(grants_requests(&h), 0, "no grant may be created for a refused name");
    let o = restact(&d, &[], None, &["--context", "main", "grant", "create", "agent", "--force"]);
    assert_eq!(o.code, 0, "{}", o.all());
    assert_ne!(std::fs::read_to_string(d.grant_file("agent")).unwrap(), before);
}

#[tokio::test(flavor = "multi_thread")]
async fn create_with_token_stdin_uses_that_token_and_stores_nothing_of_it() {
    let h = grant_host(900).await;
    let d = Dir::new("stdin");
    user_setup(&d, &h.url(), false);
    let o = restact(
        &d, &[], Some(&format!("{USER_TOKEN}\n")),
        &["--context", "main", "grant", "create", "agent", "--token-stdin"],
    );
    assert_eq!(o.code, 0, "{}", o.all());
    let c = &h.to("POST", "/v1/tokens/grants")[0];
    assert_eq!(c.header("authorization"), Some(format!("Bearer {USER_TOKEN}").as_str()));
    assert!(!d.0.join("credentials.toml").exists());
    assert!(!o.all().contains(USER_TOKEN));
}

#[tokio::test(flavor = "multi_thread")]
async fn create_on_a_host_without_client_actors_is_exit_3_and_leaves_no_context() {
    let h = grant_host(900).await;
    h.with(|s| s.features = vec![]);
    let d = Dir::new("off");
    user_setup(&d, &h.url(), true);
    let o = restact(&d, &[], None, &["--context", "main", "grant", "create", "agent"]);
    assert_eq!(o.code, 3, "{}", o.all());
    assert!(o.err.contains("delegated-client-actors"), "{}", o.err);
    assert_eq!(grants_requests(&h), 0);
    assert!(!d.grant_file("agent").exists());
    assert!(!std::fs::read_to_string(d.config()).unwrap().contains("agent"));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_failed_redeem_revokes_the_grant_and_leaves_no_local_state() {
    let h = grant_host(900).await;
    let id = h.id();
    h.with(|s| s.redeem_status = 500);
    let d = Dir::new("redeemfail");
    user_setup(&d, &h.url(), true);
    let o = restact(&d, &[], None, &["--context", "main", "grant", "create", "agent"]);
    assert_ne!(o.code, 0, "{}", o.all());
    assert_eq!(h.to("DELETE", &format!("/v1/tokens/grants/{id}")).len(), 1);
    assert!(!d.grant_file("agent").exists());
    assert!(!std::fs::read_to_string(d.config()).unwrap().contains("agent"));
}

#[tokio::test(flavor = "multi_thread")]
async fn create_on_a_host_without_delegated_tokens_is_exit_3_before_any_grant_request() {
    let h = grant_host(900).await;
    h.with(|s| s.features = vec!["delegated-client-actors".into()]);
    let d = Dir::new("notokens");
    user_setup(&d, &h.url(), true);
    let o = restact(&d, &[], None, &["--context", "main", "grant", "create", "agent"]);
    assert_eq!(o.code, 3, "{}", o.all());
    assert!(o.err.contains("delegated-tokens"), "{}", o.err);
    assert_eq!(grants_requests(&h), 0);
    assert!(!d.grant_file("agent").exists());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_create_reply_missing_a_field_revokes_the_grant_and_leaves_no_local_state() {
    for field in ["code", "subject", "expires_at"] {
        let h = grant_host(900).await;
        let id = h.id();
        h.with(|s| s.create_omit = Some(field.to_string()));
        let d = Dir::new("omit");
        user_setup(&d, &h.url(), true);
        let o = restact(&d, &[], None, &["--context", "main", "grant", "create", "agent"]);
        assert_ne!(o.code, 0, "{field}: {}", o.all());
        assert_eq!(h.to("DELETE", &format!("/v1/tokens/grants/{id}")).len(), 1, "{field}: the grant must be revoked");
        assert!(!d.grant_file("agent").exists(), "{field}");
        assert!(!std::fs::read_to_string(d.config()).unwrap().contains("agent"), "{field}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_revoke_that_fails_after_a_failed_create_names_the_grant_and_the_command() {
    let h = grant_host(900).await;
    let id = h.id();
    h.with(|s| {
        s.redeem_status = 500;
        s.delete_status = 500;
    });
    let d = Dir::new("stranded");
    user_setup(&d, &h.url(), true);
    let o = restact(&d, &[], None, &["--context", "main", "grant", "create", "agent"]);
    assert_ne!(o.code, 0, "{}", o.all());
    assert!(
        o.err.contains(&format!("restact grant rm -- {id}")),
        "the grant is live and the user needs the command to end it: {}",
        o.err
    );
}

const HOSTILE_ID: &str = "g;touch-pwned";

// A grant id outside the route alphabet reaches a copy-paste line and a record the parser refuses, so it
// is refused where the reply is read.
#[tokio::test(flavor = "multi_thread")]
async fn a_create_reply_with_an_unusable_grant_id_writes_nothing_and_never_prints_the_id() {
    let h = grant_host(900).await;
    h.with(|s| s.grant_id = HOSTILE_ID.into());
    let d = Dir::new("badcreateid");
    user_setup(&d, &h.url(), true);
    let before = std::fs::read_to_string(d.config()).unwrap();
    let o = restact(&d, &[], None, &["--context", "main", "grant", "create", "agent"]);
    assert_eq!(o.code, 5, "{}", o.all());
    assert!(o.err.contains("unusable grant id"), "{}", o.err);
    assert!(!o.all().contains("touch-pwned") && !o.all().contains("grant rm"), "{}", o.all());
    assert!(h.to("POST", "/v1/tokens/grants/redeem").is_empty(), "a grant with no usable id is not redeemed");
    assert!(!d.grant_file("agent").exists());
    assert_eq!(std::fs::read_to_string(d.config()).unwrap(), before);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_redeem_reply_with_an_unusable_grant_id_revokes_by_the_create_id_and_writes_nothing() {
    for delete_status in [204u16, 500] {
        let h = grant_host(900).await;
        let id = h.id();
        h.with(|s| {
            s.redeem_grant_id = Some(HOSTILE_ID.into());
            s.delete_status = delete_status;
        });
        let d = Dir::new("badredeemid");
        user_setup(&d, &h.url(), true);
        let before = std::fs::read_to_string(d.config()).unwrap();
        let o = restact(&d, &[], None, &["--context", "main", "grant", "create", "agent"]);
        assert_eq!(o.code, 5, "{delete_status}: {}", o.all());
        assert!(o.err.contains("unusable grant id"), "{}", o.err);
        assert!(!o.all().contains("touch-pwned"), "{}", o.all());
        assert_eq!(h.to("DELETE", &format!("/v1/tokens/grants/{id}")).len(), 1, "{delete_status}");
        assert!(!d.grant_file("agent").exists(), "{delete_status}");
        assert_eq!(std::fs::read_to_string(d.config()).unwrap(), before, "{delete_status}");
    }
}

// A valid id can start with '-', so the hints and the parser use `--`.
#[tokio::test(flavor = "multi_thread")]
async fn grant_rm_takes_an_id_that_starts_with_a_dash_after_a_double_dash() {
    let h = grant_host(900).await;
    h.with(|s| s.grant_id = "-dash-1".into());
    let d = Dir::new("dashid");
    user_setup(&d, &h.url(), true);
    let o = restact(&d, &[], None, &["--context", "main", "grant", "create", "agent"]);
    assert_eq!(o.code, 0, "{}", o.all());
    let o = restact(&d, &[], None, &["--context", "main", "grant", "rm", "--yes", "--", "-dash-1"]);
    assert_eq!(o.code, 0, "{}", o.all());
    assert_eq!(h.to("DELETE", "/v1/tokens/grants/-dash-1").len(), 1);
    assert!(!d.grant_file("agent").exists());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_failed_save_revokes_the_grant_and_a_failed_revoke_is_reported() {
    for delete_status in [204u16, 500] {
        let h = grant_host(900).await;
        let id = h.id();
        h.with(|s| s.delete_status = delete_status);
        let d = Dir::new("savefail");
        user_setup(&d, &h.url(), true);
        // A grants directory nobody can write to makes the save fail after the redeem.
        std::fs::create_dir(d.grants()).unwrap();
        std::fs::set_permissions(d.grants(), std::fs::Permissions::from_mode(0o500)).unwrap();
        let o = restact(&d, &[], None, &["--context", "main", "grant", "create", "agent"]);
        std::fs::set_permissions(d.grants(), std::fs::Permissions::from_mode(0o700)).unwrap();
        assert_ne!(o.code, 0, "{delete_status}: {}", o.all());
        assert_eq!(h.to("DELETE", &format!("/v1/tokens/grants/{id}")).len(), 1, "{delete_status}");
        if delete_status != 204 {
            assert!(o.err.contains(&format!("restact grant rm -- {id}")), "{}", o.err);
        }
    }
}

// Asserts the file store's record. On macOS save_new_context writes the secret to the Keychain, which no
// cargo test touches; the live leg of scripts/mac-grant-check.sh is what drives it there.
#[tokio::test(flavor = "multi_thread")]
async fn a_failed_force_restores_the_record_as_it_is_then_not_as_it_was_read_first() {
    let h = grant_host(900).await;
    let d = Dir::new("stale");
    both(&d, &h);
    let rotated = record_toml_for(&h.url(), "secret-rotated-by-another-process", &h.id());
    let (grant_file, dir) = (d.grant_file("agent"), d.0.clone());
    // While the new grant is being redeemed, another process rotates the old secret and the
    // directory of config.toml turns read-only, so the context entry cannot be written.
    h.with(|s| {
        s.redeem_hook = Some(Box::new(move || {
            std::fs::write(&grant_file, &rotated).unwrap();
            std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o500)).unwrap();
        }))
    });
    let o = restact(&d, &[], None, &["--context", "main", "grant", "create", "agent", "--force"]);
    std::fs::set_permissions(&d.0, std::fs::Permissions::from_mode(0o700)).unwrap();
    assert_ne!(o.code, 0, "{}", o.all());
    let after = std::fs::read_to_string(d.grant_file("agent")).unwrap();
    assert!(after.contains("secret-rotated-by-another-process"), "the newer secret was overwritten: {after}");
}

// A failed config write after the record was saved revokes the new grant and puts the old record back.
#[tokio::test(flavor = "multi_thread")]
async fn a_failed_config_write_on_force_revokes_the_new_grant_and_restores_the_old_record() {
    let h = grant_host(900).await;
    let id = h.id();
    let d = Dir::new("cfgfail");
    both(&d, &h);
    h.with(|s| s.secret = "secret-of-the-new-grant".into());
    let (before_rec, before_cfg) = (
        GrantRecord::parse(&std::fs::read_to_string(d.grant_file("agent")).unwrap()).unwrap(),
        std::fs::read_to_string(d.config()).unwrap(),
    );
    // The grants directory stays writable, so the record saves; config.toml's directory does not.
    let dir = d.0.clone();
    h.with(|s| {
        s.redeem_hook = Some(Box::new(move || {
            std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o500)).unwrap();
        }))
    });
    let guard = ReadOnly(d.0.clone());
    let o = restact(&d, &[], None, &["--context", "main", "grant", "create", "agent", "--force"]);
    drop(guard);
    assert_eq!(o.code, 2, "{}", o.all());
    assert_eq!(h.to("DELETE", &format!("/v1/tokens/grants/{id}")).len(), 1, "the new grant is revoked");
    let after = std::fs::read_to_string(d.grant_file("agent")).unwrap();
    assert!(!after.contains("secret-of-the-new-grant"), "the new secret was kept: {after}");
    assert_eq!(GrantRecord::parse(&after).unwrap(), before_rec);
    assert_eq!(std::fs::read_to_string(d.config()).unwrap(), before_cfg);
    assert!(!o.all().contains("secret-of-the-new-grant"), "{}", o.all());
}

#[tokio::test(flavor = "multi_thread")]
async fn create_refuses_a_context_name_that_is_not_a_valid_name() {
    let h = grant_host(900).await;
    let d = Dir::new("badname");
    user_setup(&d, &h.url(), true);
    let o = restact(&d, &[], None, &["--context", "main", "grant", "create", "../evil"]);
    assert_eq!(o.code, 2, "{}", o.all());
    assert!(o.err.contains("invalid context name"), "{}", o.err);
    assert_eq!(grants_requests(&h), 0);
}

// ---- grant commands on a grant context ----------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread")]
async fn every_grant_command_on_a_grant_context_is_exit_2_before_any_request() {
    let h = grant_host(900).await;
    let d = Dir::new("selfmanage");
    both(&d, &h);
    for args in [
        vec!["grant", "create", "other"],
        vec!["grant", "ls"],
        vec!["grant", "rm", "main", "--yes"],
        vec!["grant", "set", "main", "--write"],
    ] {
        let mut a = vec!["--context", "agent"];
        a.extend(args.iter());
        let o = restact(&d, &[], None, &a);
        assert_eq!(o.code, 2, "{args:?}: {}", o.all());
        assert!(o.err.contains("grant context"), "{args:?}: it must be the refusal, not a usage error: {}", o.err);
    }
    assert!(h.requests().is_empty(), "{:?}", h.requests());
}

#[tokio::test(flavor = "multi_thread")]
async fn restact_token_on_a_grant_context_is_refused_and_nothing_is_sent() {
    let h = grant_host(900).await;
    let d = Dir::new("envtoken");
    both(&d, &h);
    let o = restact(&d, &[("RESTACT_TOKEN", "full-authority-token")], None, &["--context", "agent", "get", "x"]);
    assert_eq!(o.code, 2, "{}", o.all());
    assert!(o.err.contains("RESTACT_TOKEN") && o.err.contains("grant context"), "{}", o.err);
    assert!(!o.all().contains("full-authority-token"));
    assert!(h.requests().is_empty(), "the env token must not reach the host");
    // The same variable on the user's own context is unchanged.
    let o = restact(&d, &[("RESTACT_TOKEN", "full-authority-token")], None, &["--context", "main", "get", "x"]);
    assert_eq!(o.code, 0, "{}", o.all());
}

// ---- running on a grant context -------------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread")]
async fn a_command_on_a_grant_context_exchanges_and_sends_the_access_token() {
    let h = grant_host(900).await;
    let d = Dir::new("use");
    both(&d, &h);
    let o = restact(&d, &[], None, &["--context", "agent", "get", "x"]);
    assert_eq!(o.code, 0, "{}", o.all());
    let ex = h.exchange_requests();
    assert_eq!(ex.len(), 1);
    assert_eq!(ex[0].header("authorization"), None);
    let gets = h.to("GET", "/v1/x");
    assert_eq!(gets.len(), 1);
    assert_eq!(gets[0].header("authorization"), Some("Bearer access-token-1-do-not-leak"));
    // The rotated secret is saved before the token is used.
    let saved = std::fs::read_to_string(d.grant_file("agent")).unwrap();
    assert!(saved.contains("grant-secret-1-do-not-leak"), "{saved}");
    assert!(!o.all().contains("access-token") && !o.all().contains("grant-secret"));
    assert_eq!(h.errors(), Vec::<String>::new());
    for r in h.requests() {
        assert_ne!(r.header("authorization"), Some(format!("Bearer {USER_TOKEN}").as_str()), "the user's token must not be used");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_401_on_an_ordinary_call_triggers_one_new_exchange_and_one_retry() {
    let h = grant_host(900).await;
    h.with(|s| s.data_script.push_back(401));
    let d = Dir::new("reexchange");
    both(&d, &h);
    let o = restact(&d, &[], None, &["--context", "agent", "get", "x"]);
    assert_eq!(o.code, 0, "{}", o.all());
    assert_eq!(h.exchange_requests().len(), 2);
    let gets = h.to("GET", "/v1/x");
    assert_eq!(gets.len(), 2);
    assert_eq!(gets[1].header("authorization"), Some("Bearer access-token-2-do-not-leak"));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_second_401_is_final_and_there_is_no_third_exchange() {
    let h = grant_host(900).await;
    h.with(|s| s.data_script.extend([401, 401, 401]));
    let d = Dir::new("twice");
    both(&d, &h);
    let o = restact(&d, &[], None, &["--context", "agent", "get", "x"]);
    assert_eq!(o.code, 4, "{}", o.all());
    assert_eq!(h.exchange_requests().len(), 2);
    assert_eq!(h.to("GET", "/v1/x").len(), 2);
}

#[tokio::test(flavor = "multi_thread")]
async fn an_ended_grant_fails_locally_with_the_recreate_hint() {
    let h = grant_host(900).await;
    h.with(|s| s.revoked = true);
    let d = Dir::new("endedcmd");
    both(&d, &h);
    let o = restact(&d, &[], None, &["--context", "agent", "get", "x"]);
    assert_eq!(o.code, 4, "{}", o.all());
    assert!(o.err.contains("the grant for context agent has ended; run `restact grant create agent` again"), "{}", o.err);
    assert!(std::fs::read_to_string(d.grant_file("agent")).unwrap().contains("ended = true"));
    let n = h.requests().len();
    let o = restact(&d, &[], None, &["--context", "agent", "get", "x"]);
    assert_eq!(o.code, 4, "{}", o.all());
    assert!(o.err.contains("has ended"), "{}", o.err);
    assert_eq!(h.requests().len(), n, "an ended grant must not reach the host again");
}

#[tokio::test(flavor = "multi_thread")]
async fn parallel_commands_on_one_grant_context_leave_the_grant_live() {
    let h = grant_host(900).await;
    let d = Dir::new("parallel");
    both(&d, &h);
    let bin = env!("CARGO_BIN_EXE_restact");
    let (cfg, home) = (d.config(), d.0.clone());
    let kids: Vec<_> = (0..12)
        .map(|_| {
            Command::new(bin)
                .env_clear()
                .env("HOME", &home)
                .env("RESTACT_CONFIG", &cfg)
                .env("RESTACT_TEST_GRANT_STORE", "file")
                .args(["--context", "agent", "get", "x"])
                .stdout(Stdio::null())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap()
        })
        .collect();
    for k in kids {
        let o = k.wait_with_output().unwrap();
        assert_eq!(o.status.code(), Some(0), "{}", String::from_utf8_lossy(&o.stderr));
    }
    assert!(!h.with(|s| s.revoked), "two processes exchanged one secret");
    assert_eq!(h.exchange_requests().len(), 12);
}

// ---- the bridge on a grant context ----------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread")]
async fn an_env_token_on_a_grant_context_is_exit_2_for_the_bridge_and_sends_nothing() {
    for var in ["RESTACT_MCP_BEARER", "RESTACT_TOKEN"] {
        let h = grant_host(900).await;
        let d = Dir::new("bridge");
        both(&d, &h);
        let env = [(var, "full-authority-token")];
        let o = restact(&d, &env, None, &["--context", "agent", "mcp"]);
        assert_eq!(o.code, 2, "{var}: {}", o.all());
        assert!(o.err.contains(var) && o.err.contains("grant context"), "{var}: {}", o.err);
        let mut with_env = env.to_vec();
        with_env.push(("RESTACT_CONTEXT", "agent"));
        let o = restact(&d, &with_env, None, &["mcp"]);
        assert_eq!(o.code, 2, "{var}: {}", o.all());
        assert!(o.err.contains(var) && o.err.contains("grant context"), "{var}: {}", o.err);
        assert!(!o.all().contains("full-authority-token"), "{}", o.all());
        assert!(h.requests().is_empty(), "{var}: nothing may reach the host: {:?}", h.requests());
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn the_bridge_on_the_users_own_context_is_not_refused_for_a_grant_beside_it() {
    let h = grant_host(900).await;
    let d = Dir::new("bridgeown");
    both(&d, &h);
    let o = restact(&d, &[], None, &["--context", "main", "mcp"]);
    assert!(!o.err.contains("grant context"), "{}", o.err);
}

// ---- context show and rm ---------------------------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread")]
async fn context_show_names_the_grant_and_never_the_secret() {
    let h = grant_host(900).await;
    let id = h.id();
    let d = Dir::new("show");
    both(&d, &h);
    let o = restact(&d, &[], None, &["context", "show", "agent"]);
    assert_eq!(o.code, 0, "{}", o.all());
    for want in [id.as_str(), ACTOR, "read-only", "file"] {
        assert!(o.out.contains(want), "lacks {want}: {}", o.out);
    }
    assert!(!o.all().contains(SECRET0));
    let o = restact(&d, &[], None, &["--json", "context", "show", "agent"]);
    assert!(o.out.contains(id.as_str()) && !o.all().contains(SECRET0), "{}", o.all());
    assert!(h.requests().is_empty(), "context show is local");
}

#[tokio::test(flavor = "multi_thread")]
async fn context_rm_is_local_forgets_the_secret_and_says_the_grant_stays_live() {
    let h = grant_host(900).await;
    let d = Dir::new("ctxrm");
    both(&d, &h);
    let o = restact(&d, &[], None, &["context", "rm", "agent"]);
    assert_eq!(o.code, 0, "{}", o.all());
    assert!(o.err.contains("stays live") && o.err.contains("restact grant rm"), "{}", o.err);
    assert!(!d.grant_file("agent").exists());
    assert!(!std::fs::read_to_string(d.config()).unwrap().contains("agent"));
    assert!(h.requests().is_empty(), "context rm makes no network call");
}

#[tokio::test(flavor = "multi_thread")]
async fn context_rm_changes_nothing_when_the_grant_record_cannot_be_removed() {
    let h = grant_host(900).await;
    let d = Dir::new("ctxrmro");
    both(&d, &h);
    let files = [d.config(), d.0.join("credentials.toml"), d.grant_file("agent")];
    let before: Vec<String> = files.iter().map(|f| std::fs::read_to_string(f).unwrap()).collect();
    let guard = ReadOnly::new(&d.grants());
    let o = restact(&d, &[], None, &["context", "rm", "agent"]);
    drop(guard);
    assert_eq!(o.code, 2, "{}", o.all());
    let after: Vec<String> = files.iter().map(|f| std::fs::read_to_string(f).unwrap()).collect();
    assert_eq!(before, after, "the record goes first, so a failure leaves config and credentials as they were");
}

#[tokio::test(flavor = "multi_thread")]
async fn context_rm_with_an_unreadable_credentials_file_changes_nothing() {
    let h = grant_host(900).await;
    let d = Dir::new("ctxrmcred");
    both(&d, &h);
    let creds = d.0.join("credentials.toml");
    std::fs::write(&creds, "this is [not toml").unwrap();
    std::fs::set_permissions(&creds, std::fs::Permissions::from_mode(0o600)).unwrap();
    let (cfg, rec) = (
        std::fs::read_to_string(d.config()).unwrap(),
        std::fs::read_to_string(d.grant_file("agent")).unwrap(),
    );
    let o = restact(&d, &[], None, &["context", "rm", "agent"]);
    assert_ne!(o.code, 0, "{}", o.all());
    assert_eq!(std::fs::read_to_string(d.config()).unwrap(), cfg);
    assert_eq!(std::fs::read_to_string(d.grant_file("agent")).unwrap(), rec, "the record stays");
}

#[tokio::test(flavor = "multi_thread")]
async fn context_rm_says_the_grant_stays_live_even_when_a_later_write_fails() {
    let h = grant_host(900).await;
    let id = h.id();
    let d = Dir::new("ctxrmlate");
    both(&d, &h);
    // The record's directory is writable, config.toml's and credentials.toml's is not.
    let guard = ReadOnly::new(&d.0);
    let o = restact(&d, &[], None, &["context", "rm", "agent"]);
    drop(guard);
    assert_ne!(o.code, 0, "{}", o.all());
    assert!(!d.grant_file("agent").exists(), "the record was deleted before the failure");
    assert!(o.err.contains("stays live") && o.err.contains(&format!("restact grant rm -- {id}")), "{}", o.err);
}

// ---- grant rm, set, ls -----------------------------------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread")]
async fn grant_rm_revokes_then_forgets_the_context() {
    let h = grant_host(900).await;
    let id = h.id();
    let d = Dir::new("grm");
    both(&d, &h);
    let o = restact(&d, &[], None, &["--context", "main", "grant", "rm", "agent", "--yes"]);
    assert_eq!(o.code, 0, "{}", o.all());
    assert_eq!(h.to("DELETE", &format!("/v1/tokens/grants/{id}")).len(), 1);
    assert!(!d.grant_file("agent").exists());
    assert!(!std::fs::read_to_string(d.config()).unwrap().contains("[contexts.agent]"));
    let o = restact(&d, &[], None, &["--context", "agent", "get", "x"]);
    assert_eq!(o.code, 2, "a removed context is unknown: {}", o.all());
}

#[tokio::test(flavor = "multi_thread")]
async fn grant_rm_keeps_the_local_state_when_the_revoke_fails() {
    let h = grant_host(900).await;
    let id = h.id();
    h.with(|s| s.delete_status = 500);
    let d = Dir::new("grmfail");
    both(&d, &h);
    let before = std::fs::read_to_string(d.grant_file("agent")).unwrap();
    let o = restact(&d, &[], None, &["--context", "main", "grant", "rm", "agent", "--yes"]);
    assert_eq!(o.code, 1, "{}", o.all());
    assert!(o.err.contains(id.as_str()), "the failure names the grant id: {}", o.err);
    assert_eq!(std::fs::read_to_string(d.grant_file("agent")).unwrap(), before);
    assert!(std::fs::read_to_string(d.config()).unwrap().contains("[contexts.agent]"));
}

#[tokio::test(flavor = "multi_thread")]
async fn grant_rm_without_yes_off_a_terminal_revokes_nothing() {
    let h = grant_host(900).await;
    let id = h.id();
    let d = Dir::new("grmyes");
    both(&d, &h);
    let o = restact(&d, &[], None, &["--context", "main", "grant", "rm", "agent"]);
    assert_eq!(o.code, 2, "{}", o.all());
    assert!(o.err.contains("--yes"), "{}", o.err);
    assert!(h.to("DELETE", &format!("/v1/tokens/grants/{id}")).is_empty());
    assert!(d.grant_file("agent").exists());
}

#[tokio::test(flavor = "multi_thread")]
async fn grant_set_patches_the_grant_and_updates_the_local_copy() {
    let h = grant_host(900).await;
    let id = h.id();
    let d = Dir::new("set");
    both(&d, &h);
    let o = restact(
        &d, &[], None,
        &["--context", "main", "grant", "set", "agent", "--write", "--ttl", "2h", "--label", "renamed"],
    );
    assert_eq!(o.code, 0, "{}", o.all());
    let p = &h.to("PATCH", &format!("/v1/tokens/grants/{id}"))[0];
    assert_eq!(p.header("authorization"), Some(format!("Bearer {USER_TOKEN}").as_str()));
    let body: serde_json::Value = serde_json::from_slice(&p.body).unwrap();
    assert_eq!(body["read_only"], false);
    assert_eq!(body["ttl_seconds"], 7200);
    assert_eq!(body["label"], "renamed");
    let text = std::fs::read_to_string(d.grant_file("agent")).unwrap();
    assert!(text.contains("read_only = false"), "{text}");
    let o = restact(&d, &[], None, &["--context", "main", "grant", "set", id.as_str(), "--read-only"]);
    assert_eq!(o.code, 0, "an id works as well as a context name: {}", o.all());
    let body: serde_json::Value = serde_json::from_slice(&h.to("PATCH", &format!("/v1/tokens/grants/{id}"))[1].body).unwrap();
    assert_eq!(body["read_only"], true);
}

#[tokio::test(flavor = "multi_thread")]
async fn grant_set_refuses_read_only_with_write() {
    let h = grant_host(900).await;
    let d = Dir::new("setboth");
    both(&d, &h);
    let o = restact(&d, &[], None, &["--context", "main", "grant", "set", "agent", "--read-only", "--write"]);
    assert_eq!(o.code, 2, "{}", o.all());
    assert!(o.err.contains("cannot be used with"), "a conflict, not an unknown command: {}", o.err);
    assert!(h.requests().is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn grant_ls_lists_grants_and_the_local_context_holding_each() {
    let h = grant_host(900).await;
    let id = h.id();
    let d = Dir::new("ls");
    both(&d, &h);
    let o = restact(&d, &[], None, &["--context", "main", "grant", "ls"]);
    assert_eq!(o.code, 0, "{}", o.all());
    for want in [id.as_str(), "listed-label", "agent"] {
        assert!(o.out.contains(want), "lacks {want}: {}", o.out);
    }
    assert_eq!(h.to("GET", "/v1/tokens/grants")[0].header("authorization"), Some(format!("Bearer {USER_TOKEN}").as_str()));
}

// ---- a record whose grant id a route cannot carry -------------------------------------------------------------

#[test]
fn a_record_with_a_grant_id_a_route_cannot_carry_does_not_parse_and_never_shows_the_id() {
    for bad in ["g;touch-pwned", "g/../x", "g x", "g?a=b", ""] {
        let text = record_toml_for("http://127.0.0.1:1", SECRET0, bad);
        let e = GrantRecord::parse(&text).unwrap_err().to_string();
        assert!(e.contains("grant id"), "{bad:?}: {e}");
        for leak in [bad, SECRET0] {
            assert!(leak.is_empty() || !e.contains(leak), "{bad:?}: the message shows {leak}: {e}");
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_damaged_record_is_exit_2_for_the_commands_that_read_it_and_its_id_is_never_printed() {
    let h = grant_host(900).await;
    let d = Dir::new("badid");
    user_setup(&d, &h.url(), true);
    let mut cfg = std::fs::read_to_string(d.config()).unwrap();
    cfg.push_str(&format!("\n[contexts.agent]\nurl = \"{}\"\n", h.url()));
    std::fs::write(d.config(), cfg).unwrap();
    write_grant_file(&d, "agent", &record_toml_for(&h.url(), SECRET0, "g;touch-pwned"));
    for args in [
        vec!["context", "show", "agent"],
        vec!["--context", "main", "grant", "rm", "agent", "--yes"],
        vec!["--context", "agent", "get", "x"],
    ] {
        let o = restact(&d, &[], None, &args);
        assert_eq!(o.code, 2, "{args:?}: {}", o.all());
        assert!(!o.all().contains("touch-pwned"), "{args:?}: {}", o.all());
    }
    assert_eq!(grants_requests(&h), 0, "nothing is sent for a damaged record");
}
