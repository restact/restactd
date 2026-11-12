//! Finds `.rs` files that no `mod` declaration reaches. rustc never reports such a file: it is not
//! compiled and its tests silently stop running. A line-based scan, no parser dependency; shared by
//! the host, cli and conformance layout tests.

#![allow(dead_code)] // each including test uses a subset

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

/// The `mod` declaration on `line`, if any: `(name, is_inline_block)`. Accepts same-line attributes
/// and a `pub`, `pub(crate)` or `pub(super)` prefix.
fn mod_decl(line: &str) -> Option<(&str, bool)> {
    let mut rest = line.trim();
    while rest.starts_with("#[") {
        rest = rest[rest.find(']')? + 1..].trim_start();
    }
    for vis in ["pub(crate) ", "pub(super) ", "pub "] {
        if let Some(r) = rest.strip_prefix(vis) {
            rest = r;
            break;
        }
    }
    let rest = rest.strip_prefix("mod ")?;
    let end = rest.find(|c: char| !(c.is_alphanumeric() || c == '_'))?;
    let (name, tail) = (&rest[..end], rest[end..].trim_start());
    if name.is_empty() {
        return None;
    }
    if tail.starts_with(';') {
        Some((name, false))
    } else if tail.starts_with('{') {
        Some((name, true))
    } else {
        None
    }
}

/// The value of a `#[path = "..."]` attribute on `line`, if it carries one.
fn path_attr(line: &str) -> Option<&str> {
    let rest = line.trim().strip_prefix("#[path")?.trim_start().strip_prefix('=')?.trim_start().strip_prefix('"')?;
    Some(&rest[..rest.find('"')?])
}

/// Net `{` minus `}` on `line`, ignoring string and char literals and `//` comments.
fn brace_delta(line: &str) -> i32 {
    let (mut delta, mut in_str) = (0, false);
    let c: Vec<char> = line.chars().collect();
    let mut i = 0;
    while i < c.len() {
        match c[i] {
            '\\' if in_str => i += 1,
            '"' => in_str = !in_str,
            '/' if !in_str && c.get(i + 1) == Some(&'/') => break,
            '\'' if !in_str && c.get(i + 2) == Some(&'\'') => i += 2,
            '\'' if !in_str && c.get(i + 1) == Some(&'\\') && c.get(i + 3) == Some(&'\'') => i += 3,
            '{' if !in_str => delta += 1,
            '}' if !in_str => delta -= 1,
            _ => {}
        }
        i += 1;
    }
    delta
}

/// File modules `text` declares at its top level: `(name, #[path] value)`. Inline `mod x { ... }`
/// blocks map to no file and are skipped whole.
fn file_mods(text: &str) -> Vec<(String, Option<String>)> {
    let (mut out, mut pending, mut depth, mut block_comment) = (Vec::new(), None::<String>, 0i32, false);
    for raw in text.lines() {
        let line = raw.trim();
        if block_comment {
            block_comment = !line.contains("*/");
            continue;
        }
        if line.starts_with("/*") {
            block_comment = !line.contains("*/");
            continue;
        }
        if depth > 0 {
            depth += brace_delta(line);
            continue;
        }
        if let Some(p) = path_attr(line) {
            pending = Some(p.to_string());
        }
        match mod_decl(line) {
            Some((name, false)) => out.push((name.to_string(), pending.take().or_else(|| path_attr(line).map(str::to_string)))),
            Some((_, true)) => {
                pending = None;
                depth = brace_delta(line).max(0);
            }
            None if !line.starts_with("#[") && !line.starts_with("//") && !line.is_empty() => pending = None,
            None => {}
        }
    }
    out
}

/// Where a `mod name;` declared in `file` lives; `None` when neither candidate exists.
fn resolve(file: &Path, name: &str, path: Option<&str>) -> Option<PathBuf> {
    let parent = file.parent()?;
    if let Some(p) = path {
        // `#[path]` on a file module is relative to the declaring file's directory.
        return Some(parent.join(p)).filter(|p| p.is_file());
    }
    let stem = file.file_stem()?.to_str()?;
    let owns_dir = matches!(stem, "lib" | "main" | "mod") || file.parent().is_some_and(|d| d.file_name().is_some_and(|n| n == "bin"));
    let dir = if owns_dir { parent.to_path_buf() } else { parent.join(stem) };
    [dir.join(format!("{name}.rs")), dir.join(name).join("mod.rs")].into_iter().find(|p| p.is_file())
}

