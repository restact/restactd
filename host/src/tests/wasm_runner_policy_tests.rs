//! The wasm-runner applies restactd's import allowlist to a component before it compiles anything.
//! The vector `examples/wasm-runner/tests/import-policy.json` records what the runner answers for
//! each import name, and this module holds restactd's own functions to it, so the two cannot drift
//! apart unnoticed:
//!
//! 1. the runner accepting a name restactd refuses fails (the security direction);
//! 2. a host interface restactd defines with no entry in the vector fails, so a new interface
//!    cannot land without someone deciding whether the runner forwards it;
//! 3. restactd accepting a name the runner refuses fails unless the entry carries a `known_gap`.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::path::PathBuf;

use serde_json::Value;

use crate::wasm_exec::{check_imports, undefined_host_interface, HOST_INTERFACES};

struct Entry {
    import: String,
    runner_accepts: bool,
    known_gap: Option<String>,
    /// Set when the name is not a valid extern name, so restactd refuses it at compile time.
    restactd_invalid_component: bool,
}

fn load() -> Vec<Entry> {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../examples/wasm-runner/tests/import-policy.json");
    let text = std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    parse(&text)
}

fn parse(text: &str) -> Vec<Entry> {
    let doc: Value = serde_json::from_str(text).expect("the vector is JSON");
    doc["entries"]
        .as_array()
        .expect("entries is an array")
        .iter()
        .map(|e| Entry {
            import: e["import"].as_str().expect("import is a string").to_string(),
            runner_accepts: match e["runner"].as_str().expect("runner is a string") {
                "accept" => true,
                "disallowed-import" => false,
                other => panic!("unknown runner verdict '{other}'"),
            },
            restactd_invalid_component: e.get("restactd").and_then(Value::as_str) == Some("invalid-component"),
            known_gap: e.get("known_gap").and_then(Value::as_str).map(str::to_string),
        })
        .collect()
}

/// restactd's verdict on one import name: the deploy-time allowlist, then the undefined-interface rule.
fn restactd_accepts(import: &str) -> bool {
    let names = [import.to_string()];
    check_imports(&names).is_ok() && undefined_host_interface(&names).is_none()
}

/// Every way `entries` and restactd's policy disagree, one line each.
fn gaps(entries: &[Entry], host_interfaces: &[&str], accepts: &dyn Fn(&str) -> bool) -> Vec<String> {
    let mut out = Vec::new();
    for e in entries {
        let ours = accepts(&e.import);
        match (e.runner_accepts, ours, &e.known_gap) {
            (true, false, _) => out.push(format!("the runner accepts '{}' and restactd refuses it", e.import)),
            (false, true, None) => out.push(format!(
                "restactd accepts '{}', the runner refuses it, and the entry names no known_gap",
                e.import
            )),
            (_, _, Some(_)) if e.runner_accepts || !ours => out.push(format!(
                "'{}' carries a known_gap but is not a case of restactd accepting what the runner refuses",
                e.import
            )),
            _ => {}
        }
    }
    for name in host_interfaces {
        let prefix = format!("rest-act:plugin/{name}");
        let listed = entries.iter().any(|e| {
            let base = e.import.split('@').next().unwrap_or(&e.import);
            base == prefix
        });
        if !listed {
            out.push(format!("the host interface '{name}' has no entry in the vector"));
        }
    }
    out
}

fn entry(import: &str, runner_accepts: bool, known_gap: Option<&str>) -> Entry {
    Entry {
        import: import.into(),
        runner_accepts,
        known_gap: known_gap.map(str::to_string),
        restactd_invalid_component: false,
    }
}

#[test]
fn restactd_agrees_with_the_runner_policy_vector() {
    let entries = load();
    assert!(entries.len() >= 20, "the vector is too thin to guard anything: {} entries", entries.len());
    let found = gaps(&entries, HOST_INTERFACES, &restactd_accepts);
    assert!(found.is_empty(), "restactd and the wasm-runner disagree:\n{}", found.join("\n"));
}

#[test]
fn the_vector_covers_both_verdicts_and_every_allowed_prefix() {
    let entries = load();
    assert!(entries.iter().any(|e| e.runner_accepts) && entries.iter().any(|e| !e.runner_accepts));
    for prefix in crate::wasm_exec::ALLOWED_IMPORT_PREFIXES {
        assert!(
            entries.iter().any(|e| e.import.starts_with(prefix) && e.runner_accepts),
            "no accepted entry under '{prefix}'"
        );
    }
    // Refusals the runner must give on the names an attacker would try first.
    for name in ["wasi:sockets/", "wasi:http/", "rest-act:plugin/secret", "env"] {
        assert!(
            entries.iter().any(|e| e.import.starts_with(name) && !e.runner_accepts),
            "no refusal entry for '{name}'"
        );
    }
}

// The three rules, each shown to fire on a synthetic vector, so the real test cannot go quiet.

#[test]
fn rule_one_fires_when_the_runner_accepts_what_restactd_refuses() {
    let entries = [entry("wasi:sockets/tcp@0.2.6", true, None)];
    let found = gaps(&entries, &[], &restactd_accepts);
    assert_eq!(found.len(), 1, "{found:?}");
    assert!(found[0].contains("runner accepts"), "{found:?}");
}

