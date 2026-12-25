//! ADR-0100 B.6 rule 9 — the ONE shared helper both cluster pin files
//! (`adr0100_b6_c1_registrations_events.rs`, `adr0100_b6_c2_store_pg.rs`) use
//! to check a converted site's LEVEL, TARGET and ARGS, not only its message
//! text. Per the review I-1: a substring-only check (`.contains(msg)`)
//! is satisfied by `:673` lowered to `debug!`, `:612`'s args swapped, or
//! `:784` retargeted to the wrong constant — none of those move the message
//! TEXT, so a text-only pin cannot see them. This module locates the
//! ENCLOSING `tracing::<level>!( … )` macro call for a given source fragment
//! and asserts its level, its `target:` (resolved against
//! `host/src/telemetry/facade.rs`'s own constant values, never restated),
//! and its exact trailing argument list (whitespace-collapsed, so
//! reformatting alone never flips the pin).
//!
//! Included via `#[path = "common/site_pin.rs"] mod site_pin;` — a file
//! under `tests/common/` is not itself compiled as a separate test binary by
//! Cargo (only files directly under `tests/` are), so this is the standard
//! shared-test-helper idiom for this tree, matching the brief's own
//! suggestion ("a module under `host/tests/common/`").
//!
//! ADR-0100 B.6 clusters 3-4 additions:
//! - [`strip_test_module`]: a message-literal fragment this module resolves
//!   for [`check_sites`] must be unique in the SOURCE FILE TEXT
//!   (`locate_and_extract`'s own `occurrences == 1` assertion) — but a bare,
//!   short format string (e.g. `"{msg}"`) can ALSO occur, unrelated, inside
//!   the file's own `#[cfg(test)] mod tests { … }` (an `assert!(cond,
//!   "{msg}")` uses the exact same literal text as a diagnostic). Stripping
//!   the test module before searching — the SAME recognition rule the
//!   pin-file's own `count_production_eprintln` uses — removes that
//!   accidental collision without weakening the pin (it polices PRODUCTION
//!   code only, same as that structural check).
//! - [`AuditSitePin`] / [`check_audit_sites`]: two cluster-4 sites
//!   (`egress.rs`'s `egress-audit:`, `llm.rs`'s `llm-audit:`) build their
//!   message as a bare `"{}"` passthrough around an `audit_line(...)` call —
//!   there is no fixed message-literal SUBSTRING for [`SitePin`]'s
//!   message-anchored search to key on (the audit RECORD's own field-by-field
//!   CONTENT — e.g. that `secrets=` names the reference path, never a
//!   resolved value — is pinned by a dedicated unit test elsewhere, per this
//!   cluster's brief: "reuse, don't duplicate"). This sibling anchors on the
//!   unique ARGUMENT-expression text instead, and checks level + target the
//!   same way [`check_sites`] does, PLUS an exact `rest` comparison (review
//!   B6-c34.md B-1(a)): the whitespace-collapsed text from immediately after
//!   `target: <expr>,` through the call's own closing paren — the message
//!   literal (so `"{}"` becoming `"{:?}"` is caught even though the
//!   ARGUMENT-anchor text does not move) and the full argument list (so an
//!   added field, e.g. `connector = %connector,`, spliced in before the
//!   message literal is caught too) in one comparison, matching
//!   [`check_sites`]'s existing fields-must-be-empty check but for a site
//!   that has no message-literal substring to anchor on in the first place.
//!
//! **Layout constraint (ADR-0100 B.6 cluster 6, orchestrator ruling on
//! the review's Check 2): a [`SitePin::fragment`] matches RAW SOURCE
//! TEXT, not an evaluated/unescaped string value.** [`locate_and_extract`]
//! never unescapes anything — it slices `source` bytes directly — so a
//! `fragment` must be written EXACTLY as the literal appears in the `.rs`
//! file: a single-line, escape-free literal (rustfmt does not re-wrap a
//! long string literal, so this stays stable), OR, when the message itself
//! contains an unescaped `"` (which a normal string could only spell via a
//! `\"` escape — a literal BACKSLASH byte no compiled-constant-derived
//! `fragment` can ever byte-match), a hashed raw string (`r#"…"#`) written
//! out in full, continuation included, in `fragment` itself. A production
//! literal that instead wraps across lines with a `\`+newline continuation,
//! or uses a `\"`/`\n`/etc. escape, can only be matched by a `fragment`
//! that embeds that exact SOURCE text, escapes, backslash-newline and the
//! next line's indentation included (cluster 2's `pg/mod.rs` pins do this) —
//! a fragment derived from the evaluated message never matches it. Cluster 6
//! accepted this constraint rather than
//! reverting its flattened literals (the review's Check 2
//! recommendation); a small EVALUATING helper (unescape-then-compare
//! instead of match-raw-text) that would retire this constraint and let
//! production keep idiomatic wrapping is queued for cluster 7 or its own
//! follow-up, not built here.

#![allow(dead_code)]

use std::collections::HashMap;
use std::path::PathBuf;

