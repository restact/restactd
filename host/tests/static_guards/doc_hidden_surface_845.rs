//! #845: the binary-support items that must be `pub` for `main.rs` and the worker are hidden
//! from the documented embedding surface. A source-text pin (rustdoc JSON needs nightly):
//! every top-level `pub` item of `src/cli.rs`, and `telemetry::{enter_worker_root,
//! WorkerRootGuard}`, carries `#[doc(hidden)]` in its attribute block.

use std::path::Path;

fn read(rel: &str) -> Vec<String> {
    let p = Path::new(env!("CARGO_MANIFEST_DIR")).join(rel);
    std::fs::read_to_string(&p).unwrap().lines().map(str::to_owned).collect()
}

/// True when the contiguous doc/attribute/comment block directly above line `i` has `#[doc(hidden)]`.
fn hidden_above(lines: &[String], i: usize) -> bool {
    let mut j = i;
    while j > 0 {
        let l = lines[j - 1].trim_start();
        if l.starts_with("#[doc(hidden)]") {
            return true;
        }
        if l.starts_with("///") || l.starts_with("#[") || l.starts_with("//") {
            j -= 1;
        } else {
            return false;
        }
    }
    false
}

fn missing(lines: &[String], is_target: impl Fn(&str) -> bool) -> Vec<String> {
    let mut found = 0;
    let mut bad = Vec::new();
    for (i, l) in lines.iter().enumerate() {
        if is_target(l) {
            found += 1;
            if !hidden_above(lines, i) {
                bad.push(format!("line {}: {}", i + 1, l.trim()));
            }
        }
    }
    assert!(found > 0, "pin found no target items: the source moved, update this test");
    bad
}

fn cli_pub_items_are_doc_hidden() {
    let lines = read("src/cli.rs");
    let bad = missing(&lines, |l| l.starts_with("pub ") && !l.starts_with("pub(crate)"));
    assert!(bad.is_empty(), "cli.rs pub items lack #[doc(hidden)]: {bad:?}");
}

fn worker_root_telemetry_items_are_doc_hidden() {
    let lines = read("src/telemetry.rs");
    let bad = missing(&lines, |l| l.starts_with("pub struct WorkerRootGuard") || l.starts_with("pub fn enter_worker_root"));
    assert!(bad.is_empty(), "telemetry items lack #[doc(hidden)]: {bad:?}");
}

#[test]
fn doc_hidden_surface_845_batch_01() {
    batch!(
        cli_pub_items_are_doc_hidden,
        worker_root_telemetry_items_are_doc_hidden,
    );
}
