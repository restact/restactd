//! The checks that admit a new object are called from `wasm_exec/creation.rs`, so a write and the answer for an
//! object its caller may not read apply one list. A call anywhere else is pinned here with its reason, or it is a
//! rule missing from the list.

use crate::adr0108_d7_readers_sites::production_lines;
use crate::rust_source::blank_source;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

const CHECKS: [&str; 21] = [
    "check_object_size",
    "check_object_size_with",
    "check_object_size_stamped",
    "check_object_count",
    "admit_creation",
    "guard_creation",
    "check_blob_storage",
    "storage_over_cap",
    "no_subject_refusal",
    "NO_SUBJECT_REFUSAL",
    "refuse_new_object_depth",
    "past_new_object_depth",
    "check_creation_gate",
    "creation_gate_anchor",
    "creation_gate_at_call",
    "require_resolved",
    "authorize_policy_write",
    "check_object_write",
    "connector_birth_refusal",
    "connector_birth_check",
    "birth_policy_refusal",
];

/// (file under host/src, check, calls).
const PINNED: [(&str, &str, usize); 30] = [
    // A startup seed is sized when it is planned, before there is an executor.
    ("seed.rs", "check_object_size_stamped", 1),
    // Commit rechecks, under the locks, of writes already admitted at the call; and the shared scope, which
    // creates no object.
    ("wasm_exec.rs", "NO_SUBJECT_REFUSAL", 1),
    ("wasm_exec.rs", "admit_creation", 2),
    ("wasm_exec.rs", "check_object_size", 4),
    ("wasm_exec.rs", "check_object_size_with", 1),
    ("wasm_exec.rs", "no_subject_refusal", 1),
    ("wasm_exec.rs", "past_new_object_depth", 2),
    ("wasm_exec.rs", "creation_gate_anchor", 2),
    ("wasm_exec.rs", "connector_birth_refusal", 2),
    // The same rechecks, a held `set-at` of a stored row, and a held removal, which creates nothing.
    ("wasm_exec.rs", "check_creation_gate", 2),
    ("wasm_exec.rs", "require_resolved", 4),
    ("wasm_exec.rs", "check_object_write", 3),
    // `admit_creation`, the commit recheck of count then guard.
    ("wasm_exec/ancestry.rs", "check_object_count", 1),
    ("wasm_exec/ancestry.rs", "guard_creation", 1),
    // Seal checks the stored size again after its backend write; the other three are calls inside wrappers.
    ("wasm_exec/data.rs", "check_object_size", 1),
    ("wasm_exec/data.rs", "check_object_size_stamped", 1),
    ("wasm_exec/data.rs", "check_object_size_with", 1),
    ("wasm_exec/data.rs", "storage_over_cap", 1),
    // Seal asks the depth of a new slot before its refusal of reserved paths, an order the list does not have.
    ("wasm_exec/data.rs", "refuse_new_object_depth", 1),
    // The bound `set` asks the mount rule before the gate, an order the list does not have; and the refusal of a
    // hidden row asks whether the path is past the depth.
    ("wasm_exec/data.rs", "past_new_object_depth", 3),
    ("wasm_exec/data.rs", "creation_gate_at_call", 2),
    ("wasm_exec/data.rs", "connector_birth_check", 1),
    // A permission query, which writes nothing, and the wrapper of the bound `set`.
    ("wasm_exec/data.rs", "check_creation_gate", 2),
    // The gates of a stored row (JSON write, seal, binary write), and the wrapper `check_creation_gate`.
    ("wasm_exec/data.rs", "creation_gate_anchor", 4),
    // Those three stored-row gates, plus a delete, a binary removal, the bound policy and a permission query.
    ("wasm_exec/data.rs", "require_resolved", 7),
    // Stored rows: seal and the JSON write.
    ("wasm_exec/data.rs", "authorize_policy_write", 2),
    ("wasm_exec/data.rs", "check_object_write", 2),
    // A stored row with no owner on the secrets mount.
    ("wasm_exec/data.rs", "birth_policy_refusal", 1),
    // Removing a stored row's '$policy', and the wrapper `connector_birth_check`.
    ("wasm_exec/data.rs", "connector_birth_refusal", 2),
    // The wrapper `refuse_new_object_depth`.
    ("wasm_exec/types.rs", "past_new_object_depth", 1),
];

const LIST: &str = "wasm_exec/creation.rs";

