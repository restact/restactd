//! Finds `.rs` files that no `mod` declaration reaches. rustc never reports such a file: it is not
//! compiled and its tests silently stop running. A small lexer plus an item scan, no parser
//! dependency; shared by the host, cli and conformance layout tests. Not followed: a `mod` produced
//! by a macro, and `include!` with a non-literal path (a file reached only that way is reported).

#![allow(dead_code)] // each including test uses a subset

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, PartialEq)]
enum Tok {
    Ident(String),
    Str(String),
    Punct(char),
}

/// Tokens of `text` with comments (nested block comments included) dropped and string, raw-string and
/// char literals folded into one token, so text inside them is never read as code.
fn lex(text: &str) -> Vec<Tok> {
    let c: Vec<char> = text.chars().collect();
    let (mut i, mut out) = (0, Vec::new());
    let is_start = |ch: char| ch.is_alphabetic() || ch == '_';
    while i < c.len() {
        let ch = c[i];
        if ch.is_whitespace() {
            i += 1;
        } else if ch == '/' && c.get(i + 1) == Some(&'/') {
            while i < c.len() && c[i] != '\n' {
                i += 1;
            }
        } else if ch == '/' && c.get(i + 1) == Some(&'*') {
            let mut depth = 0;
            while i < c.len() {
                if c[i] == '/' && c.get(i + 1) == Some(&'*') {
                    depth += 1;
                    i += 2;
                } else if c[i] == '*' && c.get(i + 1) == Some(&'/') {
                    depth -= 1;
                    i += 2;
                    if depth == 0 {
                        break;
                    }
                } else {
                    i += 1;
                }
            }
        } else if ch == '"' || ((ch == 'r' || ch == 'b') && raw_or_byte_string_start(&c, i).is_some()) {
            let (hashes, raw, body) = raw_or_byte_string_start(&c, i).unwrap_or((0, false, i + 1));
            i = body;
            let mut s = String::new();
            while i < c.len() {
                if !raw && c[i] == '\\' {
                    i += 2;
                    continue;
                }
                if c[i] == '"' && c[i + 1..].iter().take(hashes).filter(|&&h| h == '#').count() == hashes {
                    i += 1 + hashes;
                    break;
                }
                s.push(c[i]);
                i += 1;
            }
            out.push(Tok::Str(s));
        } else if ch == '\'' {
            // A char literal closes within a few characters; otherwise it is a lifetime tick.
            if c.get(i + 1) == Some(&'\\') {
                // Start past the escaped character, so `'\''` closes on its own second quote.
                i += 3;
                while i < c.len() && c[i] != '\'' {
                    i += 1;
                }
                i += 1;
            } else if c.get(i + 2) == Some(&'\'') {
                i += 3;
            } else {
                i += 1;
            }
        } else if is_start(ch) {
            let raw_ident = ch == 'r' && c.get(i + 1) == Some(&'#') && c.get(i + 2).is_some_and(|&n| is_start(n));
            if raw_ident {
                i += 2;
            }
            let start = i;
            while i < c.len() && (c[i].is_alphanumeric() || c[i] == '_') {
                i += 1;
            }
            out.push(Tok::Ident(c[start..i].iter().collect()));
        } else {
            out.push(Tok::Punct(ch));
            i += 1;
        }
    }
    out
}

/// For `r"..."`, `r#"..."#`, `b"..."`, `br#"..."#` at `i`: `(hash count, is raw, index of the body)`.
fn raw_or_byte_string_start(c: &[char], i: usize) -> Option<(usize, bool, usize)> {
    let mut j = i;
    if c[j] == 'b' {
        j += 1;
    }
    let raw = c.get(j) == Some(&'r');
    if raw {
        j += 1;
    }
    let mut hashes = 0;
    while raw && c.get(j) == Some(&'#') {
        hashes += 1;
        j += 1;
    }
    (c.get(j) == Some(&'"') && (raw || j > i)).then_some((hashes, raw, j + 1))
}

