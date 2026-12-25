//! Guard: a failed blocking task (a tokio `JoinError`, which carries the panic message) never
//! reaches a client's problem detail. The failure goes to a tracing event and the response keeps a
//! fixed detail, as `invoke.rs` does for the execution task. A new site that formats the failure into a
//! response fails here with its file:line.
//!
//! Limits: the scan is textual. A failure mapped into a wrapper that is formatted later (`map_err` into an
//! error type whose Display reaches a response) is not followed, nor is a match arm more than 12 lines below
//! its await, or a use more than 7 lines below its arm. A span's `record` is not a log macro, so handing it
//! the failure is flagged.

use std::path::{Path, PathBuf};

/// A failure message built for a response names the task that failed.
const FAILED_PHRASES: &[&str] = &["task failed", "task panicked", "task aborted", "task was cancelled"];
/// What a log macro is given goes to the log, which is the fix: the call is exempt, not its line.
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

/// Spaces over `from..to`, byte for byte, so columns and line breaks stay put.
fn blank(s: &mut String, from: usize, to: usize) {
    let spaces: String =
        s[from..to].chars().map(|c| if c == '\n' { "\n".into() } else { " ".repeat(c.len_utf8()) }).collect();
    s.replace_range(from..to, &spaces);
}

/// The production lines of a file in two views, column for column: with comments blanked, and with literals
/// blanked too, so brackets are counted on code alone. Every `#[cfg(test)] mod` block is empty in both.
fn production_views(src: &str) -> (Vec<String>, Vec<String>) {
    let text = crate::rust_source::blank_source(src, true);
    let bare = crate::rust_source::blank_source(src, false);
    let code: String = text
        .chars()
        .zip(bare.chars())
        .map(|(t, c)| if t == c { c.to_string() } else { " ".repeat(t.len_utf8()) })
        .collect();
    let split = |s: &str| s.lines().map(str::to_string).collect::<Vec<_>>();
    let (mut text, mut code) = (split(&text), split(&code));
    let mut i = 0;
    while i < code.len() {
        if code[i].trim() == "#[cfg(test)]" && code.get(i + 1).is_some_and(|n| n.trim_start().starts_with("mod ")) {
            let mut depth: i32 = 0;
            let mut opened = false;
            let mut j = i + 1;
            text[i].clear();
            code[i].clear();
            while j < code.len() {
                let l = std::mem::take(&mut code[j]);
                text[j].clear();
                opened |= l.contains('{');
                depth += l.matches('{').count() as i32 - l.matches('}').count() as i32;
                // `mod tests;` ends on its own line; a `;` inside a block (a `use`) ends nothing.
                if (opened && depth <= 0) || (j == i + 1 && l.trim_end().ends_with(';')) {
                    break;
                }
                j += 1;
            }
            i = j;
        }
        i += 1;
    }
    (text, code)
}

