//! A stored token is used only while its context still names the URL the command resolved.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use crate::grant_support::Dir;
use restact::config::check_context_unchanged;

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
