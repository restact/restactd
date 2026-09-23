//! ADR-0100 B.6 rule 9 — the ONE shared helper both cluster pin files
//! (`adr0100_b6_c1_registrations_events.rs`, `adr0100_b6_c2_store_pg.rs`) use
//! to check a converted site's LEVEL, TARGET and ARGS, not only its message
//! text. Per `review-B6-c1.md` I-1: a substring-only check (`.contains(msg)`)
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
    let text = std::fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("read host/src/telemetry/facade.rs: {e}"));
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
    /// today (review-B6-c12.md I-1). A non-empty value means the site grew a
    /// structured field this helper does not yet know how to check.
    fields: String,
    args: String,
}

const LEVEL_NAMES: &[&str] = &["error", "warn", "info", "debug", "trace"];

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
    let fragment_pos = source.find(fragment).unwrap_or_else(|| {
        panic!("site_pin: fragment {fragment:?} not found in source at all")
    });

    // Find the nearest preceding `tracing::<ident>!(` — walking strictly
    // backwards so nothing else (`tracing::Instrument`, `tracing::field::Empty`,
    // an unrelated `tracing::` path) can be mistaken for it, and so no OTHER
    // `tracing::`/`eprintln!` call can lie between the one we pick and the
    // fragment (review-B6-c1.md I-1's fix step 2).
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
        let is_level = LEVEL_NAMES.contains(&ident)
            && !ident.contains(':')
            && !ident.contains(char::is_whitespace);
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
    let open_paren = bang_pos + source[bang_pos..].find('(').unwrap_or_else(|| {
        panic!("site_pin: no `(` after tracing::{level}! at byte {bang_pos}")
    });
    let bytes = source.as_bytes();
    let mut depth = 0i32;
    let mut in_string = false;
    let mut escaped = false;
    let mut string_spans: Vec<(usize, usize)> = Vec::new();
    let mut string_open_at = 0usize;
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
                string_spans.push((string_open_at, i));
            }
        } else {
            match c {
                '"' => {
                    in_string = true;
                    string_open_at = i;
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
    let target_kw_rel = call_body.find("target:").unwrap_or_else(|| {
        panic!("site_pin: no `target:` inside tracing::{level}!( for fragment {fragment:?}")
    });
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
    let msg_span = string_spans
        .into_iter()
        .find(|&(s, e)| s <= fragment_pos && fragment_pos <= e)
        .unwrap_or_else(|| {
            panic!(
                "site_pin: no string literal inside tracing::{level}!( contains fragment \
                 {fragment:?} at byte {fragment_pos}"
            )
        });

    // review-B6-c12.md I-1: the text between `target: <expr>,` and the
    // message literal's OPENING quote is where a structured field (e.g.
    // `sub_body = ?e,`) would sit — rule 4 (never-list fields) governs
    // exactly this region, and neither the level/target check above nor the
    // trailing-args check below ever looks at it. Every pinned site today is
    // `target: <expr>, "<message>"` with nothing in between, so this must be
    // whitespace-only; a real future field site becomes a `SitePin.args`-style
    // exact-text column here, not a silent pass.
    let fields = collapse_ws(source[target_comma_abs + 1..msg_span.0].trim());

    // Trailing args: everything after the message literal's closing quote,
    // up to (excluding) the call's own closing paren.
    let args_raw = &source[msg_span.1 + 1..close_paren];
    let mut args_trimmed = args_raw.trim();
    if let Some(rest) = args_trimmed.strip_prefix(',') {
        args_trimmed = rest.trim_start();
    }
    if let Some(rest) = args_trimmed.strip_suffix(',') {
        args_trimmed = rest.trim_end();
    }
    let args = collapse_ws(args_trimmed);

    LocatedCall {
        level,
        target_value,
        fields,
        args,
    }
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
            std::fs::read_to_string(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(pin.file))
                .unwrap_or_else(|e| panic!("read {}: {e}", pin.file))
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
                 literal ({:?}), but this pin lists none — review-B6-c12.md I-1",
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
