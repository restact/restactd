//! Release task T3 (restact#485 PR-1): the runner hashes baked into a release build.
//!
//! `RESTACT_BUILD_JS_RUNNER_SHA` and `RESTACT_BUILD_PY_RUNNER_SHA` are build-time variables read by
//! `host/build.rs` (release.md 5.2 and 16.4, cli.md 1.6). Each is 64 lowercase hex digits; empty
//! means unset; they appear together or not at all; anything else fails the build with a message
//! naming the variable. A stamped build's `--version` line gains `js-runner=<hex> py-runner=<hex>`
//! after `features=`; an unstamped build prints exactly what it printed before.
//!
//! Black-box on the build script itself: the script is compiled with `rustc` and run the way cargo
//! runs it (cargo's `TARGET`, `PROFILE`, `CARGO_PKG_VERSION` and `CARGO_MANIFEST_DIR` set), and its
//! `cargo:` output lines and exit status are asserted. This needs no second build of `restactd`.
//! It asserts the `RESTACTD_BUILD_INFO` line (the string `--version` and the boot line print) and
//! the `rerun-if-env-changed` lines, not the names of any other variable the script exports for
//! the accessor: those are T3's choice.
//!
//! Red today: the script ignores both variables, so the stamped cases print six tokens and the
//! bad-value cases exit 0. The unstamped and empty cases are green controls.

use std::path::PathBuf;
use std::process::{Command, Output};
use std::sync::OnceLock;

const JS_VAR: &str = "RESTACT_BUILD_JS_RUNNER_SHA";
const PY_VAR: &str = "RESTACT_BUILD_PY_RUNNER_SHA";
const JS_HASH: &str = "6c1e0f3a9b2d4e5f60718293a4b5c6d7e8f9012345678901234567890abcdef0";
const PY_HASH: &str = "a90b1c2d3e4f5061728394a5b6c7d8e9f0a1b2c3d4e5f60718293a4b5c6d7e8f";

/// The build script compiled once per test process.
fn build_script() -> &'static PathBuf {
    static BIN: OnceLock<PathBuf> = OnceLock::new();
    BIN.get_or_init(|| {
        let host = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        // One copy under target/, renamed into place so a concurrent run never execs a half-written
        // file. The per-process name has no dot: rustc names its intermediate objects after the stem.
        let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR"));
        // Cargo creates it only when it compiles this test; something may have cleared it since.
        std::fs::create_dir_all(&dir).expect("create CARGO_TARGET_TMPDIR");
        let tmp = dir.join(format!("build-script-t3-{}", std::process::id()));
        let out = dir.join("build-script-t3");
        let o = Command::new(std::env::var("RUSTC").unwrap_or_else(|_| "rustc".into()))
            .current_dir(&host)
            .args(["--edition", "2021", "--crate-type", "bin", "--crate-name", "build_script"])
            .arg(host.join("build.rs"))
            .arg("-o")
            .arg(&tmp)
            .output()
            .expect("run rustc on host/build.rs");
        assert!(o.status.success(), "host/build.rs must compile standalone: {}", String::from_utf8_lossy(&o.stderr));
        std::fs::rename(&tmp, &out).expect("move the build script into place");
        out
    })
}

fn run_script(extra: &[(&str, &str)]) -> Output {
    let mut cmd = Command::new(build_script());
    cmd.env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("CARGO_MANIFEST_DIR", env!("CARGO_MANIFEST_DIR"))
        .env("CARGO_PKG_VERSION", "0.1.0")
        .env("TARGET", "x86_64-unknown-linux-gnu")
        .env("PROFILE", "release")
        // A fixed commit, so the script never consults git.
        .env("RESTACT_BUILD_COMMIT", "3f2a9c1d0b7e");
    for (k, v) in extra {
        cmd.env(k, v);
    }
    cmd.output().expect("run the build script")
}

fn stdout(o: &Output) -> String {
    String::from_utf8_lossy(&o.stdout).into_owned()
}

fn stderr(o: &Output) -> String {
    String::from_utf8_lossy(&o.stderr).into_owned()
}

/// The value of the `RESTACTD_BUILD_INFO` env line the script emits.
fn build_info(o: &Output) -> String {
    let out = stdout(o);
    out.lines()
        .find_map(|l| l.strip_prefix("cargo:rustc-env=RESTACTD_BUILD_INFO="))
        .unwrap_or_else(|| panic!("no RESTACTD_BUILD_INFO line; stdout:\n{out}\nstderr:\n{}", stderr(o)))
        .to_string()
}

fn assert_refused_naming(o: &Output, vars: &[&str], what: &str) {
    assert!(!o.status.success(), "{what}: the build must fail; stdout:\n{}", stdout(o));
    let msg = format!("{}{}", stdout(o), stderr(o));
    for v in vars {
        assert!(msg.contains(v), "{what}: the message names {v}: {msg}");
    }
}

// ---- unstamped: nothing changes ------------------------------------------------------------------

fn an_unstamped_build_prints_five_tokens_after_restactd_and_no_pins() {
    let o = run_script(&[]);
    assert!(o.status.success(), "{}", stderr(&o));
    let info = build_info(&o);
    assert_eq!(
        info,
        "dev commit=3f2a9c1d0b7e target=x86_64-unknown-linux-gnu profile=release features=none",
        "version, commit, target, profile, features and nothing else"
    );
    assert!(!info.contains("runner"), "{info}");
}

fn empty_values_mean_unset() {
    let o = run_script(&[(JS_VAR, ""), (PY_VAR, "")]);
    assert!(o.status.success(), "{}", stderr(&o));
    assert!(!build_info(&o).contains("runner"), "{}", build_info(&o));
}