/// One converted site's expected shape.
///
/// `target` is EITHER a `pub(crate) const` NAME from `facade.rs` (e.g.
/// `"TARGET_REGISTRATIONS"`) — resolved against the facade's own string
/// value, so a table entry can never silently drift from what the facade
/// actually mints — OR a bare `restact.`-prefixed literal (e.g.
/// `"restact.guest.registrations"`) for a target the facade does not (yet)
/// name a constant for, per rule 8's not-yet-shipped guest-text target.
pub struct SitePin {
    pub file: &'static str,
    pub fragment: &'static str,
    pub level: &'static str,
    pub target: &'static str,
    pub args: &'static str,
}

/// Read `host/src/telemetry/facade.rs` and parse every
/// `pub(crate) const NAME: &str = "value";` line into a name -> value map.
/// Textual, not compiled: a `#[cfg(feature = "postgres")]`-gated constant
/// (e.g. `TARGET_STORE_PG`) is still present in the SOURCE TEXT regardless
/// of which features this test binary itself was built with, so it resolves
/// the same way in every build.
fn facade_constants() -> HashMap<String, String> {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("src/telemetry/facade.rs");
    let text = std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("read host/src/telemetry/facade.rs: {e}"));
    let mut map = HashMap::new();
    for line in text.lines() {
        let line = line.trim();
        let Some(rest) = line.strip_prefix("pub(crate) const ") else {
            continue;
        };
        let Some((name, rest)) = rest.split_once(':') else {
            continue;
        };
        let rest = rest.trim();
        let Some(rest) = rest.strip_prefix("&str = \"") else {
            continue;
        };
        let Some(end) = rest.find("\";") else {
            continue;
        };
        map.insert(name.trim().to_string(), rest[..end].to_string());
    }
    map
}

/// Resolve a `SitePin::target` spec to its actual string value.
fn resolve_target_spec(spec: &str, facade: &HashMap<String, String>) -> String {
    if spec.starts_with("restact.") {
        return spec.to_string();
    }
    facade.get(spec).cloned().unwrap_or_else(|| {
        panic!(
            "site_pin: no `pub(crate) const {spec}` found in facade.rs — a SitePin's `target` \
             must be either a bare `restact.`-prefixed literal or an exact facade constant name"
        )
    })
}

/// Resolve a target EXPRESSION as it appears in source (e.g.
/// `crate::telemetry::facade::TARGET_REGISTRATIONS` or a bare string
/// literal) to its actual string value, the same way regardless of which
/// shape the implementer wrote.
fn resolve_target_expr(expr: &str, facade: &HashMap<String, String>) -> String {
    let expr = expr.trim();
    if let Some(inner) = expr.strip_prefix('"') {
        if let Some(end) = inner.find('"') {
            return inner[..end].to_string();
        }
    }
    let name = expr.rsplit("::").next().unwrap_or(expr).trim();
    facade.get(name).cloned().unwrap_or_else(|| {
        panic!(
            "site_pin: target expression {expr:?} resolves to constant name {name:?}, which is \
             not a `pub(crate) const` in facade.rs"
        )
    })
}

/// Collapse every run of whitespace (including newlines) to one space and
/// trim both ends — so a reformatted-but-unchanged macro call still
/// compares equal.
fn collapse_ws(s: &str) -> String {
    let mut out = String::new();
    let mut last_was_space = true;
    for ch in s.chars() {
        if ch.is_whitespace() {
            if !last_was_space {
                out.push(' ');
                last_was_space = true;
            }
        } else {
            out.push(ch);
            last_was_space = false;
        }
    }
    if out.ends_with(' ') {
        out.pop();
    }
    out
}

/// A located `tracing::<level>!( … )` call: its level name, the RESOLVED
/// target string, and the whitespace-collapsed trailing args text.
struct LocatedCall {
    level: String,
    target_value: String,
    /// Whitespace-collapsed text between `target: <expr>,` and the message
    /// literal's opening quote — empty for every site this helper covers
    /// today (I-1). A non-empty value means the site grew a
    /// structured field this helper does not yet know how to check.
    fields: String,
    args: String,
}

const LEVEL_NAMES: &[&str] = &["error", "warn", "info", "debug", "trace"];

/// If `bytes[i]` is `r` and it opens a raw string literal (`r`, then zero or
/// more `#`, then `"`), returns the hash count; else `None`. Used by
/// [`locate_and_extract`]'s quote-aware scan so a raw string (needed when a
/// byte-identical message itself contains an unescaped `"`) is recognized
/// rather than mis-parsed as a normal string whose first embedded `"` would
/// end it early. [`locate_call_by_anchor`] does NOT call this — its own
/// quote-aware scan has no raw-string state at all (m-3e;
/// every `AuditSitePin` anchor to date sits in the call's ARGUMENTS, never
/// inside a raw-string message literal, so it has never needed one).
fn raw_string_prefix_hashes(bytes: &[u8], i: usize) -> Option<usize> {
    if bytes.get(i) != Some(&b'r') {
        return None;
    }
    let mut n = 0usize;
    while bytes.get(i + 1 + n) == Some(&b'#') {
        n += 1;
    }
    if bytes.get(i + 1 + n) == Some(&b'"') {
        Some(n)
    } else {
        None
    }
}

