//! Guard: a failed blocking task (a tokio `JoinError`, which carries the panic message) never
//! reaches a client's problem detail. The failure goes to a tracing event and the response keeps a
//! fixed detail, as `invoke.rs` does for the execution task. A new site that formats the failure into a
//! response fails here with its file:line.
//!
//! Limits: the scan is textual. A failure mapped into a wrapper that is formatted later (`map_err` into an
//! error type whose Display reaches a response) is not followed, and braces inside string literals are
//! counted by the test-module blanker.

use std::path::{Path, PathBuf};

/// A failure message built for a response names the task that failed.
const FAILED_PHRASES: &[&str] = &["task failed", "task panicked", "task aborted", "task was cancelled"];
/// A line that logs the failure is the correct half of the fix.
const LOG_MACROS: &[&str] = &["tracing::", "eprintln!", "println!", "log::", "task_failed!"];
/// What a handler awaits to hop onto another task; the failure it returns is a `JoinError`.
const HOPS: &[&str] = &[
    "spawn_blocking(",
    "tokio::spawn(",
    "run_blocking_read",
    "run_with_permit",
    "run_wasm_blocking",
    "run_store_blocking",
    "hop_holding",
    "starting_hop",
];
/// Constructors that carry text to a client or a stored error.
const CARRIERS: &[&str] = &[
    "problem(",
    "problem_value(",
    "Error::other(",
    "Error::new(",
    "Failed(",
    "DeployError::",
    "CheckpointError::",
    "structured_error(",
];

fn rs_files(dir: &Path, out: &mut Vec<PathBuf>) {
    for e in std::fs::read_dir(dir).expect("read dir").filter_map(Result::ok) {
        let p = e.path();
        if p.is_dir() {
            if p.file_name().is_some_and(|n| n == "tests") {
                continue;
            }
            rs_files(&p, out);
        } else if p.extension().is_some_and(|x| x == "rs")
            && !p.file_name().unwrap().to_string_lossy().ends_with("_tests.rs")
        {
            out.push(p);
        }
    }
}

