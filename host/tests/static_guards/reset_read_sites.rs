//! A read that overlaps a reset's clear or wipe answers `503 unavailable` with `Retry-After` (ADR-0047): what judges a stored
//! object against the registry or the policy rows runs inside `Registry::judged`, or is listed here with why not.
//! All of `src` outside test code is scanned.

use std::path::{Path, PathBuf};

use crate::rust_source::blank_source;

/// The core reads that call `judged`.
const WRAPPED: &[&str] = &[
    "list_page",
    "object_access",
    "object_admits",
    "object_get_blob_capped",
    "object_get_repr",
    "object_policy",
    "object_provenance",
    "query_objects_bounded",
    "read_object_checked",
    "read_object_withheld",
    "readers_can_read",
];

/// What judges a stored object: against the registry, or against the policy and floor rows.
const JUDGING: &[&str] = &[
    "declarations_named_under",
    "effective_object_policy",
    "effective_object_policy_checked",
    "effective_properties",
    "lists_above",
    "nearest_marked_anchor",
    "object_read_allowed_checked",
    "object_read_gate",
    "policy_for_checked",
    "query_page",
    "write_policy",
    "write_policy_checked",
    "readers_can_read",
    "replay_floor",
    "replay_floor_marked",
    "resolve_policy",
    "resolve_property",
    "rules_if_shared_at",
    "taken_in",
    "walk_above",
    "walk_governing_ancestors",
];

/// A reviewed function that calls some of [`JUDGING`] outside a `judged` closure.
struct Reviewed {
    file: &'static str,
    function: &'static str,
    calls: &'static [&'static str],
    why: &'static str,
}

/// Reached only while a verb runs.
const VERB: &str = "runs inside a running verb: a reset on this node waits for it";
const WRITE: &str = "a write: it holds a wasm permit, which a reset on this node waits for";
/// The resolver and its own steps: every caller is scanned under the outer name.
const RESOLVER: &str = "a step of a resolver whose callers are scanned";
const VIEW: &str =
    "builds a member view, for judged reads and for running verbs and writes, which a reset on this node waits for";
const SELF_JUDGED: &str = "`readers_can_read` judges its own read, which WRAPPED asserts";

