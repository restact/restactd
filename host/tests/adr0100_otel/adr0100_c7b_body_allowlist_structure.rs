//! ADR-0100 C.7b pins 4 and 5 — the structure of `facade::EXPORT_BODY_TARGETS`
//! (P-2 option A, ADR-0100 D6).
//!
//! Source-text pins (the list is `pub(crate)`, so an integration test reads
//! `host/src/telemetry/facade.rs` rather than the compiled value — the same
//! textual approach `common/site_pin.rs` takes for the B.6 site tables):
//!
//! - **Pin 5 (declared consts, exact entries).** `EXPORT_BODY_TARGETS` is
//!   declared in `facade.rs` as `&[&str]`; every entry is a bare `TARGET_*`
//!   identifier naming a `pub(crate) const` of that file — never a string
//!   literal, never a path, never a macro; no duplicate; and each listed
//!   const's doc comment records `body exported: path-free` (D6's
//!   listing rule). EXACT matching is pinned behaviourally in
//!   `adr0100_c7b_inproc_appender.rs` (near-miss targets carry no body).
//! - **Pin 4 (site inventory per listed target).** The set of listed
//!   targets equals [`INVENTORY`]'s, and for each one every production emit
//!   site (`target: …TARGET_X`) is counted and checked against its recorded
//!   row (file, message literal, level, no field, no argument — via
//!   `common/site_pin.rs::check_sites`). A NEW site on a listed target, an
//!   edited message, a changed level, an added field/argument, a second
//!   spelling of the target (a string literal `"restact.sse"`), or any other
//!   production reference to the const (an alias `const X: &str =
//!   TARGET_SSE;` that a site could then use) turns this RED until the row is
//!   updated — and updating the row is what forces the path-free re-audit.
//!
//! **The audit (re-derived at restact 3b78013 with `rg`, 2026-09-25):**
//! - `TARGET_SSE` (`restact.sse`): ONE site, `host/src/lib.rs:2843`,
//!   `tracing::debug!(target: telemetry::facade::TARGET_SSE, "sse subscribe")`
//!   — a compile-time literal, no interpolation. DEBUG: silent at the
//!   default `restact.=info`, so its body is exported only under an explicit
//!   `RESTACT_LOG` that enables it.
//! - `TARGET_LIFECYCLE` (`restact.lifecycle`): FOUR sites, all in
//!   `host/src/server/serve.rs`: one per shutdown signal, each a
//!   compile-time literal with no interpolation, and two that count the
//!   accepted operations waiting at a stop and those it did not start (a
//!   literal plus that number, and the configured wait in seconds).
//!
//! - **Pin 5 hardening (review C.7b m-3, widened by Round 2 R2-2).** Every
//!   `const`/`static` item in `facade.rs`, of type `&str` or `&'static str`,
//!   at ANY visibility, under ANY name, must be a plain, escape-free string
//!   literal — never `concat!`, `const_format`, an alias of another const,
//!   or a literal containing a `\` escape. This is a **source-text
//!   tripwire on facade.rs, not a proof** — the runtime guarantee that only
//!   an exact `EXPORT_BODY_TARGETS` entry carries a body is pin 1
//!   (`adr0100_c7b_inproc_appender.rs`'s near-miss-target behavioural
//!   check). **Named residual, not caught here (D.11):** a `concat!` (or
//!   other macro) value declared OUTSIDE `facade.rs`, or written INLINE in
//!   a `target:` argument rather than through any named const — this test
//!   reads only `facade.rs`'s own `const`/`static` declarations.
//!
//! RED before C.7b: `EXPORT_BODY_TARGETS` does not exist.
//!
//! Mutations this file must catch: an emit site with `{path}` added on
//! `restact.sse` → pin 4; a string-literal entry, or a target listed without
//! an inventory row → pin 5 / pin 4; a `concat!`-built alias const (`const`
//! or `static`, any visibility, `&str` or `&'static str`), or a literal
//! containing a `\` escape → the pin 5 hardening test.
//!
//! Run: `cargo test -p restactd --features otel --test
//! adr0100_c7b_body_allowlist_structure`. Textual, but gated on `otel` like
//! the rest of C.7b: the list only governs what the otel log signal exports,
//! and the default-feature suite must stay green while C.7b is RED.

#![cfg(feature = "otel")]
use crate::site_pin;

use std::path::{Path, PathBuf};

use site_pin::SitePin;

