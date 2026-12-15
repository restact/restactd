//! Supply-chain pins over the resolved dependency graph (restact#273).
//!
//! `unsafe-libyaml` (RUSTSEC-2024-0449, unmaintained) must not be anywhere in the workspace graph:
//! the YAML parser was swapped for a pure-Rust one.
//! Run with `cargo test -p restactd --test static_guards -- supply_chain_static::`.

fn assert_not_in_graph(krate: &str) {
    // `cargo tree -i` exits non-zero with "did not match any packages" when the crate is not in
    // the graph. Whole workspace, so any member that pulls it in is caught. Any other failure is a
    // broken probe, not a pass. Not `--offline` (restact#403); `--locked` keeps it read-only.
    let cargo = std::env::var("CARGO").unwrap_or_else(|_| "cargo".to_string());
    let out = std::process::Command::new(&cargo)
        .args(["tree", "--locked", "-e", "normal,build", "--workspace", "-i", krate])
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .output()
        .expect("run cargo tree");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success(), "the workspace still links {krate}:\n{stdout}");
    assert!(
        stderr.contains("did not match any packages"),
        "cargo tree failed for another reason, so this proves nothing:\n{stderr}"
    );
}

fn unsafe_libyaml_is_not_in_the_resolved_dependency_graph() {
    assert_not_in_graph("unsafe-libyaml");
}

fn serde_yaml_ng_is_not_in_the_resolved_dependency_graph() {
    assert_not_in_graph("serde_yaml_ng");
}

#[test]
fn supply_chain_static_batch_01() {
    batch!(
        unsafe_libyaml_is_not_in_the_resolved_dependency_graph,
        serde_yaml_ng_is_not_in_the_resolved_dependency_graph,
    );
}
