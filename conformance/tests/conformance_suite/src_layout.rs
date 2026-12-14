//! Layout guard: every `.rs` file under `src/` is reached by a `mod` declaration.

use std::path::PathBuf;

#[path = "../../../host/tests/support/mod_tree.rs"]
mod mod_tree;

#[test]
fn every_src_file_is_declared_by_a_mod() {
    let src = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("src");
    let problems = mod_tree::orphans(&src, &[]);
    assert!(problems.is_empty(), "declare each file in its parent module, or delete it:\n{}", problems.join("\n"));
}
