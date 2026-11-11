//! restact#423: the docs bootstrap seeds one explicit list of pages, never "every `.md` file of the
//! docs directory". Whatever `RESTACT_DOCS_DIR` points at, a page that is not on the list is not
//! seeded, so a stray internal note in the directory never becomes a `docs/<page>` object on an example host.
//!
//! The list is spelled out here on purpose: the test pins the behaviour, and the drift test in
//! `host/tests/docs_allowlist_423.rs` keeps the production const, the site viewer and the seed
//! script in step with each other.
use crate::bootstrap::BootPaths;

const ALLOWED: [&str; 8] =
    ["README", "architecture", "authoring-verbs", "building-applications", "cli", "configuration", "development", "http-api"];

fn paths_over(docs: &std::path::Path, render: &std::path::Path) -> BootPaths {
    let mut p = BootPaths::from_env();
    p.examples = true;
    p.docs_dir = Some(docs.to_string_lossy().into_owned());
    p.render_wasm = Some(render.to_string_lossy().into_owned());
    p
}

fn write(dir: &std::path::Path, name: &str, body: &str) {
    std::fs::write(dir.join(name), body).unwrap();
}

#[test]
fn docs_seeds_only_the_allowlisted_pages_of_the_docs_directory() {
    let d = tempfile::tempdir().unwrap();
    let render = d.path().join("render.wasm");
    write(d.path(), "render.wasm", "not a real component; only its readability is checked");
    let docs = d.path().join("docs");
    std::fs::create_dir(&docs).unwrap();
    write(&docs, "architecture.md", "# Architecture\n\nallowlisted\n");
    write(&docs, "deferred-issue-map.md", "# Deferred issue map\n\ninternal\n");
    write(&docs, "getting-started.md", "# Getting started\n\na redirect stub\n");
    write(&docs, "internal-notes.md", "# Internal notes\n\nmade up\n");

    let p = paths_over(&docs, &render);
    let stems: Vec<String> = p.docs().into_iter().map(|d| d.stem).collect();
    assert_eq!(stems, vec!["architecture".to_string()], "only the allowlisted page is seeded; got {stems:?}");

    let seeds = p.seeds();
    assert!(seeds.objects.contains_key("docs/architecture"), "control: the allowlisted page is a seeded object");
    for stray in ["docs/deferred-issue-map", "docs/getting-started", "docs/internal-notes"] {
        assert!(!seeds.objects.contains_key(stray), "{stray} is not on the allowlist and must not be seeded");
    }
}

#[test]
fn docs_seeds_every_allowlisted_page_that_exists_and_skips_the_missing_ones() {
    let d = tempfile::tempdir().unwrap();
    let render = d.path().join("render.wasm");
    write(d.path(), "render.wasm", "x");
    let docs = d.path().join("docs");
    std::fs::create_dir(&docs).unwrap();
    // Every allowlisted page except `cli`, plus two strays.
    for stem in ALLOWED.iter().filter(|s| **s != "cli") {
        write(&docs, &format!("{stem}.md"), &format!("# {stem}\n"));
    }
    write(&docs, "formal-verification.md", "# Formal verification\n");
    write(&docs, "dependency-majors-2026-09.md", "# Dependency majors\n");

    let mut stems: Vec<String> = paths_over(&docs, &render).docs().into_iter().map(|d| d.stem).collect();
    stems.sort();
    let mut want: Vec<String> = ALLOWED.iter().filter(|s| **s != "cli").map(|s| s.to_string()).collect();
    want.sort();
    assert_eq!(stems, want, "the whole list is seeded; a missing page is skipped; strays are ignored");
}

#[test]
fn an_allowlisted_name_that_is_not_a_regular_markdown_file_is_not_seeded() {
    let d = tempfile::tempdir().unwrap();
    let render = d.path().join("render.wasm");
    write(d.path(), "render.wasm", "x");
    let docs = d.path().join("docs");
    std::fs::create_dir(&docs).unwrap();
    // `architecture.md` is a directory (unreadable as text) and `cli.txt` has the wrong extension.
    std::fs::create_dir(docs.join("architecture.md")).unwrap();
    write(&docs, "cli.txt", "# cli\n");
    write(&docs, "internal-notes.md", "# stray\n");
    let stems: Vec<String> = paths_over(&docs, &render).docs().into_iter().map(|d| d.stem).collect();
    assert!(stems.is_empty(), "nothing readable on the list, so nothing is seeded; got {stems:?}");
}
