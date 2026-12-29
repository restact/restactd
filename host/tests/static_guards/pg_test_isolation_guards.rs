//! Source-scan guards for the PostgreSQL test-isolation flakes (restact#1164, restact#1166).
//!
//! Both rules are about how TEST code touches shared process state, so each scan looks only
//! at test regions (`#[cfg(test)]` items and out-of-line `#[cfg(test)] mod x;` files) under
//! `host/src`. Production code is exempt. Comments and string literals are blanked first, so
//! a doc line that mentions a call is not a call.

use std::fs;
use std::path::{Path, PathBuf};

/// The ONE place allowed to write `RESTACT_PG_ALLOW_PLAINTEXT` to a value of its own choosing,
/// and to open PostgreSQL backends for tests (`pg::test_support`, cfg(test) and postgres): it sets
/// the opt-out only when unset and reserves connection units from the process-wide budget before
/// building a pool.
const SHARED_TEST_HELPER: &str = "host/src/pg/test_support.rs";

/// `(file suffix, enclosing fn)` pairs that save, restore or deliberately vary the opt-out to
/// test the refusal logic itself, rather than turning it on for a database-backed test.
const PLAINTEXT_WRITE_ALLOWED: &[(&str, &str)] = &[
    ("host/src/pg/mod.rs", "PlaintextEnvRestore::drop"),
    ("host/src/pg/mod.rs", "the_connect_audit_test_restores_the_plaintext_optout"),
    ("host/src/pg/mod.rs", "connect_options_default_require_then_optout_prefer"),
    ("host/src/pg/mod.rs", "connect_options_pin_read_committed_beside_statement_timeout"),
    ("host/src/pg/mod.rs", "plaintext_optout_is_parsed_not_just_present"),
    ("host/src/pg/mod.rs", "connect_options_refuses_plaintext_without_optout"),
    ("host/src/pg/mod.rs", "connect_audit_maps_a_refused_url_to_invalid_input_without_the_secret"),
];

/// Tests that call a connect entry point with a URL it refuses before any connection opens.
const CONNECT_REFUSAL_ALLOWED: &[(&str, &str)] =
    &[("host/src/pg/mod.rs", "connect_audit_maps_a_refused_url_to_invalid_input_without_the_secret")];

/// Calls that open a PostgreSQL pool or connection. Matched on the blanked text.
const CONNECT_PATTERNS: &[&str] = &[
    "PgPoolOptions",
    "PgPool::connect",
    "PgConnection::connect",
    "PgListener::connect",
    "PgConnectOptions",
    "Connection>::connect",
    "connect_lazy",
    "connect_sized(",
    "connect_inner(",
    "connect_with_caps(",
    "connect_worker(",
    "connect_audit(",
    "connect_reown(",
];

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).parent().expect("workspace root").to_path_buf()
}

fn rs_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let mut entries: Vec<_> = fs::read_dir(dir).expect("read_dir").map(|e| e.expect("entry").path()).collect();
    entries.sort();
    for p in entries {
        if p.is_dir() {
            rs_files(&p, out);
        } else if p.extension().is_some_and(|e| e == "rs") {
            out.push(p);
        }
    }
}

/// Replace comment and literal contents with spaces, keeping byte offsets and newlines.
fn blank(src: &str) -> String {
    let b = src.as_bytes();
    let mut out = b.to_vec();
    let n = b.len();
    let mut i = 0;
    let wipe = |out: &mut Vec<u8>, from: usize, to: usize| {
        for k in from..to.min(out.len()) {
            if out[k] != b'\n' {
                out[k] = b' ';
            }
        }
    };
    while i < n {
        let c = b[i];
        if c == b'/' && i + 1 < n && b[i + 1] == b'/' {
            let s = i;
            while i < n && b[i] != b'\n' {
                i += 1;
            }
            wipe(&mut out, s, i);
        } else if c == b'/' && i + 1 < n && b[i + 1] == b'*' {
            let s = i;
            let mut depth = 0;
            while i < n {
                if b[i] == b'/' && i + 1 < n && b[i + 1] == b'*' {
                    depth += 1;
                    i += 2;
                } else if b[i] == b'*' && i + 1 < n && b[i + 1] == b'/' {
                    depth -= 1;
                    i += 2;
                    if depth == 0 {
                        break;
                    }
                } else {
                    i += 1;
                }
            }
            wipe(&mut out, s, i);
        } else if c == b'r' && i + 1 < n && (b[i + 1] == b'"' || b[i + 1] == b'#') && raw_prefix_starts(b, i) {
            let mut j = i + 1;
            let mut hashes = 0;
            while j < n && b[j] == b'#' {
                hashes += 1;
                j += 1;
            }
            if j < n && b[j] == b'"' {
                let mut close = vec![b'"'];
                close.extend(std::iter::repeat_n(b'#', hashes));
                let s = j + 1;
                let mut k = s;
                while k + close.len() <= n && b[k..k + close.len()] != close[..] {
                    k += 1;
                }
                wipe(&mut out, s, k);
                i = (k + close.len()).min(n);
            } else {
                i += 1;
            }
        } else if c == b'"' {
            let s = i + 1;
            i += 1;
            while i < n && b[i] != b'"' {
                i += if b[i] == b'\\' { 2 } else { 1 };
            }
            wipe(&mut out, s, i);
            i += 1;
        } else if c == b'\'' {
            // A char literal, not a lifetime: `'x'` or `'\n'`.
            if i + 2 < n && b[i + 1] == b'\\' {
                let mut k = i + 2;
                while k < n && b[k] != b'\'' {
                    k += 1;
                }
                wipe(&mut out, i + 1, k);
                i = k + 1;
            } else if i + 2 < n && b[i + 2] == b'\'' {
                wipe(&mut out, i + 1, i + 2);
                i += 3;
            } else {
                i += 1;
            }
        } else {
            i += 1;
        }
    }
    String::from_utf8(out).expect("blanking keeps utf-8 boundaries for ascii replacements")
}