const REVIEWED: &[Reviewed] = &[
    Reviewed { file: "wasm_exec.rs", function: "bound_target_refusal", calls: &["resolve_property"], why: VERB },
    Reviewed { file: "wasm_exec.rs", function: "read_copy", calls: &["rules_if_shared_at"], why: VERB },
    Reviewed { file: "wasm_exec.rs", function: "own", calls: &["resolve_property"], why: VERB },
    Reviewed { file: "wasm_exec.rs", function: "reads_written", calls: &["resolve_property"], why: VERB },
    Reviewed { file: "wasm_exec.rs", function: "compare_ahead", calls: &["resolve_property"], why: VERB },
    Reviewed { file: "wasm_exec.rs", function: "get_from_copy", calls: &["resolve_property"], why: VERB },
    Reviewed { file: "wasm_exec.rs", function: "answered_from", calls: &["resolve_property"], why: VERB },
    Reviewed { file: "wasm_exec.rs", function: "forget_replaced", calls: &["resolve_property"], why: VERB },
    Reviewed { file: "wasm_exec.rs", function: "unwritten", calls: &["resolve_property"], why: VERB },
    Reviewed { file: "wasm_exec.rs", function: "get_many_bound", calls: &["resolve_property"], why: VERB },
    Reviewed { file: "wasm_exec.rs", function: "differs", calls: &["resolve_property"], why: VERB },
    Reviewed { file: "wasm_exec.rs", function: "bound_get_answers", calls: &["resolve_property"], why: VERB },
    Reviewed { file: "wasm_exec.rs", function: "resolve_bound", calls: &["resolve_property"], why: VERB },
    Reviewed { file: "wasm_exec.rs", function: "give_bound", calls: &["resolve_property"], why: VERB },
    Reviewed { file: "wasm_exec.rs", function: "judged_views", calls: &["resolve_property"], why: VERB },
    Reviewed {
        file: "wasm_exec.rs",
        function: "get_many_seen",
        calls: &["object_read_allowed_checked", "resolve_property"],
        why: VERB,
    },
    Reviewed { file: "wasm_exec.rs", function: "bound_member_closed", calls: &["resolve_property"], why: VERB },
    Reviewed { file: "wasm_exec.rs", function: "write_bound", calls: &["resolve_property"], why: VERB },
    Reviewed {
        file: "wasm_exec.rs",
        function: "try_load_frame_snapshot",
        calls: &["effective_properties", "rules_if_shared_at"],
        why: VERB,
    },
    Reviewed { file: "wasm_exec.rs", function: "buffer_foreign_set", calls: &["write_policy"], why: VERB },
    Reviewed { file: "wasm_exec.rs", function: "buffer_foreign_remove", calls: &["write_policy"], why: VERB },
    Reviewed {
        file: "wasm_exec.rs",
        function: "bound_stored_target",
        calls: &["write_policy", "resolve_property"],
        why: VERB,
    },
    Reviewed { file: "wasm_exec.rs", function: "judge_names", calls: &["resolve_property"], why: VERB },
    Reviewed { file: "wasm_exec.rs", function: "ask_commit", calls: &["resolve_property"], why: VERB },
    Reviewed { file: "wasm_exec.rs", function: "decide_instance_gates", calls: &["write_policy"], why: VERB },
    Reviewed { file: "wasm_exec.rs", function: "refused_unseen", calls: &["write_policy"], why: VERB },
    Reviewed { file: "wasm_exec.rs", function: "atomic_write_rules", calls: &["write_policy"], why: VERB },
    Reviewed {
        file: "wasm_exec.rs",
        function: "get_at_seen",
        calls: &["object_read_allowed_checked", "resolve_property"],
        why: VERB,
    },
    Reviewed { file: "wasm_exec.rs", function: "add_rule_records", calls: &["resolve_property"], why: VERB },
    Reviewed { file: "wasm_exec.rs", function: "instance_gates", calls: &["resolve_property"], why: VERB },
    Reviewed { file: "wasm_exec.rs", function: "persist_atomic", calls: &["resolve_property"], why: VERB },
    Reviewed {
        file: "wasm_exec.rs",
        function: "late_verdicts",
        calls: &["replay_floor_marked"],
        why: "judges the events a running verb publishes: a reset on this node waits for the verb",
    },
    Reviewed { file: "wasm_exec/data.rs", function: "inherit_candidate", calls: &["resolve_property"], why: VERB },
    Reviewed {
        file: "wasm_exec/data.rs",
        function: "bound_read_allowed",
        calls: &["object_read_allowed_checked"],
        why: VERB,
    },
    Reviewed {
        file: "wasm_exec/data.rs",
        function: "buffered_prop_read_checked",
        calls: &["resolve_property"],
        why: VERB,
    },
    Reviewed { file: "wasm_exec/data.rs", function: "compared_name", calls: &["resolve_property"], why: VERB },
    Reviewed { file: "wasm_exec/data.rs", function: "buffered_set_check", calls: &["write_policy"], why: VERB },
    Reviewed { file: "wasm_exec/data.rs", function: "bound_policy", calls: &["write_policy"], why: VERB },
    Reviewed {
        file: "wasm_exec/data.rs",
        function: "buffered_prop_write_authz",
        calls: &["resolve_property"],
        why: VERB,
    },
    Reviewed {
        file: "wasm_exec/data.rs",
        function: "overlay_final_violation",
        calls: &["resolve_property"],
        why: VERB,
    },
    Reviewed { file: "wasm_exec/creation.rs", function: "admit", calls: &["write_policy"], why: WRITE },
    Reviewed {
        file: "wasm_exec/governor_hold.rs",
        function: "marked_anchor_path",
        calls: &["nearest_marked_anchor"],
        why: WRITE,
    },
    Reviewed {
        file: "wasm_exec/data/secret_records.rs",
        function: "may_write_secret",
        calls: &["effective_object_policy_checked"],
        why: WRITE,
    },
    Reviewed {
        file: "wasm_exec/data/secret_records.rs",
        function: "secret_put",
        calls: &["effective_object_policy"],
        why: WRITE,
    },
    Reviewed {
        file: "wasm_exec/data/secret_records.rs",
        function: "secret_delete",
        calls: &["effective_object_policy_checked"],
        why: WRITE,
    },
    Reviewed {
        file: "wasm_exec/data/secret_records.rs",
        function: "secret_page_judged",
        calls: &["effective_object_policy"],
        why: "`secret_page` calls it inside its `judged` closure",
    },
    Reviewed {
        file: "wasm_exec/data.rs",
        function: "delete_authority",
        calls: &["effective_object_policy", "write_policy"],
        why: WRITE,
    },
    Reviewed {
        file: "wasm_exec/data.rs",
        function: "write_object_props_held",
        calls: &["write_policy", "nearest_marked_anchor"],
        why: WRITE,
    },
    Reviewed { file: "wasm_exec/data.rs", function: "blob_gate", calls: &["write_policy"], why: WRITE },
    Reviewed { file: "wasm_exec/data.rs", function: "remove_blob_gate", calls: &["write_policy"], why: WRITE },
    Reviewed { file: "wasm_exec/data.rs", function: "check_object_write", calls: &["resolve_property"], why: WRITE },
    Reviewed {
        file: "wasm_exec/data.rs",
        function: "write_stateless_refusal",
        calls: &["resolve_property"],
        why: WRITE,
    },
    Reviewed {
        file: "wasm_exec/data.rs",
        function: "creation_gate_anchor",
        calls: &["walk_governing_ancestors"],
        why:
            "a creation rule: for writes, which a reset on this node waits for, and for `object_access`, a judged read",
    },
    Reviewed {
        file: "wasm_exec/data.rs",
        function: "authorize_policy_write",
        calls: &["nearest_marked_anchor"],
        why: WRITE,
    },
    Reviewed {
        file: "wasm_exec/data.rs",
        function: "may_read_property",
        calls: &["object_read_allowed_checked", "resolve_property"],
        why: "checks a write and its precondition: a write holds a wasm permit, which a reset on this node waits for",
    },
    Reviewed {
        file: "wasm_exec/data.rs",
        function: "may_set_policy",
        calls: &["nearest_marked_anchor"],
        why: "reached from judged reads, and from writes, which a reset on this node waits for",
    },
    Reviewed {
        file: "wasm_exec/data.rs",
        function: "object_get_at_in",
        calls: &["resolve_property"],
        why:
            "a verb's get-at and a write's precondition: each holds a wasm permit, which a reset on this node waits for",
    },
    Reviewed { file: "wasm_exec/data.rs", function: "judge_names", calls: &["object_read_allowed_checked"], why: VERB },
    Reviewed {
        file: "wasm_exec/data.rs",
        function: "bound_read_inherited",
        calls: &["object_read_allowed_checked"],
        why: VERB,
    },
    Reviewed { file: "wasm_exec/data.rs", function: "rules_of", calls: &["resolve_property"], why: VERB },
    Reviewed {
        file: "wasm_exec/data.rs",
        function: "object_get_at_noted",
        calls: &["resolve_property"],
        why: "picks the shared record read beside the row; `object_get_at_in` judges",
    },
    Reviewed {
        file: "wasm_exec/data.rs",
        function: "object_get_blob_step",
        calls: &["effective_object_policy", "object_read_allowed_checked"],
        why: "reached from a judged read, and from a running verb, which a reset on this node waits for",
    },
    Reviewed {
        file: "wasm_exec/data.rs",
        function: "object_read_allowed_checked",
        calls: &["object_read_gate"],
        why: RESOLVER,
    },
    Reviewed { file: "wasm_exec/data.rs", function: "member_read_permitted", calls: &["resolve_property"], why: VIEW },
    Reviewed { file: "wasm_exec/data.rs", function: "read_members", calls: &["effective_properties"], why: VIEW },
    Reviewed {
        file: "wasm_exec/data/inherit_pass.rs",
        function: "inherit_once",
        calls: &["object_read_allowed_checked", "object_read_gate"],
        why: VIEW,
    },
    Reviewed { file: "registry.rs", function: "rules_if_shared_at", calls: &["effective_properties"], why: RESOLVER },
    Reviewed {
        file: "registry.rs",
        function: "declaration_gone",
        calls: &["resolve_property"],
        why: "asks what a write is refused with; it judges no stored object",
    },
    Reviewed {
        file: "registry.rs",
        function: "any_read_name",
        calls: &["resolve_property"],
        why: "picks the names to compare after a read; the read judges, and is checked or listed itself",
    },
    Reviewed {
        file: "wasm_exec/data.rs",
        function: "query_page",
        calls: &["declarations_named_under"],
        why: "called only inside judged closures, which this scan checks",
    },
    Reviewed {
        file: "wasm_exec/data.rs",
        function: "effective_object_policy",
        calls: &["effective_object_policy_checked"],
        why: RESOLVER,
    },
    Reviewed {
        file: "wasm_exec/data.rs",
        function: "effective_object_policy_checked",
        calls: &["resolve_policy"],
        why: RESOLVER,
    },
    Reviewed {
        file: "wasm_exec/data.rs",
        function: "resolve_policy",
        calls: &["lists_above", "walk_above"],
        why: RESOLVER,
    },
    Reviewed { file: "wasm_exec/data.rs", function: "lists_above", calls: &["walk_above"], why: RESOLVER },
    Reviewed { file: "wasm_exec/data.rs", function: "taken_in", calls: &["lists_above"], why: RESOLVER },
    Reviewed { file: "wasm_exec/data.rs", function: "anchor_lets_read", calls: &["taken_in"], why: WRITE },
    Reviewed {
        file: "wasm_exec/data/inherit_pass.rs",
        function: "taken_in_or_malformed",
        calls: &["taken_in"],
        why: VIEW,
    },
    Reviewed {
        file: "wasm_exec/data.rs",
        function: "policy_for_checked",
        calls: &["effective_object_policy_checked"],
        why: RESOLVER,
    },
    Reviewed {
        file: "wasm_exec/data.rs",
        function: "write_policy_checked",
        calls: &["policy_for_checked"],
        why: RESOLVER,
    },
    Reviewed { file: "wasm_exec/data.rs", function: "write_policy", calls: &["write_policy_checked"], why: RESOLVER },
    Reviewed { file: "wasm_exec/data.rs", function: "object_read_gate", calls: &["policy_for_checked"], why: RESOLVER },
    Reviewed {
        file: "wasm_exec/data.rs",
        function: "nearest_marked_anchor",
        calls: &["walk_governing_ancestors"],
        why: RESOLVER,
    },
    Reviewed { file: "wasm_exec/data.rs", function: "replay_floor", calls: &["replay_floor_marked"], why: RESOLVER },
    Reviewed { file: "wasm_exec/data.rs", function: "replay_floor_marked", calls: &["lists_above"], why: RESOLVER },
    Reviewed {
        file: "wasm_exec/data.rs",
        function: "allows_read",
        calls: &["effective_object_policy"],
        why:
            "walks only for a policy a write is judged by: it holds a wasm permit, which a reset on this node waits for",
    },
    Reviewed {
        file: "wasm_exec/data.rs",
        function: "publish_verdict",
        calls: &["effective_object_policy_checked"],
        why: VERB,
    },
    Reviewed {
        file: "wasm_exec/data.rs",
        function: "object_verb_write_allowed_over",
        calls: &["write_policy_checked"],
        why: "decides a write authority (deploy, cascade delete): answers no stored value",
    },
    Reviewed {
        file: "wasm_exec/data.rs",
        function: "object_governance_fault",
        calls: &["effective_object_policy"],
        why: "only tells a fault from a refusal once a read has answered nothing: answers no stored value",
    },
    Reviewed {
        file: "wasm_exec/data.rs",
        function: "accessor_read_advisory",
        calls: &["nearest_marked_anchor"],
        why: "words a warning on a write already committed: answers no stored value",
    },
    Reviewed {
        file: "wasm_exec/data.rs",
        function: "managed_read_atoms",
        calls: &["effective_object_policy"],
        why: "words a warning on a write already committed: answers no stored value",
    },
    Reviewed { file: "wasm_exec/data.rs", function: "hidden_gate_refusal", calls: &["write_policy"], why: WRITE },
    Reviewed {
        file: "wasm_exec/data.rs",
        function: "principal_can_read",
        calls: &["readers_can_read"],
        why: SELF_JUDGED,
    },
    Reviewed { file: "executors.rs", function: "principal_can_read", calls: &["readers_can_read"], why: SELF_JUDGED },
];

