//! Guard: a failed blocking task (a tokio `JoinError`, which carries the panic message) never
//! reaches a client's problem detail. The failure goes to a tracing event and the response keeps a
//! fixed detail, as `invoke.rs` does for the execution task. A new site that formats the failure into a
//! response fails here with its file:line.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::path::{Path, PathBuf};

/// Names a task failure is bound to in this crate's handlers.
const JOIN_BINDERS: &[&str] = &["j", "join", "joined", "je", "join_err", "join_error"];
/// A failure message built for a response names the task that failed.
const FAILED_PHRASES: &[&str] = &["task failed", "task panicked", "task aborted", "task was cancelled"];
/// A line that logs the failure is the correct half of the fix.
const LOG_MACROS: &[&str] = &["tracing::", "eprintln!", "println!", "log::"];

fn rs_files(dir: &Path, out: &mut Vec<PathBuf>) {
    for e in std::fs::read_dir(dir).expect("read dir").filter_map(Result::ok) {
        let p = e.path();
        if p.is_dir() {
            if p.file_name().is_some_and(|n| n == "tests") {
                continue;
            }
            rs_files(&p, out);
        } else if p.extension().is_some_and(|x| x == "rs") && !p.file_name().unwrap().to_string_lossy().ends_with("_tests.rs") {
            out.push(p);
        }
    }
}

/// The production lines of a file: comments blanked and every `#[cfg(test)] mod` block blanked (by brace depth,
/// wherever it sits), so a test module's `format!` is not a site.
fn production_lines(text: &str) -> Vec<String> {
    let raw: Vec<&str> = text.lines().collect();
    let mut out: Vec<String> = raw.iter().map(|l| if l.trim_start().starts_with("//") { String::new() } else { (*l).to_string() }).collect();
    let mut i = 0;
    while i < raw.len() {
        if raw[i].trim() == "#[cfg(test)]" && raw.get(i + 1).is_some_and(|n| n.trim_start().starts_with("mod ")) {
            let mut depth: i32 = 0;
            let mut j = i;
            loop {
                let l = raw[j];
                depth += l.matches('{').count() as i32 - l.matches('}').count() as i32;
                out[j].clear();
                if j > i && depth <= 0 || l.trim_end().ends_with(';') {
                    break;
                }
                j += 1;
                if j >= raw.len() {
                    break;
                }
            }
            i = j;
        }
        i += 1;
    }
    out
}

fn is_log(line: &str) -> bool {
    LOG_MACROS.iter().any(|m| line.contains(m))
}

/// The first string literal of a `format!(` starting at `line`, read across up to four lines.
fn format_literal(lines: &[String], at: usize) -> Option<String> {
    let joined: String = lines[at..lines.len().min(at + 4)].join("\n");
    let start = joined.find("format!(")? + "format!(".len();
    let rest = joined[start..].trim_start();
    let body = rest.strip_prefix('"')?;
    let mut lit = String::new();
    let mut chars = body.chars();
    while let Some(c) = chars.next() {
        match c {
            '\\' => {
                lit.push(c);
                lit.extend(chars.next());
            }
            '"' => return Some(lit),
            _ => lit.push(c),
        }
    }
    None
}

/// Every `file:line` that turns a failed blocking task into response text.
fn offending_sites(file: &str, text: &str) -> Vec<String> {
    let lines = production_lines(text);
    let mut hits = Vec::new();
    for (i, line) in lines.iter().enumerate() {
        if !line.contains("format!(") || is_log(line) {
            continue;
        }
        let Some(lit) = format_literal(&lines, i) else { continue };
        let interpolates = lit.replace("{{", "").contains('{');
        if interpolates && FAILED_PHRASES.iter().any(|p| lit.contains(p)) {
            hits.push(format!("{file}:{}: {}", i + 1, line.trim()));
        }
    }
    // A failure bound to a join-style name and formatted into a string within the next few lines.
    for (i, line) in lines.iter().enumerate() {
        for name in JOIN_BINDERS {
            let binds = line.contains(&format!("Err({name})")) || line.contains(&format!("|{name}|"));
            if !binds {
                continue;
            }
            for (j, l) in lines.iter().enumerate().take(i + 7).skip(i) {
                let uses = l.contains("format!(") && (l.contains(&format!("{{{name}}}")) || l.contains(&format!(", {name})")) || l.contains(&format!(", {name},")));
                if uses && !is_log(l) {
                    let site = format!("{file}:{}: {}", j + 1, l.trim());
                    if !hits.contains(&site) {
                        hits.push(site);
                    }
                }
            }
        }
    }
    hits
}

#[test]
fn no_failed_blocking_task_text_reaches_a_response() {
    let src = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut files = Vec::new();
    rs_files(&src, &mut files);
    files.sort();
    assert!(files.len() > 50, "the scan found no sources under {}", src.display());
    let mut hits = Vec::new();
    for f in &files {
        let rel = f.strip_prefix(&src).unwrap().display().to_string();
        hits.extend(offending_sites(&format!("host/src/{rel}"), &std::fs::read_to_string(f).expect("read source")));
    }
    assert!(
        hits.is_empty(),
        "a failed blocking task's text must not reach a client; answer with a fixed detail and log the failure as a tracing event (as invoke.rs does):\n{}",
        hits.join("\n")
    );
}

#[test]
fn the_scan_flags_the_old_form_and_passes_the_fixed_one() {
    let old = "fn f() {\n    let r = x.await.unwrap_or_else(|e| Err(io::Error::other(format!(\"the registration task failed: {e}\"))));\n}\n";
    assert_eq!(offending_sites("a.rs", old).len(), 1, "a formatted task failure is a site");
    let arm = "match x {\n    Err(j) => return problem(S, \"internal\", format!(\"scan {j}\"), \"\"),\n}\n";
    assert_eq!(offending_sites("a.rs", arm).len(), 1, "a join-bound name formatted into a detail is a site");
    let fixed = "match x {\n    Err(join) => {\n        tracing::error!(target: T, route, \"execution task failed: {join}\");\n        problem(S, \"internal\", \"the execution task failed\".to_string(), route)\n    }\n}\n";
    assert!(offending_sites("a.rs", fixed).is_empty(), "a fixed detail plus a tracing event passes");
    let in_tests = "fn f() {}\n#[cfg(test)]\nmod tests {\n    fn g() { let _ = format!(\"x task failed: {e}\"); }\n}\n";
    assert!(offending_sites("a.rs", in_tests).is_empty(), "test modules are not scanned");
    let after_tests = format!("{in_tests}{old}");
    assert_eq!(offending_sites("a.rs", &after_tests).len(), 1, "production code after a test module is still scanned");
}
