// Rust source as text, for the scans of production code. Included by `#[path]` or `include!`.

/// Whether an `r` after `before` can open a raw string: it starts a word, alone or as `br` or `cr`.
fn raw_prefix(before: &[char]) -> bool {
    let word = |ch: Option<&char>| ch.is_some_and(|ch| ch.is_alphanumeric() || *ch == '_');
    match before {
        [rest @ .., 'b' | 'c'] => !word(rest.last()),
        _ => !word(before.last()),
    }
}

/// `text` with comments blanked and, when `keep_literals`, string and char literals left as written; every
/// character keeps its position, so line numbers still line up with `text`.
pub fn blank_source(text: &str, keep_literals: bool) -> String {
    let c: Vec<char> = text.chars().collect();
    let mut out = String::with_capacity(text.len());
    let blank = |out: &mut String, ch: char| out.push(if ch == '\n' { '\n' } else { ' ' });
    let lit = |out: &mut String, ch: char| if keep_literals { out.push(ch) } else { blank(out, ch) };
    let mut i = 0;
    while i < c.len() {
        let rest_is = |s: &str, at: usize| {
            let mut iter = c[at..].iter();
            s.chars().all(|ch| iter.next() == Some(&ch))
        };
        if rest_is("//", i) {
            while i < c.len() && c[i] != '\n' {
                out.push(' ');
                i += 1;
            }
        } else if rest_is("/*", i) {
            let mut depth = 0;
            while i < c.len() {
                if rest_is("/*", i) {
                    depth += 1;
                    out.push_str("  ");
                    i += 2;
                } else if rest_is("*/", i) {
                    depth -= 1;
                    out.push_str("  ");
                    i += 2;
                    if depth == 0 {
                        break;
                    }
                } else {
                    blank(&mut out, c[i]);
                    i += 1;
                }
            }
        } else if c[i] == 'r' && raw_prefix(&c[..i]) && {
            let mut j = i + 1;
            while j < c.len() && c[j] == '#' {
                j += 1;
            }
            j < c.len() && c[j] == '"'
        } {
            let mut hashes = 0;
            let mut j = i + 1;
            while c[j] == '#' {
                hashes += 1;
                j += 1;
            }
            let close: String = std::iter::once('"').chain(std::iter::repeat_n('#', hashes)).collect();
            j += 1;
            while j < c.len() && !rest_is(&close, j) {
                j += 1;
            }
            let end = (j + close.len()).min(c.len());
            for &ch in &c[i..end] {
                lit(&mut out, ch);
            }
            i = end;
        } else if c[i] == '"' {
            let mut j = i + 1;
            while j < c.len() && c[j] != '"' {
                j += if c[j] == '\\' { 2 } else { 1 };
            }
            let end = (j + 1).min(c.len());
            for &ch in &c[i..end] {
                lit(&mut out, ch);
            }
            i = end;
        } else if c[i] == '\'' {
            // A char literal ('x', '\n', '\u{..}') is blanked; a lifetime ('a) is left alone.
            let end = if i + 1 < c.len() && c[i + 1] == '\\' {
                // Past the escaped character, which may itself be a quote.
                let mut j = i + 3;
                while j < c.len() && c[j] != '\'' {
                    j += 1;
                }
                Some(j + 1)
            } else if i + 2 < c.len() && c[i + 2] == '\'' {
                Some(i + 3)
            } else {
                None
            };
            match end {
                Some(e) => {
                    for &ch in &c[i..e.min(c.len())] {
                        lit(&mut out, ch);
                    }
                    i = e.min(c.len());
                }
                None => {
                    out.push('\'');
                    i += 1;
                }
            }
        } else {
            out.push(c[i]);
            i += 1;
        }
    }
    out
}
