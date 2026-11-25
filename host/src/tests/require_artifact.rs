//! One definition of "a test's built artifact is missing" (restact#366).
//!
//! A test that needs a built wasm artifact calls [`missing`] where it would otherwise skip. With
//! the class's env var set to `1` the call panics, naming the artifact and how to build it; with
//! it unset the call prints a `(skip)` note and returns, so `cargo test` on a checkout without the
//! artifacts still works. A CI job that built the artifacts sets all three variables, so a gate
//! that cannot find its artifact fails the job instead of passing vacuously.
//!
//! * `RESTACT_REQUIRE_JS=1`   the QuickJS runner (`scripts/build-js-runner.sh`)
//! * `RESTACT_REQUIRE_PY=1`   the monty runner (`scripts/build-py-runner.sh`)
//! * `RESTACT_REQUIRE_DEMO=1` the example verbs (`scripts/build-examples.sh`)
//!
//! [`scrub_nested_cargo_env`] lives here too: the tests that spawn a nested `cargo build --bin
//! restactd` call it so cargo's per-package test env cannot dirty ring's build fingerprint
//! (restact#411).
//!
//! Integration tests include this with `#[path = "../src/tests/require_artifact.rs"] mod
//! require_artifact;`; the lib's unit tests reach it as `crate::tests::require_artifact` (declared in
//! `tests.rs` under `#[cfg(test)]`, which also keeps the print-allowlist scanner off it).
#![allow(dead_code)]

#[derive(Clone, Copy, Debug)]
pub enum Artifact {
    Js,
    Py,
    Demo,
}

impl Artifact {
    pub fn env_var(self) -> &'static str {
        match self {
            Artifact::Js => "RESTACT_REQUIRE_JS",
            Artifact::Py => "RESTACT_REQUIRE_PY",
            Artifact::Demo => "RESTACT_REQUIRE_DEMO",
        }
    }

    pub fn build_hint(self) -> &'static str {
        match self {
            Artifact::Js => "run `scripts/build-js-runner.sh`",
            Artifact::Py => "run `scripts/build-py-runner.sh`",
            Artifact::Demo => "run `scripts/build-examples.sh`",
        }
    }

    /// True when the class's `RESTACT_REQUIRE_*` variable is exactly `1`.
    pub fn required(self) -> bool {
        std::env::var(self.env_var()).as_deref() == Ok("1")
    }
}

/// Call where a test finds its artifact missing: panics when the class is required, else notes
/// the skip on stderr. The caller returns afterwards.
pub fn missing(class: Artifact, what: &str) {
    if class.required() {
        panic!("{}=1 but {what} is not built: {}", class.env_var(), class.build_hint());
    }
    eprintln!("  (skip) {what} unavailable");
}

/// True for the variables cargo sets per package for a test or build-script process.
fn is_per_package_var(k: &str) -> bool {
    k.starts_with("CARGO_PKG_")
        || matches!(
            k,
            "CARGO_MANIFEST_DIR"
                | "CARGO_MANIFEST_PATH"
                | "CARGO_CRATE_NAME"
                | "CARGO_BIN_NAME"
                | "CARGO_PRIMARY_PACKAGE"
                | "CARGO_TARGET_TMPDIR"
                | "CARGO_MANIFEST_LINKS"
                | "OUT_DIR"
        )
        || k.starts_with("CARGO_BIN_EXE_")
        // Inert here (cargo sets these only for build scripts, never for a test process); kept so a
        // build script run by hand cannot leak them into a nested build.
        || k.starts_with("CARGO_CFG_")
        || k.starts_with("CARGO_FEATURE_")
}

/// Strip the per-package variables `cargo test` exports to the test process from a NESTED
/// `cargo build` command (restact#411). Cargo reads them while fingerprinting. ring's build
/// script declares `rerun-if-env-changed` for `CARGO_MANIFEST_DIR`, `OUT_DIR` and
/// `CARGO_PKG_NAME` / `CARGO_PKG_VERSION_*`, so a child cargo that inherits any of them flips
/// ring's fingerprint against every plain `cargo build`, rebuilding ring, rustls, ureq and
/// restactd each way. `CARGO`, `CARGO_HOME`, `CARGO_TARGET_DIR`, `CARGO_INCREMENTAL`, the
/// rustflags and the toolchain variables are kept: they legitimately shape the build.
pub fn scrub_nested_cargo_env(cmd: &mut std::process::Command) {
    for (k, _) in std::env::vars_os() {
        if let Some(k) = k.to_str().filter(|k| is_per_package_var(k)) {
            cmd.env_remove(k);
        }
    }
}

#[cfg(test)]
mod scrub_tests {
    use super::is_per_package_var;

    #[test]
    fn nested_cargo_build_drops_per_package_env() {
        for k in [
            "CARGO_PKG_NAME",
            "CARGO_PKG_VERSION_MAJOR",
            "CARGO_MANIFEST_DIR",
            "CARGO_MANIFEST_PATH",
            "OUT_DIR",
        ] {
            assert!(is_per_package_var(k), "{k} must be scrubbed");
        }
        for k in [
            "CARGO",
            "CARGO_HOME",
            "RUSTUP_TOOLCHAIN",
            "CARGO_TARGET_DIR",
            "CARGO_INCREMENTAL",
            "RUSTFLAGS",
        ] {
            assert!(!is_per_package_var(k), "{k} must be kept");
        }
        // Against the real test environment: every per-package variable cargo exported here is
        // removed from the command, and nothing else is touched.
        let mut cmd = std::process::Command::new("cargo");
        super::scrub_nested_cargo_env(&mut cmd);
        let removed: Vec<String> = cmd
            .get_envs()
            .filter(|(_, v)| v.is_none())
            .map(|(k, _)| k.to_string_lossy().into_owned())
            .collect();
        let expected: Vec<String> = std::env::vars_os()
            .filter_map(|(k, _)| k.to_str().map(str::to_owned))
            .filter(|k| is_per_package_var(k))
            .collect();
        assert!(removed.iter().any(|k| k == "CARGO_PKG_NAME"), "lib tests carry CARGO_PKG_NAME");
        assert!(removed.iter().any(|k| k == "CARGO_MANIFEST_DIR"));
        for k in &expected {
            assert!(removed.contains(k), "{k} not removed");
        }
        assert_eq!(removed.len(), expected.len(), "only per-package vars are removed");
    }
}