fn walk(root: &Path, reached: &mut BTreeSet<PathBuf>, unresolved: &mut Vec<String>, strict: bool) {
    let Ok(root) = root.canonicalize() else { return };
    if !reached.insert(root.clone()) {
        return;
    }
    let text = std::fs::read_to_string(&root).unwrap_or_default();
    for (name, path) in file_mods(&text) {
        match resolve(&root, &name, path.as_deref()) {
            Some(child) => walk(&child, reached, unresolved, strict),
            None if strict => unresolved.push(format!("{}: `mod {name};` names no file", root.display())),
            None => {}
        }
    }
}

fn rs_files(dir: &Path, out: &mut Vec<PathBuf>) {
    for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let p = e.path();
        if p.is_dir() {
            rs_files(&p, out);
        } else if p.extension().is_some_and(|x| x == "rs") {
            out.push(p);
        }
    }
}

/// Every problem under `src`: `.rs` files no declaration reaches from the crate roots (`lib.rs`,
/// `main.rs`, `bin/`, plus `extra_roots`, e.g. integration tests that `#[path]`-include a src file),
/// and `mod x;` lines naming a missing file.
pub fn orphans(src: &Path, extra_roots: &[PathBuf]) -> Vec<String> {
    let mut all = Vec::new();
    rs_files(src, &mut all);
    let (mut reached, mut problems) = (BTreeSet::new(), Vec::new());
    for name in ["lib.rs", "main.rs"] {
        walk(&src.join(name), &mut reached, &mut problems, true);
    }
    let mut bins = Vec::new();
    rs_files(&src.join("bin"), &mut bins);
    for b in &bins {
        walk(b, &mut reached, &mut problems, true);
    }
    for r in extra_roots {
        walk(r, &mut reached, &mut problems, false);
    }
    for f in all {
        let canon = f.canonicalize().unwrap_or_else(|_| f.clone());
        if !reached.contains(&canon) {
            problems.push(format!("{}: no `mod` or `#[path]` declaration reaches this file", f.strip_prefix(src).unwrap_or(&f).display()));
        }
    }
    problems.sort();
    problems
}

/// The `.rs` files of `tests_dir` (one level), for `orphans`'s `extra_roots`.
pub fn integration_roots(tests_dir: &Path) -> Vec<PathBuf> {
    let mut v = Vec::new();
    for e in std::fs::read_dir(tests_dir).into_iter().flatten().flatten() {
        let p = e.path();
        if p.is_file() && p.extension().is_some_and(|x| x == "rs") {
            v.push(p);
        }
    }
    v
}

/// Fixture trees proving the scan sees each declaration shape and still flags a real orphan.
pub fn self_check() -> std::io::Result<()> {
    let base = std::env::temp_dir().join(format!("1366-modtree-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    let write = |rel: &str, body: &str| -> std::io::Result<()> {
        let p = base.join(rel);
        if let Some(dir) = p.parent() {
            std::fs::create_dir_all(dir)?;
        }
        std::fs::write(p, body)
    };
    write("lib.rs", "pub mod a;\n#[cfg(test)]\nmod tests;\npub(crate) mod plain;\nmod inline {\n    mod not_a_file;\n    fn f() { let _ = \"}\"; }\n}\n#[path = \"odd/name.rs\"]\nmod renamed;\n/*\nmod commented;\n*/\n")?;
    write("a.rs", "mod b;\n")?;
    write("a/b.rs", "")?;
    write("tests.rs", "#[cfg(all(test, feature = \"x\"))] mod t1;\npub(crate) mod t2;\n")?;
    write("tests/t1.rs", "")?;
    write("tests/t2.rs", "#[path = \"t3.rs\"]\nmod t3_renamed;\n")?;
    write("tests/t3.rs", "")?;
    write("plain/mod.rs", "")?;
    write("odd/name.rs", "")?;
    write("orphan.rs", "")?;
    write("a/orphan_nested.rs", "")?;
    write("commented.rs", "")?;
    write("tests/t4.rs", "")?;
    let got = orphans(&base, &[]);
    let _ = std::fs::remove_dir_all(&base);
    let want = ["a/orphan_nested.rs", "commented.rs", "orphan.rs", "tests/t4.rs"];
    assert_eq!(got.len(), want.len(), "scan result: {got:#?}");
    for (g, w) in got.iter().zip(want) {
        assert!(g.starts_with(w), "expected {w} flagged, got {g}");
    }
    Ok(())
}