#[test]
fn rule_two_fires_when_a_host_interface_has_no_entry() {
    let entries = [entry("rest-act:plugin/host@0.1.0", true, None)];
    let found = gaps(&entries, &["host", "newly-added"], &restactd_accepts);
    assert_eq!(found.len(), 1, "{found:?}");
    assert!(found[0].contains("'newly-added'"), "{found:?}");
}

#[test]
fn rule_three_fires_when_restactd_accepts_what_the_runner_refuses_without_a_reason() {
    let refuse_host = [entry("rest-act:plugin/host@0.1.0", false, None)];
    let found = gaps(&refuse_host, &["host"], &restactd_accepts);
    assert_eq!(found.len(), 1, "{found:?}");
    assert!(found[0].contains("known_gap"), "{found:?}");
    // With a reason it is a recorded difference, not a failure.
    let recorded = [entry("rest-act:plugin/host@0.1.0", false, Some("the runner does not forward it yet"))];
    assert!(gaps(&recorded, &["host"], &restactd_accepts).is_empty());
}

#[test]
fn a_stale_known_gap_fails() {
    let stale = [entry("wasi:sockets/tcp@0.2.6", false, Some("left over"))];
    assert_eq!(gaps(&stale, &[], &restactd_accepts).len(), 1);
}

#[test]
fn restactds_own_functions_give_the_verdicts_the_vector_assumes() {
    for ok in ["rest-act:plugin/host@0.1.0", "rest-act:plugin/llm@0.1.0", "wasi:cli/exit@0.2.6", "wasi:io/poll@0.2.6"] {
        assert!(restactd_accepts(ok), "{ok}");
    }
    for bad in ["wasi:sockets/tcp@0.2.6", "rest-act:plugin/secret@0.1.0", "plain", "rest-act:plugin2/host@0.1.0"] {
        assert!(!restactd_accepts(bad), "{bad}");
    }
}

#[test]
fn parse_reads_the_documented_shape() {
    let e = parse(
        r#"{"entries":[{"import":"a","runner":"accept"},{"import":"b","runner":"disallowed-import","known_gap":"why"}]}"#,
    );
    assert!(e[0].runner_accepts && e[0].known_gap.is_none());
    assert!(!e[1].runner_accepts && e[1].known_gap.as_deref() == Some("why"));
}

/// The runner words a disallowed import as restactd's deploy refusal does; the vector carries the
/// template, `forbidden_interface_detail` is the one place restactd builds it, and every management
/// site must go through it.
#[test]
fn the_vectors_refusal_text_is_the_one_every_management_site_sends() {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../examples/wasm-runner/tests/import-policy.json");
    let doc: Value = serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
    let template = doc["refusal_text"].as_str().expect("refusal_text");
    let (head, _) = template.split_once("{import}").expect("the template names the import");
    let sample = "wasi:sockets/tcp@0.2.6";
    assert_eq!(
        crate::wasm_exec::forbidden_interface_detail(sample),
        template.replace("{import}", sample),
        "restactd's refusal wording differs from the vector's refusal_text"
    );
    let source = include_str!("../management.rs");
    let sites = source.matches("forbidden_interface_detail(").count();
    let refusals = source.matches("DeployError::DisallowedImport(").count();
    assert_eq!(sites, 3, "management.rs has {sites} calls to forbidden_interface_detail, the vector was written against three: check the new site words its refusal through it and that the runner's text still matches, then update this count");
    assert_eq!(refusals, sites, "management.rs maps {refusals} DisallowedImport errors but only {sites} go through forbidden_interface_detail: a site words its refusal by hand");
    assert!(
        !source.contains(head),
        "a management.rs site words the refusal by hand instead of through forbidden_interface_detail"
    );
}

/// restactd's allowlist refuses a marked name too, so the marker never hides an accept; at deploy,
/// compile refuses it first.
#[test]
fn marked_entries_are_refused_by_restactd_as_invalid_names() {
    let marked: Vec<_> = load().into_iter().filter(|e| e.restactd_invalid_component).collect();
    assert!(marked.len() >= 2, "the vector lost its invalid-name entries");
    for e in marked {
        assert!(!e.runner_accepts, "{}: the runner must refuse it", e.import);
        assert!(!restactd_accepts(&e.import), "{}: restactd accepted it", e.import);
    }
}

/// The vector's `host_rule` marker names exactly the imports restactd grants by the `http` declaration rule
/// (`is_http_import`), and the runner accepts every one of them: the rule is the host's, not the runner's.
#[test]
fn the_http_marker_names_exactly_restactds_http_imports() {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../examples/wasm-runner/tests/import-policy.json");
    let doc: Value = serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
    let mut marked = 0;
    for e in doc["entries"].as_array().unwrap() {
        let name = e["import"].as_str().unwrap();
        let marker = e.get("host_rule");
        assert!(
            marker.is_none() || marker.and_then(Value::as_str) == Some("http"),
            "{name}: host_rule must be absent or the string \"http\""
        );
        assert_eq!(
            marker.is_some(),
            crate::wasm_exec::is_http_import(name),
            "{name}: the marker and restactd's HTTP import rule disagree"
        );
        if marker.is_some() {
            marked += 1;
            assert_eq!(
                e["runner"], "accept",
                "{name}: the runner must accept an import a host grants by the http rule"
            );
            assert!(e.get("known_gap").is_none(), "{name}: an http-rule import is no known gap");
        }
    }
    assert!(marked >= 2, "the vector lost its http-rule entries");
}