/// One call of a [`JUDGING`] name outside every `judged` closure.
#[derive(Debug)]
struct Site {
    file: String,
    function: String,
    call: &'static str,
    line: usize,
}

pub(crate) fn ident(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// The end of the bracketed group that opens at byte `open`, one past its closing bracket.
pub(crate) fn group_end(code: &str, open: usize) -> usize {
    let mut depth = 0usize;
    for (i, c) in code[open..].char_indices() {
        match c {
            '{' | '(' | '[' => depth += 1,
            '}' | ')' | ']' => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return open + i + 1;
                }
            }
            _ => {}
        }
    }
    code.len()
}

/// The body brace of the item starting at `from`, or `None` when a `;` ends it first.
pub(crate) fn body_open(code: &str, from: usize) -> Option<usize> {
    let mut depth = 0usize;
    for (i, c) in code[from..].char_indices() {
        match c {
            '(' | '[' => depth += 1,
            ')' | ']' => depth = depth.saturating_sub(1),
            '{' if depth == 0 => return Some(from + i),
            ';' if depth == 0 => return None,
            _ => {}
        }
    }
    None
}

/// Whether the attribute opening at `at` is a `cfg` that holds only under `test`.
fn test_only(code: &str, at: usize) -> Option<usize> {
    let end = group_end(code, at + 1);
    let attr = &code[at..end];
    let words: Vec<&str> = attr.split(|c: char| !ident(c)).filter(|w| !w.is_empty()).collect();
    let gated =
        words.first() == Some(&"cfg") && words.contains(&"test") && !words.contains(&"any") && !words.contains(&"not");
    gated.then_some(end)
}