/// `r` at `i` opens a raw string when it starts a token, or follows a `b` that does (`br#"…"#`).
fn raw_prefix_starts(b: &[u8], i: usize) -> bool {
    i == 0 || !is_ident(b[i - 1]) || (b[i - 1] == b'b' && (i == 1 || !is_ident(b[i - 2])))
}

fn is_ident(c: u8) -> bool {
    c.is_ascii_alphanumeric() || c == b'_'
}

fn matching_brace(b: &[u8], open: usize) -> usize {
    let mut depth = 0;
    for (k, &c) in b.iter().enumerate().skip(open) {
        if c == b'{' {
            depth += 1;
        } else if c == b'}' {
            depth -= 1;
            if depth == 0 {
                return k;
            }
        }
    }
    panic!("unbalanced braces");
}

/// A file's test regions: byte ranges, plus the out-of-line modules it declares under cfg(test).
struct Regions {
    ranges: Vec<(usize, usize)>,
    sidecars: Vec<String>,
    whole: bool,
}

fn regions(blanked: &str) -> Regions {
    let b = blanked.as_bytes();
    let mut r = Regions { ranges: vec![], sidecars: vec![], whole: blanked.contains("#![cfg(test)]") };
    let mut from = 0;
    while let Some(off) = blanked[from..].find("#[cfg(") {
        let at = from + off;
        let close = at + blanked[at..].find(']').expect("attribute end");
        let attr = &blanked[at..=close];
        from = close + 1;
        if !attr.contains("test") || attr.contains("not(") {
            continue;
        }
        // Skip any further attributes, then read the item header up to a `{` or `;` outside parens and
        // brackets (an array type's `;` is not a terminator).
        let mut p = from;
        loop {
            let rest = blanked[p..].trim_start();
            p = blanked.len() - rest.len();
            if rest.starts_with("#[") {
                p += rest.find(']').expect("attribute end") + 1;
            } else {
                break;
            }
        }
        // Only an item takes the region: a cfg'd field, initializer or statement does not open one.
        let mut words = blanked[p..].split_whitespace();
        let mut w = words.next().unwrap_or("");
        if w.starts_with("pub") {
            w = words.next().unwrap_or("");
        }
        const ITEMS: &[&str] = &[
            "fn",
            "mod",
            "impl",
            "struct",
            "enum",
            "trait",
            "const",
            "static",
            "type",
            "use",
            "async",
            "unsafe",
            "extern",
            "macro_rules!",
        ];
        if !ITEMS.contains(&w) {
            continue;
        }
        let mut depth = 0i32;
        let mut end = None;
        for (k, &c) in b.iter().enumerate().skip(p) {
            match c {
                b'(' | b'[' => depth += 1,
                b')' | b']' => depth -= 1,
                b'{' | b';' if depth == 0 => {
                    end = Some(k);
                    break;
                }
                _ => {}
            }
        }
        let Some(end) = end else { continue };
        let header = blanked[p..end].trim();
        if header.starts_with("use ") || header.contains(" use ") || header.starts_with("pub use") {
            continue;
        }
        if b[end] == b';' {
            if let Some(m) = header.split_whitespace().skip_while(|w| *w != "mod").nth(1) {
                r.sidecars.push(m.to_string());
            }
        } else {
            r.ranges.push((end, matching_brace(b, end)));
        }
    }
    r
}

fn sidecar_path(file: &Path, name: &str) -> Option<PathBuf> {
    let dir = file.parent()?;
    let stem = file.file_stem()?.to_str()?;
    let base = if matches!(stem, "mod" | "lib" | "main") { dir.to_path_buf() } else { dir.join(stem) };
    [base.join(format!("{name}.rs")), base.join(name).join("mod.rs")].into_iter().find(|p| p.exists())
}

