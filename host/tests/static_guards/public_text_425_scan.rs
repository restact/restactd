//! restact#425: a source scan behind `public_text_425.rs`. The black-box tests only reach the
//! strings they can trigger, so this one reads every string literal in the host and client
//! sources (test code excluded) and refuses a design-record id, an issue number or a bare
//! decision id such as `D5` or `D7.1`. Ids stay in comments.
//!
//! Run with `cargo test -p restactd --test static_guards -- public_text_425_scan::`.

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

/// Index of the `}` that closes the `{` at `open`, counting braces outside strings, char
/// literals and comments with the same rules as `string_literals`. `None` if unbalanced.
fn matching_brace(b: &[char], open: usize) -> Option<usize> {
    let (mut i, mut depth) = (open, 0usize);
    while i < b.len() {
        let c = b[i];
        if c == '/' && b.get(i + 1) == Some(&'/') {
            while i < b.len() && b[i] != '\n' {
                i += 1;
            }
        } else if c == '/' && b.get(i + 1) == Some(&'*') {
            let mut d = 0;
            while i < b.len() {
                if b[i] == '/' && b.get(i + 1) == Some(&'*') {
                    d += 1;
                    i += 2;
                } else if b[i] == '*' && b.get(i + 1) == Some(&'/') {
                    d -= 1;
                    i += 2;
                    if d == 0 {
                        break;
                    }
                } else {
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
            let close: Vec<char> = std::iter::once('"').chain(std::iter::repeat_n('#', hashes)).collect();
            while j < b.len() && b[j..].len() >= close.len() && b[j..j + close.len()] != close[..] {
                j += 1;
            }
            i = j + close.len();
        } else if c == '"' {
            let mut j = i + 1;
            while j < b.len() && b[j] != '"' {
                j += if b[j] == '\\' { 2 } else { 1 };
            }
            i = j + 1;
        } else if c == '\'' {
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
            if c == '{' {
                depth += 1;
            } else if c == '}' {
                depth -= 1;
                if depth == 0 {
                    return Some(i);
                }
            }
            i += 1;
        }
    }
    None
}

/// `src` with every `#[cfg(test)] mod name { .. }` block (at any nesting) blanked to spaces,
/// newlines kept so line numbers stay right. Code before and after each block is kept.
fn without_test_modules(src: &str) -> String {
    let mut b: Vec<char> = src.chars().collect();
    let attr: Vec<char> = "#[cfg(test)]".chars().collect();
    let mut i = 0;
    while i + attr.len() <= b.len() {
        let at_line_start = b[..i].iter().rev().take_while(|c| **c != '\n').all(|c| c.is_whitespace());
        if at_line_start && b[i..i + attr.len()] == attr[..] {
            let mut j = i + attr.len();
            while b.get(j).is_some_and(|c| c.is_whitespace()) {
                j += 1;
            }
            let line: String = b[j..].iter().take_while(|c| **c != '\n').collect();
            let trimmed = line.trim_end();
            let decl = trimmed.strip_prefix("pub ").unwrap_or(trimmed);
            if decl.starts_with("mod ") && trimmed.ends_with('{') {
                let open = j + trimmed.chars().count() - 1;
                if let Some(close) = matching_brace(&b, open) {
                    for c in &mut b[i..=close] {
                        if *c != '\n' {
                            *c = ' ';
                        }
                    }
                    i = close + 1;
                    continue;
                }
            }
        }
        i += 1;
    }
    b.into_iter().collect()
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
            || bare_decision_id(&c, at);
        if hit {
            out.push(c[at.saturating_sub(30)..(at + 40).min(c.len())].iter().collect::<String>().replace('\n', " "));
        }
    }
    out
}

/// A design-record decision id such as `D8` or `D7.1` standing as its own word: `D`, one or more
/// digits, with no letter, digit or `_` on either side.
fn bare_decision_id(c: &[char], at: usize) -> bool {
    let word = |ch: &char| ch.is_ascii_alphanumeric() || *ch == '_';
    if c[at] != 'D' || at.checked_sub(1).and_then(|k| c.get(k)).is_some_and(word) {
        return false;
    }
    let mut end = at + 1;
    while c.get(end).is_some_and(char::is_ascii_digit) {
        end += 1;
    }
    end > at + 1 && !c.get(end).is_some_and(|ch| ch.is_ascii_alphabetic() || *ch == '_')
}

fn rust_files(dir: &Path, out: &mut Vec<PathBuf>) {
    for e in std::fs::read_dir(dir).unwrap() {
        let p = e.unwrap().path();
        if p.is_dir() {
            rust_files(&p, out);
        } else if p.extension().is_some_and(|x| x == "rs") {
            let name = p.file_name().unwrap().to_string_lossy().into_owned();
            if !(name.ends_with("_tests.rs") || name.ends_with("_test.rs") || name == "tests.rs") {
                out.push(p);
            }
        }
    }
}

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
        for (line, lit) in string_literals(&without_test_modules(&src)) {
            literals += 1;
            for h in id_hits(&lit) {
                hits.push(format!("{}:{line}: {h}", f.strip_prefix(&root).unwrap().display()));
            }
        }
    }
    eprintln!("scan: {} files, {literals} literals", files.len());
    assert!(literals > 3000, "the scan saw only {literals} literals; the tokenizer drifted");
    assert!(hits.is_empty(), "string literals carry design-record ids:\n  {}", hits.join("\n  "));
}