/// `code` with every item under `#[cfg(test)]` blanked, and the names of the file modules so declared.
fn production(code: &str) -> (String, Vec<String>) {
    let mut out = code.as_bytes().to_vec();
    let mut test_mods = Vec::new();
    let mut from = 0;
    while let Some(found) = code[from..].find("#[") {
        let at = from + found;
        from = at + 2;
        let Some(mut item) = test_only(code, at) else { continue };
        // Further attributes sit between the cfg and the item.
        while let Some(rest) = code[item..].trim_start().strip_prefix("#[") {
            item = group_end(code, code.len() - rest.len() - 1);
        }
        let end = match body_open(code, item) {
            Some(open) => group_end(code, open),
            None => {
                let end = code[item..].find(';').map_or(code.len(), |i| item + i + 1);
                let words: Vec<&str> = code[item..end].split(|c: char| !ident(c)).filter(|w| !w.is_empty()).collect();
                if let Some(at) = words.iter().position(|w| *w == "mod") {
                    test_mods.extend(words.get(at + 1).map(|w| (*w).to_string()));
                }
                end
            }
        };
        for b in &mut out[at..end] {
            if *b != b'\n' {
                *b = b' ';
            }
        }
        from = end;
    }
    (String::from_utf8_lossy(&out).into_owned(), test_mods)
}