struct Src {
    path: PathBuf,
    rel: String,
    blanked: String,
    /// Byte ranges of test code in this file; the whole file when declared out-of-line under cfg(test).
    test_ranges: Vec<(usize, usize)>,
}

fn load_sources() -> Vec<Src> {
    let root = repo_root();
    let mut files = vec![];
    rs_files(&root.join("host/src"), &mut files);
    let mut parsed: Vec<(PathBuf, String, Regions)> = files
        .into_iter()
        .map(|p| {
            let blanked = blank(&fs::read_to_string(&p).expect("read"));
            let r = regions(&blanked);
            (p, blanked, r)
        })
        .collect();
    let mut whole_test: Vec<PathBuf> = vec![];
    for (p, _, r) in &parsed {
        if r.whole {
            whole_test.push(p.clone());
        }
        for s in &r.sidecars {
            whole_test.push(
                sidecar_path(p, s).unwrap_or_else(|| panic!("unresolvable cfg(test) mod {s} in {}", p.display())),
            );
        }
    }
    parsed
        .drain(..)
        .map(|(path, blanked, r)| {
            let rel = path.strip_prefix(&root).unwrap().to_string_lossy().replace('\\', "/");
            let test_ranges = if whole_test.contains(&path) { vec![(0, blanked.len())] } else { r.ranges };
            Src { path, rel, blanked, test_ranges }
        })
        .collect()
}

fn line_of(text: &str, off: usize) -> usize {
    text[..off].bytes().filter(|&c| c == b'\n').count() + 1
}

fn enclosing_fn(text: &str, off: usize) -> String {
    let head = &text[..off];
    let mut best = String::from("<none>");
    let mut from = 0;
    while let Some(i) = head[from..].find("fn ") {
        let at = from + i;
        from = at + 3;
        if at > 0 && is_ident(head.as_bytes()[at - 1]) {
            continue;
        }
        let name: String = head[from..].chars().take_while(|c| c.is_ascii_alphanumeric() || *c == '_').collect();
        if !name.is_empty() {
            best = name;
        }
    }
    // `drop` is in every guard type: name the impl so one allowlist entry cannot cover them all.
    if best == "drop" {
        if let Some(i) = head.rfind("impl") {
            let hdr = &head[i..head[i..].find('{').map_or(head.len(), |e| i + e)];
            if let Some(t) = hdr.split(" for ").nth(1) {
                return format!("{}::drop", t.trim());
            }
        }
    }
    best
}

fn in_test(s: &Src, off: usize) -> bool {
    s.test_ranges.iter().any(|&(a, b)| off >= a && off <= b)
}

fn find_all<'a>(s: &'a Src, needle: &'a str) -> impl Iterator<Item = usize> + 'a {
    s.blanked.match_indices(needle).map(|(i, _)| i)
}

/// restact#1164. A test helper that writes `1` into the process-global opt-out can overwrite the
/// sentinel the connect-audit test parks there, under parallel test threads.
fn no_test_overwrites_the_plaintext_optout_outside_the_shared_helper() {
    let srcs = load_sources();
    let mut offenders = vec![];
    for s in &srcs {
        if s.rel == SHARED_TEST_HELPER {
            continue;
        }
        // The variable name sits in a string literal, so look in the raw text for it and in the
        // blanked text for the call: a `set_var(` followed (after blanking) by empty quotes.
        let raw = fs::read_to_string(&s.path).unwrap();
        for off in find_all(s, "set_var(").chain(find_all(s, "remove_var(")) {
            let tail = &raw[off..(off + 120).min(raw.len())];
            if !tail.contains("\"RESTACT_PG_ALLOW_PLAINTEXT\"") {
                continue;
            }
            let fname = enclosing_fn(&s.blanked, off);
            if PLAINTEXT_WRITE_ALLOWED.iter().any(|(f, n)| s.rel == *f && fname == *n) {
                continue;
            }
            offenders.push(format!("{}:{} (in fn {fname})", s.rel, line_of(&s.blanked, off)));
        }
    }
    assert!(
        offenders.is_empty(),
        "{} site(s) write RESTACT_PG_ALLOW_PLAINTEXT outside {SHARED_TEST_HELPER}; route them through the \
         shared helper, which sets it only when unset (restact#1164):\n  {}",
        offenders.len(),
        offenders.join("\n  ")
    );
}

