//! The `restact grant` commands and grant contexts, through the binary against a mock host.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use crate::config_lock::{hold, start};
use crate::grant_support::*;
use crate::kill_on_drop::SpawnOwned as _;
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
    let mut child = c.spawn_owned().unwrap();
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
    std::fs::set_permissions(d.config(), std::fs::Permissions::from_mode(0o600)).unwrap();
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
    h.requests().iter().filter(|r| r.path.starts_with("/act/tokens/grants")).count()
}

const HOSTILE_ID: &str = "g;touch-pwned";

// ---- create -----------------------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread")]
async fn grant_create_happy_paths_report_force_and_stdin() {
    // 1. Private storage, file/dir modes, ordinary config.toml, untouched credentials.toml.
    {
        let h = grant_host(900).await;
        let id = h.id();
        let d = Dir::new("create");
        user_setup(&d, &h.url(), true);
        let o = restact(&d, &[], None, &["--context", "main", "grant", "create", "agent", "--label", "my agent"]);
        assert_eq!(o.code, 0, "create: {}", o.all());
        let text = std::fs::read_to_string(d.grant_file("agent")).unwrap();
        assert!(text.contains(id.as_str()) && text.contains(ACTOR), "create: {text}");
        assert!(text.contains(SECRET0), "create: {text}");
        let fm = std::fs::metadata(d.grant_file("agent")).unwrap().permissions().mode() & 0o777;
        let dm = std::fs::metadata(d.grants()).unwrap().permissions().mode() & 0o777;
        assert_eq!((fm, dm), (0o600, 0o700), "create modes");
        let cfg = restact::config::ConfigFile::parse(&std::fs::read_to_string(d.config()).unwrap()).unwrap();
        assert_eq!(cfg.contexts["agent"].url, h.url(), "create url");
        assert!(cfg.contexts.contains_key("main"), "create keeps main");
        let raw = std::fs::read_to_string(d.config()).unwrap();
        assert!(!raw.contains(SECRET0) && !raw.contains("secret"), "config.toml stays an ordinary config: {raw}");
        let creds = std::fs::read_to_string(d.0.join("credentials.toml")).unwrap();
        assert!(!creds.contains("agent") && !creds.contains(SECRET0), "create creds: {creds}");
        assert_eq!(h.errors(), Vec::<String>::new(), "create host errors");
    }

    // 2. Report text, stderr storage warning, no secret leaks, JSON + --write.
    {
        let h = grant_host(900).await;
        let id = h.id();
        let d = Dir::new("report");
        user_setup(&d, &h.url(), true);
        let o = restact(&d, &[], None, &["--context", "main", "grant", "create", "agent"]);
        assert_eq!(o.code, 0, "report: {}", o.all());
        for want in [id.as_str(), ACTOR, "read-only"] {
            assert!(o.out.contains(want), "report stdout lacks {want}: {}", o.out);
        }
        assert!(o.err.contains("may be able to read"), "the storage warning goes to stderr: {}", o.err);
        for leak in [SECRET0, USER_TOKEN] {
            assert!(!o.all().contains(leak), "output shows a secret: {}", o.all());
        }
        let o = restact(&d, &[], None, &["--context", "main", "--json", "grant", "create", "again", "--write"]);
        assert_eq!(o.code, 0, "report json: {}", o.all());
        let v: serde_json::Value = serde_json::from_str(&o.out).unwrap();
        assert!(v.to_string().contains(id.as_str()) && !v.to_string().contains(SECRET0), "report json: {v}");
        assert!(!o.out.contains("read-only"), "a --write grant is not described as read-only: {}", o.out);
    }

    // 3. Refuses existing agent without --force, overwrites with --force.
    {
        let h = grant_host(900).await;
        let d = Dir::new("force");
        both(&d, &h);
        let before = std::fs::read_to_string(d.grant_file("agent")).unwrap();
        let o = restact(&d, &[], None, &["--context", "main", "grant", "create", "agent"]);
        assert_eq!(o.code, 2, "no-force: {}", o.all());
        assert!(o.err.contains("--force"), "no-force: {}", o.err);
        assert_eq!(std::fs::read_to_string(d.grant_file("agent")).unwrap(), before, "no-force unchanged");
        assert_eq!(grants_requests(&h), 0, "no grant may be created for a refused name");
        let o = restact(&d, &[], None, &["--context", "main", "grant", "create", "agent", "--force"]);
        assert_eq!(o.code, 0, "force: {}", o.all());
        assert_ne!(std::fs::read_to_string(d.grant_file("agent")).unwrap(), before, "force changed");
    }

    // 4. --token-stdin uses token and stores nothing of it.
    {
        let h = grant_host(900).await;
        let d = Dir::new("stdin");
        user_setup(&d, &h.url(), false);
        let o = restact(
            &d,
            &[],
            Some(&format!("{USER_TOKEN}\n")),
            &["--context", "main", "grant", "create", "agent", "--token-stdin"],
        );
        assert_eq!(o.code, 0, "stdin: {}", o.all());
        let c = &h.to("POST", "/act/tokens/grants")[0];
        assert_eq!(c.header("authorization"), Some(format!("Bearer {USER_TOKEN}").as_str()), "stdin auth");
        assert!(!d.0.join("credentials.toml").exists(), "stdin no creds");
        assert!(!o.all().contains(USER_TOKEN), "stdin no leak");
    }

    // 5. Leading-dash grant id works with `--` on grant rm.
    {
        let h = grant_host(900).await;
        h.with(|s| s.grant_id = "-dash-1".into());
        let d = Dir::new("dashid");
        user_setup(&d, &h.url(), true);
        let o = restact(&d, &[], None, &["--context", "main", "grant", "create", "agent"]);
        assert_eq!(o.code, 0, "dash create: {}", o.all());
        let o = restact(&d, &[], None, &["--context", "main", "grant", "rm", "--yes", "--", "-dash-1"]);
        assert_eq!(o.code, 0, "dash rm: {}", o.all());
        assert_eq!(h.to("DELETE", "/act/tokens/grants/-dash-1").len(), 1, "dash delete");
        assert!(!d.grant_file("agent").exists(), "dash removed");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn grant_create_precondition_refusals() {
    let cases: &[(&str, Vec<&str>, &str, i32, &str)] = &[
        ("no-client-actors", vec![], "agent", 3, "delegated-client-actors"),
        ("no-delegated-tokens", vec!["delegated-client-actors"], "agent", 3, "delegated-tokens"),
        (
            "invalid-context-name",
            vec!["delegated-client-actors", "delegated-tokens"],
            "../evil",
            2,
            "invalid context name",
        ),
    ];
    for (label, features, name, want_code, want_err) in cases {
        let h = grant_host(900).await;
        h.with(|s| s.features = features.iter().map(|f| (*f).into()).collect());
        let d = Dir::new(label);
        user_setup(&d, &h.url(), true);
        let o = restact(&d, &[], None, &["--context", "main", "grant", "create", name]);
        assert_eq!(o.code, *want_code, "{label}: {}", o.all());
        assert!(o.err.contains(want_err), "{label}: {}", o.err);
        assert_eq!(grants_requests(&h), 0, "{label}: no grant requests");
        if *name == "agent" {
            assert!(!d.grant_file("agent").exists(), "{label}: no grant file");
            assert!(!std::fs::read_to_string(d.config()).unwrap().contains("agent"), "{label}: no config entry");
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn grant_create_failure_revoke_and_hostile_id_paths() {
    // 1. Failed redeem revokes grant and leaves no local state.
    {
        let h = grant_host(900).await;
        let id = h.id();
        h.with(|s| s.redeem_status = 500);
        let d = Dir::new("redeemfail");
        user_setup(&d, &h.url(), true);
        let o = restact(&d, &[], None, &["--context", "main", "grant", "create", "agent"]);
        assert_ne!(o.code, 0, "redeemfail: {}", o.all());
        assert_eq!(h.to("DELETE", &format!("/act/tokens/grants/{id}")).len(), 1, "redeemfail revoke");
        assert!(!d.grant_file("agent").exists(), "redeemfail no grant file");
        assert!(!std::fs::read_to_string(d.config()).unwrap().contains("agent"), "redeemfail no config");
    }

    // 2. Create reply missing a required field revokes and leaves no local state.
    for field in ["code", "subject", "expires_at"] {
        let h = grant_host(900).await;
        let id = h.id();
        h.with(|s| s.create_omit = Some(field.to_string()));
        let d = Dir::new("omit");
        user_setup(&d, &h.url(), true);
        let o = restact(&d, &[], None, &["--context", "main", "grant", "create", "agent"]);
        assert_ne!(o.code, 0, "omit {field}: {}", o.all());
        assert_eq!(
            h.to("DELETE", &format!("/act/tokens/grants/{id}")).len(),
            1,
            "omit {field}: the grant must be revoked"
        );
        assert!(!d.grant_file("agent").exists(), "omit {field}");
        assert!(!std::fs::read_to_string(d.config()).unwrap().contains("agent"), "omit {field}");
    }

    // 3. Failed revoke after failed redeem names the grant and the `restact grant rm -- {id}` command.
    {
        let h = grant_host(900).await;
        let id = h.id();
        h.with(|s| {
            s.redeem_status = 500;
            s.delete_status = 500;
        });
        let d = Dir::new("stranded");
        user_setup(&d, &h.url(), true);
        let o = restact(&d, &[], None, &["--context", "main", "grant", "create", "agent"]);
        assert_ne!(o.code, 0, "stranded: {}", o.all());
        assert!(
            o.err.contains(&format!("restact grant rm -- {id}")),
            "the grant is live and the user needs the command to end it: {}",
            o.err
        );
    }

    // 4. Unusable grant id in create reply writes nothing, does not redeem, never prints id.
    {
        let h = grant_host(900).await;
        h.with(|s| s.grant_id = HOSTILE_ID.into());
        let d = Dir::new("badcreateid");
        user_setup(&d, &h.url(), true);
        let before = std::fs::read_to_string(d.config()).unwrap();
        let o = restact(&d, &[], None, &["--context", "main", "grant", "create", "agent"]);
        assert_eq!(o.code, 5, "badcreateid: {}", o.all());
        assert!(o.err.contains("unusable grant id"), "badcreateid: {}", o.err);
        assert!(!o.all().contains("touch-pwned") && !o.all().contains("grant rm"), "badcreateid: {}", o.all());
        assert!(h.to("POST", "/act/tokens/grants/redeem").is_empty(), "a grant with no usable id is not redeemed");
        assert!(!d.grant_file("agent").exists(), "badcreateid no grant file");
        assert_eq!(std::fs::read_to_string(d.config()).unwrap(), before, "badcreateid config unchanged");
    }

    // 5. Unusable grant id in redeem reply revokes by create id and writes nothing.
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
        assert_eq!(o.code, 5, "badredeemid {delete_status}: {}", o.all());
        assert!(o.err.contains("unusable grant id"), "badredeemid {delete_status}: {}", o.err);
        assert!(!o.all().contains("touch-pwned"), "badredeemid {delete_status}: {}", o.all());
        assert_eq!(h.to("DELETE", &format!("/act/tokens/grants/{id}")).len(), 1, "badredeemid {delete_status}");
        assert!(!d.grant_file("agent").exists(), "badredeemid {delete_status}");
        assert_eq!(std::fs::read_to_string(d.config()).unwrap(), before, "badredeemid {delete_status}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn grant_create_save_and_config_failure_rollbacks() {
    // 1. Failed save revokes the grant, and a failed revoke prints the grant rm hint.
    for delete_status in [204u16, 500] {
        let h = grant_host(900).await;
        let id = h.id();
        h.with(|s| s.delete_status = delete_status);
        let d = Dir::new("savefail");
        user_setup(&d, &h.url(), true);
        std::fs::create_dir(d.grants()).unwrap();
        std::fs::set_permissions(d.grants(), std::fs::Permissions::from_mode(0o500)).unwrap();
        let o = restact(&d, &[], None, &["--context", "main", "grant", "create", "agent"]);
        std::fs::set_permissions(d.grants(), std::fs::Permissions::from_mode(0o700)).unwrap();
        assert_ne!(o.code, 0, "savefail {delete_status}: {}", o.all());
        assert_eq!(h.to("DELETE", &format!("/act/tokens/grants/{id}")).len(), 1, "savefail {delete_status}");
        if delete_status != 204 {
            assert!(o.err.contains(&format!("restact grant rm -- {id}")), "savefail {delete_status}: {}", o.err);
        }
    }

    // 2. Failed --force restores the record as it is then (including concurrent rotation), not stale.
    {
        let h = grant_host(900).await;
        let d = Dir::new("stale");
        both(&d, &h);
        let rotated = record_toml_for(&h.url(), "secret-rotated-by-another-process", &h.id());
        let (grant_file, dir) = (d.grant_file("agent"), d.0.clone());
        h.with(|s| {
            s.redeem_hook = Some(Box::new(move || {
                std::fs::write(&grant_file, &rotated).unwrap();
                std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o500)).unwrap();
            }))
        });
        let o = restact(&d, &[], None, &["--context", "main", "grant", "create", "agent", "--force"]);
        std::fs::set_permissions(&d.0, std::fs::Permissions::from_mode(0o700)).unwrap();
        assert_ne!(o.code, 0, "stale: {}", o.all());
        let after = std::fs::read_to_string(d.grant_file("agent")).unwrap();
        assert!(after.contains("secret-rotated-by-another-process"), "the newer secret was overwritten: {after}");
    }

    // 3. Failed config write on --force revokes the new grant and restores the old record.
    {
        let h = grant_host(900).await;
        let id = h.id();
        let d = Dir::new("cfgfail");
        both(&d, &h);
        h.with(|s| s.secret = "secret-of-the-new-grant".into());
        let (before_rec, before_cfg) = (
            GrantRecord::parse(&std::fs::read_to_string(d.grant_file("agent")).unwrap()).unwrap(),
            std::fs::read_to_string(d.config()).unwrap(),
        );
        let dir = d.0.clone();
        h.with(|s| {
            s.redeem_hook = Some(Box::new(move || {
                std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o500)).unwrap();
            }))
        });
        let guard = ReadOnly(d.0.clone());
        let o = restact(&d, &[], None, &["--context", "main", "grant", "create", "agent", "--force"]);
        drop(guard);
        assert_eq!(o.code, 2, "cfgfail: {}", o.all());
        assert_eq!(h.to("DELETE", &format!("/act/tokens/grants/{id}")).len(), 1, "the new grant is revoked");
        let after = std::fs::read_to_string(d.grant_file("agent")).unwrap();
        assert!(!after.contains("secret-of-the-new-grant"), "the new secret was kept: {after}");
        assert_eq!(GrantRecord::parse(&after).unwrap(), before_rec, "cfgfail record restored");
        assert_eq!(std::fs::read_to_string(d.config()).unwrap(), before_cfg, "cfgfail config unchanged");
        assert!(!o.all().contains("secret-of-the-new-grant"), "cfgfail no leak: {}", o.all());
    }
}

// ---- grant commands & env tokens on a grant context --------------------------------------------------

#[tokio::test(flavor = "multi_thread")]
async fn grant_context_self_manage_and_env_token_refusals() {
    // 1. Every grant subcommand on a grant context is exit 2 before any request.
    {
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

    // 2. RESTACT_TOKEN is refused on a grant context, accepted on user's own context.
    {
        let h = grant_host(900).await;
        let d = Dir::new("envtoken");
        both(&d, &h);
        let o = restact(&d, &[("RESTACT_TOKEN", "full-authority-token")], None, &["--context", "agent", "get", "x"]);
        assert_eq!(o.code, 2, "envtoken agent: {}", o.all());
        assert!(o.err.contains("RESTACT_TOKEN") && o.err.contains("grant context"), "envtoken agent: {}", o.err);
        assert!(!o.all().contains("full-authority-token"), "envtoken no leak");
        assert!(h.requests().is_empty(), "the env token must not reach the host");
        let o = restact(&d, &[("RESTACT_TOKEN", "full-authority-token")], None, &["--context", "main", "get", "x"]);
        assert_eq!(o.code, 0, "envtoken main: {}", o.all());
    }
}

#[cfg(feature = "mcp")]
#[tokio::test(flavor = "multi_thread")]
async fn grant_context_bridge_env_token_refusal_and_user_context() {
    for var in ["RESTACT_MCP_BEARER", "RESTACT_TOKEN"] {
        let h = grant_host(900).await;
        let d = Dir::new("bridge");
        both(&d, &h);
        let env = [(var, "full-authority-token")];
        let o = restact(&d, &env, None, &["--context", "agent", "mcp"]);
        assert_eq!(o.code, 2, "{var} --context: {}", o.all());
        assert!(o.err.contains(var) && o.err.contains("grant context"), "{var} --context: {}", o.err);
        let mut with_env = env.to_vec();
        with_env.push(("RESTACT_CONTEXT", "agent"));
        let o = restact(&d, &with_env, None, &["mcp"]);
        assert_eq!(o.code, 2, "{var} RESTACT_CONTEXT: {}", o.all());
        assert!(o.err.contains(var) && o.err.contains("grant context"), "{var} RESTACT_CONTEXT: {}", o.err);
        assert!(!o.all().contains("full-authority-token"), "{var} no leak: {}", o.all());
        assert!(h.requests().is_empty(), "{var}: nothing may reach the host: {:?}", h.requests());
    }

    // Bridge on the user's own context is not refused just because a grant context sits beside it.
    let h = grant_host(900).await;
    let d = Dir::new("bridgeown");
    both(&d, &h);
    let o = restact(&d, &[], None, &["--context", "main", "mcp"]);
    assert!(!o.err.contains("grant context"), "bridgeown: {}", o.err);
}

// ---- running on a grant context -------------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread")]
async fn grant_context_execution_retry_and_ended() {
    // 1. Normal call exchanges, sends access token, rotates secret, never sends user token.
    {
        let h = grant_host(900).await;
        let d = Dir::new("use");
        both(&d, &h);
        let o = restact(&d, &[], None, &["--context", "agent", "get", "x"]);
        assert_eq!(o.code, 0, "use: {}", o.all());
        let ex = h.exchange_requests();
        assert_eq!(ex.len(), 1, "use exchange count");
        assert_eq!(ex[0].header("authorization"), None, "use exchange no auth");
        let gets = h.to("GET", "/act/x");
        assert_eq!(gets.len(), 1, "use get count");
        assert_eq!(gets[0].header("authorization"), Some("Bearer access-token-1-do-not-leak"), "use bearer");
        let saved = std::fs::read_to_string(d.grant_file("agent")).unwrap();
        assert!(saved.contains("grant-secret-1-do-not-leak"), "use rotated: {saved}");
        assert!(!o.all().contains("access-token") && !o.all().contains("grant-secret"), "use no leak");
        assert_eq!(h.errors(), Vec::<String>::new(), "use host errors");
        for r in h.requests() {
            assert_ne!(
                r.header("authorization"),
                Some(format!("Bearer {USER_TOKEN}").as_str()),
                "the user's token must not be used"
            );
        }
    }

    // 2. One 401 triggers one re-exchange and one retry.
    {
        let h = grant_host(900).await;
        h.with(|s| s.data_script.push_back(401));
        let d = Dir::new("reexchange");
        both(&d, &h);
        let o = restact(&d, &[], None, &["--context", "agent", "get", "x"]);
        assert_eq!(o.code, 0, "reexchange: {}", o.all());
        assert_eq!(h.exchange_requests().len(), 2, "reexchange count");
        let gets = h.to("GET", "/act/x");
        assert_eq!(gets.len(), 2, "reexchange gets");
        assert_eq!(gets[1].header("authorization"), Some("Bearer access-token-2-do-not-leak"), "reexchange bearer");
    }

    // 3. A second 401 is final (exit 4, no third exchange).
    {
        let h = grant_host(900).await;
        h.with(|s| s.data_script.extend([401, 401, 401]));
        let d = Dir::new("twice");
        both(&d, &h);
        let o = restact(&d, &[], None, &["--context", "agent", "get", "x"]);
        assert_eq!(o.code, 4, "twice: {}", o.all());
        assert_eq!(h.exchange_requests().len(), 2, "twice exchange count");
        assert_eq!(h.to("GET", "/act/x").len(), 2, "twice get count");
    }

    // 4. Ended grant records `ended = true` and fails locally on subsequent calls without hitting host.
    {
        let h = grant_host(900).await;
        h.with(|s| s.revoked = true);
        let d = Dir::new("endedcmd");
        both(&d, &h);
        let o = restact(&d, &[], None, &["--context", "agent", "get", "x"]);
        assert_eq!(o.code, 4, "endedcmd 1: {}", o.all());
        assert!(
            o.err.contains("the grant for context agent has ended; run `restact grant create agent` again"),
            "endedcmd 1: {}",
            o.err
        );
        assert!(std::fs::read_to_string(d.grant_file("agent")).unwrap().contains("ended = true"), "endedcmd persisted");
        let n = h.requests().len();
        let o = restact(&d, &[], None, &["--context", "agent", "get", "x"]);
        assert_eq!(o.code, 4, "endedcmd 2: {}", o.all());
        assert!(o.err.contains("has ended"), "endedcmd 2: {}", o.err);
        assert_eq!(h.requests().len(), n, "an ended grant must not reach the host again");
    }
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
                .spawn_owned()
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

// ---- context show and rm ---------------------------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread")]
async fn context_show_and_rm_lifecycle_and_failure_modes() {
    // 1. context show (text + json) is local, names grant, never leaks secret.
    {
        let h = grant_host(900).await;
        let id = h.id();
        let d = Dir::new("show");
        both(&d, &h);
        let o = restact(&d, &[], None, &["context", "show", "agent"]);
        assert_eq!(o.code, 0, "show: {}", o.all());
        for want in [id.as_str(), ACTOR, "read-only", "file"] {
            assert!(o.out.contains(want), "show lacks {want}: {}", o.out);
        }
        assert!(!o.all().contains(SECRET0), "show no secret");
        let o = restact(&d, &[], None, &["--json", "context", "show", "agent"]);
        assert!(o.out.contains(id.as_str()) && !o.all().contains(SECRET0), "show json: {}", o.all());
        assert!(h.requests().is_empty(), "context show is local");
    }

    // 2. context rm is local, removes file & config entry, warns grant stays live.
    {
        let h = grant_host(900).await;
        let d = Dir::new("ctxrm");
        both(&d, &h);
        let o = restact(&d, &[], None, &["context", "rm", "agent"]);
        assert_eq!(o.code, 0, "ctxrm: {}", o.all());
        assert!(o.err.contains("stays live") && o.err.contains("restact grant rm"), "ctxrm: {}", o.err);
        assert!(!d.grant_file("agent").exists(), "ctxrm file gone");
        assert!(!std::fs::read_to_string(d.config()).unwrap().contains("agent"), "ctxrm config gone");
        assert!(h.requests().is_empty(), "context rm makes no network call");
    }

    // 3. context rm leaves config/credentials/record untouched when grant record cannot be removed.
    {
        let h = grant_host(900).await;
        let d = Dir::new("ctxrmro");
        both(&d, &h);
        let files = [d.config(), d.0.join("credentials.toml"), d.grant_file("agent")];
        let before: Vec<String> = files.iter().map(|f| std::fs::read_to_string(f).unwrap()).collect();
        let guard = ReadOnly::new(&d.grants());
        let o = restact(&d, &[], None, &["context", "rm", "agent"]);
        drop(guard);
        assert_eq!(o.code, 2, "ctxrmro: {}", o.all());
        let after: Vec<String> = files.iter().map(|f| std::fs::read_to_string(f).unwrap()).collect();
        assert_eq!(before, after, "the record goes first, so a failure leaves config and credentials as they were");
    }

    // 4. context rm with unreadable credentials.toml changes nothing.
    {
        let h = grant_host(900).await;
        let d = Dir::new("ctxrmcred");
        both(&d, &h);
        let creds = d.0.join("credentials.toml");
        std::fs::write(&creds, "this is [not toml").unwrap();
        std::fs::set_permissions(&creds, std::fs::Permissions::from_mode(0o600)).unwrap();
        let (cfg, rec) =
            (std::fs::read_to_string(d.config()).unwrap(), std::fs::read_to_string(d.grant_file("agent")).unwrap());
        let o = restact(&d, &[], None, &["context", "rm", "agent"]);
        assert_ne!(o.code, 0, "ctxrmcred: {}", o.all());
        assert_eq!(std::fs::read_to_string(d.config()).unwrap(), cfg, "ctxrmcred config");
        assert_eq!(std::fs::read_to_string(d.grant_file("agent")).unwrap(), rec, "the record stays");
    }

    // 5. context rm says grant stays live even when later config/creds write fails.
    {
        let h = grant_host(900).await;
        let id = h.id();
        let d = Dir::new("ctxrmlate");
        both(&d, &h);
        let grant_lock = d.grants().join("agent.lock");
        let held = hold(&grant_lock);
        let mut cmd = start(&d, &d.config(), "", &["context", "rm", "agent"]);
        cmd.waits_for(&grant_lock);
        // A non-empty directory in the config's place refuses the save, after the record is gone.
        std::fs::remove_file(d.config()).unwrap();
        std::fs::create_dir_all(d.config().join("x")).unwrap();
        drop(held);
        let (code, said) = cmd.finish();
        assert_ne!(code, 0, "ctxrmlate: the save did not fail");
        assert!(!d.grant_file("agent").exists(), "the record was deleted before the failure");
        assert!(
            said.contains("stays live") && said.contains(&format!("restact grant rm -- {id}")),
            "ctxrmlate: {}",
            said.replace(SECRET0, "[redacted]").replace(USER_TOKEN, "[redacted]")
        );
    }
}

// ---- grant rm, set, ls, and damaged record -----------------------------------------------------------

#[tokio::test(flavor = "multi_thread")]
async fn grant_rm_set_ls_and_damaged_record() {
    // 1. grant rm revokes then forgets context.
    {
        let h = grant_host(900).await;
        let id = h.id();
        let d = Dir::new("grm");
        both(&d, &h);
        let o = restact(&d, &[], None, &["--context", "main", "grant", "rm", "agent", "--yes"]);
        assert_eq!(o.code, 0, "grm: {}", o.all());
        assert_eq!(h.to("DELETE", &format!("/act/tokens/grants/{id}")).len(), 1, "grm delete");
        assert!(!d.grant_file("agent").exists(), "grm file gone");
        assert!(!std::fs::read_to_string(d.config()).unwrap().contains("[contexts.agent]"), "grm config gone");
        let o = restact(&d, &[], None, &["--context", "agent", "get", "x"]);
        assert_eq!(o.code, 2, "a removed context is unknown: {}", o.all());
    }

    // 2. grant rm keeps local state when revoke fails.
    for (status, exit) in [(500u16, 1), (403, 4)] {
        let h = grant_host(900).await;
        let id = h.id();
        h.with(|s| s.delete_status = status);
        let d = Dir::new(&format!("grmfail-{status}"));
        both(&d, &h);
        let before = std::fs::read_to_string(d.grant_file("agent")).unwrap();
        let o = restact(&d, &[], None, &["--context", "main", "grant", "rm", "agent", "--yes"]);
        assert_eq!(o.code, exit, "grmfail {status}: {}", o.all());
        assert!(o.err.contains(id.as_str()), "the failure names the grant id: {}", o.err);
        assert_eq!(std::fs::read_to_string(d.grant_file("agent")).unwrap(), before, "grmfail record kept");
        assert!(std::fs::read_to_string(d.config()).unwrap().contains("[contexts.agent]"), "grmfail config kept");
    }

    // A grant the host no longer knows is forgotten locally.
    {
        let h = grant_host(900).await;
        h.with(|s| s.delete_status = 404);
        let d = Dir::new("grmgone");
        both(&d, &h);
        let o = restact(&d, &[], None, &["--context", "main", "grant", "rm", "agent", "--yes"]);
        assert_eq!(o.code, 0, "grmgone: {}", o.all());
        assert!(!d.grant_file("agent").exists(), "grmgone file gone");
        assert!(!std::fs::read_to_string(d.config()).unwrap().contains("[contexts.agent]"), "grmgone config gone");
    }

    // 3. grant rm without --yes off a terminal revokes nothing.
    {
        let h = grant_host(900).await;
        let id = h.id();
        let d = Dir::new("grmyes");
        both(&d, &h);
        let o = restact(&d, &[], None, &["--context", "main", "grant", "rm", "agent"]);
        assert_eq!(o.code, 2, "grmyes: {}", o.all());
        assert!(o.err.contains("--yes"), "grmyes: {}", o.err);
        assert!(h.to("DELETE", &format!("/act/tokens/grants/{id}")).is_empty(), "grmyes no delete");
        assert!(d.grant_file("agent").exists(), "grmyes file kept");
    }

    // 4. grant set patches grant & updates local copy (by context name and by grant id).
    {
        let h = grant_host(900).await;
        let id = h.id();
        let d = Dir::new("set");
        both(&d, &h);
        let o = restact(
            &d,
            &[],
            None,
            &["--context", "main", "grant", "set", "agent", "--write", "--ttl", "2h", "--label", "renamed"],
        );
        assert_eq!(o.code, 0, "set: {}", o.all());
        let p = &h.to("PATCH", &format!("/act/tokens/grants/{id}"))[0];
        assert_eq!(p.header("authorization"), Some(format!("Bearer {USER_TOKEN}").as_str()), "set auth");
        let body: serde_json::Value = serde_json::from_slice(&p.body).unwrap();
        assert_eq!(body["read_only"], false, "set read_only");
        assert_eq!(body["ttl_seconds"], 7200, "set ttl");
        assert_eq!(body["label"], "renamed", "set label");
        let text = std::fs::read_to_string(d.grant_file("agent")).unwrap();
        assert!(text.contains("read_only = false"), "set local: {text}");
        let o = restact(&d, &[], None, &["--context", "main", "grant", "set", id.as_str(), "--read-only"]);
        assert_eq!(o.code, 0, "an id works as well as a context name: {}", o.all());
        let body: serde_json::Value =
            serde_json::from_slice(&h.to("PATCH", &format!("/act/tokens/grants/{id}"))[1].body).unwrap();
        assert_eq!(body["read_only"], true, "set by id read_only");
    }

    // A renewal without --label keeps the client's label in the local record.
    {
        let h = grant_host(900).await;
        let d = Dir::new("setkeep");
        both(&d, &h);
        let o = restact(&d, &[], None, &["--context", "main", "grant", "set", "agent", "--ttl", "2h"]);
        assert_eq!(o.code, 0, "setkeep: {}", o.all());
        let text = std::fs::read_to_string(d.grant_file("agent")).unwrap();
        assert!(text.contains("label = \"x\""), "the client's label is kept: {text}");
    }

    // 5. grant set refuses --read-only with --write.
    {
        let h = grant_host(900).await;
        let d = Dir::new("setboth");
        both(&d, &h);
        let o = restact(&d, &[], None, &["--context", "main", "grant", "set", "agent", "--read-only", "--write"]);
        assert_eq!(o.code, 2, "setboth: {}", o.all());
        assert!(o.err.contains("cannot be used with"), "a conflict, not an unknown command: {}", o.err);
        assert!(h.requests().is_empty(), "setboth no requests");
    }

    // 6. grant ls lists grants and local context holding each.
    {
        let h = grant_host(900).await;
        let id = h.id();
        let d = Dir::new("ls");
        both(&d, &h);
        let o = restact(&d, &[], None, &["--context", "main", "grant", "ls"]);
        assert_eq!(o.code, 0, "ls: {}", o.all());
        for want in [id.as_str(), "listed-label", "agent"] {
            assert!(o.out.contains(want), "ls lacks {want}: {}", o.out);
        }
        let o = restact(&d, &[], None, &["--json", "--context", "main", "grant", "ls"]);
        assert_eq!(o.code, 0, "ls --json: {}", o.all());
        assert!(o.out.contains("listed-label"), "ls --json lacks the label: {}", o.out);
        assert_eq!(
            h.to("GET", "/act/tokens/grants")[0].header("authorization"),
            Some(format!("Bearer {USER_TOKEN}").as_str()),
            "ls auth"
        );
    }

    // 7. GrantRecord::parse refuses non-route grant ids without leaking id or secret.
    for bad in ["g;touch-pwned", "g/../x", "g x", "g?a=b", ""] {
        let text = record_toml_for("http://127.0.0.1:1", SECRET0, bad);
        let e = GrantRecord::parse(&text).unwrap_err().to_string();
        assert!(e.contains("grant id"), "{bad:?}: {e}");
        for leak in [bad, SECRET0] {
            assert!(leak.is_empty() || !e.contains(leak), "{bad:?}: the message shows {leak}: {e}");
        }
    }

    // 8. Damaged record is exit 2 for commands that read it and never prints its id.
    {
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
            assert_eq!(o.code, 2, "badid {args:?}: {}", o.all());
            assert!(!o.all().contains("touch-pwned"), "badid {args:?}: {}", o.all());
        }
        assert_eq!(grants_requests(&h), 0, "nothing is sent for a damaged record");
    }
}

// ---- a refused actor sees the grants that bind it ----------------------------------------------------

const TODAY_403: &str = "restact: the host refused the request (HTTP 403): delegation-bound\n";
/// 1_782_864_000 as the command prints times.
const EXPIRY: u64 = 1_782_864_000;
const EXPIRY_UTC: &str = "2026-07-01 00:00:00 UTC";

fn bound_problem(bound: Option<serde_json::Value>) -> serde_json::Value {
    let mut body = serde_json::json!({
        "type": "about:blank", "title": "Forbidden", "status": 403, "restact_code": "delegation-bound",
        "restact_verb": "", "detail": "SERVER-DETAIL-must-not-show", "restact_other": "SERVER-OTHER-must-not-show",
    });
    if let Some(b) = bound {
        body["restact_bound_by"] = b;
    }
    body
}

/// A delegation host that refuses the grants API `403` with `body`.
async fn refusing_host(body: serde_json::Value) -> restact::testing::MockHost {
    restact::testing::mock_router(move |req| {
        if req.method == "GET" && req.path == "/.well-known/restact" {
            let features = ["delegated-tokens".to_string(), "delegated-client-actors".to_string()];
            return restact::testing::json_reply(200, &discovery(&features));
        }
        (403, "content-type: application/problem+json\r\n".to_string(), body.to_string().into_bytes())
    })
    .await
}

/// `grant create` against a host that answers with `body`; the refusal must have been served.
async fn create_refused(tag: &str, body: serde_json::Value, json: bool) -> Out {
    let h = refusing_host(body).await;
    let d = Dir::new(tag);
    user_setup(&d, &h.url, true);
    let mut args = vec!["--context", "main", "grant", "create", "agent"];
    if json {
        args.insert(0, "--json");
    }
    let o = restact(&d, &[], None, &args);
    assert!(
        h.requests().iter().any(|r| r.method == "POST" && r.path == "/act/tokens/grants"),
        "{tag}: the refusal was never served: {}",
        o.all()
    );
    assert_eq!(o.code, 4, "{tag}: a 403 stays an auth failure: {}", o.all());
    o
}

fn entry(id: &str, expires_at: u64) -> serde_json::Value {
    serde_json::json!({"id": id, "expires_at": expires_at})
}

/// The id is shown on a line that also shows its expiry.
fn assert_shown(o: &Out, id: &str) {
    assert!(
        o.err.lines().any(|l| l.contains(id) && (l.contains(EXPIRY_UTC) || l.contains(&EXPIRY.to_string()))),
        "grant {id} and its expiry are not shown: {}",
        o.all()
    );
}

fn assert_no_server_text(o: &Out) {
    for leak in ["SERVER-DETAIL", "SERVER-OTHER", "HOSTILE", "\u{1b}", "\u{7}", "\u{202e}"] {
        assert!(!o.all().contains(leak), "server text {leak:?} is repeated: {:?}", o.all());
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_refused_actor_sees_the_one_grant_that_binds_it() {
    let o =
        create_refused("bound-one", bound_problem(Some(serde_json::json!([entry("bnd-one-1", EXPIRY)]))), false).await;
    assert!(o.err.contains("delegation-bound"), "{}", o.all());
    assert_shown(&o, "bnd-one-1");
    assert_no_server_text(&o);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_refused_actor_sees_every_grant_that_binds_it() {
    let list = serde_json::json!([entry("bnd-a.1", EXPIRY), entry("bnd_b~2", EXPIRY), entry("bnd-c-3", EXPIRY)]);
    let o = create_refused("bound-many", bound_problem(Some(list)), false).await;
    for id in ["bnd-a.1", "bnd_b~2", "bnd-c-3"] {
        assert_shown(&o, id);
    }
    assert_no_server_text(&o);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_malformed_entry_is_left_out_and_never_echoed() {
    use serde_json::json;
    let long = format!("HOSTILE{}", "a".repeat(4096));
    let list = json!([
        "HOSTILE-string", 7, null, ["HOSTILE-array"],
        {"expires_at": EXPIRY},
        {"id": "HOSTILE-no-time"},
        {"id": 12345, "expires_at": EXPIRY},
        {"id": "", "expires_at": EXPIRY},
        {"id": "..", "expires_at": EXPIRY},
        {"id": "HOSTILE with space", "expires_at": EXPIRY},
        {"id": "HOSTILE\nrestact: forged line", "expires_at": EXPIRY},
        {"id": "HOSTILE\u{1b}[31mred", "expires_at": EXPIRY},
        {"id": "HOSTILE\u{202e}", "expires_at": EXPIRY},
        {"id": "HOSTILE;touch-x", "expires_at": EXPIRY},
        {"id": long, "expires_at": EXPIRY},
        {"id": "HOSTILE-text-time", "expires_at": "HOSTILE\u{7}"},
        {"id": "HOSTILE-negative", "expires_at": -1},
        {"id": "HOSTILE-float", "expires_at": 1.5},
        {"id": "HOSTILE-object", "expires_at": {"at": "HOSTILE"}},
        {"id": "bnd-good-1", "expires_at": EXPIRY, "label": "HOSTILE-label"},
    ]);
    let o = create_refused("bound-hostile", bound_problem(Some(list)), false).await;
    assert_shown(&o, "bnd-good-1");
    assert!(!o.all().contains("forged line") && !o.all().contains("touch-x"), "{}", o.all());
    assert_no_server_text(&o);
    assert!(o.err.len() < 1024, "the refused entries leave no trace: {:?}", o.err);
}

#[tokio::test(flavor = "multi_thread")]
async fn the_largest_expiry_does_not_break_the_refusal() {
    // `create_refused` asserts the exit code, which a panic would change.
    let list = serde_json::json!([entry("bnd-max", u64::MAX), entry("bnd-next", EXPIRY)]);
    let o = create_refused("bound-max", bound_problem(Some(list)), false).await;
    assert_shown(&o, "bnd-next");
}

#[tokio::test(flavor = "multi_thread")]
async fn no_more_grants_are_shown_than_the_host_may_send() {
    let list: Vec<_> = (0..200).map(|n| entry(&format!("bnd{n:03}x"), EXPIRY)).collect();
    let o = create_refused("bound-flood", bound_problem(Some(serde_json::Value::Array(list))), false).await;
    for n in 0..16 {
        assert_shown(&o, &format!("bnd{n:03}x"));
    }
    for n in 16..200 {
        assert!(!o.all().contains(&format!("bnd{n:03}x")), "entry {n} is past the cap: {}", o.all());
    }
    assert!(o.err.lines().count() <= 20, "{}", o.err);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_refusal_that_names_no_grant_prints_as_before() {
    use serde_json::json;
    for (tag, bound) in [
        ("bound-absent", None),
        ("bound-empty", Some(json!([]))),
        ("bound-string", Some(json!("HOSTILE"))),
        ("bound-object", Some(json!({"id": "HOSTILE", "expires_at": EXPIRY}))),
        ("bound-all-bad", Some(json!([{"id": "HOSTILE x", "expires_at": EXPIRY}]))),
    ] {
        let o = create_refused(tag, bound_problem(bound), false).await;
        assert_eq!((o.out.as_str(), o.err.as_str()), ("", TODAY_403), "{tag}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn the_json_error_names_the_binding_grants_and_no_other_server_text() {
    let list = serde_json::json!([entry("bnd-json-1", EXPIRY), {"id": "HOSTILE x", "expires_at": EXPIRY}]);
    let o = create_refused("bound-json", bound_problem(Some(list)), true).await;
    let doc: serde_json::Value = serde_json::from_str(o.out.trim()).unwrap_or_else(|e| panic!("{e}: {}", o.all()));
    assert_eq!(doc["error"]["exit"], 4, "{doc}");
    assert!(doc.to_string().contains("bnd-json-1"), "{doc}");
    assert_no_server_text(&o);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_refused_grant_set_names_the_binding_grants() {
    let h = refusing_host(bound_problem(Some(serde_json::json!([entry("bnd-set-1", EXPIRY)])))).await;
    let d = Dir::new("bound-set");
    user_setup(&d, &h.url, true);
    let o = restact(&d, &[], None, &["--context", "main", "grant", "set", "some-grant-id", "--write"]);
    assert!(h.requests().iter().any(|r| r.method == "PATCH"), "the refusal was never served: {}", o.all());
    assert_eq!(o.code, 4, "{}", o.all());
    assert_shown(&o, "bnd-set-1");
}
