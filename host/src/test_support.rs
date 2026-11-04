//! Shared test-only helpers (restact#1030).
//!
//! The lib test binary runs every `#[cfg(test)]` test in one process, in parallel, and several
//! tests spawn the `restactd` binary as a child. A child inherits the parent's environment at
//! spawn time, so a spawned host must never see configuration it was not given explicitly.

use std::process::Command;
use std::sync::OnceLock;

/// `RESTACT_*` variables a spawned host legitimately receives from the test environment (CI
/// legs set them): the PostgreSQL backend, the runner / example artifact paths and the
/// "require the artifact" switches. Everything else under `RESTACT_*` and `OTEL_*` is removed.
const FORWARD: &[&str] = &[
    "RESTACT_DATABASE_URL",
    "RESTACT_TEST_REQUIRE_PG",
    "RESTACT_JS_RUNNER_WASM",
    "RESTACT_PY_RUNNER_WASM",
    "RESTACT_DEMO_WASM",
    "RESTACT_RENDER_WASM",
    "RESTACT_RENDER_PDF_WASM",
    "RESTACT_REQUIRE_JS",
    "RESTACT_REQUIRE_PY",
    "RESTACT_REQUIRE_DEMO",
    "RESTACT_REQUIRE_SDK",
    "RESTACT_BUILD_COMMIT",
];

/// Proxy variables a spawned host's HTTP client would honour.
const PROXY: &[&str] = &["HTTP_PROXY", "http_proxy", "ALL_PROXY", "all_proxy", "HTTPS_PROXY", "https_proxy"];

/// The inherited keys to strip: every `RESTACT_*` / `OTEL_*` / proxy variable in the parent's
/// environment that is not forwarded. Only keys already present can be inherited, so removing
/// exactly those is a complete scrub.
fn scrubbed_keys() -> Vec<String> {
    std::env::vars_os()
        .filter_map(|(k, _)| k.into_string().ok())
        .filter(|k| {
            ((k.starts_with("RESTACT_") || k.starts_with("OTEL_")) && !FORWARD.contains(&k.as_str()))
                || PROXY.contains(&k.as_str())
        })
        .collect()
}

/// `RESTACT_PG_ALLOW_PLAINTEXT` is flipped by the `pg` tests (under their own lock), so a
/// spawned host never reads the live value: it gets the value the test process started with
/// (PostgreSQL CI legs set it), and only when a database URL is forwarded.
fn pg_plaintext_at_start() -> &'static Option<String> {
    static V: OnceLock<Option<String>> = OnceLock::new();
    V.get_or_init(|| std::env::var("RESTACT_PG_ALLOW_PLAINTEXT").ok())
}

/// Remove every inherited `RESTACT_*`, `OTEL_*` and proxy variable that is not in [`FORWARD`]
/// from `cmd`. Call it BEFORE setting the variables the test means the child to see.
pub(crate) fn scrub_inherited_env(cmd: &mut Command) {
    for k in scrubbed_keys() {
        cmd.env_remove(k);
    }
    // Never inherit the live (test-mutated) value.
    cmd.env_remove("RESTACT_PG_ALLOW_PLAINTEXT");
    if std::env::var_os("RESTACT_DATABASE_URL").is_some() {
        if let Some(v) = pg_plaintext_at_start() {
            cmd.env("RESTACT_PG_ALLOW_PLAINTEXT", v);
        }
    }
}

/// A `Command` for the built `restactd` binary with a scrubbed inherited environment.
pub(crate) fn host_command(bin: impl AsRef<std::ffi::OsStr>) -> Command {
    let mut cmd = Command::new(bin);
    scrub_inherited_env(&mut cmd);
    cmd
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env_of(cmd: &Command, key: &str) -> Option<Option<String>> {
        cmd.get_envs().find(|(k, _)| *k == key).map(|(_, v)| v.map(|v| v.to_string_lossy().into_owned()))
    }

    #[test]
    fn scrub_removes_unforwarded_restact_otel_and_proxy_but_keeps_forwarded() {
        // The pure key selection, over the real environment plus names no other test touches.
        let keys = scrubbed_keys();
        assert!(!keys.iter().any(|k| FORWARD.contains(&k.as_str())), "forwarded keys are never scrubbed");
        assert!(keys.iter().all(|k| k.starts_with("RESTACT_") || k.starts_with("OTEL_") || PROXY.contains(&k.as_str())));
    }

    #[test]
    fn host_command_marks_secrets_vars_removed_when_present() {
        // Uses a unique name so it cannot collide with any other test's variable; the
        // set/remove is by this test only and nothing else reads `RESTACT_T1030_PROBE`.
        std::env::set_var("RESTACT_T1030_PROBE", "x");
        let cmd = host_command("true");
        std::env::remove_var("RESTACT_T1030_PROBE");
        assert_eq!(env_of(&cmd, "RESTACT_T1030_PROBE"), Some(None), "an inherited RESTACT_* var is env_remove'd");
    }
}
