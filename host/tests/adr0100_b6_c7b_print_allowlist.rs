//! ADR-0100 B.6 cluster 7b (part B) -- the GLOBAL structural pin: no
//! `eprintln!`/`eprint!`/`dbg!` (and no direct `std::io::stderr` handle) in
//! ANY `host/src/**/*.rs` production region unless it is on the named
//! stderr allowlist below, and no `println!`/`print!` (and no direct
//! `std::io::stdout` handle) unless it is on the SEPARATE, named D3 stdout
//! residual allowlist. Per `brief-B6-c7b-pins.md` (B) and conversion rule 7
//! (`brief-B6-conversion.md`): once cluster 7b lands, every stderr
//! diagnostic this crate prints is a `tracing` event except the handful
//! that CANNOT be (the pre-subscriber boot path), and the stdout residual
//! (ADR-0100 D3, recorded at close-out) is enumerated here so it can never
//! grow silently.
//!
//! This is its own test file (not a section of
//! `adr0100_b6_c7b_final_sites.rs`) because it polices the WHOLE crate, not
//! cluster 7b's sites: it outlives the cluster, and a future cluster or
//! feature that adds a print anywhere under `host/src` must meet it here.
//!
//! ## What counts as a production region
//!
//! Every `.rs` file under `host/src`, walked recursively, EXCEPT:
//! - a file whose name ends in `_tests.rs` (e.g. `http_tests.rs`,
//!   `spans_tests.rs`, both `#[cfg(test)] mod …;` in `lib.rs`); and
//! - a file declared out-of-line behind `#[cfg(test)]` (`#[cfg(test)] mod
//!   test_capture;` in `telemetry.rs` -> `telemetry/test_capture.rs`) --
//!   resolved from the DECLARATION, so a renamed test file is still found;
//!   an unresolvable declaration panics rather than silently counting or
//!   skipping anything.
//!
//! Inside a production file, a `#[cfg(test)]`-attributed `mod … { … }`,
//! `fn … { … }` or `impl … { … }` item is skipped **by brace depth** -- the
//! scan finds the item's own matching close brace in a comment- and
//! literal-blanked copy of the source, so production code BELOW an inline
//! test module (`lib.rs` has three inline test modules with production
//! functions between them, e.g. `handle_v1_inner` after
//! `event_to_sse_frame_tests`) is still scanned. It never stops at the
//! first marker and never relies on a column-0 `}` (the c1-c7a
//! `count_production_eprintln` convention, which review-B6-c7a.md n-7
//! showed misses `#[cfg(test)] pub(crate) mod conformance`). Comments
//! (line, doc, nested block) and string/char/byte/raw-string literals are
//! blanked before any match, so an `eprintln!` spelled inside a comment or
//! an assertion message is never counted.
//!
//! A `#[cfg(test)]` attribute on anything else (a struct field, a `use`, a
//! statement) is NOT skipped -- such an item can hold no print, and if one
//! ever did it would be counted (a loud RED, never a silent pass).
//!
//! ## Allowlist matching
//!
//! Each allowlist entry is (file, literal fragment, one-line reason) --
//! never a line number. The fragment is matched against the RAW source text
//! of the site's own macro call (or, for a bare handle, its source line),
//! so it follows `site_pin.rs`'s layout constraint: it must be spelled
//! exactly as the source spells it. Every entry must match EXACTLY ONE
//! site (review-B6-c6.md n-1: "some allowlisted substring" is not enough),
//! so a stale entry fails, and a second site sharing an entry's fragment
//! fails too.
//!
//! ## The stderr allowlist (ruled P sites, plus the formatter's own writer)
//!
//! - `lib.rs` `run`'s `"fatal: telemetry initialization failed: {e}"` -- the
//!   cluster-6 rule-P site: `telemetry::init` itself failed, so there is no
//!   subscriber to carry an event.
//! - `lib.rs` `register_route`'s two `"restact: register_route ignored — …"`
//!   warnings -- cluster-6 rule-P sites: `HostBuilder::register_route` runs on
//!   the embedder's builder chain, BEFORE `run()` calls `telemetry::init`.
//! - `telemetry.rs` `init`'s `eprintln!("{}", boot_line(&config))` -- ADR-0100
//!   D3's one unconditional `telemetry:` boot line, printed raw by design so
//!   `RESTACT_LOG`/`RESTACT_LOG_FORMAT` never hide or wrap it.
//! - `telemetry.rs` `.with_writer(std::io::stderr)` -- the subscriber's own
//!   output sink (every converted event reaches stderr through this one
//!   handle; rule 6 requires it to be stderr and never stdout).
//!
//! **Cluster 7b's own re-inventory (`adr0100_b6_c7b_final_sites.rs`'s
//! header) found NO pre-init-reachable site, so it PROPOSES no addition to
//! this list.** Today this pin's stderr test is RED, naming exactly the 14
//! cluster-7b sites; it goes GREEN when the implementer converts them.
//!
//! ## The stdout D3 residual allowlist
//!
//! 30 `println!` sites plus the worker's response writer, enumerated in
//! [`STDOUT_RESIDUAL_D3`] below. Per the brief they stay `println!` (ADR-0100
//! D3 residual, recorded at close-out) and are NOT converted. GREEN today.
//!
//! Run with `cd host && cargo test --test adr0100_b6_c7b_print_allowlist`.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic, dead_code)]

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

