//! restact#423 under ADR-0193: the seeded docs are the pages a bundle's manifest names, never "every `.md` file of
//! the directory". A page the manifest does not list is not seeded, so a stray internal note beside the docs never
//! becomes a `docs/<page>` object on a host that seeds the directory.
//!
//! The drift test in `host/tests/docs_allowlist_423.rs` keeps the repository's own manifest, the site viewer and the
//! pages on disk in step with each other.
use crate::auth::Principal;
use crate::tests::http_tests::fresh_state;

fn write(dir: &std::path::Path, name: &str, body: &str) {
    std::fs::write(dir.join(name), body).unwrap();
}

/// A bundle whose manifest lists the `stems` as `docs/<stem>` objects (all optional, like the repository's).
fn docs_bundle(dir: &std::path::Path, stems: &[&str]) {
    let entries: Vec<serde_json::Value> = stems
        .iter()
        .map(|s| serde_json::json!({"object": format!("docs/{s}"), "text": {"document": format!("{s}.md")}, "members": {"title": *s}, "optional": true}))
        .collect();
    write(dir, "restact-seed.json", &serde_json::json!({"restact_seed": 1, "entries": entries}).to_string());
}

fn seeded(st: &crate::AppState, stem: &str) -> bool {
    st.exec.object_get(&format!("docs/{stem}"), &Principal::anonymous()).is_some()
}

fn seed(st: &crate::AppState, dir: &std::path::Path) {
    let plan = crate::seed::plan(&crate::write_rules::WriteRules::from_state(st), &[dir.to_path_buf()])
        .expect("the bundle plans");
    crate::seed::apply(st, &plan).expect("the bundle applies");
}

#[test]
fn a_docs_directory_seeds_only_the_pages_its_manifest_lists() {
    let d = tempfile::tempdir().unwrap();
    write(d.path(), "architecture.md", "# Architecture\n\nlisted\n");
    write(d.path(), "deferred-issue-map.md", "# Deferred issue map\n\ninternal\n");
    write(d.path(), "getting-started.md", "# Getting started\n\na redirect stub\n");
    write(d.path(), "internal-notes.md", "# Internal notes\n\nmade up\n");
    docs_bundle(d.path(), &["architecture"]);

    let st = fresh_state();
    seed(&st, d.path());
    assert!(seeded(&st, "architecture"), "control: the listed page is a seeded object");
    for stray in ["deferred-issue-map", "getting-started", "internal-notes"] {
        assert!(!seeded(&st, stray), "docs/{stray} is not in the manifest and must not be seeded");
    }
}

#[test]
fn a_listed_page_that_is_absent_is_skipped_and_the_others_still_seed() {
    let d = tempfile::tempdir().unwrap();
    let all = ["README", "architecture", "cli", "http-api"];
    for stem in all.iter().filter(|s| **s != "cli") {
        write(d.path(), &format!("{stem}.md"), &format!("# {stem}\n"));
    }
    write(d.path(), "formal-verification.md", "# Formal verification\n");
    docs_bundle(d.path(), &all);

    let st = fresh_state();
    seed(&st, d.path());
    for stem in ["README", "architecture", "http-api"] {
        assert!(seeded(&st, stem), "docs/{stem} exists and is listed, so it is seeded");
    }
    assert!(!seeded(&st, "cli"), "an optional page whose file is absent is skipped");
    assert!(!seeded(&st, "formal-verification"), "a stray beside the pages is ignored");
}

#[test]
fn a_listed_name_that_is_not_a_regular_file_is_not_seeded() {
    let d = tempfile::tempdir().unwrap();
    // `architecture.md` is a directory, so its text cannot be read; the manifest's optional flag only covers an absent file.
    std::fs::create_dir(d.path().join("architecture.md")).unwrap();
    write(d.path(), "internal-notes.md", "# stray\n");
    docs_bundle(d.path(), &["architecture"]);

    let st = fresh_state();
    let plan = crate::seed::plan(&crate::write_rules::WriteRules::from_state(&st), &[d.path().to_path_buf()]);
    if let Ok(plan) = plan {
        let _ = crate::seed::apply(&st, &plan);
    }
    assert!(!seeded(&st, "architecture"), "a directory is not a page");
    assert!(!seeded(&st, "internal-notes"), "a stray is not a page");
}

#[test]
fn a_manifest_page_reaches_the_store_with_its_literal_title() {
    let d = tempfile::tempdir().unwrap();
    write(d.path(), "architecture.md", "# Architecture\n\nlisted\n");
    docs_bundle(d.path(), &["architecture"]);
    let st = fresh_state();
    seed(&st, d.path());
    let attrs = st.exec.object_get("docs/architecture", &Principal::anonymous()).expect("the page is seeded");
    assert_eq!(attrs.get("title").and_then(|v| v.as_str()), Some("architecture"), "{attrs:?}");
    assert!(attrs.get("document").and_then(|v| v.as_str()).is_some_and(|s| s.contains("listed")), "{attrs:?}");
}