#[derive(Debug)]
enum Decl {
    /// `mod name;`, with its `#[path]` value and the inline modules it sits in.
    File { name: String, path: Option<String>, alts: Vec<String>, inline: Vec<String> },
    /// `include!("lit")` with the inline modules it sits in.
    Include { path: String, inline: Vec<String> },
}

/// The `path = "..."` carried by an attribute body: `(false, p)` for `#[path = p]`, `(true, p)` for one
/// inside `cfg_attr(...)`, which applies only when its predicate holds.
fn attr_path(body: &[Tok]) -> Option<(bool, String)> {
    let conditional = match body.first()? {
        Tok::Ident(h) if h == "path" => false,
        Tok::Ident(h) if h == "cfg_attr" => true,
        _ => return None,
    };
    body.windows(3).find_map(|w| match w {
        [Tok::Ident(p), Tok::Punct('='), Tok::Str(s)] if p == "path" => Some((conditional, s.clone())),
        _ => None,
    })
}

/// Index just past the group opened at `toks[i]` (`{`, `(` or `[`).
fn skip_group(toks: &[Tok], mut i: usize) -> usize {
    let mut depth = 0;
    while i < toks.len() {
        match toks[i] {
            Tok::Punct('{' | '(' | '[') => depth += 1,
            Tok::Punct('}' | ')' | ']') => {
                depth -= 1;
                if depth == 0 {
                    return i + 1;
                }
            }
            _ => {}
        }
        i += 1;
    }
    i
}

/// Declarations at item level. Every other `{}` body (fns, impls, `macro_rules!`) is skipped whole; an inline
/// `mod x { ... }` is entered, because a file module inside it resolves under `x/`.
fn scan(toks: &[Tok], i: &mut usize, inline: &mut Vec<String>, out: &mut Vec<Decl>) {
    let (mut path, mut alts): (Option<String>, Vec<String>) = (None, Vec::new());
    while *i < toks.len() {
        match &toks[*i] {
            Tok::Punct('}') => return,
            Tok::Punct('#') => {
                let mut j = *i + 1;
                if toks.get(j) == Some(&Tok::Punct('!')) {
                    j += 1;
                }
                if toks.get(j) == Some(&Tok::Punct('[')) {
                    let end = skip_group(toks, j);
                    // An attribute left unclosed at end of file has no body.
                    match attr_path(toks.get(j + 1..end.saturating_sub(1)).unwrap_or(&[])) {
                        Some((false, p)) => path = Some(p),
                        Some((true, p)) => alts.push(p),
                        None => {}
                    }
                    *i = end;
                    continue;
                }
            }
            Tok::Ident(k) if k == "mod" => {
                if let (Some(Tok::Ident(name)), Some(next)) = (toks.get(*i + 1), toks.get(*i + 2)) {
                    match next {
                        Tok::Punct(';') => {
                            out.push(Decl::File {
                                name: name.clone(),
                                path: path.take(),
                                alts: std::mem::take(&mut alts),
                                inline: inline.clone(),
                            });
                            *i += 3;
                            continue;
                        }
                        Tok::Punct('{') => {
                            inline.push(path.take().unwrap_or_else(|| name.clone()));
                            *i += 3;
                            scan(toks, i, inline, out);
                            inline.pop();
                            *i += 1;
                            continue;
                        }
                        _ => {}
                    }
                }
            }
            Tok::Ident(k) if k == "include" && toks.get(*i + 1) == Some(&Tok::Punct('!')) => {
                if let (Some(Tok::Punct('(')), Some(Tok::Str(p))) = (toks.get(*i + 2), toks.get(*i + 3)) {
                    out.push(Decl::Include { path: p.clone(), inline: inline.clone() });
                }
            }
            Tok::Punct('{' | '(' | '[') => {
                let braces = toks[*i] == Tok::Punct('{');
                *i = skip_group(toks, *i);
                if braces {
                    path = None;
                    alts.clear();
                }
                continue;
            }
            Tok::Punct(';') => {
                path = None;
                alts.clear();
            }
            _ => {}
        }
        *i += 1;
    }
}

