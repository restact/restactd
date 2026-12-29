//! restact#799 (ADR-0133): library code never calls `CryptoProvider::install_default()`. Only a
//! binary `main` may. Scans the client and host sources (code lines, not comments).
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::path::{Path, PathBuf};

fn walk(dir: &Path, out: &mut Vec<PathBuf>) {
    for e in std::fs::read_dir(dir).unwrap() {
        let p = e.unwrap().path();
        if p.is_dir() {
            walk(&p, out);
        } else if p.extension().is_some_and(|x| x == "rs") {
            out.push(p);
        }
    }
}

#[test]
fn no_library_source_calls_install_default() {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("..");
    let mut files = Vec::new();
    walk(&root.join("cli/src"), &mut files);
    walk(&root.join("host/src"), &mut files);
    assert!(files.len() > 20, "scan found too few sources ({}); wrong root?", files.len());
    let mut hits = Vec::new();
    for f in files {
        let rel = f.strip_prefix(&root).unwrap().to_string_lossy().replace('\\', "/");
        if rel == "cli/src/main.rs" || rel == "host/src/main.rs" {
            continue;
        }
        for (i, l) in std::fs::read_to_string(&f).unwrap().lines().enumerate() {
            if l.trim_start().starts_with("//") {
                continue;
            }
            if l.contains("install_default") {
                hits.push(format!("{rel}:{}: {}", i + 1, l.trim()));
            }
        }
    }
    assert!(hits.is_empty(), "library code installs a process-wide provider:\n{}", hits.join("\n"));
}