/// The production code under `root`: each file's path relative to it and its blanked text.
pub(crate) fn sources(root: &Path) -> Vec<(String, String)> {
    fn walk(dir: &Path, out: &mut Vec<PathBuf>) {
        for e in std::fs::read_dir(dir).unwrap().flatten() {
            let p = e.path();
            if p.is_dir() {
                walk(&p, out);
            } else if p.extension().is_some_and(|x| x == "rs") {
                out.push(p);
            }
        }
    }
    let mut files = Vec::new();
    walk(root, &mut files);
    files.sort();
    let mut read = Vec::new();
    let mut test_only = Vec::new();
    for f in files {
        let (code, mods) = production(&blank_source(&std::fs::read_to_string(&f).unwrap(), false));
        // `a.rs` declares its children under `a/`; `mod.rs`, `lib.rs` and `main.rs` beside themselves.
        let beside = f.file_name().is_some_and(|n| n == "mod.rs" || n == "lib.rs" || n == "main.rs");
        let dir = if beside { f.parent().unwrap().to_path_buf() } else { f.with_extension("") };
        for m in mods {
            test_only.push(dir.join(format!("{m}.rs")));
            test_only.push(dir.join(m));
        }
        read.push((f, code));
    }
    read.into_iter()
        .filter(|(f, _)| !test_only.iter().any(|t| f.starts_with(t)))
        .map(|(f, code)| (f.strip_prefix(root).unwrap().to_string_lossy().into_owned(), code))
        .collect()
}