fn the_script_re_runs_when_either_variable_changes() {
    let out = stdout(&run_script(&[]));
    for v in [JS_VAR, PY_VAR] {
        let want = format!("cargo:rerun-if-env-changed={v}");
        assert!(out.lines().any(|l| l == want), "missing {want:?}; stdout:\n{out}");
    }
}

// ---- stamped -------------------------------------------------------------------------------------

fn a_stamped_build_appends_both_runner_hashes_after_features() {
    let o = run_script(&[(JS_VAR, JS_HASH), (PY_VAR, PY_HASH)]);
    assert!(o.status.success(), "{}", stderr(&o));
    assert_eq!(
        build_info(&o),
        format!(
            "dev commit=3f2a9c1d0b7e target=x86_64-unknown-linux-gnu profile=release features=none js-runner={JS_HASH} py-runner={PY_HASH}"
        )
    );
}

fn a_stamped_release_build_keeps_the_version_and_features_tokens() {
    let o = run_script(&[
        (JS_VAR, JS_HASH),
        (PY_VAR, PY_HASH),
        ("RESTACT_RELEASE_VERSION", "0.1.0"),
        ("CARGO_FEATURE_POSTGRES", "1"),
        ("CARGO_FEATURE_OPENBAO", "1"),
    ]);
    assert!(o.status.success(), "{}", stderr(&o));
    assert_eq!(
        build_info(&o),
        format!(
            "0.1.0 commit=3f2a9c1d0b7e target=x86_64-unknown-linux-gnu profile=release features=openbao,postgres js-runner={JS_HASH} py-runner={PY_HASH}"
        )
    );
}

// ---- refusals: one without the other, and bad values ----------------------------------------------

fn one_pin_without_the_other_fails_the_build() {
    let only_js = run_script(&[(JS_VAR, JS_HASH)]);
    assert_refused_naming(&only_js, &[PY_VAR], "only the JS pin");
    let only_py = run_script(&[(PY_VAR, PY_HASH)]);
    assert_refused_naming(&only_py, &[JS_VAR], "only the Python pin");
    // An empty value is unset, so an empty partner does not rescue it.
    let js_and_empty = run_script(&[(JS_VAR, JS_HASH), (PY_VAR, "")]);
    assert_refused_naming(&js_and_empty, &[PY_VAR], "the JS pin with an empty Python pin");
}

fn a_bad_value_fails_the_build_naming_its_variable() {
    let upper = JS_HASH.to_uppercase();
    let bad: Vec<(&str, String)> = vec![
        ("uppercase hex", upper),
        ("63 digits", JS_HASH[..63].to_string()),
        ("65 digits", format!("{JS_HASH}0")),
        ("non-hex", format!("{}g", &JS_HASH[..63])),
        ("leading space", format!(" {JS_HASH}")),
        ("trailing newline", format!("{JS_HASH}\n")),
        ("a sha256: prefix", format!("sha256:{JS_HASH}")),
        ("a word", "latest".to_string()),
    ];
    for (what, value) in &bad {
        let in_js = run_script(&[(JS_VAR, value), (PY_VAR, PY_HASH)]);
        assert_refused_naming(&in_js, &[JS_VAR], &format!("JS pin: {what}"));
        let in_py = run_script(&[(JS_VAR, JS_HASH), (PY_VAR, value)]);
        assert_refused_naming(&in_py, &[PY_VAR], &format!("Python pin: {what}"));
    }
}

fn a_refused_stamp_never_prints_a_build_info_line_with_partial_pins() {
    let o = run_script(&[(JS_VAR, JS_HASH)]);
    assert!(!stdout(&o).contains("js-runner="), "no half-stamped line: {}", stdout(&o));
}

// ---- review r1: one channel, no ambient baked pin ------------------------------------------------

fn an_ambient_baked_pin_without_the_stamp_is_refused_or_cleared() {
    // `RESTACT_BAKED_{JS,PY}_RUNNER_SHA` is the channel the pin rule reads at compile time. If it is
    // set in the build environment while the stamp variables are not, the binary would pin runners
    // that its `--version` line does not show. The script must refuse that build, or override both
    // variables to empty so nothing is baked.
    for var in ["RESTACT_BAKED_JS_RUNNER_SHA", "RESTACT_BAKED_PY_RUNNER_SHA"] {
        let o = run_script(&[(var, JS_HASH)]);
        let out = stdout(&o);
        let refused = !o.status.success() && format!("{out}{}", stderr(&o)).contains(var);
        let cleared = o.status.success()
            && ["RESTACT_BAKED_JS_RUNNER_SHA", "RESTACT_BAKED_PY_RUNNER_SHA"]
                .iter()
                .all(|v| out.lines().any(|l| l == format!("cargo:rustc-env={v}=")));
        assert!(
            refused || cleared,
            "{var} set with no stamp must fail the build naming it, or be cleared for both tiers; \
             status {:?}, stdout:\n{out}\nstderr:\n{}",
            o.status.code(),
            stderr(&o)
        );
    }
}

#[test]
fn build_runner_pins_t3_batch_01() {
    batch!(
        an_unstamped_build_prints_five_tokens_after_restactd_and_no_pins,
        empty_values_mean_unset,
        the_script_re_runs_when_either_variable_changes,
        a_stamped_build_appends_both_runner_hashes_after_features,
        a_stamped_release_build_keeps_the_version_and_features_tokens,
        one_pin_without_the_other_fails_the_build,
    );
}

#[test]
fn build_runner_pins_t3_batch_02() {
    batch!(
        a_bad_value_fails_the_build_naming_its_variable,
        a_refused_stamp_never_prints_a_build_info_line_with_partial_pins,
        an_ambient_baked_pin_without_the_stamp_is_refused_or_cleared,
    );
}
