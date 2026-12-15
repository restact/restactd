//! Layout guard: every `.rs` file under `src/` is reached by a `mod` declaration. rustc never
//! reports an undeclared file, so its tests would silently stop running.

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
fn the_orphan_scan_flags_what_it_should() {
    mod_tree::self_check().expect("fixture io");
}