/// Each `fn` of `code` with the byte range of its body.
pub(crate) fn functions(code: &str) -> Vec<(&str, std::ops::Range<usize>)> {
    let mut out = Vec::new();
    for (at, _) in code.match_indices("fn ") {
        if code[..at].ends_with(ident) {
            continue;
        }
        let rest = &code[at + 3..];
        let name = &rest[..rest.find(|c: char| !ident(c)).unwrap_or(rest.len())];
        if name.is_empty() {
            continue;
        }
        if let Some(open) = body_open(code, at + 3) {
            out.push((name, open..group_end(code, open)));
        }
    }
    out
}

/// The argument ranges of every `judged(..)` call.
fn judged_spans(code: &str) -> Vec<std::ops::Range<usize>> {
    code.match_indices("judged(")
        .filter(|(i, _)| !code[..*i].ends_with(ident))
        .map(|(i, m)| i..group_end(code, i + m.len() - 1))
        .collect()
}

/// The offsets at which `name` is called in `code`; its own definition is not a call.
fn call_sites<'a>(code: &'a str, name: &'a str) -> impl Iterator<Item = usize> + 'a {
    code.match_indices(name).map(|(i, _)| i).filter(move |&i| {
        !code[..i].ends_with(ident) && code[i + name.len()..].starts_with('(') && !code[..i].ends_with("fn ")
    })
}

/// Every unjudged call. A function that only passes a call on under the same name (a trait forwarder) is no
/// site: its callers are scanned for that name themselves.
fn unjudged(files: &[(String, String)]) -> Vec<Site> {
    let mut out = Vec::new();
    for (file, code) in files {
        let spans = judged_spans(code);
        let fns = functions(code);
        for call in JUDGING {
            for at in call_sites(code, call) {
                if spans.iter().any(|s| s.contains(&at)) {
                    continue;
                }
                let inner = fns.iter().filter(|(_, r)| r.contains(&at)).min_by_key(|(_, r)| r.len());
                let function = inner.map_or("<no function>", |(n, _)| *n);
                if function == *call {
                    continue;
                }
                let line = code[..at].matches('\n').count() + 1;
                out.push(Site { file: file.clone(), function: function.to_string(), call, line });
            }
        }
    }
    out
}