// ═════════════════════════════════════════════════════════════════════════
// The two named allowlists.
// ═════════════════════════════════════════════════════════════════════════

/// (file relative to `host/`, raw-source fragment of the site's own call,
/// reason).
type Entry = (&'static str, &'static str, &'static str);

const STDERR_ALLOWLIST: &[Entry] = &[
    (
        "src/lib.rs",
        r#"eprintln!("fatal: telemetry initialization failed: {e}")"#,
        "rule P (cluster 6): telemetry::init itself failed, so no subscriber exists to carry an event",
    ),
    (
        "src/lib.rs",
        r#"eprintln!("restact: register_route ignored — invalid HTTP method {method:?}")"#,
        "rule P (cluster 6): HostBuilder::register_route runs on the embedder's chain before run() calls telemetry::init",
    ),
    (
        "src/lib.rs",
        r#"eprintln!("restact: register_route ignored — unsupported method {parsed} (use GET/POST/PUT/PATCH/DELETE/HEAD/OPTIONS)")"#,
        "rule P (cluster 6): the sibling register_route arm, same pre-init reachability",
    ),
    (
        "src/telemetry.rs",
        r#"eprintln!("{}", boot_line(&config))"#,
        "ADR-0100 D3: the one unconditional `telemetry:` boot line, raw by design (never RESTACT_LOG-filtered or JSON-wrapped)",
    ),
    (
        "src/telemetry.rs",
        ".with_writer(std::io::stderr)",
        "the subscriber's own sink: every converted event reaches stderr through this handle (rule 6: never stdout)",
    ),
];

/// ADR-0100 D3's stdout residual: boot/config summary lines on the SERVER
/// process's stdout, plus the worker's single response writer. These stay
/// `println!` per the brief ("an ADR D3 residual, recorded at close-out");
/// none is reachable on the `RESTACT_WORKER` path except the response
/// writer itself (rule 6: that path's stdout carries ONLY the response).
const STDOUT_RESIDUAL_D3: &[Entry] = &[
    // -- bootstrap.rs (6): bootstrap success summaries, serve() only --
    ("src/bootstrap.rs", r#""bootstrapped verbs: demo:run -> {{demo:other}}, demo:other""#, "D3 residual: demo bootstrap success summary"),
    ("src/bootstrap.rs", r#""registered JavaScript runtime: {}…""#, "D3 residual: JS runtime registration success"),
    ("src/bootstrap.rs", r#""registered Python runtime: {}…""#, "D3 residual: Python runtime registration success"),
    ("src/bootstrap.rs", r#""bootstrapped JavaScript examples: {}""#, "D3 residual: JS examples bootstrap summary"),
    ("src/bootstrap.rs", r#""bootstrapped Python examples: {}""#, "D3 residual: Python examples bootstrap summary"),
    ("src/bootstrap.rs", r#""bootstrapped docs (docs:renderHTML): {}""#, "D3 residual: docs seed summary"),
    // -- checkpoint.rs (1) --
    ("src/checkpoint.rs", r#""interval checkpoints: every {secs}s (ADR-0048)""#, "D3 residual: interval-checkpoint posture"),
    // -- egress.rs (1) --
    ("src/egress.rs", r#""mediated egress: on for {} destination(s), connectors under '{}'{} (ADR-0094)""#, "D3 residual: egress posture"),
    // -- secrets.rs (2) --
    ("src/secrets.rs", r#""secrets: file backend at {path} (ADR-0087)""#, "D3 residual: secrets backend posture (file)"),
    ("src/secrets.rs", r#""secrets: openbao backend at {url} (ADR-0087)""#, "D3 residual: secrets backend posture (openbao; ADR-0100 ruling 9/P-4, 2026-09-24: `url` is now the userinfo-redacted form, shadowed just above this call — no longer the raw URL review-B6-c7a.md R2-n4 flagged)"),
    // -- lib.rs (20 println! + the worker response writer) --
    ("src/lib.rs", r#""store: postgresql (durable, active-active capable; ADR-0050)""#, "D3 residual: store posture (pg)"),
    ("src/lib.rs", r#""store: filesystem (durable) at {dir}""#, "D3 residual: store posture (fs)"),
    ("src/lib.rs", r#""store: in-memory (ephemeral); set RESTACT_DATA_DIR to persist""#, "D3 residual: store posture (mem)"),
    ("src/lib.rs", r#""isolation: per-request worker process (ADR-0019){}""#, "D3 residual: isolation posture"),
    ("src/lib.rs", r#""auth: {}""#, "D3 residual: auth posture"),
    ("src/lib.rs", r#""auth: trusted identity header '{h}' enabled (Phase 1, no signature — "#, "D3 residual: trusted-header auth notice (a `\\`-continued literal; this fragment is its first source line)"),
    ("src/lib.rs", r#""auth: OIDC/JWKS verification enabled (issuer '{}', aud '{}', header '{}', jwks '{}')""#, "D3 residual: OIDC auth posture (ADR-0100 ruling 9/B-1, 2026-09-24: `issuer` and `jwks` are now redact_url()'d at the call site — this banner printed a userinfo-bearing JWKS URL and issuer verbatim on every successful OIDC boot until this fix, review-B6-c7b.md B-1)"),
    ("src/lib.rs", r#""mcp facet: {} (ADR-0093; set RESTACT_MCP=1 to enable)""#, "D3 residual: MCP facet posture"),
    ("src/lib.rs", r#""object binding: {} (ADR-0030)""#, "D3 residual: object-binding posture"),
    ("src/lib.rs", r#""accessor dispatch: {} (ADR-0031)""#, "D3 residual: accessor-dispatch posture"),
    ("src/lib.rs", r#""lifecycle hooks: {} (ADR-0035/0039)""#, "D3 residual: lifecycle-hooks posture"),
    ("src/lib.rs", r#""admin reset: on for [{}] (POST /admin/reset, ADR-0047)""#, "D3 residual: admin-reset posture (on)"),
    ("src/lib.rs", r#""admin reset: off (RESTACT_ADMIN_RESET unset)""#, "D3 residual: admin-reset posture (off)"),
    ("src/lib.rs", r#""admin checkpoint: on for [{}] → {} (POST /admin/checkpoint, ADR-0048)""#, "D3 residual: admin-checkpoint posture (on)"),
    ("src/lib.rs", r#""admin checkpoint: off (RESTACT_ADMIN_CHECKPOINT unset)""#, "D3 residual: admin-checkpoint posture (off)"),
    ("src/lib.rs", r#""openapi: merging operator base spec from {path} (ADR-0055)""#, "D3 residual: openapi base-spec merge notice"),
    ("src/lib.rs", r#""schedules: on (ADR-0045; RESTACT_DISABLE_SCHEDULES=1 to disable)""#, "D3 residual: schedules posture (on)"),
    ("src/lib.rs", r#""schedules: off (RESTACT_DISABLE_SCHEDULES)""#, "D3 residual: schedules posture (off)"),
    ("src/lib.rs", r#""REST/ACT host (spike) on http://{addr}""#, "D3 residual: the bind banner"),
    ("src/lib.rs", r#""shutdown complete""#, "D3 residual: the shutdown banner"),
    ("src/lib.rs", "let mut out = std::io::stdout();", "rule 6: run_worker's response writer -- the ONLY stdout the RESTACT_WORKER path may ever write"),
];

// ═════════════════════════════════════════════════════════════════════════
// The scanner: blank comments + literals, find `#[cfg(test)]` items by
// brace depth, then find every print site in what is left.
// ═════════════════════════════════════════════════════════════════════════

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Family {
    /// `eprintln!`, `eprint!`, `dbg!`, or a `…::stderr` handle.
    Stderr,
    /// `println!`, `print!`, or a `…::stdout` handle.
    Stdout,
}

#[derive(Clone, Debug)]
struct PrintSite {
    file: String,
    line: usize,
    family: Family,
    /// The RAW source text of the site: the macro call from its name
    /// through its closing delimiter, or (for a bare handle) the handle's
    /// whole source line.
    text: String,
}

fn is_ident_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

/// Return a copy of `src` with every comment and every string / char /
/// byte / raw-string literal replaced byte-for-byte by spaces (newlines
/// kept), so byte offsets are identical to `src` and no text inside a
/// comment or literal can ever look like code (`"}"`, `'{'`, a
/// `// eprintln!(…)` remark, an `eprintln!` inside an assertion message).
fn blank_comments_and_literals(src: &str) -> String {
    let b = src.as_bytes();
    let mut out = b.to_vec();
    let blank = |out: &mut Vec<u8>, from: usize, to: usize| {
        for byte in out.iter_mut().take(to).skip(from) {
            if *byte != b'\n' {
                *byte = b' ';
            }
        }
    };
    let n = b.len();
    let mut i = 0;
    while i < n {
        let c = b[i];
        // Line comment (incl. `///`, `//!`).
        if c == b'/' && i + 1 < n && b[i + 1] == b'/' {
            let mut j = i;
            while j < n && b[j] != b'\n' {
                j += 1;
            }
            blank(&mut out, i, j);
            i = j;
            continue;
        }
        // Block comment, nested.
        if c == b'/' && i + 1 < n && b[i + 1] == b'*' {
            let mut depth = 0usize;
            let mut j = i;
            while j < n {
                if b[j] == b'/' && j + 1 < n && b[j + 1] == b'*' {
                    depth += 1;
                    j += 2;
                } else if b[j] == b'*' && j + 1 < n && b[j + 1] == b'/' {
                    depth -= 1;
                    j += 2;
                    if depth == 0 {
                        break;
                    }
                } else {
                    j += 1;
                }
            }
            blank(&mut out, i, j);
            i = j;
            continue;
        }
        let prev_is_ident = i > 0 && is_ident_byte(b[i - 1]);
        // Raw string: `r"…"`, `r#"…"#`, `br#…`, `cr#…` (NOT a raw identifier
        // `r#type`, whose hashes are followed by an ident char, not `"`).
        {
            let mut k = i;
            let prefix_ok = if !prev_is_ident && (c == b'b' || c == b'c') && i + 1 < n && b[i + 1] == b'r' {
                k = i + 1;
                true
            } else {
                c == b'r' && !prev_is_ident
            };
            if prefix_ok {
                let mut h = k + 1;
                while h < n && b[h] == b'#' {
                    h += 1;
                }
                if h < n && b[h] == b'"' {
                    let hashes = h - (k + 1);
                    let mut j = h + 1;
                    loop {
                        assert!(j < n, "unterminated raw string starting at byte {i}");
                        if b[j] == b'"' && (0..hashes).all(|t| j + 1 + t < n && b[j + 1 + t] == b'#') {
                            j += 1 + hashes;
                            break;
                        }
                        j += 1;
                    }
                    blank(&mut out, i, j);
                    i = j;
                    continue;
                }
            }
        }
        // Normal / byte / C string.
        if c == b'"' {
            let mut j = i + 1;
            while j < n {
                if b[j] == b'\\' {
                    j += 2;
                    continue;
                }
                if b[j] == b'"' {
                    j += 1;
                    break;
                }
                j += 1;
            }
            blank(&mut out, i, j);
            i = j;
            continue;
        }
        // Char / byte-char literal vs. lifetime/label.
        if c == b'\'' {
            if i + 1 < n && b[i + 1] == b'\\' {
                // Escaped char literal (`'\''`, `'\\'`, `'\u{…}'`): the byte
                // after the backslash is always content, so start past it.
                let mut j = i + 3;
                while j < n && b[j] != b'\'' {
                    j += 1;
                }
                blank(&mut out, i, j + 1);
                i = j + 1;
                continue;
            }
            // One (possibly multi-byte UTF-8) char, then a closing quote?
            if i + 1 < n {
                let rest = &src[i + 1..];
                if let Some(ch) = rest.chars().next() {
                    let after = i + 1 + ch.len_utf8();
                    if after < n && b[after] == b'\'' {
                        blank(&mut out, i, after + 1);
                        i = after + 1;
                        continue;
                    }
                }
            }
            // A lifetime or loop label: leave it.
            i += 1;
            continue;
        }
        i += 1;
    }
    String::from_utf8(out).expect("blanking only ever writes ASCII spaces over whole chars")
}

/// Index of the `close` byte matching the `open` byte at `start` in the
/// BLANKED text (so literals/comments can never unbalance it).
fn matching_close(code: &[u8], start: usize, open: u8, close: u8) -> usize {
    assert_eq!(code[start], open, "matching_close must start on the opening delimiter");
    let mut depth = 0i64;
    for (j, &byte) in code.iter().enumerate().skip(start) {
        if byte == open {
            depth += 1;
        } else if byte == close {
            depth -= 1;
            if depth == 0 {
                return j;
            }
        }
    }
    panic!("unbalanced {} starting at byte {start}", open as char);
}

fn skip_ws(code: &[u8], mut i: usize) -> usize {
    while i < code.len() && code[i].is_ascii_whitespace() {
        i += 1;
    }
    i
}

fn read_ident(code: &[u8], i: usize) -> (String, usize) {
    let mut j = i;
    while j < code.len() && is_ident_byte(code[j]) {
        j += 1;
    }
    (String::from_utf8_lossy(&code[i..j]).into_owned(), j)
}

/// Result of scanning one file's `#[cfg(test)]` items.
struct TestItems {
    /// Byte ranges (`start..end`, `end` exclusive) of every inline
    /// `#[cfg(test)]` `mod`/`fn`/`impl` item, attribute included.
    regions: Vec<(usize, usize)>,
    /// Names of out-of-line `#[cfg(test)] mod NAME;` declarations.
    out_of_line_mods: Vec<String>,
}

fn find_test_items(code: &str) -> TestItems {
    let b = code.as_bytes();
    let mut regions = Vec::new();
    let mut out_of_line_mods = Vec::new();
    let mut i = 0;
    while i < b.len() {
        if b[i] != b'#' || i + 1 >= b.len() || b[i + 1] != b'[' {
            i += 1;
            continue;
        }
        let attr_start = i;
        let attr_end = matching_close(b, i + 1, b'[', b']');
        let attr: String = code[attr_start..=attr_end].chars().filter(|c| !c.is_whitespace()).collect();
        if attr != "#[cfg(test)]" {
            i = attr_end + 1;
            continue;
        }
        // Skip further attributes and whitespace.
        let mut j = skip_ws(b, attr_end + 1);
        while j + 1 < b.len() && b[j] == b'#' && b[j + 1] == b'[' {
            j = skip_ws(b, matching_close(b, j + 1, b'[', b']') + 1);
        }
        // Visibility.
        let (word, after) = read_ident(b, j);
        if word == "pub" {
            j = skip_ws(b, after);
            if j < b.len() && b[j] == b'(' {
                j = skip_ws(b, matching_close(b, j, b'(', b')') + 1);
            }
        }
        // Qualifiers, then the item keyword.
        let kw = loop {
            let (w, after) = read_ident(b, j);
            match w.as_str() {
                "const" | "async" | "unsafe" | "extern" | "default" => {
                    j = skip_ws(b, after);
                }
                _ => {
                    j = after;
                    break w;
                }
            }
        };
        match kw.as_str() {
            "mod" => {
                let k = skip_ws(b, j);
                let (name, after) = read_ident(b, k);
                let k = skip_ws(b, after);
                if b[k] == b'{' {
                    let end = matching_close(b, k, b'{', b'}');
                    regions.push((attr_start, end + 1));
                    i = end + 1;
                    continue;
                }
                assert_eq!(b[k], b';', "`#[cfg(test)] mod {name}` is neither inline nor `;`");
                out_of_line_mods.push(name);
            }
            "fn" | "impl" => {
                // The item body is the first `{` at paren/bracket depth 0.
                let mut k = j;
                let mut depth = 0i64;
                while k < b.len() {
                    match b[k] {
                        b'(' | b'[' => depth += 1,
                        b')' | b']' => depth -= 1,
                        b'{' if depth == 0 => break,
                        b';' if depth == 0 => break,
                        _ => {}
                    }
                    k += 1;
                }
                if k < b.len() && b[k] == b'{' {
                    let end = matching_close(b, k, b'{', b'}');
                    regions.push((attr_start, end + 1));
                    i = end + 1;
                    continue;
                }
            }
            _ => {}
        }
        i = attr_end + 1;
    }
    TestItems { regions, out_of_line_mods }
}

/// Every print site in `src`'s production region. `file` is only a label.
fn scan_source(file: &str, src: &str) -> (Vec<PrintSite>, Vec<String>) {
    let code = blank_comments_and_literals(src);
    let items = find_test_items(&code);
    let b = code.as_bytes();
    let in_test = |pos: usize| items.regions.iter().any(|&(s, e)| s <= pos && pos < e);
    let line_of = |pos: usize| src[..pos].bytes().filter(|&x| x == b'\n').count() + 1;
    let mut sites = Vec::new();
    let mut i = 0;
    while i < b.len() {
        if !is_ident_byte(b[i]) || (i > 0 && is_ident_byte(b[i - 1])) {
            i += 1;
            continue;
        }
        let (word, after) = read_ident(b, i);
        let start = i;
        i = after;
        if in_test(start) {
            continue;
        }
        let macro_family = match word.as_str() {
            "eprintln" | "eprint" | "dbg" => Some(Family::Stderr),
            "println" | "print" => Some(Family::Stdout),
            _ => None,
        };
        if let Some(family) = macro_family {
            let k = skip_ws(b, after);
            if k < b.len() && b[k] == b'!' && b.get(k + 1) != Some(&b'=') {
                let open = skip_ws(b, k + 1);
                let (o, c) = match b.get(open) {
                    Some(b'(') => (b'(', b')'),
                    Some(b'[') => (b'[', b']'),
                    Some(b'{') => (b'{', b'}'),
                    other => panic!("{file}: `{word}!` not followed by a delimiter ({other:?})"),
                };
                let end = matching_close(b, open, o, c);
                sites.push(PrintSite {
                    file: file.to_string(),
                    line: line_of(start),
                    family,
                    text: src[start..=end].to_string(),
                });
            }
            continue;
        }
        let handle_family = match word.as_str() {
            "stderr" => Some(Family::Stderr),
            "stdout" => Some(Family::Stdout),
            _ => None,
        };
        if let Some(family) = handle_family {
            if start >= 2 && &b[start - 2..start] == b"::" {
                let ls = src[..start].rfind('\n').map_or(0, |p| p + 1);
                let le = src[start..].find('\n').map_or(src.len(), |p| start + p);
                sites.push(PrintSite {
                    file: file.to_string(),
                    line: line_of(start),
                    family,
                    text: src[ls..le].trim().to_string(),
                });
            }
        }
    }
    (sites, items.out_of_line_mods)
}

fn host_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

fn walk_rs(dir: &Path, out: &mut Vec<PathBuf>) {
    let mut entries: Vec<_> = std::fs::read_dir(dir)
        .unwrap_or_else(|e| panic!("read_dir {}: {e}", dir.display()))
        .map(|e| e.expect("dir entry").path())
        .collect();
    entries.sort();
    for p in entries {
        if p.is_dir() {
            walk_rs(&p, out);
        } else if p.extension().is_some_and(|x| x == "rs") {
            out.push(p);
        }
    }
}

/// The directory an out-of-line `mod NAME;` declared in `decl_file` lives
/// in: `lib.rs`/`main.rs`/`mod.rs` declare children beside themselves;
/// any other `foo.rs` declares them under `foo/`.
fn child_module_file(decl_file: &Path, name: &str) -> PathBuf {
    let parent = decl_file.parent().expect("file has a parent");
    let stem = decl_file.file_stem().and_then(|s| s.to_str()).expect("utf8 stem");
    let dir = if matches!(stem, "lib" | "main" | "mod") { parent.to_path_buf() } else { parent.join(stem) };
    let flat = dir.join(format!("{name}.rs"));
    if flat.exists() {
        return flat;
    }
    let nested = dir.join(name).join("mod.rs");
    assert!(
        nested.exists(),
        "`#[cfg(test)] mod {name};` in {} resolves to neither {} nor {} -- refusing to guess \
         which file is test-only",
        decl_file.display(),
        flat.display(),
        nested.display()
    );
    nested
}

/// Every production print site under `host/src`, plus the set of files
/// excluded as test-only (for the self-checks below).
fn production_print_sites() -> (Vec<PrintSite>, BTreeSet<PathBuf>) {
    let src_dir = host_dir().join("src");
    let mut files = Vec::new();
    walk_rs(&src_dir, &mut files);
    let mut excluded: BTreeSet<PathBuf> = files
        .iter()
        .filter(|p| p.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.ends_with("_tests.rs")))
        .cloned()
        .collect();
    let mut scanned = Vec::new();
    for f in &files {
        let src = std::fs::read_to_string(f).unwrap_or_else(|e| panic!("read {}: {e}", f.display()));
        let rel = f.strip_prefix(host_dir()).expect("under host/").to_string_lossy().into_owned();
        let (sites, test_mods) = scan_source(&rel, &src);
        for m in test_mods {
            excluded.insert(child_module_file(f, &m));
        }
        scanned.push((f.clone(), sites));
    }
    let sites = scanned
        .into_iter()
        .filter(|(f, _)| !excluded.contains(f))
        .flat_map(|(_, s)| s)
        .collect();
    (sites, excluded)
}

/// Sites of `family` not matched by any `allow` entry, plus every entry
/// that does not match EXACTLY one site of that family.
fn check_family(sites: &[PrintSite], family: Family, allow: &[Entry]) -> (Vec<String>, Vec<String>) {
    let fam: Vec<&PrintSite> = sites.iter().filter(|s| s.family == family).collect();
    let matches = |e: &Entry, s: &PrintSite| s.file == e.0 && s.text.contains(e.1);
    let offenders = fam
        .iter()
        .filter(|s| !allow.iter().any(|e| matches(e, s)))
        .map(|s| format!("{}:{}: {}", s.file, s.line, s.text.split_whitespace().collect::<Vec<_>>().join(" ")))
        .collect();
    let bad_entries = allow
        .iter()
        .filter_map(|e| {
            let hits = fam.iter().filter(|s| matches(e, s)).count();
            (hits != 1).then(|| format!("{} {:?} matched {hits} site(s), expected exactly 1", e.0, e.1))
        })
        .collect();
    (offenders, bad_entries)
}

// ═════════════════════════════════════════════════════════════════════════
// The pins.
// ═════════════════════════════════════════════════════════════════════════

/// RED today, naming exactly cluster 7b's 14 unconverted sites; GREEN once
/// they are `tracing` events.
#[test]
fn b6c7b_no_stderr_print_outside_the_named_allowlist_anywhere_in_host_src() {
    let (sites, _) = production_print_sites();
    let (offenders, _) = check_family(&sites, Family::Stderr, STDERR_ALLOWLIST);
    assert!(
        offenders.is_empty(),
        "ADR-0100 B.6 rule 7 (global): every stderr print in host/src production code must be a \
         `tracing` event unless it is on STDERR_ALLOWLIST (rule-P pre-init sites and the \
         subscriber's own writer). {} offender(s):\n{}",
        offenders.len(),
        offenders.join("\n")
    );
}

/// Every stderr allowlist entry still names exactly one live site -- a
/// stale entry, or a second site sharing an entry's fragment, is RED.
#[test]
fn b6c7b_every_stderr_allowlist_entry_matches_exactly_one_site() {
    let (sites, _) = production_print_sites();
    let (_, bad) = check_family(&sites, Family::Stderr, STDERR_ALLOWLIST);
    assert!(bad.is_empty(), "stale or ambiguous STDERR_ALLOWLIST entries:\n{}", bad.join("\n"));
}

/// The D3 stdout residual cannot grow silently: any stdout print not on
/// STDOUT_RESIDUAL_D3 is RED. GREEN today.
#[test]
fn b6c7b_no_stdout_print_outside_the_d3_residual_allowlist() {
    let (sites, _) = production_print_sites();
    let (offenders, _) = check_family(&sites, Family::Stdout, STDOUT_RESIDUAL_D3);
    assert!(
        offenders.is_empty(),
        "ADR-0100 D3 stdout residual: a new stdout print in host/src production code must be \
         added to STDOUT_RESIDUAL_D3 with a reason (and be justified against rule 6 -- worker \
         stdout is sacred), or be a `tracing` event instead. {} offender(s):\n{}",
        offenders.len(),
        offenders.join("\n")
    );
}

#[test]
fn b6c7b_every_stdout_residual_entry_matches_exactly_one_site() {
    let (sites, _) = production_print_sites();
    let (_, bad) = check_family(&sites, Family::Stdout, STDOUT_RESIDUAL_D3);
    assert!(bad.is_empty(), "stale or ambiguous STDOUT_RESIDUAL_D3 entries:\n{}", bad.join("\n"));
    assert_eq!(STDOUT_RESIDUAL_D3.len(), 31, "the D3 residual is 30 println! sites + the worker response writer");
}

// ── Scanner self-checks against the REAL tree ─────────────────────────────

/// The scanner excludes the test-only files by name AND by declaration, and
/// still scans `lib.rs`'s production code BELOW its first inline test
/// module (never stopping at the first marker).
#[test]
fn b6c7b_scanner_real_tree_excludes_test_files_and_scans_past_inline_test_modules() {
    let (_, excluded) = production_print_sites();
    let src = host_dir().join("src");
    for f in ["http_tests.rs", "spans_tests.rs", "telemetry/test_capture.rs"] {
        assert!(excluded.contains(&src.join(f)), "{f} must be excluded as test-only; excluded = {excluded:#?}");
    }
    assert!(!excluded.contains(&src.join("lib.rs")), "lib.rs is production");

    let lib = std::fs::read_to_string(src.join("lib.rs")).expect("read lib.rs");
    let code = blank_comments_and_literals(&lib);
    let items = find_test_items(&code);
    let first_test_mod = lib.find("mod event_to_sse_frame_tests {").expect("lib.rs's first inline test mod");
    let prod_fn = lib.find("async fn handle_v1_inner(").expect("a lib.rs production fn");
    assert!(prod_fn > first_test_mod, "fixture premise: handle_v1_inner sits BELOW the first inline test mod");
    let in_test = |pos: usize| items.regions.iter().any(|&(s, e)| s <= pos && pos < e);
    assert!(in_test(first_test_mod), "event_to_sse_frame_tests must be recognized as a test region");
    assert!(!in_test(prod_fn), "handle_v1_inner (production, below a test mod) must NOT be skipped");
    let cors = lib.find("mod cors_tests {").expect("lib.rs's cors_tests");
    assert!(in_test(cors), "cors_tests (the SECOND inline test mod) must be recognized too");

    // secrets.rs's `#[cfg(test)] pub(crate) mod conformance {` (review-B6-c7a.md
    // n-7: the column-0 convention missed it).
    let secrets = std::fs::read_to_string(src.join("secrets.rs")).expect("read secrets.rs");
    let items = find_test_items(&blank_comments_and_literals(&secrets));
    let conf = secrets.find("pub(crate) mod conformance {").expect("secrets.rs conformance mod");
    assert!(
        items.regions.iter().any(|&(s, e)| s <= conf && conf < e),
        "`#[cfg(test)] pub(crate) mod conformance` must be recognized as a test region"
    );
}

// ── Scanner self-checks against synthetic sources ─────────────────────────

fn scan(src: &str) -> Vec<(usize, Family)> {
    scan_source("synthetic.rs", src).0.into_iter().map(|s| (s.line, s.family)).collect()
}

#[test]
fn b6c7b_scanner_skips_inline_test_modules_by_brace_depth_and_keeps_code_below_them() {
    let src = "fn a() {}\n\
               #[cfg(test)]\n\
               mod tests {\n\
                   fn t() { eprintln!(\"in test\"); let s = \"}\"; let c = '}'; }\n\
                   mod nested { fn u() { println!(\"nested test\"); } }\n\
               }\n\
               fn prod() { eprintln!(\"prod\"); }\n\
               #[cfg(test)]\n\
               #[allow(dead_code)]\n\
               pub(crate) mod conformance { fn v() { eprintln!(\"x\"); } }\n\
               fn prod2() { println!(\"prod2\"); }\n";
    assert_eq!(scan(src), vec![(7, Family::Stderr), (11, Family::Stdout)]);
}

#[test]
fn b6c7b_scanner_ignores_comments_and_literals_and_sees_every_macro_spelling() {
    let src = "// eprintln!(\"comment\")\n\
               /* outer /* nested eprintln!(\"x\") */ still comment println!() */\n\
               /// doc eprintln!(\"doc\")\n\
               fn f<'a>(x: &'a str) {\n\
                   let _ = \"eprintln!(\\\"in a string\\\")\";\n\
                   let _ = r#\"println!(\"raw\") \"# still raw\"#;\n\
                   let _ = b'{'; let _q = '\\''; let _r = '\"'; let _s = '\\\\';\n\
                   eprint!(\"a\");\n\
                   std::eprintln!(\"b\");\n\
                   dbg!(x);\n\
                   print!(\"c\");\n\
                   let _w = std::io::stderr();\n\
                   let _o = std::io::stdout();\n\
               }\n";
    assert_eq!(
        scan(src),
        vec![
            (8, Family::Stderr),
            (9, Family::Stderr),
            (10, Family::Stderr),
            (11, Family::Stdout),
            (12, Family::Stderr),
            (13, Family::Stdout),
        ]
    );
}

#[test]
fn b6c7b_scanner_skips_cfg_test_fns_and_impls_but_not_other_cfg_test_items() {
    let src = "struct S {\n\
                   #[cfg(test)]\n\
                   calls: usize,\n\
               }\n\
               impl S {\n\
                   #[cfg(test)]\n\
                   pub(crate) fn for_test() -> Self { eprintln!(\"t\"); S {} }\n\
                   fn prod(&self) { eprintln!(\"p\"); }\n\
               }\n\
               #[cfg(test)]\n\
               impl Default for S { fn default() -> Self { println!(\"t\"); S {} } }\n\
               #[cfg(not(test))]\n\
               fn not_test() { eprintln!(\"counted\"); }\n";
    assert_eq!(scan(src), vec![(8, Family::Stderr), (13, Family::Stderr)]);
}
