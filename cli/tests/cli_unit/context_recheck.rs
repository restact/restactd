//! A stored token is used only while its context still names the URL the command resolved.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use crate::grant_support::Dir;
use restact::config::{
    check_context_unchanged, credentials_path, load_token, save_credentials, Credentials, Target, TokenSource,
};

const RESOLVED: &str = "http://127.0.0.1:1/";

fn check(tag: &str, config: &str) -> anyhow::Result<()> {
    let d = Dir::new(tag);
    std::fs::write(d.config(), config).unwrap();
    check_context_unchanged(&d.config(), "x", RESOLVED)
}

fn refused(tag: &str, config: &str) {
    let e = check(tag, config).unwrap_err().to_string();
    assert!(e.contains("changed") && e.contains("run it again"), "{e}");
}

#[test]
fn a_context_with_the_resolved_url_passes() {
    check("recheck-same", "[contexts.x]\nurl = \"http://127.0.0.1:1\"\n").unwrap();
}

#[test]
fn a_context_with_another_url_is_refused() {
    refused("recheck-port", "[contexts.x]\nurl = \"http://127.0.0.1:2\"\n");
    refused("recheck-path", "[contexts.x]\nurl = \"http://127.0.0.1:1/api\"\n");
}

#[test]
fn a_context_that_is_gone_is_refused() {
    refused("recheck-gone", "[contexts.y]\nurl = \"http://127.0.0.1:1\"\n");
}

/// What `load_token` gives a command that resolved context `x` at `RESOLVED`, while the config names `url`.
fn loaded(tag: &str, url: &str, env: Option<&str>) -> anyhow::Result<Option<(String, TokenSource)>> {
    let d = Dir::new(tag);
    std::fs::write(d.config(), format!("[contexts.x]\nurl = \"{url}\"\n")).unwrap();
    let mut creds = Credentials::default();
    creds.set("x", "stored-token");
    save_credentials(&credentials_path(&d.config()), &creds).unwrap();
    let target = Target { url: RESOLVED.into(), context: Some("x".into()), allow_plaintext: false, is_default: false };
    load_token(Some(&d.config()), &target, env)
}

#[test]
fn a_stored_token_is_loaded_only_while_its_context_keeps_the_url() {
    let same = loaded("load-same", RESOLVED, None).unwrap();
    assert!(matches!(same, Some((_, TokenSource::Stored))));
    let e = loaded("load-moved", "http://127.0.0.1:2", None).unwrap_err().to_string();
    assert!(e.contains("changed") && e.contains("run it again"), "{e}");
}

#[test]
fn an_environment_token_does_not_depend_on_the_context() {
    let env = loaded("load-env", "http://127.0.0.1:2", Some("env-token")).unwrap();
    assert!(matches!(env, Some((_, TokenSource::Env))));
}