/// Whether the raw string opened with `n` hashes closes at `bytes[i]` (a
/// `"` already confirmed by the caller): true only when the `n` bytes
/// immediately following are ALL `#` — Rust's own raw-string closing rule.
fn raw_string_closes_here(bytes: &[u8], i: usize, n: usize) -> bool {
    (1..=n).all(|k| bytes.get(i + k) == Some(&b'#'))
}

/// Locate the ENCLOSING `tracing::<level>!( … )` call for `fragment` inside
/// `source`, and extract its level/target/args. Panics (with a message that
/// names the mismatch) on any structural surprise — this function is a test
/// helper, not production code, so a panic is the correct failure mode.
fn locate_and_extract(source: &str, fragment: &str, facade: &HashMap<String, String>) -> LocatedCall {
    let occurrences = source.matches(fragment).count();
    assert_eq!(
        occurrences, 1,
        "site_pin: fragment {fragment:?} must appear EXACTLY once in the source (found \
         {occurrences}) — an ambiguous fragment cannot be pinned to one call site"
    );
    let fragment_pos =
        source.find(fragment).unwrap_or_else(|| panic!("site_pin: fragment {fragment:?} not found in source at all"));

    // Find the nearest preceding `tracing::<ident>!(` — walking strictly
    // backwards so nothing else (`tracing::Instrument`, `tracing::field::Empty`,
    // an unrelated `tracing::` path) can be mistaken for it, and so no OTHER
    // `tracing::`/`eprintln!` call can lie between the one we pick and the
    // fragment (I-1's fix step 2).
    let mut search_end = fragment_pos;
    let (call_start, bang_pos, level) = loop {
        let Some(rel) = source[..search_end].rfind("tracing::") else {
            panic!(
                "site_pin: no `tracing::<level>!(` call precedes fragment {fragment:?} (byte \
                 {fragment_pos}); nearby source:\n{:?}",
                &source[fragment_pos.saturating_sub(80)..(fragment_pos + 20).min(source.len())]
            );
        };
        let after_colons = &source[rel + "tracing::".len()..];
        let Some(bang_rel) = after_colons.find('!') else {
            search_end = rel;
            continue;
        };
        // The identifier between `tracing::` and `!` must be a plain level
        // name with no other punctuation in between (rules out
        // `tracing::field::Empty` or a `!=` appearing later in the line).
        let ident = &after_colons[..bang_rel];
        let is_level = LEVEL_NAMES.contains(&ident) && !ident.contains(':') && !ident.contains(char::is_whitespace);
        let after_bang = after_colons[bang_rel + 1..].trim_start();
        if is_level && after_bang.starts_with('(') {
            break (rel, rel + "tracing::".len() + bang_rel + 1, ident.to_string());
        }
        search_end = rel;
    };

    // No other `eprintln!` may lie between the call we picked and the
    // fragment it encloses (I-1's fix step 2, defensive half — the
    // backwards-nearest search above already rules out an intervening
    // `tracing::` call by construction).
    let between = &source[call_start..fragment_pos];
    assert!(
        !between.contains("eprintln!"),
        "site_pin: an `eprintln!` call lies between the located tracing::{level}!( at byte \
         {call_start} and fragment {fragment:?} — picked the wrong enclosing call"
    );

    // Quote-aware scan from the `!(` onward: find the opening paren, the
    // matching CLOSING paren (never confused by a literal `(`/`)` INSIDE the
    // message string, e.g. "async-op create failed ({e})"), and every
    // top-level string-literal span along the way.
    let open_paren = bang_pos
        + source[bang_pos..]
            .find('(')
            .unwrap_or_else(|| panic!("site_pin: no `(` after tracing::{level}! at byte {bang_pos}"));
    let bytes = source.as_bytes();
    let mut depth = 0i32;
    let mut in_string = false;
    let mut escaped = false;
    // `Some(n)` while scanning the BODY of a raw string literal (`r##..#"…"#..##`)
    // opened with `n` `#` characters — a byte-identical message that itself
    // contains an unescaped `"` (e.g. ADR-0100 B.6 cluster 6's governed-creation
    // fatal line, which quotes the word `"ungoverned"` verbatim) can only be
    // written as a raw string, since a normal string's `\"` escape would put a
    // literal BACKSLASH in the source text that a `fragment` built from the
    // COMPILED (escape-resolved) constant can never byte-match. Inside a raw
    // string, an embedded `"` is content, not a terminator — only a `"` followed
    // immediately by exactly `n` `#` characters closes it — so it needs its own
    // state, never merged into the normal-string `in_string`/`escaped` handling
    // above (which would otherwise treat the first embedded `"` as the closer).
    let mut raw_hashes: Option<usize> = None;
    // `(quote_open, quote_close, raw_hash_count)` — `raw_hash_count` is
    // `None` for a normal string (no `r`/`#` prefix to skip) and `Some(n)`
    // for a raw string opened with `n` hashes, so the fields/args slicing
    // below can step OUTSIDE the quote bytes to the true start (`r`) / end
    // (trailing `#`s) of the literal, not just its quoted content. `n` MAY
    // be `0` (a legal `r"…"` spelling, no `#` at all) — that is why this is
    // `Option<usize>` and not a bare `usize` with `0` doing double duty as
    // "not raw": a plain `usize` cannot distinguish "normal string" from
    // "raw string opened with zero hashes", and conflating them is exactly
    // what let `r"…"`'s own `r` prefix leak into the `fields` region below,
    // a false RED on a legal spelling (m-5).
    let mut string_spans: Vec<(usize, usize, Option<usize>)> = Vec::new();
    let mut string_open_at = 0usize;
    let mut i = open_paren;
    let close_paren = loop {
        if i >= bytes.len() {
            panic!("site_pin: unterminated tracing::{level}!( starting at byte {open_paren}");
        }
        let c = bytes[i] as char;
        if let Some(n) = raw_hashes {
            if c == '"' && raw_string_closes_here(bytes, i, n) {
                string_spans.push((string_open_at, i, Some(n)));
                raw_hashes = None;
                i += n;
            }
        } else if in_string {
            if escaped {
                escaped = false;
            } else if c == '\\' {
                escaped = true;
            } else if c == '"' {
                in_string = false;
                string_spans.push((string_open_at, i, None));
            }
        } else {
            match c {
                '"' => {
                    in_string = true;
                    string_open_at = i;
                }
                'r' if raw_string_prefix_hashes(bytes, i).is_some() => {
                    let n = raw_string_prefix_hashes(bytes, i)
                        .unwrap_or_else(|| panic!("site_pin: raw string prefix vanished between checks at byte {i}"));
                    // Position ourselves ON the opening quote (byte `i + 1 + n`)
                    // so `string_open_at` matches a normal string's own
                    // convention (the quote BYTE itself, not the `r`/`#`
                    // prefix) — the trailing `i += 1` below then steps past it,
                    // same as every other single-byte match in this loop.
                    let quote_pos = i + 1 + n;
                    raw_hashes = Some(n);
                    string_open_at = quote_pos;
                    i = quote_pos;
                }
                '(' => depth += 1,
                ')' => {
                    depth -= 1;
                    if depth == 0 {
                        break i;
                    }
                }
                _ => {}
            }
        }
        i += 1;
    };
    assert!(
        fragment_pos >= open_paren && fragment_pos <= close_paren,
        "site_pin: the located tracing::{level}!( call (bytes {open_paren}..{close_paren}) does \
         not enclose fragment {fragment:?} at byte {fragment_pos}"
    );

    let call_body = &source[open_paren + 1..close_paren];

    // `target: <expr>,` — always the first thing inside a converted site's
    // call in this tree (per the facade's own convention); extract `<expr>`
    // up to the next top-level comma. None of these expressions ever
    // contain a comma of their own (a bare path or a string literal), so a
    // plain forward scan for the first comma OUTSIDE the target string span
    // suffices.
    let target_kw_rel = call_body
        .find("target:")
        .unwrap_or_else(|| panic!("site_pin: no `target:` inside tracing::{level}!( for fragment {fragment:?}"));
    let after_target = &call_body[target_kw_rel + "target:".len()..];
    let comma_rel = after_target.find(',').unwrap_or_else(|| {
        panic!("site_pin: no comma after `target:` inside tracing::{level}!( for fragment {fragment:?}")
    });
    let target_expr = after_target[..comma_rel].trim();
    let target_value = resolve_target_expr(target_expr, facade);

    // Absolute (whole-`source`) position of the comma that ends `target:
    // <expr>,` — `call_body` is `source[open_paren + 1..close_paren]`, so
    // its byte offsets are `open_paren + 1` off from `source`'s.
    let target_comma_abs = open_paren + 1 + target_kw_rel + "target:".len() + comma_rel;

    // The message format-string literal: the first (and, in every site this
    // helper covers, only) string literal in the call whose bounds contain
    // `fragment_pos`.
    let (msg_span, raw_hash_count) = string_spans
        .into_iter()
        .find(|&(s, e, _)| s <= fragment_pos && fragment_pos <= e)
        .map(|(s, e, n)| ((s, e), n))
        .unwrap_or_else(|| {
            panic!(
                "site_pin: no string literal inside tracing::{level}!( contains fragment \
                 {fragment:?} at byte {fragment_pos}"
            )
        });

    // R2-B1(a) (review B6-c34.md): `fragment` must FILL the literal, not
    // merely sit inside it — otherwise a byte at either edge (a trailing
    // `.` appended after the fragment, a leading `~` prepended before it)
    // still finds the same literal, still contains the fragment, and passes
    // silently (G7/G8: a whole-literal `fragment` is necessary but not
    // sufficient without this check). `msg_span.0`/`msg_span.1` are the
    // positions of the literal's own opening/closing quote BYTES (not the
    // content), so the content spans `msg_span.0 + 1 .. msg_span.1`
    // exclusive — `fragment` must span exactly that.
    assert_eq!(
        msg_span.0 + 1,
        fragment_pos,
        "site_pin: fragment {fragment:?} does not start at the literal's opening quote — there \
         is at least one byte of the literal BEFORE it that no pin checks"
    );
    assert_eq!(
        fragment_pos + fragment.len(),
        msg_span.1,
        "site_pin: fragment {fragment:?} does not reach the literal's closing quote — there is \
         at least one byte of the literal AFTER it that no pin checks"
    );

    // Review I-1: the text between `target: <expr>,` and the
    // message literal's OPENING quote is where a structured field (e.g.
    // `sub_body = ?e,`) would sit — rule 4 (never-list fields) governs
    // exactly this region, and neither the level/target check above nor the
    // trailing-args check below ever looks at it. Every pinned site today is
    // `target: <expr>, "<message>"` with nothing in between, so this must be
    // whitespace-only; a real future field site becomes a `SitePin.args`-style
    // exact-text column here, not a silent pass.
    //
    // For a RAW string literal, `msg_span.0` is the position of its opening
    // QUOTE byte — same convention as a normal string — but the literal's
    // own `r`/`#`* prefix sits BEFORE that quote and is not itself content;
    // subtracting `1 + n` (the `r` plus the `n` hashes) moves the boundary
    // back to the prefix's own start, so that prefix is correctly excluded
    // from `fields` rather than misread as a structured-field expression.
    // This branches on `raw_hash_count` being `Some`/`None`, NOT on it being
    // nonzero — `Some(0)` (a raw string with ZERO hashes, `r"…"`) must still
    // take the raw-string branch, since its `r` prefix is exactly as real as
    // a `r#"…"#`'s. A `> 0` test here previously treated `Some(0)` the same
    // as `None` (no such literal existed at the time, so it was
    // indistinguishable from "not raw"), which left that `r` byte inside
    // `fields` and falsely reddened a legal spelling (m-5;
    // regression-tested by `m5_zero_hash_raw_string_is_not_misread_as_a_
    // field` below).
    let literal_start = match raw_hash_count {
        Some(n) => msg_span.0 - (1 + n),
        None => msg_span.0,
    };
    let fields = collapse_ws(source[target_comma_abs + 1..literal_start].trim());

    // Trailing args: everything after the message literal's closing quote —
    // and, for a raw string, its trailing `#`* closing sequence too — up to
    // (excluding) the call's own closing paren. (Unlike `literal_start`
    // above, `+ raw_hash_count.unwrap_or(0)` was already correct for
    // `Some(0)` under the old `usize`-with-`0` encoding, since it never
    // needed to distinguish "no hashes" from "not raw" — only
    // `literal_start`'s `r`-prefix subtraction did.)
    let literal_end = msg_span.1 + 1 + raw_hash_count.unwrap_or(0);
    let args_raw = &source[literal_end..close_paren];
    let mut args_trimmed = args_raw.trim();
    if let Some(rest) = args_trimmed.strip_prefix(',') {
        args_trimmed = rest.trim_start();
    }
    if let Some(rest) = args_trimmed.strip_suffix(',') {
        args_trimmed = rest.trim_end();
    }
    let args = collapse_ws(args_trimmed);

    LocatedCall { level, target_value, fields, args }
}

