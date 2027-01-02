//! ADR-0173 D10: no refusal or error detail built in the execution engine names a principal.
//!
//! The engine's details reach a guest through `invocation-error`, so one that interpolates a subject tells a
//! verb holding only `compose`, or `object` under a caller who may not write, who its caller is. The check has
//! three rules, all over the non-test source of `host/src/wasm_exec.rs` and `host/src/wasm_exec/**`:
//!
//! 1. no `'{…}' may not` literal (a refusal that opens with a quoted interpolation). `function '{}' may not`
//!    names a verb, not a principal, and is exempt.
//! 2. no `.subject` or `$owner` inside a `format!` (on the line, or within the three lines above it with no
//!    `;` between, which covers a multi-line argument list), which is how a subject or owner reaches a detail string.
//! 3. no `.label()` call outside [`ALLOW`], the engine's non-detail uses of a principal's name (`$owner`
//!    stamps, ownership comparisons, quota keys, audit and log lines). A new use must be added here with its
//!    reason, which is the review that it does not reach a message.
//!
//! Entries match by file plus a stable snippet (never a line number); `prev` additionally pins the line above
//! when one snippet is shared between a detail use and a non-detail use. Each entry states how many lines it covers, and a different count fails.
//!
//! shortcut: a column-0 `#[cfg(test)]` skips the item after it (a `;` declaration, else through the next
//! column-0 `}`), `*_tests*` files and comment lines are skipped, instead of parsing; use a real parser if a
//! test item ever sits indented.

use std::path::{Path, PathBuf};

/// (file suffix under host/src, line-above snippet or "", snippet on the line, exact match count, reason).
const ALLOW: &[(&str, &str, &str, usize, &str)] = &[
    ("wasm_exec.rs", "", "created.then(|| principal.label())", 1, "$owner stamp on create"),
    ("wasm_exec.rs", "", ".or_insert_with(|| principal.label().to_string().into())", 2, "$owner stamp on create"),
    ("wasm_exec.rs", "", "insert(\"$owner\".to_string(), self.principal.label().into())", 2, "$owner stamp on create"),
    ("wasm_exec.rs", "", "pending_create.then(|| self.principal.label())", 1, "read gate owner input"),
    ("wasm_exec.rs", "", "pending.then(|| self.principal.label())", 1, "read gate owner input for a held object"),
    ("wasm_exec.rs", "", "principal.label() == \"anonymous\"", 2, "comparison"),
    ("wasm_exec/anchor_delete.rs", "", "principal.label() != \"anonymous\"", 1, "comparison"),
    ("wasm_exec.rs", "", "entry.map_or_else(|| CostAccount::principal(principal.label())", 1, "quota/cost account key"),
    ("wasm_exec.rs", "", "CostAccount::principal(invoker.label())", 1, "quota/cost account key"),
    ("wasm_exec.rs", "", "filter(|(owner, _)| owner == principal.label())", 1, "ownership comparison"),
    (
        "wasm_exec.rs",
        "",
        "above.push((principal.label().to_string(), paths))",
        1,
        "the owner a pending creation counts for",
    ),
    (
        "wasm_exec.rs",
        "",
        "let who = crate::egress::escape_field(principal.label());",
        2,
        "operator warn line (tracing) only, never returned",
    ),
    (
        "wasm_exec/anchor_delete.rs",
        "",
        "let who = crate::egress::escape_field(principal.label());",
        2,
        "operator warn lines (tracing) only, never returned: a stored descendant and a same-frame create",
    ),
    (
        "wasm_exec/governor_hold.rs",
        "",
        "let who = crate::egress::escape_field(principal.label());",
        1,
        "operator warn line (tracing) only, never returned",
    ),
    (
        "wasm_exec/ancestry.rs",
        "",
        "let who = principal.label();",
        1,
        "operator log line only (tracing), never returned",
    ),
    ("wasm_exec.rs", "", "!lets_ask(callee, caller.label())", 1, "comparison with an invokerVia list, never returned"),
    ("wasm_exec.rs", "", "let originator_owns = invoker.label() == calling.owner;", 1, "ownership comparison"),
    ("wasm_exec/ancestry.rs", "", "owner_object_count(principal.label())", 1, "quota lookup key"),
    (
        "wasm_exec/creation.rs",
        "",
        "let stamp = row.stamps_owner.then(|| c.principal.label());",
        1,
        "$owner stamp counted in a creation's size; the refusal gives totals, never the name",
    ),
    (
        "wasm_exec/data/inherit_pass.rs",
        "",
        "let creator = buffered.is_some_and(|b| b.pending_create).then(|| principal.label());",
        1,
        "ownership comparison: the owner of an ancestor this call creates, never returned",
    ),
    ("wasm_exec/lifecycle.rs", "", "self.store.label()", 1, "the store's label in a boot log line, not a principal"),
    (
        "wasm_exec/data.rs",
        "",
        "let who = crate::egress::escape_field(principal.label());",
        1,
        "operator warn line (tracing) only, never returned: an object delete refused over an elevated verb",
    ),
    (
        "wasm_exec/data.rs",
        "",
        "None if current.is_empty() => Some(principal.label().to_string())",
        1,
        "$owner stamp on create",
    ),
    ("wasm_exec/data.rs", "", "let caller = principal.label().to_string();", 1, "owner stamp, never a message"),
    (
        "wasm_exec/data.rs",
        "(bool, Option<crate::store::Attrs>), InvokeError> {",
        "let caller = principal.label();",
        1,
        "$owner stamp only in this body (the restamp path)",
    ),
    (
        "wasm_exec/data.rs",
        "",
        "let caller = principal.label();",
        1,
        "ownership comparison and ACL owner input; its refusal text is fixed",
    ),
    (
        "wasm_exec/data/secret_records.rs",
        "",
        "record.insert(\"$owner\".into(), Value::from(principal.label()));",
        1,
        "$owner stamp on create",
    ),
    ("wasm_exec/data.rs", "", "row.attrs.str_of(\"$owner\") == Some(principal.label())", 3, "ownership comparison"),
    (
        "wasm_exec/data.rs",
        "",
        "let creator = pending_create.then(|| principal.label());",
        1,
        "ACL owner resolution input",
    ),
    (
        "wasm_exec/data.rs",
        "",
        "let creator = buf.is_some_and(|b| b.pending_create).then(|| principal.label());",
        1,
        "ACL owner resolution input",
    ),
    (
        "wasm_exec/data.rs",
        "",
        "as_created(instance_attrs, pending_create.then(|| principal.label()))",
        1,
        "read gate owner input for an object this frame creates",
    ),
    (
        "wasm_exec/data.rs",
        "",
        "acl_owner_of(instance_attrs, pending_create.then(|| principal.label()))",
        1,
        "ACL owner resolution input",
    ),
    (
        "wasm_exec/data.rs",
        "",
        "(pending_create || instance_attrs.is_empty()).then(|| principal.label())",
        1,
        "ACL owner resolution input",
    ),
    (
        "wasm_exec/data.rs",
        "",
        "(true, true) => who.principal.label(),",
        1,
        "publish list owner input for an object this frame creates; the refusal text is fixed",
    ),
];

