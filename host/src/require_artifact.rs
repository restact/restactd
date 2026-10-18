//! One definition of "a test's built artifact is missing" (restact#366).
//!
//! A test that needs a built wasm artifact calls [`missing`] where it would otherwise skip. With
//! the class's env var set to `1` the call panics, naming the artifact and how to build it; with
//! it unset the call prints a `SKIP` note and returns, so `cargo test` on a checkout without the
//! artifacts still works. A CI job that built the artifacts sets all three variables, so a gate
//! that cannot find its artifact fails the job instead of passing vacuously.
//!
//! * `RESTACT_REQUIRE_JS=1`   the QuickJS runner (`scripts/build-js-runner.sh`)
//! * `RESTACT_REQUIRE_PY=1`   the monty runner (`scripts/build-py-runner.sh`)
//! * `RESTACT_REQUIRE_DEMO=1` the example verbs (`scripts/build-examples.sh`)
//!
//! Integration tests include this with `#[path = "../src/require_artifact.rs"] mod
//! require_artifact;`; the lib's unit tests reach it as `crate::require_artifact` (declared in
//! `lib.rs` under `#[cfg(test)]`, which also keeps the print-allowlist scanner off it).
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
            Artifact::Js => "run `scripts/build-js-runner.sh` (or set RESTACT_JS_RUNNER_WASM)",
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