/// Whether `line` opens an inline module at column 0, whatever its visibility. The unit tests' twin is
/// `opens_inline_mod` in `host/src/tests/test_support.rs`.
pub fn opens_inline_mod(line: &str) -> bool {
    let decl = match line.strip_prefix("pub") {
        Some(rest) if rest.starts_with('(') => rest.split_once(')').map_or("", |(_, d)| d).trim_start(),
        Some(rest) => rest.trim_start(),
        None => line,
    };
    decl.starts_with("mod ") && line.trim_end().ends_with('{')
}

/// Strip a column-0 `#[cfg(test)]` + `mod … {` block's body from `source` —
/// the SAME recognition rule the c1/c34 pin files' own
/// `count_production_eprintln` uses (an inline `mod` on the line right after
/// a bare `#[cfg(test)]`, ended by the first column-0 `}`, which — by the
/// same rustfmt convention that check relies on — is that outer mod's own
/// closing brace, never a nested item's). See this file's header comment for
/// why: a message-literal fragment that also appears, unrelated, inside the
/// file's own test module must not make [`locate_and_extract`]'s
/// occurs-exactly-once check ambiguous for a production-only site.
pub fn strip_test_module(source: &str) -> String {
    let mut out = String::with_capacity(source.len());
    let lines: Vec<&str> = source.lines().collect();
    let mut in_test_mod = false;
    for (i, line) in lines.iter().enumerate() {
        if in_test_mod {
            if line.starts_with('}') {
                in_test_mod = false;
            }
            continue;
        }
        let next_is_inline_mod = lines.get(i + 1).is_some_and(|n| opens_inline_mod(n));
        if *line == "#[cfg(test)]" && next_is_inline_mod {
            in_test_mod = true;
            continue;
        }
        out.push_str(line);
        out.push('\n');
    }
    out
}

