//! A `route` or `path` field of a tracing event holds what a caller sent, so it is written through `escape_field`:
//! in the call itself, or in a `let` of the same name above it in an enclosing block. Textual: a field under another
//! name, `tracing::event!` and a macro called without its `tracing::` path are not seen.

use std::path::{Path, PathBuf};

const FIELDS: &[&str] = &["route", "path"];
const LEVELS: &[&str] = &["error", "warn", "info", "debug", "trace"];

fn rs_files(dir: &Path, out: &mut Vec<PathBuf>) {
    for e in std::fs::read_dir(dir).expect("read dir").filter_map(Result::ok) {
        let p = e.path();
        let name = e.file_name().to_string_lossy().into_owned();
        if p.is_dir() {
            if name != "tests" {
                rs_files(&p, out);
            }
        } else if name.ends_with(".rs") && !name.ends_with("_tests.rs") {
            out.push(p);
        }
    }
}

/// The arguments of the call whose text after `(` is `tail`, split at its own commas. Literals are blank in `tail`.
fn arguments(tail: &str) -> Vec<&str> {
    let (mut depth, mut from, mut out) = (0i32, 0, Vec::new());
    for (i, c) in tail.char_indices() {
        match c {
            '(' | '[' | '{' => depth += 1,
            ')' if depth == 0 => {
                out.push(tail[from..i].trim());
                return out;
            }
            ')' | ']' | '}' => depth -= 1,
            ',' if depth == 0 => {
                out.push(tail[from..i].trim());
                from = i + 1;
            }
            _ => {}
        }
    }
    out
}

/// Whether `bound` stands above the end of `before` in an enclosing block of the same function, told by indentation.
fn bound_above(before: &str, bound: &str) -> bool {
    let mut indent = usize::MAX;
    for l in before.lines().rev() {
        if l.trim().is_empty() && indent != usize::MAX {
            continue;
        }
        let own = l.len() - l.trim_start().len();
        if own <= indent && l.contains(bound) {
            return true;
        }
        if l.contains("fn ") {
            return false;
        }
        indent = indent.min(own);
    }
    false
}

/// Each raw field in `src`, as its line and the argument.
fn raw_fields(src: &str) -> Vec<(usize, String)> {
    let code = crate::rust_source::blank_source(src, false);
    let mut out = Vec::new();
    for level in LEVELS {
        let call = format!("tracing::{level}!(");
        for (at, _) in code.match_indices(&call) {
            let line = code[..at].lines().count();
            for arg in arguments(&code[at + call.len()..]) {
                let (name, value) = match arg.split_once('=') {
                    Some((n, v)) => (n.trim(), v.trim()),
                    None => (arg.trim_start_matches(['%', '?']), arg),
                };
                if !FIELDS.contains(&name) || value.contains("escape_field(") {
                    continue;
                }
                let bound = format!("let {} = crate::egress::escape_field(", value.trim_start_matches(['%', '?']));
                if !bound_above(&code[..at], &bound) {
                    out.push((line, arg.to_string()));
                }
            }
        }
    }
    out
}

#[test]
fn an_event_writes_its_route_and_path_fields_escaped() {
    let src = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut files = Vec::new();
    rs_files(&src, &mut files);
    let mut raw = Vec::new();
    for f in files {
        for (line, arg) in raw_fields(&std::fs::read_to_string(&f).expect("read source")) {
            raw.push(format!("{}:{line}: {arg}", f.strip_prefix(&src).unwrap().display()));
        }
    }
    assert!(raw.is_empty(), "write these through crate::egress::escape_field:\n{}", raw.join("\n"));
}

#[test]
fn the_scan_tells_a_raw_field_from_an_escaped_one() {
    for raw in [
        r#"tracing::error!(target: T, route, "x: {j}");"#,
        r#"tracing::error!(target: T, route = $route, "x");"#,
        r#"tracing::warn!(%path, "x");"#,
        "tracing::info!(\n    target: T,\n    path = %path,\n    \"x\"\n);",
        "fn a() {\n    let path = crate::egress::escape_field(path);\n}\nfn b() {\n    tracing::info!(%path, \"x\");\n}",
        "    if a {\n        let path = crate::egress::escape_field(path);\n    }\n    tracing::info!(%path, \"x\");",
    ] {
        assert_eq!(raw_fields(raw).len(), 1, "{raw}");
    }
    for fine in [
        r#"tracing::error!(target: T, route = %crate::egress::escape_field(route), "x");"#,
        "let path = crate::egress::escape_field(path);\ntracing::info!(path = %path, \"x\");",
        "    let path = crate::egress::escape_field(path);\n    if a {\n        tracing::info!(%path, \"x\");\n    }",
        r#"tracing::error!(target: T, "route, {route}");"#,
        r#"tracing::error!(status, "x {}", f(route, path));"#,
    ] {
        assert!(raw_fields(fine).is_empty(), "{fine}");
    }
}