fn src_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("src")
}

fn files(dir: &Path, out: &mut Vec<PathBuf>) {
    for e in std::fs::read_dir(dir).unwrap_or_else(|e| panic!("read_dir {}: {e}", dir.display())) {
        let p = e.expect("dir entry").path();
        let name = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
        if p.is_dir() {
            if !name.ends_with("_tests") {
                files(&p, out);
            }
        } else if name.ends_with(".rs") && !name.contains("_tests") {
            out.push(p);
        }
    }
}

#[test]
fn engine_details_name_no_principal() {
    let root = src_root();
    let mut all = vec![root.join("wasm_exec.rs")];
    files(&root.join("wasm_exec"), &mut all);
    all.sort();

    let mut literals: Vec<String> = Vec::new();
    let mut labels: Vec<String> = Vec::new();
    let mut formats: Vec<String> = Vec::new();
    let mut used = vec![0usize; ALLOW.len()];

    for p in &all {
        let rel = p.strip_prefix(&root).expect("under src").to_string_lossy().replace('\\', "/");
        let text = std::fs::read_to_string(p).unwrap_or_else(|e| panic!("read {rel}: {e}"));
        let mut prev = "";
        let mut recent: [&str; 3] = [""; 3];
        let mut skip_to_close = false;
        let mut after_attr = false;
        for (i, line) in text.lines().enumerate() {
            if skip_to_close {
                skip_to_close = line != "}";
                continue;
            }
            if after_attr {
                after_attr = false;
                skip_to_close = !line.trim_end().ends_with(';') && !line.trim_end().ends_with("}");
                continue;
            }
            if line == "#[cfg(test)]" {
                after_attr = true;
                continue;
            }
            let t = line.trim();
            if t.is_empty() || t.starts_with("//") {
                continue;
            }
            let at = format!("{rel}:{}", i + 1);
            if let (Some(a), Some(b)) = (line.find("'{"), line.find("}' may not")) {
                if a < b && !line[..a].ends_with("function ") {
                    literals.push(format!("{at}: {t}"));
                }
            }
            if (line.contains(".subject") || line.contains("$owner"))
                && (line.contains("format!(") || recent.iter().any(|r| r.contains("format!(")))
            {
                formats.push(format!("{at}: {t}"));
            }
            if line.contains(".label()") {
                let hit = ALLOW.iter().position(|(f, pv, s, _, _)| {
                    rel.ends_with(f) && line.contains(s) && (pv.is_empty() || prev.contains(pv))
                });
                match hit {
                    Some(k) => used[k] += 1,
                    None => labels.push(format!("{at}: {t}")),
                }
            }
            prev = line;
            // A `;` ends the statement a `format!` could still be reading.
            recent = if t.ends_with(';') { [""; 3] } else { [recent[1], recent[2], line] };
        }
    }

    let stale: Vec<String> = ALLOW
        .iter()
        .zip(&used)
        .filter(|(e, n)| e.3 != **n)
        .map(|(e, n)| format!("{} :: {} (expected {}, matched {n})", e.0, e.2, e.3))
        .collect();
    let mut msg = String::new();
    if !literals.is_empty() {
        msg += &format!("\n{} refusal literal(s) open with a quoted interpolation ('{{..}}' may not), which names the principal:\n  {}\n", literals.len(), literals.join("\n  "));
    }
    if !formats.is_empty() {
        msg += &format!(
            "\n{} format! site(s) interpolate .subject or $owner:\n  {}\n",
            formats.len(),
            formats.join("\n  ")
        );
    }
    if !labels.is_empty() {
        msg += &format!(
            "\n{} .label() call(s) outside the allow-list (add one only if the value never reaches a message):\n  {}\n",
            labels.len(),
            labels.join("\n  ")
        );
    }
    if !stale.is_empty() {
        msg += &format!(
            "\nallow-list entries whose match count differs (a new site may hide behind a shared snippet):\n  {}\n",
            stale.join("\n  ")
        );
    }
    assert!(msg.is_empty(), "ADR-0173 D10: engine details must not name a principal ({} literal sites, {} format sites, {} label sites):{msg}", literals.len(), formats.len(), labels.len());
}