/// Check every [`SitePin`] in `sites` and return a human-readable failure
/// per mismatch (empty = every site's level, target and args match). Each
/// `file` is read once per distinct path across the whole slice.
pub fn check_sites(sites: &[SitePin]) -> Vec<String> {
    let facade = facade_constants();
    let mut sources: HashMap<&str, String> = HashMap::new();
    let mut failures = Vec::new();
    for pin in sites {
        let source = sources.entry(pin.file).or_insert_with(|| {
            let raw = std::fs::read_to_string(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(pin.file))
                .unwrap_or_else(|e| panic!("read {}: {e}", pin.file));
            strip_test_module(&raw)
        });
        let expected_target = resolve_target_spec(pin.target, &facade);
        let located = locate_and_extract(source, pin.fragment, &facade);
        if located.level != pin.level {
            failures.push(format!(
                "{}: fragment {:?}: level {:?}, expected {:?}",
                pin.file, pin.fragment, located.level, pin.level
            ));
        }
        if located.target_value != expected_target {
            failures.push(format!(
                "{}: fragment {:?}: target {:?}, expected {:?} (spec {:?})",
                pin.file, pin.fragment, located.target_value, expected_target, pin.target
            ));
        }
        if !located.fields.is_empty() {
            failures.push(format!(
                "{}: fragment {:?}: found a structured field between `target:` and the message \
                 literal ({:?}), but this pin lists none — the review I-1",
                pin.file, pin.fragment, located.fields
            ));
        }
        let expected_args = collapse_ws(pin.args);
        if located.args != expected_args {
            failures.push(format!(
                "{}: fragment {:?}: args {:?}, expected {:?}",
                pin.file, pin.fragment, located.args, expected_args
            ));
        }
    }
    failures
}