/// The variants of `CreationRule`. Each has a cell in `EVERY_RULE` of `host/src/tests/creation_rules_tests.rs` or
/// `creation_rules_no_subject_tests.rs`, except `GovernorHold`, which refuses only a write that lost a race.
const RULES: [&str; 15] = [
    "Depth",
    "Gate",
    "Resolved",
    "PolicyAuthority",
    "WriteCheck",
    "HeldMount",
    "Precondition",
    "Connector",
    "MountBirth",
    "Size",
    "GovernorHold",
    "Count",
    "Ancestry",
    "Storage",
    "Subject",
];

fn src_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("src")
}

fn rs_files(dir: &Path, out: &mut Vec<PathBuf>) {
    for e in std::fs::read_dir(dir).unwrap() {
        let p = e.unwrap().path();
        if p.is_dir() {
            rs_files(&p, out);
        } else if p.extension().is_some_and(|x| x == "rs") {
            out.push(p);
        }
    }
}

/// Uses of `name` in `line`: a call of a function, any mention of the refusal text; never a definition or an import.
fn uses(line: &str, name: &str) -> usize {
    let word = |c: char| c.is_alphanumeric() || c == '_';
    if line.trim_start().starts_with("use ") || line.trim_start().starts_with("pub(crate) use ") {
        return 0;
    }
    line.match_indices(name)
        .filter(|(at, _)| {
            let (before, after) = (&line[..*at], &line[at + name.len()..]);
            let whole = !before.chars().next_back().is_some_and(word) && !after.chars().next().is_some_and(word);
            let defined = before.ends_with("fn ") || before.ends_with("const ");
            let called = after.starts_with('(') || name.starts_with(char::is_uppercase);
            whole && !defined && called
        })
        .count()
}

fn found(text: &str) -> BTreeMap<&'static str, usize> {
    let mut counts = BTreeMap::new();
    for line in production_lines(&blank_source(text, false)) {
        for name in CHECKS {
            let n = uses(&line, name);
            if n > 0 {
                *counts.entry(name).or_insert(0) += n;
            }
        }
    }
    counts
}

fn every_check_outside_the_list_is_pinned() {
    let mut files = Vec::new();
    rs_files(&src_dir(), &mut files);
    let mut got = Vec::new();
    for f in files {
        let rel = f.strip_prefix(src_dir()).unwrap().to_string_lossy().replace('\\', "/");
        if rel == LIST || rel.starts_with("tests/") || rel.ends_with("_tests.rs") {
            continue;
        }
        for (name, n) in found(&std::fs::read_to_string(&f).unwrap()) {
            got.push((rel.clone(), name, n));
        }
    }
    got.sort();
    let mut want: Vec<_> = PINNED.iter().map(|(f, name, n)| (f.to_string(), *name, *n)).collect();
    want.sort();
    assert_eq!(
        got, want,
        "the calls of the creation checks outside {LIST} changed. A new write asks `ExecCtx::admit`; pin a call here \
         only where it admits no new object"
    );
}

fn every_rule_of_the_list_is_pinned() {
    let text = blank_source(&std::fs::read_to_string(src_dir().join(LIST)).unwrap(), false);
    let body = text.split_once("enum CreationRule {").unwrap().1.split_once('}').unwrap().0;
    let got: Vec<_> = body.split(',').map(str::trim).filter(|v| !v.is_empty()).collect();
    assert_eq!(got, RULES, "`CreationRule` changed: give the rule a cell in `EVERY_RULE`, then pin its name here");
}

fn the_scanner_sees_calls_and_skips_definitions_comments_and_tests() {
    let text = "fn check_object_size(a: u8) {}\n\
                fn write() { check_object_size(&a)?; self.check_object_count(p, q, 0)?; }\n\
                // admit_creation(path) in a comment\n\
                fn say() { let s = \"guard_creation(\"; }\n\
                #[cfg(test)]\nmod tests {\n    fn t() { storage_over_cap(a) }\n}\n\
                const NO_SUBJECT_REFUSAL: &str = \"x\";\nfn r() { Forbidden(NO_SUBJECT_REFUSAL.into()) }\n";
    let want = BTreeMap::from([("NO_SUBJECT_REFUSAL", 1), ("check_object_count", 1), ("check_object_size", 1)]);
    assert_eq!(found(text), want);
}

#[test]
fn creation_rules_sites_batch_01() {
    batch!(
        every_check_outside_the_list_is_pinned,
        every_rule_of_the_list_is_pinned,
        the_scanner_sees_calls_and_skips_definitions_comments_and_tests,
    );
}