/// Every listed target's const name → its audited production sites.
const INVENTORY: &[(&str, &[SitePin])] = &[
    (
        "TARGET_SSE",
        &[SitePin {
            file: "src/sse.rs",
            fragment: "sse subscribe",
            level: "debug",
            target: "TARGET_SSE",
            args: "",
        }],
    ),
    (
        "TARGET_LIFECYCLE",
        &[
            SitePin {
                file: "src/server/serve.rs",
                fragment: "shutdown signal received; draining in-flight requests",
                level: "info",
                target: "TARGET_LIFECYCLE",
                args: "",
            },
            SitePin {
                file: "src/server/serve.rs",
                fragment: "second shutdown signal received; closing the connections still open",
                level: "info",
                target: "TARGET_LIFECYCLE",
                args: "",
            },
            // Counts the host keeps and the configured wait in seconds; no line names an operation, registration, route or key.
            SitePin {
                file: "src/server/serve.rs",
                fragment: "{waiting} accepted asynchronous operation(s) waiting to start at the stop; the host can need {wait_secs} s or more to run or settle them, and a host killed sooner can lose them",
                level: "warn",
                target: "TARGET_LIFECYCLE",
                args: "",
            },
            SitePin {
                file: "src/server/serve.rs",
                fragment: "{unstarted} accepted asynchronous operation(s) had not started at the stop and will not run; the host settles each as failed and releases its Idempotency-Key",
                level: "warn",
                target: "TARGET_LIFECYCLE",
                args: "",
            },
            SitePin {
                file: "src/server/serve.rs",
                fragment: "{queued} schedule or subscription firing(s) claimed and waiting for their turn at the stop; a stop does not wait for them, and one that has not started when the host exits is lost",
                level: "warn",
                target: "TARGET_LIFECYCLE",
                args: "",
            },
            SitePin {
                file: "src/server/serve.rs",
                fragment: "{lost} claimed schedule or subscription firing(s) had not started at the exit and will not run",
                level: "warn",
                target: "TARGET_LIFECYCLE",
                args: "",
            },
        ],
    ),
    // Variable names, host-computed numbers, hyper's own error text and the OS error from a socket option; no peer
    // address, path or caller value.
    (
        "TARGET_CONNECTIONS",
        &[
            SitePin {
                file: "src/server/listen.rs",
                fragment: "warning: per-source connection share reached ({MAX_PER_SOURCE_VAR}={max}): refused {n} connection(s) since the last report",
                level: "warn",
                target: "TARGET_CONNECTIONS",
                args: "",
            },
            SitePin {
                file: "src/server/listen.rs",
                fragment: "warning: connection cap reached ({MAX_CONNECTIONS_VAR}={cap}): refused {n} connection(s) since the last report, {open} open",
                level: "warn",
                target: "TARGET_CONNECTIONS",
                args: "",
            },
            SitePin {
                file: "src/server/listen.rs",
                fragment: "warning: could not set {SEND_BUFFER_VAR} on an accepted connection ({e}): refused {n} connection(s) since the last report",
                level: "warn",
                target: "TARGET_CONNECTIONS",
                args: "",
            },
            SitePin {
                file: "src/server/listen.rs",
                fragment: "warning: could not set TCP_NODELAY on an accepted connection ({e}): refused {n} connection(s) since the last report",
                level: "warn",
                target: "TARGET_CONNECTIONS",
                args: "",
            },
            SitePin {
                file: "src/server/listen.rs",
                fragment: "warning: {why}: closing {open} connection(s) still open",
                level: "warn",
                target: "TARGET_CONNECTIONS",
                args: "",
            },
            SitePin {
                file: "src/server/listen.rs",
                fragment: "connection ended: {e}",
                level: "debug",
                target: "TARGET_CONNECTIONS",
                args: "",
            },
        ],
    ),
];

const LIST_DECL: &str = "pub(crate) const EXPORT_BODY_TARGETS: &[&str] = &[";

fn host_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

fn facade_text() -> String {
    std::fs::read_to_string(host_dir().join("src/telemetry/facade.rs")).expect("read facade.rs")
}

/// Drop `//` comments (doc comments included) — a comment is never an emit
/// site or a reference. Quote-parity keeps a `//` inside a string literal
/// (`"http://…"`).
fn strip_comments(src: &str) -> String {
    let mut out = String::with_capacity(src.len());
    for line in src.lines() {
        let b = line.as_bytes();
        let mut in_str = false;
        let mut cut = line.len();
        let mut i = 0;
        while i < b.len() {
            match b[i] {
                b'\\' if in_str => i += 1,
                b'"' => in_str = !in_str,
                b'/' if !in_str && b.get(i + 1) == Some(&b'/') => {
                    cut = i;
                    break;
                }
                _ => {}
            }
            i += 1;
        }
        out.push_str(&line[..cut]);
        out.push('\n');
    }
    out
}