// ═════════════════════════════════════════════════════════════════════════
// ADR-0100 B.6 cluster 4: audit-line sites — see this file's header comment
// for why these need a DIFFERENT anchor (an argument expression, not a
// message-literal substring).
// ═════════════════════════════════════════════════════════════════════════

/// One audit-line site's expected shape: level, target AND (review
/// B6-c34.md B-1(a)) the exact whole-literal-plus-args text after
/// `target: <expr>,` — the audit RECORD's own per-field content (what
/// `secrets=` names, that the credential never appears, …) is pinned by a
/// dedicated unit test elsewhere, per this cluster's brief, but the
/// ENCLOSING call's message literal and argument list are pinned HERE, the
/// same way [`SitePin`]'s `args`/fields check pins them for a
/// message-anchored site — so wrapping the line in `Debug` quotes
/// (`"{}"` -> `"{:?}"`) or splicing in a structured field ahead of the
/// message literal (e.g. `raw_connector = %connector,`, which would carry
/// the caller's UNESCAPED bytes straight into a JSON `fields.raw_connector`)
/// is caught even though neither mutation moves the `anchor` text below.
pub struct AuditSitePin {
    pub file: &'static str,
    /// A source-text substring that must appear EXACTLY ONCE in `file`'s
    /// production code, sitting inside the arguments of the
    /// `tracing::<level>!( … )` call this pin locates — typically the
    /// audit-record builder's own call expression (e.g. `audit_line(a, b,
    /// c)`), which is far more distinctive than the bare `"{}"` message
    /// literal wrapping it.
    pub anchor: &'static str,
    pub level: &'static str,
    pub target: &'static str,
    /// The whitespace-collapsed, exact text from immediately after
    /// `target: <expr>,` through the call's own closing paren (the message
    /// literal plus every trailing argument) — e.g. `"\"{}\",
    /// audit_line(connector, principal, req, secret_refs, destination,
    /// outcome)"`. There is no separate `fields`/`args` split here (unlike
    /// [`SitePin`]) because every pinned audit site today has NO fields
    /// between `target:` and the message literal — a real future field
    /// site's `rest` value simply grows to include it, the same way
    /// [`SitePin::args`] would.
    pub rest: &'static str,
}