/// Declarations in `file`, with the declarations of any `include!`d file spliced in.
fn decls_of(file: &Path, reached: &mut BTreeSet<PathBuf>) -> Vec<Decl> {
    let toks = lex(&std::fs::read_to_string(file).unwrap_or_default());
    let (mut raw, mut i) = (Vec::new(), 0);
    scan(&toks, &mut i, &mut Vec::new(), &mut raw);
    let mut out = Vec::new();
    for d in raw {
        match d {
            Decl::Include { path, inline } => {
                let target = file.parent().map(|p| p.join(&path)).and_then(|p| p.canonicalize().ok());
                if let Some(t) = target.filter(|t| reached.insert(t.clone())) {
                    for inner in decls_of(&t, reached) {
                        out.push(match inner {
                            Decl::File { name, path, alts, inline: more } => {
                                Decl::File { name, path, alts, inline: [inline.clone(), more].concat() }
                            }
                            Decl::Include { path, inline: more } => {
                                Decl::Include { path, inline: [inline.clone(), more].concat() }
                            }
                        });
                    }
                }
            }
            file_decl => out.push(file_decl),
        }
    }
    out
}

/// A crate root, or a file loaded through `#[path]` or as `mod.rs`, resolves its child modules beside
/// itself (`dir` = its parent); any other `a.rs` resolves them under `a/`.
fn walk(
    file: &Path,
    dir: &Path,
    reached: &mut BTreeSet<PathBuf>,
    unresolved: &mut Vec<(PathBuf, String)>,
    strict: bool,
) {
    let Ok(file) = file.canonicalize() else { return };
    if !reached.insert(file.clone()) {
        return;
    }
    for d in decls_of(&file, reached) {
        let Decl::File { name, path, alts, inline } = d else { continue };
        let under_inline = inline.iter().fold(dir.to_path_buf(), |p, s| p.join(s));
        // `#[path]` is relative to the declaring file's directory, or to the inline module's directory inside one.
        let base = if inline.is_empty() {
            file.parent().map(Path::to_path_buf).unwrap_or_default()
        } else {
            under_inline.clone()
        };
        let via_path = |p: &String| {
            Some(base.join(p))
                .filter(|f| f.is_file())
                .map(|f| (f.parent().map(Path::to_path_buf).unwrap_or_default(), f))
        };
        // `name.rs` and `name/mod.rs` both resolve their own children under `name/`.
        let by_name = || {
            [under_inline.join(format!("{name}.rs")), under_inline.join(&name).join("mod.rs")]
                .into_iter()
                .find(|f| f.is_file())
                .map(|f| (under_inline.join(&name), f))
        };
        // A `cfg_attr` path applies only under its predicate, so the default file stays a candidate too.
        let mut found: Vec<(PathBuf, PathBuf)> = alts.iter().filter_map(via_path).collect();
        found.extend(match &path {
            Some(p) => via_path(p),
            None => by_name(),
        });
        if found.is_empty() && strict {
            unresolved.push((file.clone(), name));
        }
        for (child_dir, f) in found {
            walk(&f, &child_dir, reached, unresolved, strict);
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

/// Cargo's binary targets under `src/bin/`: `*.rs` and `*/main.rs`, nothing deeper.
fn bin_roots(src: &Path) -> Vec<PathBuf> {
    let mut v = Vec::new();
    for e in std::fs::read_dir(src.join("bin")).into_iter().flatten().flatten() {
        let p = e.path();
        if p.is_file() && p.extension().is_some_and(|x| x == "rs") {
            v.push(p);
        } else if p.join("main.rs").is_file() {
            v.push(p.join("main.rs"));
        }
    }
    v
}

/// Every problem under `src`: `.rs` files no declaration reaches from the crate roots (`lib.rs`,
/// `main.rs`, the `bin/` targets, plus `extra_roots`, e.g. integration tests that `#[path]`-include a
/// src file), and `mod x;` lines naming a missing file.
pub fn orphans(src: &Path, extra_roots: &[PathBuf]) -> Vec<String> {
    let src = src.canonicalize().unwrap_or_else(|_| src.to_path_buf());
    let mut all = Vec::new();
    rs_files(&src, &mut all);
    let (mut reached, mut unresolved) = (BTreeSet::new(), Vec::new());
    let mut roots: Vec<PathBuf> = ["lib.rs", "main.rs"].iter().map(|n| src.join(n)).collect();
    roots.extend(bin_roots(&src));
    for r in &roots {
        if let Some(dir) = r.parent() {
            walk(r, dir, &mut reached, &mut unresolved, true);
        }
    }
    for r in extra_roots {
        if let Some(dir) = r.parent() {
            walk(r, dir, &mut reached, &mut Vec::new(), false);
        }
    }
    let rel = |p: &Path| p.strip_prefix(&src).unwrap_or(p).display().to_string();
    let mut problems: Vec<String> =
        unresolved.iter().map(|(f, n)| format!("{}: `mod {n};` names no file", rel(f))).collect();
    for f in all {
        let canon = f.canonicalize().unwrap_or_else(|_| f.clone());
        if !reached.contains(&canon) {
            problems.push(format!(
                "{}: no `mod` or `#[path]` declaration reaches this file (or it is declared in a form this scan does not follow: a macro-generated `mod`, `include!` with a non-literal path; then extend mod_tree.rs)",
                rel(&canon)
            ));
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
        } else if p.is_dir() {
            let main = p.join("main.rs");
            if main.is_file() {
                v.push(main);
            }
        }
    }
    v
}

/// Fixture trees proving the scan sees each declaration shape, flags a real orphan and reports a
/// declaration that names no file.
pub fn self_check() -> std::io::Result<()> {
    let base = std::env::temp_dir().join(format!("restact-mod-tree-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    let write = |rel: &str, body: &str| -> std::io::Result<()> {
        let p = base.join(rel);
        if let Some(dir) = p.parent() {
            std::fs::create_dir_all(dir)?;
        }
        std::fs::write(p, body)
    };
    // Tree A: every shape that must count as declared, and every shape that must not.
    write(
        "a/lib.rs",
        "pub mod a;\n#[cfg(test)]\nmod tests;\npub(crate) mod plain;\npub(in crate) mod vis;\nmod r#type;\nmod p1; mod p2;\n\
         mod skipped\n{\n    fn f() { let _ = \"mod ghost_in_fn;\"; }\n}\n\
         mod outer { pub mod inner; }\n\
         #[path = \"imp/store_impl.rs\"]\npub mod store;\n\
         #[cfg(test)] #[path = \"same_line.rs\"] mod same;\n\
         #[cfg_attr(test, path = \"cfg_attr_target.rs\")]\nmod cfgattr;\n\
         include!(\"inc.rs\");\n\
         /* /* nested */\nmod ghost_comment;\n*/\n\
         const S: &str = \"\nmod ghost_string;\n\";\n\
         macro_rules! m { () => { mod ghost_macro; }; }\n\
         const R: &str = r#\"x\" mod ghost_raw; \"#;\n\
         fn q(c: char) -> bool { matches!(c, '\\''|'\"') }\n\
         const E: [char; 2] = ['\\'','\"'];\n\
         mod after_quote;\n\
         #[cfg_attr(unix, path = \"u.rs\")]\n#[cfg_attr(windows, path = \"w.rs\")]\nmod sys;\n",
    )?;
    write("a/a.rs", "mod b;\nmod inl { #[path = \"x.rs\"] mod y; }\n")?;
    write("a/a/b.rs", "")?;
    write("a/a/inl/x.rs", "")?;
    write("a/tests.rs", "#[cfg(all(test, feature = \"x\"))] mod t1;\npub(crate) mod t2;\n")?;
    write("a/tests/t1.rs", "")?;
    write("a/tests/t2.rs", "#[path = \"t3.rs\"]\nmod t3_renamed;\n")?;
    write("a/tests/t3.rs", "")?;
    for f in [
        "plain/mod.rs",
        "vis.rs",
        "type.rs",
        "p1.rs",
        "p2.rs",
        "outer/inner.rs",
        "same_line.rs",
        "cfg_attr_target.rs",
        "cfgattr.rs",
        "after_quote.rs",
        "u.rs",
        "w.rs",
        "fromincl.rs",
        "bin/multi/m.rs",
    ] {
        write(&format!("a/{f}"), "")?;
    }
    write("a/imp/store_impl.rs", "pub mod helpers;\n")?;
    write("a/imp/helpers.rs", "")?;
    write("a/inc.rs", "mod fromincl;\n")?;
    write("a/bin/tool.rs", "mod inner_bin;\n")?;
    write("a/bin/inner_bin/mod.rs", "")?;
    write("a/bin/multi/main.rs", "mod m;\n")?;
    for f in [
        "orphan.rs",
        "a/orphan_nested.rs",
        "ghost_comment.rs",
        "ghost_string.rs",
        "ghost_macro.rs",
        "ghost_raw.rs",
        "ghost_in_fn.rs",
        "tests/t4.rs",
        "bin/multi/extra.rs",
        "bin/deep/inner.rs",
    ] {
        write(&format!("a/{f}"), "")?;
    }
    let got = orphans(&base.join("a"), &[]);
    let want = [
        "a/orphan_nested.rs",
        "bin/deep/inner.rs",
        "bin/multi/extra.rs",
        "ghost_comment.rs",
        "ghost_in_fn.rs",
        "ghost_macro.rs",
        "ghost_raw.rs",
        "ghost_string.rs",
        "orphan.rs",
        "tests/t4.rs",
    ];
    // Tree B: a missing file, and a src file reached only through an integration-test root.
    write("b/src/lib.rs", "mod gone;\n")?;
    write("b/src/via_test.rs", "mod child;\n")?;
    write("b/src/child.rs", "")?;
    write("b/tests/foo.rs", "mod support;\n")?;
    write("b/tests/support/mod.rs", "#[path = \"../../src/via_test.rs\"]\nmod v;\n")?;
    // Tree C: an attribute left unclosed at the end of a file must not panic the scan.
    write("c/lib.rs", "mod u;\n")?;
    write("c/u.rs", "mod w;\n#[")?;
    write("c/u/w.rs", "")?;
    let unclosed = orphans(&base.join("c"), &[]);
    let without_roots = orphans(&base.join("b/src"), &[]);
    let with_roots = orphans(&base.join("b/src"), &integration_roots(&base.join("b/tests")));
    let _ = std::fs::remove_dir_all(&base);
    assert_eq!(got.len(), want.len(), "scan result: {got:#?}");
    for (g, w) in got.iter().zip(want) {
        assert!(g.starts_with(&format!("{w}: ")), "expected {w} flagged, got {g}");
    }
    assert!(
        without_roots.iter().any(|p| p.contains("child.rs") || p.contains("via_test.rs")),
        "an integration-only file must be flagged without extra roots: {without_roots:#?}"
    );
    assert_eq!(with_roots.len(), 1, "only the missing file is left with extra roots: {with_roots:#?}");
    assert!(with_roots[0].starts_with("lib.rs: `mod gone;` names no file"), "{with_roots:#?}");
    assert!(unclosed.is_empty(), "{unclosed:#?}");
    Ok(())
}