/// The `EXPORT_BODY_TARGETS` entries, as written, or `None` when the list is
/// not declared in the pinned shape.
fn list_entries(facade: &str) -> Option<Vec<String>> {
    let code = strip_comments(facade);
    let start = code.find(LIST_DECL)? + LIST_DECL.len();
    let end = start + code[start..].find("];")?;
    Some(
        code[start..end]
            .split(',')
            .map(|e| e.split_whitespace().collect::<Vec<_>>().join(" "))
            .filter(|e| !e.is_empty())
            .collect(),
    )
}

/// The contiguous `///` block directly above `pub(crate) const NAME:`.
fn doc_comment_of(facade: &str, name: &str) -> String {
    let decl = format!("pub(crate) const {name}: &str");
    let lines: Vec<&str> = facade.lines().collect();
    let Some(idx) = lines.iter().position(|l| l.trim_start().starts_with(&decl)) else {
        return String::new();
    };
    let mut doc = Vec::new();
    let mut i = idx;
    while i > 0 {
        i -= 1;
        let t = lines[i].trim_start();
        if t.starts_with("///") {
            doc.push(t);
        } else if t.starts_with("#[") {
            continue;
        } else {
            break;
        }
    }
    doc.reverse();
    doc.join("\n")
}

fn facade_const_value(facade: &str, name: &str) -> Option<String> {
    let decl = format!("pub(crate) const {name}: &str = \"");
    let line = facade.lines().find(|l| l.trim_start().starts_with(&decl))?;
    let rest = &line.trim_start()[decl.len()..];
    Some(rest[..rest.find("\";")?].to_string())
}

/// Every production `.rs` file under `host/src` (test-only modules — the
/// out-of-line `#[cfg(test)] mod` files — excluded; inline column-0
/// `#[cfg(test)] mod … {}` blocks stripped per file).
fn production_sources() -> Vec<(String, String)> {
    fn walk(dir: &Path, out: &mut Vec<PathBuf>) {
        let mut entries: Vec<_> = std::fs::read_dir(dir).expect("read_dir").map(|e| e.expect("entry").path()).collect();
        entries.sort();
        for p in entries {
            if p.is_dir() {
                walk(&p, out);
            } else if p.extension().is_some_and(|x| x == "rs") {
                out.push(p);
            }
        }
    }
    let src = host_dir().join("src");
    let mut files = Vec::new();
    walk(&src, &mut files);
    files
        .into_iter()
        .filter(|p| {
            let n = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
            !(n.ends_with("_tests.rs") || n == "test_capture.rs")
        })
        .map(|p| {
            let rel = p.strip_prefix(host_dir()).expect("under host/").to_string_lossy().into_owned();
            let text = std::fs::read_to_string(&p).expect("read source");
            (rel, strip_comments(&site_pin::strip_test_module(&text)))
        })
        .collect()
}

fn ident_at(code: &str, i: usize, name: &str) -> bool {
    let b = code.as_bytes();
    let is_id = |c: u8| c.is_ascii_alphanumeric() || c == b'_';
    code[i..].starts_with(name) && (i == 0 || !is_id(b[i - 1])) && b.get(i + name.len()).is_none_or(|c| !is_id(*c))
}