/// Locate the ENCLOSING `tracing::<level>!( … )` call for `anchor` (which
/// sits in the CALL'S ARGUMENTS, not inside a message-literal string, unlike
/// [`locate_and_extract`]'s fragment) and return its level, resolved target,
/// and the whitespace-collapsed `rest` text (review B6-c34.md B-1(a); see
/// [`AuditSitePin::rest`]'s doc comment). Shares the
/// backward-scan-for-`tracing::<level>!(` and quote-aware paren-matching
/// logic with [`locate_and_extract`] (duplicated rather than factored out,
/// to keep each function's contract — "fragment lives in the message
/// literal" vs. "anchor lives in the trailing args" — independently
/// readable; this module is a test helper, not a library with a stability
/// contract to protect via DRY).
fn locate_call_by_anchor(source: &str, anchor: &str, facade: &HashMap<String, String>) -> (String, String, String) {
    let occurrences = source.matches(anchor).count();
    assert_eq!(
        occurrences, 1,
        "site_pin: anchor {anchor:?} must appear EXACTLY once in the source (found \
         {occurrences}) — an ambiguous anchor cannot be pinned to one call site"
    );
    let anchor_pos =
        source.find(anchor).unwrap_or_else(|| panic!("site_pin: anchor {anchor:?} not found in source at all"));

    let mut search_end = anchor_pos;
    let (call_start, bang_pos, level) = loop {
        let Some(rel) = source[..search_end].rfind("tracing::") else {
            panic!(
                "site_pin: no `tracing::<level>!(` call precedes anchor {anchor:?} (byte \
                 {anchor_pos}); nearby source:\n{:?}",
                &source[anchor_pos.saturating_sub(80)..(anchor_pos + 20).min(source.len())]
            );
        };
        let after_colons = &source[rel + "tracing::".len()..];
        let Some(bang_rel) = after_colons.find('!') else {
            search_end = rel;
            continue;
        };
        let ident = &after_colons[..bang_rel];
        let is_level = LEVEL_NAMES.contains(&ident) && !ident.contains(':') && !ident.contains(char::is_whitespace);
        let after_bang = after_colons[bang_rel + 1..].trim_start();
        if is_level && after_bang.starts_with('(') {
            break (rel, rel + "tracing::".len() + bang_rel + 1, ident.to_string());
        }
        search_end = rel;
    };

    let between = &source[call_start..anchor_pos];
    assert!(
        !between.contains("eprintln!"),
        "site_pin: an `eprintln!` call lies between the located tracing::{level}!( at byte \
         {call_start} and anchor {anchor:?} — picked the wrong enclosing call"
    );

    let open_paren = bang_pos
        + source[bang_pos..]
            .find('(')
            .unwrap_or_else(|| panic!("site_pin: no `(` after tracing::{level}! at byte {bang_pos}"));
    let bytes = source.as_bytes();
    let mut depth = 0i32;
    let mut in_string = false;
    let mut escaped = false;
    let mut i = open_paren;
    let close_paren = loop {
        if i >= bytes.len() {
            panic!("site_pin: unterminated tracing::{level}!( starting at byte {open_paren}");
        }
        let c = bytes[i] as char;
        if in_string {
            if escaped {
                escaped = false;
            } else if c == '\\' {
                escaped = true;
            } else if c == '"' {
                in_string = false;
            }
        } else {
            match c {
                '"' => in_string = true,
                '(' => depth += 1,
                ')' => {
                    depth -= 1;
                    if depth == 0 {
                        break i;
                    }
                }
                _ => {}
            }
        }
        i += 1;
    };
    assert!(
        anchor_pos >= open_paren && anchor_pos <= close_paren,
        "site_pin: the located tracing::{level}!( call (bytes {open_paren}..{close_paren}) does \
         not enclose anchor {anchor:?} at byte {anchor_pos}"
    );

    let call_body = &source[open_paren + 1..close_paren];
    let target_kw_rel = call_body
        .find("target:")
        .unwrap_or_else(|| panic!("site_pin: no `target:` inside tracing::{level}!( for anchor {anchor:?}"));
    let after_target = &call_body[target_kw_rel + "target:".len()..];
    let comma_rel = after_target.find(',').unwrap_or_else(|| {
        panic!("site_pin: no comma after `target:` inside tracing::{level}!( for anchor {anchor:?}")
    });
    let target_expr = after_target[..comma_rel].trim();
    let target_value = resolve_target_expr(target_expr, facade);

    // Everything after the comma that ends `target: <expr>,`, through the
    // call's own closing paren — the message literal plus every trailing
    // argument, whitespace-collapsed the same way `collapse_ws` normalizes
    // [`SitePin`]'s `args`/`fields`, so reformatting alone never flips this
    // pin (review B6-c34.md B-1(a)).
    let rest = collapse_ws(after_target[comma_rel + 1..].trim());

    (level, target_value, rest)
}

/// Check every [`AuditSitePin`] in `sites` — mirrors [`check_sites`]'s
/// level/target check, plus the `rest` (message-literal + args) exact-text
/// check in place of [`check_sites`]'s separate fields/args checks (see
/// [`AuditSitePin::rest`]'s own doc comment for why this site needs a single
/// combined column instead of that split).
pub fn check_audit_sites(sites: &[AuditSitePin]) -> Vec<String> {
    let facade = facade_constants();
    let mut sources: HashMap<&str, String> = HashMap::new();
    let mut failures = Vec::new();
    for pin in sites {
        let source = sources.entry(pin.file).or_insert_with(|| {
            let raw = std::fs::read_to_string(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(pin.file))
                .unwrap_or_else(|e| panic!("read {}: {e}", pin.file));
            strip_test_module(&raw)
        });
        let expected_target = resolve_target_spec(pin.target, &facade);
        let (level, target_value, rest) = locate_call_by_anchor(source, pin.anchor, &facade);
        if level != pin.level {
            failures
                .push(format!("{}: anchor {:?}: level {:?}, expected {:?}", pin.file, pin.anchor, level, pin.level));
        }
        if target_value != expected_target {
            failures.push(format!(
                "{}: anchor {:?}: target {:?}, expected {:?} (spec {:?})",
                pin.file, pin.anchor, target_value, expected_target, pin.target
            ));
        }
        let expected_rest = collapse_ws(pin.rest);
        if rest != expected_rest {
            failures.push(format!(
                "{}: anchor {:?}: rest (message literal + args) {:?}, expected {:?} — review \
                 B6-c34.md B-1(a): the audit line's message literal and every trailing \
                 argument must match exactly",
                pin.file, pin.anchor, rest, expected_rest
            ));
        }
    }
    failures
}