/// Both views with every log macro call blanked, from its name to its closing parenthesis.
fn without_logs(lines: &[String], code: &[String]) -> (Vec<String>, Vec<String>) {
    let (mut text, mut code) = (lines.join("\n"), code.join("\n"));
    for m in LOG_MACROS {
        let mut from = 0;
        while let Some(p) = code[from..].find(m) {
            let at = from + p;
            from = at + m.len();
            let tail = &code[from..];
            let is_call = if m.ends_with('!') {
                tail.starts_with('(')
            } else {
                tail.trim_start_matches(|c| is_ident(c) || c == ':').starts_with("!(")
            };
            if !is_call || code[..at].chars().next_back().is_some_and(is_ident) {
                continue;
            }
            let mut depth = 0i32;
            let close = tail.char_indices().find(|(_, c)| {
                depth += i32::from(*c == '(') - i32::from(*c == ')');
                *c == ')' && depth == 0
            });
            // A call with no end is left whole: blanking it would hide the rest of the file.
            let Some((q, _)) = close else { continue };
            let end = from + q + 1;
            blank(&mut text, at, end);
            blank(&mut code, at, end);
        }
    }
    let split = |s: &str| s.split('\n').map(str::to_string).collect();
    (split(&text), split(&code))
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
fn err_binders(line: &str) -> Vec<(String, usize)> {
    let mut out = Vec::new();
    let mut take = |at: usize, open: usize| {
        let name: String = line[at + open..].chars().take_while(|c| is_ident(*c)).collect();
        // `None` (as in `Err(None)`) is a pattern, not a binding.
        if !name.is_empty() && name != "_" && name != "None" && line[at + open + name.len()..].starts_with(')') {
            out.push((name, at + open));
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

/// Whether `rest`, the text after a binder's name, makes it a pattern: a match arm, a guard, an `if let` or the
/// left side of an or-pattern. Anything else builds an `Err` from the name, which is a use.
fn in_pattern(rest: &str) -> bool {
    let rest = rest.trim_start_matches([')', ' ']);
    rest.starts_with("if ") || rest.starts_with('=') && !rest.starts_with("==") || rest.starts_with("| Err(")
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
fn format_call(lines: &[String], code: &[String], k: usize) -> String {
    let from = code[k].find("format!(").unwrap_or(0);
    let mut depth: i32 = 0;
    let mut text = String::new();
    for (n, l) in lines[k..lines.len().min(k + 16)].iter().enumerate() {
        let (l, c) = if n == 0 { (&l[from..], &code[k][from..]) } else { (l.as_str(), code[k + n].as_str()) };
        text.push_str(l);
        text.push(' ');
        depth += c.matches('(').count() as i32 - c.matches(')').count() as i32;
        if depth <= 0 {
            break;
        }
    }
    text.split_whitespace().collect::<Vec<_>>().join(" ").replace("( ", "(").replace(" )", ")")
}

/// Whether line `k` is an argument of a carrier call that opens on a line above (one argument per line).
fn in_carrier_call(code: &[String], k: usize) -> bool {
    let mut depth: i32 = 0;
    for j in (k.saturating_sub(8)..k).rev() {
        let l = &code[j];
        depth += l.matches('(').count() as i32 - l.matches(')').count() as i32;
        if depth > 0 {
            if CARRIERS.iter().any(|c| l.contains(c)) {
                return true;
            }
            depth -= 1;
        }
    }
    false
}

/// Whether `line` hands the failure `x` to a client or a stored error: formatted, stringified or passed to a carrier.
fn leaks(lines: &[String], code: &[String], k: usize, x: &str) -> bool {
    let line = &lines[k];
    let formatted = code[k].contains("format!(") && {
        let call = format_call(lines, code, k);
        call.contains(&format!("{{{x}}}"))
            || call.contains(&format!("{{{x}:"))
            || has_word(&call, x, ")") && call.contains(&format!(", {x})"))
            || call.contains(&format!(", {x},"))
    };
    formatted
        || has_word(line, x, ".to_string()")
        || handed_on(&code[k], x) && (CARRIERS.iter().any(|c| line.contains(c)) || in_carrier_call(code, k))
}

/// Whether `line` uses `x` for more than a yes or no question (`x.is_panic()`).
fn handed_on(line: &str, x: &str) -> bool {
    line.match_indices(x).any(|(at, _)| {
        let rest = &line[at + x.len()..];
        !line[..at].chars().next_back().is_some_and(is_ident)
            && !rest.starts_with(is_ident)
            && !rest.starts_with(".is_")
            && !rest.starts_with('|')
    })
}

/// Every `file:line` that turns a failed blocking task into response text.
fn offending_sites(file: &str, text: &str) -> Vec<String> {
    let (lines, code) = production_views(text);
    let (mut seen, mut seen_code) = without_logs(&lines, &code);
    // A pattern that binds a name is not a use of it.
    for (i, line) in code.iter().enumerate() {
        for (name, col) in err_binders(line) {
            if in_pattern(&line[col + name.len()..]) {
                blank(&mut seen[i], col, col + name.len());
                blank(&mut seen_code[i], col, col + name.len());
            }
        }
    }
    let mut hits = Vec::new();
    let add = |hits: &mut Vec<String>, k: usize| {
        let site = format!("{file}:{}: {}", k + 1, lines[k].trim());
        if !hits.contains(&site) {
            hits.push(site);
        }
    };
    // A message that names the failed task and interpolates something.
    for (i, line) in seen.iter().enumerate() {
        if !line.contains("format!(") {
            continue;
        }
        let Some(lit) = format_literal(&seen, i) else { continue };
        let interpolates = lit.replace("{{", "").contains('{');
        if interpolates && FAILED_PHRASES.iter().any(|p| lit.contains(p)) {
            add(&mut hits, i);
        }
    }
    // A name bound to a hop's failure, whatever it is called, then used in a response or a stored error.
    for (i, line) in code.iter().enumerate() {
        // An arm's name lives a few lines; a closure's ends where its call closes.
        let mut binders: Vec<(String, usize)> = Vec::new();
        if after_hop(&code, i, 12, false) {
            binders.extend(err_binders(line).into_iter().map(|(x, _)| (x, 8)));
        }
        if after_hop(&code, i, chain_reach(&code, i), true) {
            if let Some(x) = closure_binder(line) {
                binders.push((x, closure_span(&code, i)));
            }
        }
        for (x, span) in binders {
            for k in i..lines.len().min(i + span) {
                if leaks(&seen, &seen_code, k, &x) {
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
    let joined = production_views(text).0.join("\n");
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
    // `Err(None)` is a pattern, not a name bound to the failure.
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

/// Each case is a source, the number of sites it holds and why; every wrong one is reported.
fn expect_sites(cases: &[(String, usize, &str)]) {
    let wrong: Vec<String> = cases
        .iter()
        .filter_map(|(src, want, why)| {
            let got = offending_sites("a.rs", src);
            (got.len() != *want).then(|| format!("{why}: want {want}, got {got:?}"))
        })
        .collect();
    assert!(wrong.is_empty(), "\n{}", wrong.join("\n"));
}

/// An arm of a hop's match holding `body`, with the failure bound to `join`.
fn join_arm(body: &str) -> String {
    format!("async fn f() {{\n    match tokio::task::spawn_blocking(g).await {{\n        Err(join) => {{\n{body}\n        }}\n    }}\n}}\n")
}

/// A closure on a hop's failure, bound to `e`.
fn map_err(body: &str) -> String {
    format!("async fn f() {{\n    let r = tokio::task::spawn_blocking(g)\n        .await\n{body}\n}}\n")
}

fn a_log_macro_exempts_only_its_own_span() {
    expect_sites(&[
        (join_arm(r#"let m = format!("{}; {}", task_failed!(T, "x", join), join);"#), 1, "beside task_failed!"),
        (
            join_arm("let m = format!(\n\"{}; {}\",\ncrate::http_util::task_failed!(T, \"x\", join),\njoin\n);"),
            1,
            "beside task_failed!, split",
        ),
        (join_arm(r#"let m = format!("{} {join}", tracing::field::display(ROUTE));"#), 1, "beside a field helper"),
        (join_arm(r#"let m = format!("task failed: {join} {}", tracing::field::display(ROUTE));"#), 1, "by phrase"),
        (join_arm(r#"tracing::error!("x"); return problem(S, "internal", join.to_string(), "");"#), 1, "after a log"),
        (join_arm(r#"let m = catalog::name(problem(S, "internal", join.to_string(), ""));"#), 1, "catalog:: is no log"),
        (join_arm(r#"let m = format!("{}; {}", task_failed!(T, "x", join), ROUTE);"#), 0, "only the macro has it"),
        (join_arm(r#"tracing::error!(detail = %format!("task failed: {join}"), "x");"#), 0, "formatted inside a log"),
        (
            join_arm("tracing::error!(\"see\n// note\", 1);\nreturn problem(S, join.to_string());"),
            1,
            "a // inside a literal",
        ),
        (join_arm("tracing::error!(\nreturn problem(S, join.to_string());"), 1, "a macro that never closes"),
        (join_arm(r#"let m = object_log::render!(join.to_string());"#), 1, "a name ending in log"),
        (
            join_arm(r#"return problem(S, task_failed!(T, "x", route(), join).to_string());"#),
            0,
            "a call inside the macro",
        ),
        (join_arm(r#"tracing::error!("{}", format!("a")); bar(x, join);"#), 0, "a format! inside a log"),
    ]);
}

fn the_carrier_walk_stops_at_a_log_macro() {
    let inside = "return problem(\nS,\n{\ntracing::error!(\n\"scan failed\",\njoin,\n);\n\"fixed\".into()\n},\n);";
    let nested = "return problem(\nS,\ncrate::http_util::task_failed!(\nT,\n\"scan\",\njoin,\n)\n.to_string(),\n);";
    let same_line = "return problem(S, task_failed!(T, \"scan\",\njoin,\n));";
    let stringified =
        "return problem(\nS,\n{\ntracing::error!(\nerror = join.to_string(),\n);\n\"fixed\".into()\n},\n);";
    let after = "return problem(\nS,\ntask_failed!(\nT,\njoin,\n),\njoin,\n);";
    let helper = "return problem(\nS,\ntracing::field::display(\njoin,\n),\n);";
    let wrapper = "return problem(\nS,\nrender(\njoin,\n),\n);";
    expect_sites(&[
        (join_arm(inside), 0, "an argument line of a log macro"),
        (join_arm(nested), 0, "an argument line of task_failed!"),
        (join_arm(same_line), 0, "the carrier and the macro open on one line"),
        (join_arm(stringified), 0, "stringified as a log field"),
        (join_arm(after), 1, "after the macro closed"),
        (join_arm(helper), 1, "a field helper is no log macro"),
        (join_arm(wrapper), 1, "any other call inside a carrier"),
    ]);
}

fn parentheses_inside_literals_and_comments_are_not_counted() {
    let close = "let m = format!(\n\"oops :-) {}\",\njoin\n);";
    let raw = "let m = format!(\nr#\"say \") {}\"#,\njoin\n);";
    let escaped = "let m = format!(\n\"\\\") {}\",\njoin\n);";
    let ch = "let m = format!(\n\"{}{}\",\n')',\njoin\n);";
    let comment = "return problem(\nS, // step 1)\njoin,\n);";
    let block = "return problem(\nS, /* 1) */\njoin,\n);";
    let carrier = "return problem(\nS,\n\"a :-) b\",\njoin,\n);";
    let quote_char = "let q = '\"';\nlet m = format!(\n\"x :) {}\",\njoin\n);";
    let lifetime = "let v: Vec<&'a str> = f::<'a>(');');\nreturn problem(\nS,\njoin,\n);";
    let closure = "        .map_err(|e| {\n            let m = \":-)\";\n            e.to_string()\n        });";
    let open = "        .map_err(|e| { task_failed!(T, \"x\", e); fixed(\"(\") });\n    let e = parse()?;\n    Err(Failed(e.to_string()))";
    let open_format = "let a = format!(\"(\");\nlet b = (x, join);";
    let nested = "/* a /* b */ \" */\nreturn problem(\nS,\njoin,\n);";
    let generic = format!("async fn h<'a>(x: &str) {{}}\n{}", join_arm("return problem(S, join.to_string());"));
    expect_sites(&[
        (join_arm(nested), 1, "a quote in a nested block comment"),
        (generic, 1, "a lifetime above the hop"),
        (join_arm(close), 1, "a ) in the literal of a format!"),
        (join_arm(raw), 1, "a raw string"),
        (join_arm(escaped), 1, "an escaped quote"),
        (join_arm(ch), 1, "a ) char literal"),
        (join_arm(comment), 1, "a ) in a trailing comment"),
        (join_arm(block), 1, "a ) in a block comment"),
        (join_arm(carrier), 1, "a ) in a literal above the argument"),
        (join_arm(quote_char), 1, "a quote char literal opens no string"),
        (join_arm(lifetime), 1, "a lifetime opens no char literal"),
        (map_err(closure), 1, "a ) in a closure's literal"),
        (map_err(open), 0, "a ( in a closure's literal does not stretch it"),
        (join_arm(open_format), 0, "a ( in a literal does not stretch a format!"),
    ]);
}

fn the_binding_is_not_a_use() {
    let one_line = |arm: &str| {
        format!("async fn f() {{\n    match tokio::task::spawn_blocking(g).await {{\n        {arm}\n    }}\n}}\n")
    };
    expect_sites(&[
        (one_line(r#"Err(join) => problem(S, "internal", "fixed".into(), ""),"#), 0, "a one-line arm"),
        (one_line(r#"Err(HopError::Join(join)) => problem(S, "internal", "fixed".into(), ""),"#), 0, "a wrapped one"),
        (one_line(r#"Err(join) => problem(S, "internal", join, ""),"#), 1, "the arm hands it on"),
        (one_line(r#"Err(join) => Err(Failed(join)),"#), 1, "rewrapped into a carrier"),
        (one_line(r#"Err(join) => problem(S, "internal", wrap(Err(join)), ""),"#), 1, "rebuilt as an Err"),
        (one_line(r#"Err(HopError::Join(join)) => problem(S, "internal", join, ""),"#), 1, "handed on, wrapped"),
        (
            one_line(r#"Err(A::Join(join)) | Err(B::Join(join)) => problem(S, "internal", "fixed".into(), ""),"#),
            0,
            "bound by either side of an or-pattern",
        ),
        (one_line("Err(HopError::Lost(e)) => {\n            problem(S, render(Err(e)))\n        }"), 1, "an Err built"),
        (
            "async fn f() {\n    let join = tokio::task::spawn_blocking(g).await.unwrap_err();\n    problem(S, wrap(Err(join)))\n}\n"
                .to_string(),
            1,
            "an Err built from a name bound elsewhere",
        ),
        (one_line(r#"Err(join) => problem(S, "internal", text(join.into_panic()), ""),"#), 1, "its panic is handed on"),
        (one_line(r#"Err(join) => problem(S, "internal", text(&[join]), ""),"#), 1, "in an array"),
        (one_line(r#"Err(join) => problem(S, "internal", Fail { join }, ""),"#), 1, "in a struct"),
        (one_line("Err(join) => {\n            problem(S, text(join.into_panic()))\n        }"), 1, "on the next line"),
        (one_line(r#"Err(join) => problem(S, wrap(Err(join))) | flags,"#), 1, "an Err built before a bitwise or"),
        (one_line("Err(join) if join.is_cancelled() => problem(S, FIXED),"), 0, "a guard only asks about it"),
        (
            one_line("Err(join) if join.is_cancelled() => problem(S, FIXED),\n        Err(join) => problem(S, FIXED),"),
            0,
            "the next arm binds the name again",
        ),
    ]);
}

fn brackets_and_awaits_are_read_from_code_alone() {
    let unawaited = |note: &str| {
        format!("fn f() {{\n    let h = tokio::task::spawn_blocking(g); {note}\n    match s() {{\n        Err(e) => problem(S, e),\n    }}\n}}\n")
    };
    let after_module = |literal: &str| {
        format!("#[cfg(test)]\nmod tests {{\n    const B: &str = {literal};\n    fn g() {{ let _ = format!(\"task failed: {{e}}\"); }}\n}}\n{}", join_arm("problem(S, join.to_string())"))
    };
    expect_sites(&[
        (unawaited("// then .await"), 0, "an .await in a comment"),
        (unawaited(r#"note("then .await");"#), 0, "an .await in a literal"),
        (after_module(r#""{""#), 1, "a { in a test module's literal"),
        (after_module(r#""}""#), 1, "a } in a test module's literal"),
    ]);
}

fn an_arm_far_below_the_await_is_not_its() {
    let at = |gap: usize| {
        let filler = "        Ok(v) => v,\n".repeat(gap);
        format!("async fn f() {{\n    match tokio::task::spawn_blocking(g).await {{\n{filler}        Err(j) => problem(S, j),\n    }}\n}}\n")
    };
    expect_sites(&[(at(11), 1, "twelve lines below the await"), (at(12), 0, "thirteen lines below")]);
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
        a_log_macro_exempts_only_its_own_span,
        the_carrier_walk_stops_at_a_log_macro,
        parentheses_inside_literals_and_comments_are_not_counted,
        the_binding_is_not_a_use,
        an_arm_far_below_the_await_is_not_its,
        brackets_and_awaits_are_read_from_code_alone,
    );
}