/// Pin 5: the list exists, its entries are declared `TARGET_*` consts,
/// unique, each documented as path-free.
fn c7b_pin5_export_body_targets_are_declared_target_consts() {
    let facade = facade_text();
    let entries = list_entries(&facade).unwrap_or_else(|| {
        panic!(
            "pin 5: `{LIST_DECL} … ];` is not declared in host/src/telemetry/facade.rs — the P-2 option A \
             body allowlist (ADR-0100 D6) must exist, as a `&[&str]` of `TARGET_*` consts"
        )
    });
    let mut failures = Vec::new();
    if entries.is_empty() {
        failures.push("EXPORT_BODY_TARGETS is empty; the amendment lists TARGET_SSE and TARGET_LIFECYCLE".to_string());
    }
    let mut seen = std::collections::HashSet::new();
    for e in &entries {
        let is_ident =
            e.starts_with("TARGET_") && e.chars().all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_');
        if !is_ident {
            failures.push(format!(
                "entry {e:?} is not a bare `TARGET_*` const identifier (a string literal, path or expression \
                 is refused — each entry names an audited facade const)"
            ));
            continue;
        }
        if !seen.insert(e.clone()) {
            failures.push(format!("entry {e} is listed twice"));
        }
        match facade_const_value(&facade, e) {
            None => failures.push(format!("entry {e} names no `pub(crate) const {e}: &str = \"…\";` in facade.rs")),
            Some(v) if !v.starts_with("restact.") => {
                failures.push(format!("entry {e} = {v:?} is not a `restact.` target"));
            }
            Some(_) => {}
        }
        if !doc_comment_of(&facade, e).contains("body exported: path-free") {
            failures.push(format!(
                "{e}'s doc comment must record `body exported: path-free` (with its audit date and site \
                 count) — the amendment's listing rule"
            ));
        }
    }
    assert!(failures.is_empty(), "pin 5 failures (entries {entries:?}):\n{}", failures.join("\n"));
}

/// Strip a leading Rust visibility modifier — `pub`, `pub(crate)`,
/// `pub(super)`, `pub(self)`, `pub(in a::b)` — whatever it is, so the pin-5
/// hardening scan below isn't limited to the two spellings this file
/// happens to use today.
fn strip_visibility(line: &str) -> &str {
    if let Some(rest) = line.strip_prefix("pub(") {
        if let Some(close) = rest.find(')') {
            return rest[close + 1..].trim_start();
        }
        return line;
    }
    line.strip_prefix("pub ").map_or(line, str::trim_start)
}

/// Pin 5 hardening (review C.7b m-3, widened by R2-2): every `const` OR
/// `static` item declared in `facade.rs` with type `&str` or `&'static
/// str`, at ANY visibility, is a PLAIN string literal with no `\` escape —
/// never `concat!`, `const_format`, another const's name, or any other
/// expression, and never an escape sequence that can spell a different
/// byte string than its quoted text shows (`"restact.s\x73e"` reads as
/// `restact.sse` at compile time but not to a text scanner). Pins 4/5 above
/// match TEXT (the bare identifier `TARGET_*`, or a quoted literal
/// `"restact.…"`), so any of these RHS shapes could slip a path-bearing
/// message onto a listed target's body while evading both pins' text scan.
///
/// **What this catches (review C.7b Round 2, R2-2 attacks REV_B–REV_E):** a
/// non-literal `&str`/`&'static str` RHS (`concat!`, another const's name,
/// any other expression) under `const` OR `static`, at ANY visibility
/// (`pub`, `pub(crate)`, `pub(super)`, unmarked private, …); and a literal
/// RHS containing a `\` escape.
///
/// **What this does NOT catch, by design — stated residual for D.11 (R2-2,
/// attack REV_G):** a `concat!`/macro-built value used OUTSIDE
/// `facade.rs` (e.g. a stray `const` in `lib.rs`), or one written INLINE in
/// a `target:` argument (`tracing::info!(target: concat!("restact.",
/// "lifecycle"), …)`) rather than through a named const at all — this test
/// reads only `facade.rs`'s own `const`/`static` declarations, never every
/// `target:` expression under `host/src`. Both need deliberate evasion
/// inside reviewed host code; no request input reaches either.
fn c7b_pin5_every_facade_str_const_is_a_plain_literal() {
    let facade = strip_comments(&facade_text());
    let mut failures = Vec::new();
    for raw_line in facade.lines() {
        let line = strip_visibility(raw_line.trim_start());
        let (kw, rest) = if let Some(r) = line.strip_prefix("const ") {
            ("const", r)
        } else if let Some(r) = line.strip_prefix("static ") {
            ("static", r)
        } else {
            continue;
        };
        let Some(colon) = rest.find(':') else { continue };
        let name = rest[..colon].trim();
        let after_colon = &rest[colon + 1..];
        let Some(eq) = after_colon.find('=') else { continue };
        let ty = after_colon[..eq].trim();
        if ty != "&str" && ty != "&'static str" {
            continue;
        }
        let rhs = after_colon[eq + 1..].trim();
        let literal_body =
            if rhs.starts_with('"') && rhs.ends_with("\";") { Some(&rhs[1..rhs.len() - 2]) } else { None };
        let is_plain_literal = literal_body.is_some_and(|b| !b.contains('"') && !b.contains('\\'));
        if !is_plain_literal {
            failures.push(format!(
                "facade.rs `{kw} {name}: {ty} = {rhs}` is not a plain, escape-free string literal \
                 — a `concat!`/macro/const-alias RHS, or one containing a `\\` escape, could compute \
                 a value equal to (or different from) a listed EXPORT_BODY_TARGETS entry while \
                 evading pins 4/5's text-based scan"
            ));
        }
    }
    assert!(failures.is_empty(), "pin 5 hardening failures:\n{}", failures.join("\n"));
}

