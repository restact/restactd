//! restact#425: a source scan behind `public_text_425.rs`. The black-box tests only reach the
//! strings they can trigger, so this one reads every string literal in the host and client
//! sources (test code excluded) and refuses a design-record id, an issue number or a bare
//! decision id such as `(D5)`. Ids stay in comments.
//!
//! Run with `cargo test -p restactd --test public_text_425_scan`.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::path::{Path, PathBuf};

/// Every string literal in `src` (plain, byte and raw), with its 1-based line. Comments are
/// skipped, `//` inside a string is not a comment, and char literals are not mistaken for
/// the start of a string.
fn string_literals(src: &str) -> Vec<(usize, String)> {
    let b: Vec<char> = src.chars().collect();
    let mut out = Vec::new();
    let (mut i, mut line) = (0usize, 1usize);
    while i < b.len() {
        let c = b[i];
        if c == '\n' {
            line += 1;
            i += 1;
        } else if c == '/' && b.get(i + 1) == Some(&'/') {
            while i < b.len() && b[i] != '\n' {
                i += 1;
            }
        } else if c == '/' && b.get(i + 1) == Some(&'*') {
            let mut depth = 0;
            while i < b.len() {
                if b[i] == '/' && b.get(i + 1) == Some(&'*') {
                    depth += 1;
                    i += 2;
                } else if b[i] == '*' && b.get(i + 1) == Some(&'/') {
                    depth -= 1;
                    i += 2;
                    if depth == 0 {
                        break;
                    }
                } else {
                    if b[i] == '\n' {
                        line += 1;
                    }
                    i += 1;
                }
            }
        } else if (c == 'r' || (c == 'b' && b.get(i + 1) == Some(&'r')))
            && (i == 0 || !(b[i - 1].is_alphanumeric() || b[i - 1] == '_'))
            && {
                let mut j = i + if c == 'b' { 2 } else { 1 };
                while b.get(j) == Some(&'#') {
                    j += 1;
                }
                b.get(j) == Some(&'"')
            }
        {
            let mut j = i + if c == 'b' { 2 } else { 1 };
            let mut hashes = 0;
            while b[j] == '#' {
                hashes += 1;
                j += 1;
            }
            j += 1;
            let start = j;
            let close: Vec<char> = std::iter::once('"').chain(std::iter::repeat_n('#', hashes)).collect();
            while j < b.len() && b[j..].len() >= close.len() && b[j..j + close.len()] != close[..] {
                j += 1;
            }
            let lit: String = b[start..j.min(b.len())].iter().collect();
            line += lit.matches('\n').count();
            out.push((line - lit.matches('\n').count(), lit));
            i = j + close.len();
        } else if c == '"' {
            let start_line = line;
            let mut j = i + 1;
            let mut lit = String::new();
            while j < b.len() && b[j] != '"' {
                if b[j] == '\\' {
                    lit.push(b[j]);
                    j += 1;
                }
                if j < b.len() {
                    if b[j] == '\n' {
                        line += 1;
                    }
                    lit.push(b[j]);
                    j += 1;
                }
            }
            out.push((start_line, lit));
            i = j + 1;
        } else if c == '\'' {
            // A char literal ('x', '\n', '\u{..}', '"') or a lifetime ('a).
            if b.get(i + 1) == Some(&'\\') {
                let mut j = i + 2;
                while j < b.len() && b[j] != '\'' {
                    j += 1;
                }
                i = j + 1;
            } else if b.get(i + 2) == Some(&'\'') {
                i += 3;
            } else {
                i += 1;
            }
        } else {
            i += 1;
        }
    }
    out
}

/// The text of `src` before its first inline `#[cfg(test)] mod name {` block.
fn production_part(src: &str) -> &str {
    let mut from = 0;
    while let Some(at) = src[from..].find("#[cfg(test)]") {
        let at = from + at;
        let rest = src[at + "#[cfg(test)]".len()..].trim_start();
        if let Some(r) = rest.strip_prefix("mod ").or_else(|| rest.strip_prefix("pub mod ")) {
            let head: String = r.chars().take_while(|c| *c != '\n').collect();
            if head.trim_end().ends_with('{') {
                return &src[..at];
            }
        }
        from = at + 1;
    }
    src
}

/// Every id-shaped match in `lit`, each with a little context.
fn id_hits(lit: &str) -> Vec<String> {
    let c: Vec<char> = lit.chars().collect();
    let digits = |from: usize, n: usize| (from..from + n).all(|k| c.get(k).is_some_and(char::is_ascii_digit));
    let starts = |at: usize, pat: &str| pat.chars().enumerate().all(|(k, p)| c.get(at + k) == Some(&p));
    let mut out = Vec::new();
    for at in 0..c.len() {
        let hit = (starts(at, "ADR-") && digits(at + 4, 4))
            || (starts(at, "restact#") && digits(at + 8, 1))
            || (starts(at, "(D") && digits(at + 2, 1));
        if hit {
            out.push(c[at.saturating_sub(30)..(at + 40).min(c.len())].iter().collect::<String>().replace('\n', " "));
        }
    }
    out
}

fn rust_files(dir: &Path, out: &mut Vec<PathBuf>) {
    for e in std::fs::read_dir(dir).unwrap() {
        let p = e.unwrap().path();
        if p.is_dir() {
            if p.file_name().is_some_and(|n| n == "tests") {
                continue;
            }
            rust_files(&p, out);
        } else if p.extension().is_some_and(|x| x == "rs") {
            let name = p.file_name().unwrap().to_string_lossy().into_owned();
            if !(name.ends_with("_tests.rs") || name.ends_with("_test.rs") || name == "tests.rs") {
                out.push(p);
            }
        }
    }
}

#[test]
fn no_string_literal_in_the_sources_carries_a_design_record_id() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    let mut files = Vec::new();
    for d in ["host/src", "cli/src"] {
        rust_files(&root.join(d), &mut files);
    }
    assert!(files.len() > 40, "the scan found only {} files; the layout moved", files.len());
    let mut hits = Vec::new();
    let mut literals = 0;
    for f in &files {
        let src = std::fs::read_to_string(f).unwrap().replace("\r\n", "\n");
        for (line, lit) in string_literals(production_part(&src)) {
            literals += 1;
            for h in id_hits(&lit) {
                hits.push(format!("{}:{line}: {h}", f.strip_prefix(&root).unwrap().display()));
            }
        }
    }
    assert!(literals > 3000, "the scan saw only {literals} literals; the tokenizer drifted");
    assert!(hits.is_empty(), "string literals carry design-record ids:\n  {}", hits.join("\n  "));
}

#[test]
fn the_scanner_sees_what_it_should() {
    let src = "let a = \"http://x ADR-0001\"; // ADR-0002 in a comment\nlet b = r#\"see restact#9 and (D5)\"#; let c = '\"'; let d = \"ok\";";
    let lits: Vec<String> = string_literals(src).into_iter().map(|(_, l)| l).collect();
    assert_eq!(lits.len(), 3, "{lits:?}");
    assert_eq!(id_hits(&lits[0]).len(), 1);
    assert_eq!(id_hits(&lits[1]).len(), 2, "every match on a line counts");
    assert!(id_hits(&lits[2]).is_empty());
    let with_test_mod = "const A: &str = \"a\";\n#[cfg(test)]\nmod tests {\n const B: &str = \"ADR-0003\";\n}\n";
    assert!(!production_part(with_test_mod).contains("ADR-0003"));
}