/// The allowlist above must not rot into a vacuous pass: the audit test's save and restore are
/// still in the tree, and the scan really finds the writes it exempts.
fn the_plaintext_scan_sees_the_exempt_writes() {
    let srcs = load_sources();
    let raw = fs::read_to_string(repo_root().join("host/src/pg/mod.rs")).unwrap();
    assert!(raw.contains("fn the_connect_audit_test_restores_the_plaintext_optout"));
    let s = srcs.iter().find(|s| s.rel == "host/src/pg/mod.rs").expect("pg/mod.rs scanned");
    let seen = find_all(s, "set_var(")
        .chain(find_all(s, "remove_var("))
        .filter(|&o| raw[o..(o + 120).min(raw.len())].contains("\"RESTACT_PG_ALLOW_PLAINTEXT\""))
        .count();
    assert!(seen >= 5, "the scan found only {seen} opt-out writes in pg/mod.rs; the scanner is broken");
    assert!(
        srcs.iter().any(|s| s.rel == "host/src/pg/shared.rs" && !s.test_ranges.is_empty()),
        "pg/shared.rs test region not detected"
    );
}

/// restact#1166. Every PostgreSQL pool or connection a test opens goes through the shared test
/// builder, which caps pool size and reserves connection units. Production construction
/// (`PgBackend::connect_inner` and its callers outside cfg(test)) is out of scope by region.
fn every_test_opened_postgres_pool_goes_through_the_shared_builder() {
    let srcs = load_sources();
    let mut offenders = vec![];
    for s in &srcs {
        if s.rel == SHARED_TEST_HELPER {
            continue;
        }
        for pat in CONNECT_PATTERNS {
            for off in find_all(s, pat) {
                let fname = enclosing_fn(&s.blanked, off);
                if CONNECT_REFUSAL_ALLOWED.iter().any(|(f, n)| s.rel == *f && fname == *n) {
                    continue;
                }
                if in_test(s, off) {
                    offenders.push(format!("{}:{} `{pat}`", s.rel, line_of(&s.blanked, off)));
                }
            }
        }
    }
    offenders.sort();
    offenders.dedup();
    assert!(
        offenders.is_empty(),
        "{} test site(s) open a PostgreSQL pool or connection without {SHARED_TEST_HELPER} (restact#1166):\n  {}",
        offenders.len(),
        offenders.join("\n  ")
    );
}

/// The connect scan must be able to see a test region at all, or it would pass vacuously.
fn the_connect_scan_covers_the_known_test_regions() {
    let srcs = load_sources();
    for rel in ["host/src/tests/typed_values_tests.rs", "host/src/tests/object_count_tests.rs", "host/src/pg/store.rs"]
    {
        let s = srcs.iter().find(|s| s.rel == rel).unwrap_or_else(|| panic!("{rel} not scanned"));
        assert!(!s.test_ranges.is_empty(), "{rel}: no test region detected");
    }
    let prod = srcs.iter().find(|s| s.rel == "host/src/pg/mod.rs").unwrap();
    let off = prod.blanked.find("PgPoolOptions::new()").expect("production pool builder");
    assert!(!in_test(prod, off), "the production pool builder must not be classed as test code");
}

/// restactd#1930. Two tests that read the clock in the same nanosecond get one scratch database name from pid
/// and clock alone, and the second `CREATE DATABASE` fails with 23505. Only the shared helper creates a scratch
/// database, and it adds a process-wide counter to the name. The match ignores case and spacing.
fn every_test_scratch_database_is_created_by_the_shared_helper() {
    let srcs = load_sources();
    let mut offenders = vec![];
    let mut seen_in_helper = 0;
    for s in &srcs {
        let raw = fs::read_to_string(&s.path).unwrap();
        let up = raw.to_ascii_uppercase();
        let sql = up.match_indices("CREATE").map(|(i, _)| i).filter(|&i| {
            let rest = &up[i + "CREATE".len()..];
            rest.starts_with(char::is_whitespace) && rest.trim_start().starts_with("DATABASE")
        });
        for off in sql.chain(find_all(s, "create_database(")) {
            if s.rel == SHARED_TEST_HELPER {
                seen_in_helper += 1;
            } else if in_test(s, off) {
                offenders.push(format!("{}:{} (in fn {})", s.rel, line_of(&raw, off), enclosing_fn(&s.blanked, off)));
            }
        }
    }
    assert!(seen_in_helper > 0, "{SHARED_TEST_HELPER} no longer creates scratch databases; the scan is vacuous");
    assert!(
        offenders.is_empty(),
        "{} test site(s) create a database without test_support::create_scratch_database, so their names can \
         collide (restactd#1930):\n  {}",
        offenders.len(),
        offenders.join("\n  ")
    );
}

#[test]
fn pg_test_isolation_guards_batch_01() {
    batch!(
        no_test_overwrites_the_plaintext_optout_outside_the_shared_helper,
        the_plaintext_scan_sees_the_exempt_writes,
        every_test_opened_postgres_pool_goes_through_the_shared_builder,
        the_connect_scan_covers_the_known_test_regions,
        every_test_scratch_database_is_created_by_the_shared_helper,
    );
}
