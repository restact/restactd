//! ADR-0100 C.7a pin 9 — the `otel` feature's supply chain (D12 "Mechanism
//! — TLS", D1's 2026-09-22 log-bridge amendment, plan F2).
//!
//! Why a Rust test that shells out to `cargo tree`, not a `scripts/` check:
//! it runs in the SAME gate line as every other C.7a pin
//! (`cargo test -p restactd --features otel`), so the two mutations it
//! exists for — restore `tracing-opentelemetry`'s default features, or let the
//! exporter's TLS pull in a second crypto provider (`aws-lc-rs`, the C build)
//! or an OpenSSL — go RED where the implementer is already looking, with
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
//! 3. (amended 2026-09-30, D12 optional TLS) nothing in the `otel` tree is a
//!    FORBIDDEN TLS stack: `native-tls`, `openssl-sys`, `openssl`,
//!    `hyper-tls`, `tokio-native-tls` (deny.toml has NO ban list, so this pin
//!    is the ONLY guard) or `aws-lc-rs` /
//!    `aws-lc-sys` (a C build needing cmake). The exporter's TLS is rustls on
//!    the SAME `ring` provider ureq already links, via reqwest's
//!    `rustls-no-provider` feature -- so the `otel` tree has exactly ONE
//!    `rustls` version and `ring` is in it;
//! 4. the feature ADDS none of the forbidden crates, and no second `rustls`;
//! 5. `tracing-log` appears nowhere in the `otel` tree.

#![cfg(feature = "otel")]
use std::collections::BTreeSet;
use std::process::Command;

/// Crates the exporter's TLS must never pull in (2026-09-30 amendment: the
/// rustls family is now permitted, on ring only).
const TLS_CRATES: &[&str] = &[
    "native-tls",
    "openssl-sys",
    "openssl",
    "hyper-tls",
    "tokio-native-tls",
    "aws-lc-rs",
    "aws-lc-sys",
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
        "restactd",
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

/// Distinct versions of crate `name` in the tree (`cargo tree --format {p}`
/// prints `name vX.Y.Z ...`).
fn versions_of(features: Option<&str>, name: &str) -> BTreeSet<String> {
    let repo = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).parent().expect("workspace root").to_path_buf();
    let mut cmd = Command::new(env!("CARGO"));
    cmd.current_dir(&repo).args([
        "tree", "-p", "restactd", "-e", "normal", "--prefix", "none", "--format", "{p}", "--offline",
        "--locked",
    ]);
    if let Some(f) = features {
        cmd.args(["--features", f]);
    }
    let out = cmd.output().expect("run cargo tree");
    assert!(out.status.success(), "cargo tree failed: {}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|l| {
            let mut it = l.split_whitespace();
            (it.next()? == name).then(|| it.next().unwrap_or_default().to_string())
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

fn c7a_pin9_default_tree_has_no_opentelemetry() {
    let default = names(&tree(None));
    let otel: Vec<_> = default.iter().filter(|n| is_otel_root(n)).collect();
    assert!(
        otel.is_empty(),
        "pin 9: a default build (no `otel` feature) must compile no OpenTelemetry crate; found {otel:?}"
    );
}

fn c7a_pin9_otel_tree_has_rustls_on_ring_only_and_no_tracing_log() {
    let otel_tree = tree(Some("otel"));
    let otel_names = names(&otel_tree);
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
        failures.push(format!("forbidden TLS crate under an OTel crate (D12): {path}"));
    }
    for c in TLS_CRATES {
        if otel_names.contains(*c) {
            failures.push(format!("the `otel` tree contains {c}: rustls on ring only, no OpenSSL, no aws-lc"));
        }
    }
    // Positive controls: TLS really is reachable from the exporter, on ring.
    for want in ["reqwest", "hyper-rustls", "rustls-platform-verifier", "ring"] {
        if !otel_names.contains(want) {
            failures.push(format!("control: the `otel` tree must contain {want} (https:// export, ring provider)"));
        }
    }
    let rustls_versions = versions_of(Some("otel"), "rustls");
    if rustls_versions.len() != 1 {
        failures.push(format!("exactly one `rustls` version expected in the `otel` tree, got {rustls_versions:?}"));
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

#[test]
fn adr0100_c7a_supply_chain_batch_01() {
    batch!(
        c7a_pin9_default_tree_has_no_opentelemetry,
        c7a_pin9_otel_tree_has_rustls_on_ring_only_and_no_tracing_log,
    );
}
