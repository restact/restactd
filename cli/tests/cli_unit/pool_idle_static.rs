//! The client's connection pool drops idle connections before the host's header-read deadline
//! (which doubles as the keep-alive idle close) can close them under a reused request, so no
//! request ever rides a connection the host is closing. reqwest exposes no getter for the pool
//! setting, so this is a source scan: the pin is the constant, its use, and the set of client
//! construction sites, so a new site gets reviewed instead of silently skipping the setting.
//! Run with `cargo test -p restact --test pool_idle_static`.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::path::{Path, PathBuf};

fn src_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("src")
}

fn rs_files(dir: &Path, out: &mut Vec<PathBuf>) {
    for e in std::fs::read_dir(dir).unwrap() {
        let p = e.unwrap().path();
        if p.is_dir() {
            rs_files(&p, out);
        } else if p.extension().is_some_and(|x| x == "rs") {
            out.push(p);
        }
    }
}

/// The file's lines with whole-line comments dropped, so a doc line naming a call cannot match.
fn code_lines(text: &str) -> Vec<&str> {
    text.lines().filter(|l| !l.trim_start().starts_with("//")).collect()
}

fn count(text: &str, needle: &str) -> usize {
    code_lines(text).iter().map(|l| l.matches(needle).count()).sum()
}

#[test]
fn the_pool_idle_timeout_is_fifty_seconds_and_applied() {
    let host = std::fs::read_to_string(src_root().join("host.rs")).unwrap();
    let decl = code_lines(&host)
        .into_iter()
        .find(|l| l.contains("const POOL_IDLE_TIMEOUT"))
        .expect("cli/src/host.rs defines no POOL_IDLE_TIMEOUT constant");
    assert!(
        decl.contains("Duration::from_secs(50)"),
        "POOL_IDLE_TIMEOUT must be 50 s (10 s under the host's header-read deadline floor of 60 s): {decl}"
    );
    assert!(
        count(&host, ".pool_idle_timeout(") >= 1,
        "build_client must apply the pool idle timeout with .pool_idle_timeout("
    );
}

#[test]
fn client_construction_sites_are_exactly_the_reviewed_ones() {
    let mut files = Vec::new();
    rs_files(&src_root(), &mut files);
    let mut sites: Vec<(String, usize)> = Vec::new();
    for f in &files {
        let text = std::fs::read_to_string(f).unwrap();
        let n = count(&text, "reqwest::Client::builder()");
        if n > 0 {
            sites.push((f.strip_prefix(src_root()).unwrap().display().to_string(), n));
        }
        // A default-built client skips the pool setting; the builder in host.rs is the way in. The
        // crate's own `Client::new` wrapper is not reqwest's, so only the qualified forms are banned.
        for banned in
            ["reqwest::Client::new(", "reqwest::Client::default(", "reqwest::ClientBuilder::new(", "reqwest::get("]
        {
            assert_eq!(count(&text, banned), 0, "{} builds a client with {banned}", f.display());
        }
    }
    sites.sort();
    assert_eq!(
        sites,
        vec![("client.rs".to_string(), 2), ("host.rs".to_string(), 1)],
        "a new reqwest client construction site needs review: does it set the pool idle timeout?"
    );
}