fn unlisted(files: &[(String, String)]) -> Vec<String> {
    unjudged(files)
        .into_iter()
        .filter(|s| !REVIEWED.iter().any(|r| r.file == s.file && r.function == s.function && r.calls.contains(&s.call)))
        .map(|s| format!("{}:{}: `{}` calls `{}` outside `Registry::judged`", s.file, s.line, s.function, s.call))
        .collect()
}

fn src() -> Vec<(String, String)> {
    sources(&Path::new(env!("CARGO_MANIFEST_DIR")).join("src"))
}

#[test]
fn reads_that_judge_stored_objects_are_checked_or_listed() {
    let files = src();
    let mut problems = Vec::new();
    for name in WRAPPED {
        let judged = files.iter().any(|(_, code)| {
            functions(code).iter().any(|(n, r)| n == name && !judged_spans(&code[r.clone()]).is_empty())
        });
        if !judged {
            problems.push(format!("`{name}` must run its read through `Registry::judged`"));
        }
    }
    problems.extend(unlisted(&files));
    let sites = unjudged(&files);
    for r in REVIEWED {
        for call in r.calls {
            if !sites.iter().any(|s| s.file == r.file && s.function == r.function && s.call == *call) {
                problems.push(format!(
                    "{}: the entry for `{}` and `{call}` ({}) matches no unjudged call: remove it",
                    r.file, r.function, r.why
                ));
            }
        }
    }
    assert!(problems.is_empty(), "{} problem(s):\n{}", problems.len(), problems.join("\n"));
}

// ---- the guard fails on what it is for -----------------------------------------------------------

/// The problems of a tree holding exactly `files`.
fn planted(files: &[(&str, &str)]) -> Vec<String> {
    let dir = tempfile::tempdir().expect("tempdir");
    for (path, text) in files {
        let p = dir.path().join(path);
        std::fs::create_dir_all(p.parent().expect("a parent")).expect("mkdir");
        std::fs::write(p, text).expect("write");
    }
    unlisted(&sources(dir.path()))
}

#[test]
fn a_planted_new_file_fails() {
    let got = planted(&[("new/place.rs", "fn peek(k: [u8; 4]) -> u64 {\n    ctx.replay_floor(\"t\")\n}\n")]);
    assert_eq!(got, ["new/place.rs:2: `peek` calls `replay_floor` outside `Registry::judged`"]);
}

#[test]
fn a_planted_new_function_fails() {
    for call in JUDGING {
        let added = format!("\nfn planted_read() {{\n    x.{call}(y);\n}}\n");
        let mut files = src();
        let before = unlisted(&files).len();
        let data = files.iter_mut().find(|(f, _)| f == "wasm_exec/data.rs").expect("data.rs");
        data.1.push_str(&added);
        let got = unlisted(&files);
        assert_eq!(got.len(), before + 1, "{call}");
        assert!(got.iter().any(|p| p.contains("`planted_read`")), "{call}: {got:?}");
    }
}

#[test]
fn a_planted_call_after_the_closure_fails() {
    let inside = "fn read() {\n    reg.judged(|| {\n        ctx.replay_floor(t)\n    })\n}\n";
    assert!(planted(&[("a.rs", inside)]).is_empty(), "control: a call inside the closure passes");
    let after = "fn read() {\n    reg.judged(|| {\n        other(t)\n    });\n    ctx.replay_floor(t)\n}\n";
    assert_eq!(planted(&[("a.rs", after)]), ["a.rs:5: `read` calls `replay_floor` outside `Registry::judged`"]);
}

#[test]
fn test_code_is_not_scanned() {
    let lib = "#[cfg(test)]\nmod probe;\n#[cfg(test)]\nmod inline {\n    fn t() { x.replay_floor(y) }\n}\n";
    let probe = "fn t() {\n    x.replay_floor(y)\n}\n";
    assert!(planted(&[("lib.rs", lib), ("probe.rs", probe)]).is_empty());
    let any = "#[cfg(any(test, feature = \"x\"))]\nfn t() {\n    x.replay_floor(y)\n}\n";
    assert_eq!(planted(&[("b.rs", any)]).len(), 1, "code a feature also builds is scanned");
}
