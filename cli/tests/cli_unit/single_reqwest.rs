//! restact#513: one reqwest version across the workspace. `Cargo.lock` carrying two majors means
//! the client crates ship a second HTTP stack and `cargo deny`'s duplicate check fires. Reads the
//! workspace lockfile, so it needs no network and no `cargo tree`.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::path::PathBuf;

fn lock_text() -> String {
    let p = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../Cargo.lock");
    std::fs::read_to_string(&p).unwrap_or_else(|e| panic!("read {}: {e}", p.display()))
}

#[test]
fn the_lockfile_carries_exactly_one_reqwest_version() {
    let lock = lock_text();
    let mut versions = Vec::new();
    for block in lock.split("[[package]]") {
        let mut name = None;
        let mut version = None;
        for l in block.lines() {
            if let Some(v) = l.strip_prefix("name = ") {
                name = Some(v.trim_matches('"').to_string());
            } else if let Some(v) = l.strip_prefix("version = ") {
                version = Some(v.trim_matches('"').to_string());
            }
        }
        if name.as_deref() == Some("reqwest") {
            versions.push(version.unwrap_or_default());
        }
    }
    assert!(!versions.is_empty(), "the lockfile has no reqwest at all; the parser is wrong");
    assert_eq!(
        versions.len(),
        1,
        "one reqwest version across the client crates and the host, found {versions:?}"
    );
}

#[test]
fn the_cli_manifest_names_the_same_reqwest_major_as_the_host() {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("..");
    let major = |rel: &str| -> String {
        let t = std::fs::read_to_string(root.join(rel)).unwrap();
        let line = t
            .lines()
            .find(|l| l.trim_start().starts_with("reqwest = "))
            .unwrap_or_else(|| panic!("{rel} has no reqwest dependency line"));
        let v = line.split("version = \"").nth(1).unwrap().split('"').next().unwrap();
        v.split('.').take(2).collect::<Vec<_>>().join(".")
    };
    assert_eq!(major("cli/Cargo.toml"), major("host/Cargo.toml"));
}