fn the_scanner_sees_what_it_should() {
    let src = "let a = \"http://x ADR-0001\"; // ADR-0002 in a comment\nlet b = r#\"see restact#9 and (D5)\"#; let c = '\"'; let d = \"ok\";";
    let lits: Vec<String> = string_literals(src).into_iter().map(|(_, l)| l).collect();
    assert_eq!(lits.len(), 3, "{lits:?}");
    assert_eq!(id_hits(&lits[0]).len(), 1);
    assert_eq!(id_hits(&lits[1]).len(), 2, "every match on a line counts");
    assert!(id_hits(&lits[2]).is_empty());
}

fn a_bare_decision_id_is_a_hit_and_a_word_containing_one_is_not() {
    for hit in ["(D5)", "D8 {}", "by D7.1's scrub", "D2/D5"] {
        assert!(!id_hits(hit).is_empty(), "{hit}");
    }
    for miss in ["DD8", "AD8", "D", "Dx", "D8x", "my_D8", "PID 42", "SHA-256 D"] {
        assert!(id_hits(miss).is_empty(), "{miss}");
    }
}

fn hits_in(src: &str) -> Vec<(usize, String)> {
    string_literals(&without_test_modules(src)).into_iter().filter(|(_, l)| !id_hits(l).is_empty()).collect()
}

fn a_test_module_is_skipped_and_the_code_after_it_is_scanned() {
    let src = "#[cfg(test)]\nmod t {\n fn x() { let _ = \"}\"; let _ = \"ADR-0009\"; }\n}\nfn prod() { let s = \"ADR-0001\"; }";
    assert_eq!(hits_in(src), vec![(5, "ADR-0001".to_string())]);
}

fn a_nested_indented_test_module_skips_only_itself() {
    let src = "mod outer {\n    const A: &str = \"ADR-0001\";\n    #[cfg(test)]\n    mod t {\n        const B: &str = \"ADR-0002\";\n    }\n    const C: &str = \"ADR-0003\";\n}\n";
    assert_eq!(hits_in(src), vec![(2, "ADR-0001".to_string()), (7, "ADR-0003".to_string())]);
}

#[test]
fn public_text_425_scan_batch_01() {
    batch!(
        no_string_literal_in_the_sources_carries_a_design_record_id,
        the_scanner_sees_what_it_should,
        a_bare_decision_id_is_a_hit_and_a_word_containing_one_is_not,
        a_test_module_is_skipped_and_the_code_after_it_is_scanned,
        a_nested_indented_test_module_skips_only_itself,
    );
}