/// The production lines of a file: comments blanked and every `#[cfg(test)] mod` block blanked (by brace depth,
/// wherever it sits), so a test module's `format!` is not a site.
fn production_lines(text: &str) -> Vec<String> {
    let raw: Vec<&str> = text.lines().collect();
    let mut out: Vec<String> =
        raw.iter().map(|l| if l.trim_start().starts_with("//") { String::new() } else { (*l).to_string() }).collect();
    let mut i = 0;
    while i < raw.len() {
        if raw[i].trim() == "#[cfg(test)]" && raw.get(i + 1).is_some_and(|n| n.trim_start().starts_with("mod ")) {
            let mut depth: i32 = 0;
            let mut opened = false;
            let mut j = i + 1;
            out[i].clear();
            loop {
                let l = raw[j];
                opened |= l.contains('{');
                depth += l.matches('{').count() as i32 - l.matches('}').count() as i32;
                out[j].clear();
                // `mod tests;` ends on its own line; a `;` inside a block (a `use`) ends nothing.
                if (opened && depth <= 0) || (j == i + 1 && l.trim_end().ends_with(';')) {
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

fn is_ident(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// Whether `name` appears in `line` as a whole identifier, followed by `after`.
fn has_word(line: &str, name: &str, after: &str) -> bool {
    let pat = format!("{name}{after}");
    line.match_indices(&pat).any(|(at, _)| !line[..at].chars().next_back().is_some_and(is_ident))
}

/// The names a failed hop is bound to on `line`: `Err(X)` that is not the inner result of an `Ok(Err(X))`,
/// and `Err(Path::Join(X))`, the wrapper a hop helper puts around the failure.
fn err_binders(line: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut take = |at: usize, open: usize| {
        let name: String = line[at + open..].chars().take_while(|c| is_ident(*c)).collect();
        // `None` (as in `Err(None)`) is a pattern, not a binding.
        if !name.is_empty() && name != "_" && name != "None" && line[at + open + name.len()..].starts_with(')') {
            out.push(name);
        }
    };
    for (at, _) in line.match_indices("Err(") {
        if line[..at].ends_with("Ok(") || line[..at].chars().next_back().is_some_and(is_ident) {
            continue;
        }
        take(at, 4);
    }
    for (at, _) in line.match_indices("::Join(") {
        take(at, 7);
    }
    out
}

/// The name a closure right after the await binds: `.map_err(|X|`, `.unwrap_or_else(|X|` or `.or_else(|X|`.
fn closure_binder(line: &str) -> Option<String> {
    for m in [".map_err(|", ".unwrap_or_else(|", ".or_else(|"] {
        if let Some(at) = line.find(m) {
            let name: String = line[at + m.len()..].chars().take_while(|c| is_ident(*c)).collect();
            if !name.is_empty() && name != "_" && line[at + m.len() + name.len()..].starts_with('|') {
                return Some(name);
            }
        }
    }
    None
}

/// How many lines the closure opened on line `at` runs, until its call's parentheses balance.
fn closure_span(lines: &[String], at: usize) -> usize {
    let start =
        [".map_err(|", ".unwrap_or_else(|", ".or_else(|"].iter().filter_map(|m| lines[at].find(m)).min().unwrap_or(0);
    let mut depth: i32 = 0;
    for (n, l) in lines[at..].iter().enumerate() {
        let l = if n == 0 { &l[start..] } else { l.as_str() };
        depth += l.matches('(').count() as i32 - l.matches(')').count() as i32;
        if depth <= 0 {
            return n + 1;
        }
    }
    lines.len() - at
}

/// Whether `s` holds an adapter that consumes a failure at bracket depth 0, not one inside an arm or a closure.
fn adapter_at_depth_zero(s: &str) -> bool {
    const ADAPTERS: [&str; 4] = [".unwrap_or_else(", ".map_err(", ".or_else(", ".unwrap_or("];
    let mut depth = 0i32;
    for (i, c) in s.char_indices() {
        match c {
            '(' | '{' | '[' => depth += 1,
            ')' | '}' | ']' => depth -= 1,
            '.' if depth == 0 && ADAPTERS.iter().any(|m| s[i..].starts_with(m)) => return true,
            _ => {}
        }
    }
    false
}

/// Whether the await's own chain (its tail, then the lines that start with `.`, blank or comment lines skipped)
/// already consumed the failure.
fn chain_tail_consumed(lines: &[String], awaited: usize, at: usize) -> bool {
    const ADAPTERS: [&str; 4] = [".unwrap_or_else(", ".map_err(", ".or_else(", ".unwrap_or("];
    let first = &lines[awaited];
    let tail = first.rfind(".await").map_or("", |p| &first[p + ".await".len()..]);
    if adapter_at_depth_zero(tail) {
        return true;
    }
    for l in &lines[(awaited + 1).min(at)..at] {
        let t = l.trim_start();
        if t.is_empty() {
            continue;
        }
        if !t.starts_with('.') {
            return false;
        }
        if ADAPTERS.iter().any(|m| t.starts_with(m)) {
            return true;
        }
    }
    false
}

/// Whether the binder on line `at` is the failure of a hop: an `.await` within `back` lines before it
/// that closes a call to one of [`HOPS`] a few lines earlier. A match arm's binder is not the failure when
/// the await's own chain consumed it; a closure binder is the chain's adapter, so it skips that check.
fn after_hop(lines: &[String], at: usize, back: usize, closure: bool) -> bool {
    let from = at.saturating_sub(back);
    let Some(awaited) = (from..=at).rev().find(|k| lines[*k].contains(".await")) else { return false };
    if !closure && chain_tail_consumed(lines, awaited, at) {
        return false;
    }
    (awaited.saturating_sub(30)..=awaited).any(|k| HOPS.iter().any(|h| lines[k].contains(h)))
}

/// How far back a closure binder may find its await: over the blank (blanked comment) and chained `.` lines
/// directly above it.
fn chain_reach(lines: &[String], at: usize) -> usize {
    if !lines[at].trim_start().starts_with('.') {
        return 1;
    }
    let mut n = 0usize;
    let mut open = 0i32;
    for l in lines[..at].iter().rev() {
        let t = l.trim_start();
        if open <= 0 && !(t.is_empty() || t.starts_with('.') || t.starts_with('}') || t.starts_with(')')) {
            break;
        }
        open += (l.matches(')').count() + l.matches('}').count()) as i32
            - (l.matches('(').count() + l.matches('{').count()) as i32;
        n += 1;
    }
    1 + n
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

/// The `format!(` call that starts on line `k`, read to its closing parenthesis across lines (at most 16) with
/// whitespace squashed, so the text is the same whether the arguments sit on one line or one per line.
fn format_call(lines: &[String], k: usize) -> String {
    let from = lines[k].find("format!(").unwrap_or(0);
    let mut depth: i32 = 0;
    let mut text = String::new();
    for (n, l) in lines[k..lines.len().min(k + 16)].iter().enumerate() {
        let l = if n == 0 { &l[from..] } else { l.as_str() };
        text.push_str(l);
        text.push(' ');
        depth += l.matches('(').count() as i32 - l.matches(')').count() as i32;
        if depth <= 0 {
            break;
        }
    }
    text.split_whitespace().collect::<Vec<_>>().join(" ").replace("( ", "(").replace(" )", ")")
}

/// Whether line `k` is an argument of a carrier call that opens on a line above (one argument per line).
fn in_carrier_call(lines: &[String], k: usize) -> bool {
    let mut depth: i32 = 0;
    for j in (k.saturating_sub(8)..k).rev() {
        let l = &lines[j];
        depth += l.matches('(').count() as i32 - l.matches(')').count() as i32;
        if depth > 0 {
            if !is_log(l) && CARRIERS.iter().any(|c| l.contains(c)) {
                return true;
            }
            depth -= 1;
        }
    }
    false
}

/// Whether `line` hands the failure `x` to a client or a stored error: formatted, stringified or passed to a carrier.
fn leaks(lines: &[String], k: usize, x: &str) -> bool {
    let line = &lines[k];
    if is_log(line) {
        return false;
    }
    let formatted = line.contains("format!(") && {
        let call = format_call(lines, k);
        // A format! that wraps the logging macro is the fix, however its lines break.
        !is_log(&call)
            && (call.contains(&format!("{{{x}}}"))
                || call.contains(&format!("{{{x}:"))
                || has_word(&call, x, ")") && call.contains(&format!(", {x})"))
                || call.contains(&format!(", {x},")))
    };
    formatted
        || has_word(line, x, ".to_string()")
        || (has_word(line, x, ")") || has_word(line, x, ","))
            && (CARRIERS.iter().any(|c| line.contains(c)) || in_carrier_call(lines, k))
}

/// Every `file:line` that turns a failed blocking task into response text.
fn offending_sites(file: &str, text: &str) -> Vec<String> {
    let lines = production_lines(text);
    let mut hits = Vec::new();
    let add = |hits: &mut Vec<String>, k: usize| {
        let site = format!("{file}:{}: {}", k + 1, lines[k].trim());
        if !hits.contains(&site) {
            hits.push(site);
        }
    };
    // A message that names the failed task and interpolates something.
    for (i, line) in lines.iter().enumerate() {
        if !line.contains("format!(") || is_log(line) {
            continue;
        }
        let Some(lit) = format_literal(&lines, i) else { continue };
        let interpolates = lit.replace("{{", "").contains('{');
        if interpolates && FAILED_PHRASES.iter().any(|p| lit.contains(p)) {
            add(&mut hits, i);
        }
    }
    // A name bound to a hop's failure, whatever it is called, then used in a response or a stored error.
    for (i, line) in lines.iter().enumerate() {
        // An arm's name lives a few lines; a closure's ends where its call closes.
        let mut binders: Vec<(String, usize)> = Vec::new();
        if after_hop(&lines, i, 12, false) {
            binders.extend(err_binders(line).into_iter().map(|x| (x, 8)));
        }
        if after_hop(&lines, i, chain_reach(&lines, i), true) {
            if let Some(x) = closure_binder(line) {
                binders.push((x, closure_span(&lines, i)));
            }
        }
        for (x, span) in binders {
            for k in i..lines.len().min(i + span) {
                if leaks(&lines, k, &x) {
                    add(&mut hits, k);
                }
            }
        }
    }
    hits.sort();
    hits
}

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

fn the_scan_flags_the_old_form_and_passes_the_fixed_one() {
    let old = "fn f() {\n    let r = x.await.unwrap_or_else(|e| Err(io::Error::other(format!(\"the registration task failed: {e}\"))));\n}\n";
    assert_eq!(offending_sites("a.rs", old).len(), 1, "a formatted task failure is a site");
    let arm = "async fn f() {\n    match tokio::task::spawn_blocking(g).await {\n    Err(j) => return problem(S, \"internal\", format!(\"scan {j}\"), \"\"),\n    }\n}\n";
    assert_eq!(offending_sites("a.rs", arm).len(), 1, "a join-bound name formatted into a detail is a site");
    let fixed = "async fn f() {\n    match tokio::task::spawn_blocking(g).await {\n    Err(join) => {\n        tracing::error!(target: T, route, \"execution task failed: {join}\");\n        problem(S, \"internal\", \"the execution task failed\".to_string(), route)\n    }\n    }\n}\n";
    assert!(offending_sites("a.rs", fixed).is_empty(), "a fixed detail plus a tracing event passes");
    let macro_form = "async fn f() {\n    match tokio::task::spawn_blocking(g).await {\n    Err(j) => problem(S, \"internal\", crate::http_util::task_failed!(T, \"scan\", j).to_string(), \"\"),\n    }\n}\n";
    assert!(offending_sites("a.rs", macro_form).is_empty(), "task_failed! is the fix");
    let in_tests = "fn f() {}\n#[cfg(test)]\nmod tests {\n    fn g() { let _ = format!(\"x task failed: {e}\"); }\n}\n";
    assert!(offending_sites("a.rs", in_tests).is_empty(), "test modules are not scanned");
    let inline_use = "fn f() {}\n#[cfg(test)]\nmod tests {\n    use super::*;\n    fn g() { let _ = format!(\"x task failed: {e}\"); }\n}\n";
    assert!(offending_sites("a.rs", inline_use).is_empty(), "a use inside an inline test module does not end it");
    let after_tests = format!("{in_tests}{old}");
    assert_eq!(offending_sites("a.rs", &after_tests).len(), 1, "production code after a test module is still scanned");
}

fn the_scan_follows_the_hop_whatever_the_name_or_the_shape() {
    // A chained to_string through a stored error (the checkpoint shape), on a spawn and on a blocking hop.
    let chained = "async fn f() {\n    tokio::spawn(async move { g().await })\n        .await\n        .map_err(|e| CheckpointError::Failed(e.to_string()))?\n}\n";
    assert_eq!(offending_sites("a.rs", chained).len(), 1, "a to_string on a spawn's failure is a site");
    let inner = "async fn f() {\n    let r = tokio::task::spawn_blocking(g)\n        .await\n        .map_err(|e| e.to_string());\n}\n";
    assert_eq!(offending_sites("a.rs", inner).len(), 1, "a to_string on a blocking hop's failure is a site");
    let to_string = "async fn f() {\n    match run_blocking_read(p, g).await {\n        Err(j) => problem(S, \"internal\", j.to_string(), \"\"),\n    }\n}\n";
    assert_eq!(offending_sites("a.rs", to_string).len(), 1, "j.to_string() in a problem is a site");
    let debug = "async fn f() {\n    match tokio::task::spawn_blocking(g).await {\n        Err(j) => return problem(S, \"internal\", format!(\"scan {j:?}\"), \"\"),\n    }\n}\n";
    assert_eq!(offending_sites("a.rs", debug).len(), 1, "a Debug format of the failure is a site");
    let other_name = "async fn f() {\n    match run_with_permit(p, g).await {\n        Err(e) => format!(\"listing failed: {e}\"),\n    }\n}\n";
    assert_eq!(offending_sites("a.rs", other_name).len(), 1, "any name bound to a hop's failure is followed");
    let ctor = "async fn f() {\n    let r = tokio::task::spawn_blocking(g).await\n        .unwrap_or_else(|e| Err(io::Error::other(e)));\n}\n";
    assert_eq!(offending_sites("a.rs", ctor).len(), 1, "the failure passed to an error constructor is a site");
    let inner_result = "async fn f() {\n    match tokio::task::spawn_blocking(g).await {\n        Ok(Err(e)) => format!(\"store said {e}\"),\n        Ok(Ok(v)) => v,\n        Err(j) => { tracing::error!(\"{j}\"); fixed() }\n    }\n}\n";
    assert!(offending_sites("a.rs", inner_result).is_empty(), "the hop's own result is not the failure");
    let no_hop =
        "async fn f() {\n    match store.get().await {\n        Err(e) => format!(\"read failed: {e}\"),\n    }\n}\n";
    assert!(offending_sites("a.rs", no_hop).is_empty(), "an await that is no hop binds no failure");
}

fn the_scan_does_not_miss_a_failure_an_unrelated_adapter_sits_beside() {
    // An adapter in another arm, or on an unrelated line, is not the await's chain.
    let ok_arm_unwrap_or = "async fn f() {\n    match tokio::task::spawn_blocking(g).await {\n        Ok(v) => v.unwrap_or(0),\n        Err(j) => problem(S, \"internal\", format!(\"scan {j}\"), \"\"),\n    }\n}\n";
    assert_eq!(offending_sites("a.rs", ok_arm_unwrap_or).len(), 1, "an unwrap_or in the Ok arm consumes nothing");
    let ok_arm_map_err = "async fn f() {\n    match tokio::task::spawn_blocking(g).await {\n        Ok(v) => v.map_err(|z| z),\n        Err(j) => problem(S, \"internal\", j.to_string(), \"\"),\n    }\n}\n";
    assert_eq!(offending_sites("a.rs", ok_arm_map_err).len(), 1, "a map_err in the Ok arm consumes nothing");
    let unrelated = "async fn f() {\n    let r = tokio::task::spawn_blocking(g).await;\n    let c = parse(x).map_err(|q| bad(q))?;\n    match r {\n        Err(e) => format!(\"x {e}\"),\n        Ok(v) => v,\n    }\n}\n";
    assert_eq!(offending_sites("a.rs", unrelated).len(), 1, "a map_err on another statement consumes nothing");
    // A chained adapter does consume it: the arms then match a value that carries no JoinError.
    let chained = "async fn f() {\n    let done = tokio::task::spawn_blocking(g)\n        .await\n        .unwrap_or_else(|e| Err(io::Error::other(task_failed!(T, \"x\", e))));\n    if let Err(e) = done {\n        return problem(S, \"internal\", e.to_string(), \"\");\n    }\n}\n";
    assert!(offending_sites("a.rs", chained).is_empty(), "a chained unwrap_or_else consumes the failure");
    let same_line = "async fn f() {\n    let done = tokio::task::spawn_blocking(g).await.unwrap_or_else(|e| Err(task_failed!(T, \"x\", e)));\n    if let Err(e) = done {\n        return problem(S, \"internal\", e.to_string(), \"\");\n    }\n}\n";
    assert!(offending_sites("a.rs", same_line).is_empty(), "an adapter on the awaited line consumes the failure");
}

fn the_scan_reads_a_closure_through_comments_and_chained_calls() {
    let comment = "async fn f() {\n    let r = tokio::task::spawn_blocking(g)\n        .await\n        // the failure's text\n        .map_err(|e| e.to_string());\n}\n";
    assert_eq!(
        offending_sites("a.rs", comment).len(),
        1,
        "a comment between the await and the closure does not hide it"
    );
    let mapped = "async fn f() {\n    let r = tokio::task::spawn_blocking(g)\n        .await\n        .map(|x| x)\n        .map_err(|e| e.to_string());\n}\n";
    assert_eq!(
        offending_sites("a.rs", mapped).len(),
        1,
        "a chained map between the await and the closure does not hide it"
    );
    let wrapped = "async fn f() {\n    match run_store_blocking(g).await {\n        Err(StartingHopError::Join(j)) => problem(S, \"internal\", j.to_string(), \"\"),\n        Ok(v) => v,\n    }\n}\n";
    assert_eq!(offending_sites("a.rs", wrapped).len(), 1, "a Join(..) wrapper binds the failure");
}

/// The targets whose events reach the exporter as bodies (`EXPORT_BODY_TARGETS`), by constant name.
fn exported_body_targets() -> Vec<String> {
    let text = std::fs::read_to_string(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("src/telemetry/facade.rs"))
        .expect("read facade.rs");
    let at = text.find("EXPORT_BODY_TARGETS: &[&str] = &[").expect("EXPORT_BODY_TARGETS")
        + "EXPORT_BODY_TARGETS: &[&str] = &[".len();
    let list = &text[at..at + text[at..].find("];").expect("end of list")];
    list.split(',').map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect()
}

/// The last path segment of the target each `task_failed!(` names, with its `file:line`.
fn task_failed_targets(file: &str, text: &str) -> Vec<(String, String)> {
    let joined = production_lines(text).join("\n");
    joined
        .match_indices("task_failed!(")
        .filter_map(|(at, m)| {
            let rest = &joined[at + m.len()..];
            let arg = rest[..rest.find(',')?].trim();
            let line = joined[..at].matches('\n').count() + 1;
            Some((format!("{file}:{line}"), arg.rsplit("::").next().unwrap_or(arg).to_string()))
        })
        .collect()
}

fn task_failed_never_names_an_exported_body_target() {
    // A target the exporter ships as a body carries only audited path-free literals (ADR-0100 D6); a
    // failed task's text is neither.
    let exported = exported_body_targets();
    assert!(!exported.is_empty(), "the scan found no exported targets");
    let src = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut files = Vec::new();
    rs_files(&src, &mut files);
    files.sort();
    let mut sites = Vec::new();
    for f in &files {
        let rel = f.strip_prefix(&src).unwrap().display().to_string();
        sites
            .extend(task_failed_targets(&format!("host/src/{rel}"), &std::fs::read_to_string(f).expect("read source")));
    }
    assert!(sites.len() > 10, "the scan found too few task_failed! sites: {sites:?}");
    let bad: Vec<String> =
        sites.iter().filter(|(_, t)| exported.contains(t)).map(|(f, t)| format!("{f}: {t}")).collect();
    assert!(bad.is_empty(), "task_failed! names an exported body target:\n{}", bad.join("\n"));
    let one = task_failed_targets(
        "a.rs",
        "fn f() { let _ = crate::http_util::task_failed!(\n    crate::telemetry::facade::TARGET_SSE, \"x\", j); }\n",
    );
    assert_eq!(
        one,
        vec![("a.rs:1".to_string(), "TARGET_SSE".to_string())],
        "the extractor reads a target across lines"
    );
}

fn the_scan_reads_the_same_whether_the_calls_break_across_lines() {
    // rustfmt puts a long call's arguments one per line; neither the fix nor the violation depends on that.
    let fixed = "async fn f() {\n    match tokio::task::spawn_blocking(g).await {\n        Err(join) => {\n            return Err(problem(\n                S,\n                \"internal\",\n                format!(\n                    \"the reset changed nothing; {}\",\n                    crate::http_util::task_failed!(T, \"seed plan\", ROUTE, join)\n                ),\n                ROUTE,\n            ))\n        }\n    }\n}\n";
    assert!(
        offending_sites("a.rs", fixed).is_empty(),
        "a format! that wraps task_failed! over several lines is the fix"
    );
    let leak = "async fn f() {\n    match tokio::task::spawn_blocking(g).await {\n        Err(join) => {\n            return Err(problem(\n                S,\n                \"internal\",\n                format!(\n                    \"the reset changed nothing; {}; {}\",\n                    ROUTE,\n                    other,\n                    join\n                ),\n                ROUTE,\n            ))\n        }\n    }\n}\n";
    assert_eq!(offending_sites("a.rs", leak).len(), 1, "an argument far down a format!'s lines is still the failure");
    let leak_inline = "async fn f() {\n    match tokio::task::spawn_blocking(g).await {\n        Err(join) => {\n            return Err(problem(\n                S,\n                \"internal\",\n                format!(\n                    \"scan {join}\"\n                ),\n                ROUTE,\n            ))\n        }\n    }\n}\n";
    assert_eq!(offending_sites("a.rs", leak_inline).len(), 1, "an inline interpolation in a split format! is a site");
    let arg_line = "async fn f() {\n    match tokio::task::spawn_blocking(g).await {\n        Err(j) => {\n            return Err(io::Error::other(\n                j,\n            ))\n        }\n    }\n}\n";
    assert_eq!(
        offending_sites("a.rs", arg_line).len(),
        1,
        "the failure on its own argument line of a carrier is a site"
    );
    // `Err(None)` is a pattern, not a name bound to the failure, and an arm far below the await is not its.
    let none_arm = "async fn f() {\n    let ran = tokio::task::spawn_blocking(g).await;\n    match ran {\n        Ok(Ok(())) => Ok(()),\n        Err(_) => Err(None),\n    }\n    match ping.await {\n        Err(None) => problem(S, \"unavailable\", \"readiness check failed\".into(), \"\"),\n    }\n}\n";
    assert!(offending_sites("a.rs", none_arm).is_empty(), "Err(None) binds nothing");
}

fn the_scan_closes_the_gaps_a_second_review_found() {
    // io::Error::new carries the failure into a stored error.
    let new_error = "async fn f() {\n    let r = tokio::task::spawn_blocking(g)\n        .await\n        .map_err(|e| io::Error::new(io::ErrorKind::Other, e));\n}\n";
    assert_eq!(offending_sites("a.rs", new_error).len(), 1, "Error::new carries the failure");
    // An adapter inside the hop's own async block, or inside an arm on one line, is not the await's chain.
    let inner_await = "async fn f() {\n    match tokio::spawn(async move { g().await.map_err(|z| z) }).await {\n        Err(j) => problem(S, \"internal\", format!(\"scan {j}\"), \"\"),\n        Ok(v) => v,\n    }\n}\n";
    assert_eq!(offending_sites("a.rs", inner_await).len(), 1, "the last await on the line is the hop's");
    let inner_unwrap = "async fn f() {\n    match tokio::spawn(async move { g().await.unwrap_or(0) }).await {\n        Err(j) => problem(S, \"internal\", j.to_string(), \"\"),\n        Ok(v) => v,\n    }\n}\n";
    assert_eq!(
        offending_sites("a.rs", inner_unwrap).len(),
        1,
        "an adapter inside the spawned block is not the chain's"
    );
    let one_line = "async fn f() {\n    match tokio::task::spawn_blocking(g).await { Ok(v) => v.unwrap_or(0), Err(j) => problem(S, \"internal\", j.to_string(), \"\") }\n}\n";
    assert_eq!(offending_sites("a.rs", one_line).len(), 1, "an adapter inside a one-line match is not the chain's");
    // A multi-line closure between the await and the adapter does not hide it.
    let multi = "async fn f() {\n    let r = tokio::task::spawn_blocking(g)\n        .await\n        .map(|x| {\n            x + 1\n        })\n        .map_err(|e| e.to_string());\n}\n";
    assert_eq!(offending_sites("a.rs", multi).len(), 1, "a multi-line closure in the chain is walked through");
    let and_then = "async fn f() {\n    let r = run_blocking_read(p, g)\n        .await\n        .and_then(|x| {\n            validate(x)\n        })\n        .map_err(|e| format!(\"x {e}\"));\n}\n";
    assert_eq!(offending_sites("a.rs", and_then).len(), 1, "the walk continues through an unbalanced closure");
    // An unrelated adapter after a blank or comment line is not the await's chain.
    let blank = "async fn f() {\n    let a = tokio::task::spawn_blocking(g).await;\n\n    let b = x.map_err(|e| e.to_string());\n}\n";
    assert!(offending_sites("a.rs", blank).is_empty(), "a blank line ends the chain");
    let comment = "async fn f() {\n    let a = tokio::task::spawn_blocking(g).await;\n    // note\n    let b = x.map_err(|e| e.to_string());\n}\n";
    assert!(offending_sites("a.rs", comment).is_empty(), "a comment line ends the chain");
}

#[test]
fn blocking_task_detail_1820_batch_01() {
    batch!(
        no_failed_blocking_task_text_reaches_a_response,
        the_scan_flags_the_old_form_and_passes_the_fixed_one,
        the_scan_follows_the_hop_whatever_the_name_or_the_shape,
        the_scan_does_not_miss_a_failure_an_unrelated_adapter_sits_beside,
        the_scan_reads_a_closure_through_comments_and_chained_calls,
        task_failed_never_names_an_exported_body_target,
    );
}

#[test]
fn blocking_task_detail_1820_batch_02() {
    batch!(
        the_scan_closes_the_gaps_a_second_review_found,
        the_scan_reads_the_same_whether_the_calls_break_across_lines,
    );
}
