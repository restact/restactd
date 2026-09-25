//! ADR-0100 C.7a pin 9 — the `otel` feature's supply chain (D12 "Mechanism
//! — TLS", D1's 2026-09-22 log-bridge amendment, plan F2).
//!
//! Why a Rust test that shells out to `cargo tree`, not a `scripts/` check:
//! it runs in the SAME gate line as every other C.7a pin
//! (`cargo test -p restact-host --features otel`), so the two mutations it
//! exists for — restore `tracing-opentelemetry`'s default features, or add
//! `reqwest/rustls` — go RED where the implementer is already looking, with
//! no extra Makefile wiring to forget. `cargo tree` reads the lockfile and
//! the local registry only (`--offline --locked`), builds nothing, and takes
//! no build lock (the in-crate `process_exec` tests already run `cargo`
//! from inside `cargo test`). The `cargo deny` half of pin 9 is NOT here — it
//! needs the advisory DB over the network — it is a `make deny` line
//! (`cargo deny --all-features check`).
//!
//! What it asserts, over `cargo tree -e normal` (dev-dependencies excluded —
//! this crate no longer carries an `opentelemetry_sdk` `testing` dev-dep at
//! all, an unused leftover removed 2026-09-25 in the same review that added
//! this pin's neighbors; `-e normal` stays as the hygiene guard against one
//! reappearing unnoticed):
//! 1. the default tree has NO `opentelemetry*` / `tracing-opentelemetry`;
//! 2. the `--features otel` tree has the feature's crates (the positive
//!    control — else 3–4 would pass on a tree the feature never reached);
//! 3. nothing under an OTel crate's subtree is a TLS stack (`native-tls`,
//!    `openssl-sys`, `openssl`, `rustls`, `hyper-tls`, `hyper-rustls`,
//!    `tokio-rustls`, `tokio-native-tls`, `rustls-platform-verifier`) — note
//!    `rustls` IS in the default tree (ureq's, for OIDC/JWKS), which is why
//!    this is a subtree check and a set-difference check, never a bare
//!    "absent from the tree";
//! 4. the feature ADDS none of those crates to the tree at all;
//! 5. `tracing-log` appears nowhere in the `otel` tree.
#![cfg(feature = "otel")]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::collections::BTreeSet;
use std::process::Command;

const TLS_CRATES: &[&str] = &[
    "native-tls",
    "openssl-sys",
    "openssl",
    "rustls",
    "hyper-tls",
    "hyper-rustls",
    "tokio-rustls",
    "tokio-native-tls",
    "rustls-platform-verifier",
];

fn is_otel_root(name: &str) -> bool {
    name.starts_with("opentelemetry") || name == "tracing-opentelemetry"
}

/// `(depth, crate name)` per line of `cargo tree --prefix depth`.
fn tree(features: Option<&str>) -> Vec<(usize, String)> {
    let repo = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("workspace root")
        .to_path_buf();
    let mut cmd = Command::new(env!("CARGO"));
    cmd.current_dir(&repo).args([
        "tree",
        "-p",
        "restact-host",
        "-e",
        "normal",
        "--prefix",
        "depth",
        "--format",
        "{p}",
        "--offline",
        "--locked",
    ]);
    if let Some(f) = features {
        cmd.args(["--features", f]);
    }
    let out = cmd.output().expect("run cargo tree");
    assert!(
        out.status.success(),
        "cargo tree ({features:?}) failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|l| {
            let digits: String = l.chars().take_while(char::is_ascii_digit).collect();
            let depth: usize = digits.parse().ok()?;
            let name = l[digits.len()..].split_whitespace().next()?.to_string();
            Some((depth, name))
        })
        .collect()
}

fn names(t: &[(usize, String)]) -> BTreeSet<String> {
    t.iter().map(|(_, n)| n.clone()).collect()
}

/// `(ancestor path, crate)` for every node whose depth-1 ancestor is an OTel
/// crate and whose name is in `bad`.
fn bad_in_otel_subtrees(t: &[(usize, String)], bad: &[&str]) -> Vec<String> {
    let mut stack: Vec<String> = Vec::new();
    let mut hits = Vec::new();
    for (depth, name) in t {
        stack.truncate(*depth);
        stack.push(name.clone());
        let in_otel = stack.get(1).is_some_and(|root| is_otel_root(root));
        if in_otel && *depth > 1 && bad.contains(&name.as_str()) {
            hits.push(stack.join(" -> "));
        }
    }
    hits
}

#[test]
fn c7a_pin9_default_tree_has_no_opentelemetry() {
    let default = names(&tree(None));
    let otel: Vec<_> = default.iter().filter(|n| is_otel_root(n)).collect();
    assert!(
        otel.is_empty(),
        "pin 9: a default build (no `otel` feature) must compile no OpenTelemetry crate; found {otel:?}"
    );
}

#[test]
fn c7a_pin9_otel_tree_adds_no_tls_and_no_tracing_log() {
    let otel_tree = tree(Some("otel"));
    let otel_names = names(&otel_tree);
    let default_names = names(&tree(None));

    // Positive control: the feature really reaches the tree.
    for want in ["opentelemetry", "opentelemetry_sdk", "opentelemetry-otlp", "tracing-opentelemetry"] {
        assert!(
            otel_names.contains(want),
            "pin 9 control: `--features otel` must bring {want} into the tree (else the absence \
             checks below are vacuous); tree names: {otel_names:?}"
        );
    }

    let mut failures = Vec::new();
    for path in bad_in_otel_subtrees(&otel_tree, TLS_CRATES) {
        failures.push(format!("TLS crate under an OTel crate (D12: no TLS in phase 1): {path}"));
    }
    for c in TLS_CRATES {
        if otel_names.contains(*c) && !default_names.contains(*c) {
            failures.push(format!("`--features otel` ADDS {c} to the tree (D12: no TLS in phase 1)"));
        }
    }
    if otel_names.contains("tracing-log") {
        let paths: Vec<String> = {
            let mut stack: Vec<String> = Vec::new();
            let mut v = Vec::new();
            for (d, n) in &otel_tree {
                stack.truncate(*d);
                stack.push(n.clone());
                if n == "tracing-log" {
                    v.push(stack.join(" -> "));
                }
            }
            v
        };
        failures.push(format!(
            "tracing-log is in the `otel` tree — the log bridge the D1 2026-09-22 amendment \
             removed is back (F2: tracing-opentelemetry needs default-features = false): {paths:?}"
        ));
    }
    assert!(failures.is_empty(), "pin 9 failures:\n{}", failures.join("\n"));
}