/// Pin 4: the listed set equals the inventory, and each listed target's
/// production sites are exactly the audited rows.
fn c7b_pin4_every_listed_target_matches_its_site_inventory() {
    let facade = facade_text();
    let mut failures = Vec::new();
    // A missing list is a failure, but the per-target site audit below still
    // runs, so a RED run shows whether the inventory itself is current.
    let entries = list_entries(&facade).unwrap_or_else(|| {
        failures.push(format!("`{LIST_DECL} … ];` is not declared in host/src/telemetry/facade.rs"));
        Vec::new()
    });

    let listed: std::collections::BTreeSet<&str> = entries.iter().map(String::as_str).collect();
    let inventoried: std::collections::BTreeSet<&str> = INVENTORY.iter().map(|(n, _)| *n).collect();
    if listed != inventoried {
        failures.push(format!(
            "EXPORT_BODY_TARGETS lists {listed:?} but the audited inventory covers {inventoried:?} — a target is \
             listed only together with its site inventory (and removing one removes its row)"
        ));
    }

    let sources = production_sources();
    for (name, rows) in INVENTORY {
        let value = facade_const_value(&facade, name).unwrap_or_else(|| panic!("facade const {name} missing"));
        let mut sites = Vec::new();
        let mut stray = Vec::new();
        for (file, code) in &sources {
            let is_facade = file.ends_with("src/telemetry/facade.rs");
            // The list's own byte range (its entries are not stray references).
            let list_range = if is_facade {
                code.find(LIST_DECL).and_then(|s| code[s..].find("];").map(|e| s..s + e))
            } else {
                None
            };
            for (i, _) in code.match_indices(*name) {
                if !ident_at(code, i, name) {
                    continue;
                }
                let line_start = code[..i].rfind('\n').map_or(0, |p| p + 1);
                let line_end = code[i..].find('\n').map_or(code.len(), |p| i + p);
                let line = code[line_start..line_end].trim();
                let before = code[..i].trim_end();
                let before = before.trim_end_matches(|c: char| c.is_ascii_alphanumeric() || c == '_' || c == ':');
                if before.trim_end().ends_with("target:") {
                    sites.push(format!("{file}: {line}"));
                } else if is_facade
                    && (line.starts_with(&format!("pub(crate) const {name}: &str"))
                        || list_range.as_ref().is_some_and(|r| r.contains(&i)))
                {
                    // Its own definition, or its entry in the list.
                } else {
                    stray.push(format!("{file}: {line}"));
                }
            }
            let quoted = format!("\"{value}\"");
            for (i, _) in code.match_indices(&quoted) {
                let line_start = code[..i].rfind('\n').map_or(0, |p| p + 1);
                let line_end = code[i..].find('\n').map_or(code.len(), |p| i + p);
                let line = code[line_start..line_end].trim();
                if !(is_facade && line.starts_with(&format!("pub(crate) const {name}: &str"))) {
                    stray.push(format!("{file}: {line} (a second spelling of {value:?})"));
                }
            }
        }
        if sites.len() != rows.len() {
            failures.push(format!(
                "{name} ({value}): {} production emit site(s), the audited inventory records {} — a new or \
                 removed site must be re-audited against the path-free criterion and its row updated:\n  {}",
                sites.len(),
                rows.len(),
                sites.join("\n  ")
            ));
        }
        for s in &stray {
            failures.push(format!(
                "{name}: an unaudited reference outside a `target:` site, its definition and its list entry — \
                 {s}"
            ));
        }
        failures.extend(site_pin::check_sites(rows));
    }
    assert!(failures.is_empty(), "pin 4 failures:\n{}", failures.join("\n"));
}

#[test]
fn adr0100_c7b_body_allowlist_structure_batch_01() {
    batch!(
        c7b_pin5_export_body_targets_are_declared_target_consts,
        c7b_pin5_every_facade_str_const_is_a_plain_literal,
        c7b_pin4_every_listed_target_matches_its_site_inventory,
    );
}