// ═════════════════════════════════════════════════════════════════════════
// ADR-0100 B.6 cluster 6 fix round 1 (m-5): a synthetic
// self-test for `locate_and_extract`'s raw-string handling — no live
// `.rs` source or `facade.rs` file is needed, since `locate_and_extract`
// takes both `source` and `facade` as plain arguments. This is compiled
// (and run) once per integration-test binary that includes this file via
// `#[path = "common/site_pin.rs"] mod site_pin;` — harmless duplication,
// not a new test surface, matching this module's existing convention of
// being included rather than a standalone crate.
// ═════════════════════════════════════════════════════════════════════════

#[cfg(test)]
mod tests {
    use super::*;

    fn synthetic_facade() -> HashMap<String, String> {
        let mut m = HashMap::new();
        m.insert("TARGET_SYNTH".to_string(), "restact.synth".to_string());
        m
    }

    /// A test module with a visibility qualifier is stripped like a plain one; a production module is kept.
    #[test]
    fn strip_test_module_accepts_a_visibility_qualifier() {
        for vis in ["", "pub ", "pub(crate) ", "pub(super) ", "pub(in crate::a) "] {
            let source = format!("fn a() {{}}\n#[cfg(test)]\n{vis}mod tests {{\n    fn t() {{}}\n}}\nfn b() {{}}\n");
            assert_eq!(strip_test_module(&source), "fn a() {}\nfn b() {}\n", "{vis:?}");
        }
        let kept = "pub(crate) mod live {\n    fn p() {}\n}\n#[cfg(test)]\npub(crate) mod tests;\nfn b() {}\n";
        assert_eq!(strip_test_module(kept), kept);
    }

    /// The bug this regression-tests: a raw string literal opened with
    /// ZERO hashes (`r"…"`, the legal minimal raw-string spelling — no `#`
    /// at all) must be recognized as raw, not folded into "normal string"
    /// the way a `usize`-typed `raw_hash_count` (where `0` meant BOTH
    /// "zero hashes" and "not raw at all") did. Before the fix,
    /// `literal_start`'s `if raw_hash_count > 0 { … } else { 0 }` guard
    /// left this literal's own `r` prefix INSIDE the `fields` slice, so a
    /// wholly legal, unchanged raw-string site falsely reddened as "found
    /// a structured field ... (\"r\")" — the review's Check 2 case C,
    /// attacked live there and reproduced here as a standing test.
    #[test]
    fn m5_zero_hash_raw_string_is_not_misread_as_a_field() {
        let facade = synthetic_facade();
        let source = "tracing::error!(\n    target: TARGET_SYNTH,\n    r\"zero hash raw string\"\n);\n";
        let located = locate_and_extract(source, "zero hash raw string", &facade);

        assert_eq!(located.level, "error");
        assert_eq!(located.target_value, "restact.synth");
        assert_eq!(
            located.fields, "",
            "a zero-hash raw string's own `r` prefix must never appear in `fields` (m-5); got \
             {:?}",
            located.fields
        );
        assert_eq!(located.args, "");
    }

    /// Sibling control: the identical message spelled as an ORDINARY
    /// (non-raw) string must behave the same way — proving the fix
    /// distinguishes "raw with zero hashes" from "not raw at all" without
    /// disturbing the ordinary-string path the two share code with.
    #[test]
    fn m5_ordinary_string_sibling_still_has_empty_fields() {
        let facade = synthetic_facade();
        let source = "tracing::error!(\n    target: TARGET_SYNTH,\n    \"zero hash raw string\"\n);\n";
        let located = locate_and_extract(source, "zero hash raw string", &facade);

        assert_eq!(located.target_value, "restact.synth");
        assert_eq!(located.fields, "");
    }

    /// A multi-hash raw string (`r##"…"##`, review's Check 2 case A) was
    /// already correct before the fix and must stay correct after
    /// switching `raw_hash_count` from `usize` to `Option<usize>` — no
    /// regression on the case the helper already handled.
    #[test]
    fn m5_multi_hash_raw_string_still_has_empty_fields() {
        let facade = synthetic_facade();
        let source = "tracing::error!(\n    target: TARGET_SYNTH,\n    r##\"alpha \"# beta\"##\n);\n";
        let located = locate_and_extract(source, "alpha \"# beta", &facade);

        assert_eq!(located.target_value, "restact.synth");
        assert_eq!(located.fields, "");
    }

    /// A structured field genuinely present ahead of a zero-hash raw
    /// string must still be caught (the false RED this fix removes must
    /// not become a false GREEN that hides a real field).
    #[test]
    fn m5_zero_hash_raw_string_with_a_real_field_is_still_caught() {
        let facade = synthetic_facade();
        let source =
            "tracing::error!(\n    target: TARGET_SYNTH,\n    detail = 1,\n    r\"zero hash raw string\"\n);\n";
        let located = locate_and_extract(source, "zero hash raw string", &facade);

        assert_eq!(
            located.fields, "detail = 1,",
            "a real structured field ahead of a zero-hash raw string must still be reported, \
             not swallowed by the m-5 fix; got {:?}",
            located.fields
        );
    }
}
