//! Layout guard: every `.rs` file under `src/` and under `tests/` is reached by a `mod` declaration.
//! rustc never reports an undeclared file, so a test module nobody lists here would stop running silently.

use std::path::PathBuf;

#[path = "../../../host/tests/support/mod_tree.rs"]
mod mod_tree;

#[test]
fn every_src_file_is_declared_by_a_mod() {
    let src = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("src");
    let problems = mod_tree::orphans(&src, &[]);
    assert!(problems.is_empty(), "declare each file in its parent module, or delete it:\n{}", problems.join("\n"));
}

#[test]
fn every_test_file_is_declared_by_a_mod() {
    let tests = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests");
    let problems = mod_tree::orphans(&tests, &mod_tree::integration_roots(&tests));
    assert!(
        problems.is_empty(),
        "declare each file in its test crate's main.rs, or delete it:\n{}",
        problems.join("\n")
    );
}
