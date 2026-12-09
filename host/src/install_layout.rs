//! Install layout and script-runner lookup (design release.md section 5, restact#485).
//!
//! The layout is resolved once per process ([`layout`]): an executable whose parent directory has a
//! sibling `share/restactd/` directory is **installed**, and its runner defaults live under that share
//! directory; anything else is a **checkout**, whose defaults are relative to the working directory
//! (today's behaviour). An installed binary never takes a runner, demo, example or docs file from its
//! working directory.
//!
//! The pure functions take a probe closure or plain values so they can be tested without a
//! filesystem; [`detect_layout`] is the one thin wrapper that canonicalizes the executable.

use std::io;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

pub(crate) use crate::runner_pin::{baked_runner_sha, Tier};

/// Where the binary was installed from (5.1).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Layout {
    /// The executable's parent has a sibling `share/restactd/` directory.
    Installed { share: PathBuf },
    /// Today's behaviour: defaults are relative to the working directory. `why` is set when the
    /// executable could not be resolved (the boot summary says why).
    Checkout { cwd: PathBuf, why: Option<String> },
}

impl Tier {
    /// The boot-line prefix.
    pub(crate) fn label(self) -> &'static str {
        match self {
            Tier::Js => "javascript",
            Tier::Py => "python",
        }
    }

    /// The short name the runner warnings use (`JS runner at ...`).
    pub(crate) fn kind(self) -> &'static str {
        match self {
            Tier::Js => "JS",
            Tier::Py => "Python",
        }
    }

    /// The name the tier-off warnings use (`JavaScript tier withdrawn`).
    pub(crate) fn tier_name(self) -> &'static str {
        match self {
            Tier::Js => "JavaScript",
            Tier::Py => "Python",
        }
    }

    pub(crate) fn media(self) -> &'static str {
        match self {
            Tier::Js => "text/javascript",
            Tier::Py => "text/x-python",
        }
    }

    pub(crate) fn wasm_var(self) -> &'static str {
        match self {
            Tier::Js => "RESTACT_JS_RUNNER_WASM",
            Tier::Py => "RESTACT_PY_RUNNER_WASM",
        }
    }

    pub(crate) fn sha_var(self) -> &'static str {
        match self {
            Tier::Js => "RESTACT_JS_RUNNER_SHA",
            Tier::Py => "RESTACT_PY_RUNNER_SHA",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum RunnerChoice {
    Off,
    Explicit(PathBuf),
    Default(PathBuf),
}

/// The runner hash pin in force (5.2).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Pin {
    None,
    /// `RESTACT_{JS,PY}_RUNNER_SHA`.
    Env(String),
    /// The hash baked into a release build.
    Release(&'static str),
}

impl Pin {
    /// Does `actual_hex` satisfy the pin? `None` always does; hex compares case-insensitively.
    pub(crate) fn matches(&self, actual_hex: &str) -> bool {
        match self {
            Pin::None => true,
            Pin::Env(h) => h.trim().eq_ignore_ascii_case(actual_hex),
            Pin::Release(h) => h.eq_ignore_ascii_case(actual_hex),
        }
    }

    /// The hash the pin names, for a mismatch warning.
    pub(crate) fn expected(&self) -> &str {
        match self {
            Pin::None => "",
            Pin::Env(h) => h.trim(),
            Pin::Release(h) => h,
        }
    }

    /// Where the pin came from, for a warning or the boot line.
    pub(crate) fn source(&self, tier: Tier) -> String {
        match self {
            Pin::None => "none".to_string(),
            Pin::Env(_) => tier.sha_var().to_string(),
            Pin::Release(_) => "this release build".to_string(),
        }
    }

    pub(crate) fn is_set(&self) -> bool {
        !matches!(self, Pin::None)
    }
}

/// 5.1 steps 1-3 on an executable path that is already canonical (or the error that prevented
/// it). `is_dir` probes the filesystem; the share directory probed is exactly
/// `<exe parent's parent>/share/restactd` (normalized, no `..`).
pub(crate) fn resolve_layout(exe: io::Result<PathBuf>, cwd: PathBuf, is_dir: impl Fn(&Path) -> bool) -> Layout {
    let exe = match exe {
        Ok(p) => p,
        Err(e) => return Layout::Checkout { cwd, why: Some(format!("cannot resolve the executable: {e}")) },
    };
    let Some(prefix) = exe.parent().and_then(Path::parent) else {
        return Layout::Checkout { cwd, why: Some(format!("{} has no install prefix", exe.display())) };
    };
    let share = prefix.join("share").join("restactd");
    if is_dir(&share) {
        Layout::Installed { share }
    } else {
        Layout::Checkout { cwd, why: None }
    }
}

/// [`resolve_layout`] over a real, possibly symlinked executable path: canonicalizes `exe` (an
/// error, including a failed canonicalize, gives Checkout with a reason) and probes with
/// `Path::is_dir`. [`layout`] calls this once with `std::env::current_exe()`.
pub(crate) fn detect_layout(exe: io::Result<PathBuf>, cwd: PathBuf) -> Layout {
    let canonical = exe.and_then(|p| p.canonicalize());
    resolve_layout(canonical, cwd, |p| p.is_dir())
}

/// The layout of this process, resolved on first use and then fixed: `current_exe` after an
/// in-place upgrade reports the old path with a ` (deleted)` suffix, and `POST /admin/reset`
/// must see the same layout the boot did.
pub(crate) fn layout() -> &'static Layout {
    static LAYOUT: OnceLock<Layout> = OnceLock::new();
    LAYOUT.get_or_init(|| {
        let cwd = std::env::current_dir().unwrap_or_default();
        detect_layout(std::env::current_exe(), cwd)
    })
}

/// 5.1 table. `env_value` is the raw `RESTACT_{JS,PY}_RUNNER_WASM` value (`None` = unset).
pub(crate) fn runner_choice(tier: Tier, env_value: Option<&str>, layout: &Layout) -> RunnerChoice {
    let v = env_value.unwrap_or("");
    if v.trim().is_empty() {
        let file = match tier {
            Tier::Js => "js_runner.wasm",
            Tier::Py => "py_runner.wasm",
        };
        return RunnerChoice::Default(match layout {
            Layout::Installed { share } => share.join("runners").join(file),
            Layout::Checkout { .. } => PathBuf::from(match tier {
                Tier::Js => "examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm",
                Tier::Py => "examples/py-runner/target/wasm32-wasip2/release/py_runner.wasm",
            }),
        });
    }
    if v.trim().eq_ignore_ascii_case("off") {
        return RunnerChoice::Off;
    }
    RunnerChoice::Explicit(PathBuf::from(v))
}

/// 5.2: env (non-empty after trimming) wins over the baked pin, else the baked pin, else none.
pub(crate) fn effective_pin(env_value: Option<&str>, baked: Option<&'static str>) -> Pin {
    match env_value.map(str::trim) {
        Some(v) if !v.is_empty() => Pin::Env(v.to_string()),
        _ => baked.map_or(Pin::None, Pin::Release),
    }
}

/// 5.4: the path a demo/site/docs step uses. Installed mode uses only an explicitly set value;
/// checkout mode falls back to `checkout_default` (today's cwd-relative default).
pub(crate) fn bootstrap_default(layout: &Layout, env_value: Option<&str>, checkout_default: &str) -> Option<PathBuf> {
    match env_value.filter(|v| !v.trim().is_empty()) {
        Some(v) => Some(PathBuf::from(v)),
        None => match layout {
            Layout::Installed { .. } => None,
            Layout::Checkout { .. } => Some(PathBuf::from(checkout_default)),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // ---- case 1: resolve_layout -----------------------------------------------------------

    fn cwd() -> PathBuf {
        PathBuf::from("/work/dir")
    }

    #[test]
    fn case1_share_dir_present_is_installed() {
        let probe = |p: &Path| p == Path::new("/p/share/restactd");
        let l = resolve_layout(Ok(PathBuf::from("/p/bin/restactd")), cwd(), probe);
        assert_eq!(l, Layout::Installed { share: PathBuf::from("/p/share/restactd") });
    }

    #[test]
    fn case1_share_dir_absent_is_checkout() {
        let l = resolve_layout(Ok(PathBuf::from("/p/bin/restactd")), cwd(), |_| false);
        assert!(matches!(&l, Layout::Checkout { cwd: c, .. } if c == &cwd()), "{l:?}");
    }

    #[test]
    fn case1_share_path_that_is_a_file_is_checkout() {
        // The probe is a directory test: a file at share/restactd answers false.
        let is_dir = |p: &Path| p != Path::new("/p/share/restactd");
        let l = resolve_layout(Ok(PathBuf::from("/p/bin/restactd")), cwd(), is_dir);
        assert!(matches!(l, Layout::Checkout { .. }), "{l:?}");
    }

    #[test]
    fn case1_a_share_dir_elsewhere_does_not_count() {
        // Only the exe's own sibling counts, not a share dir under the cwd or the exe's directory.
        let probe = |p: &Path| p == Path::new("/work/dir/share/restactd") || p == Path::new("/p/bin/share/restactd");
        let l = resolve_layout(Ok(PathBuf::from("/p/bin/restactd")), cwd(), probe);
        assert!(matches!(l, Layout::Checkout { .. }), "{l:?}");
    }

    #[test]
    fn case1_current_exe_error_is_checkout_with_a_reason() {
        let err = io::Error::new(io::ErrorKind::NotFound, "no such exe");
        // Even a probe that says yes to everything must not make this Installed.
        let l = resolve_layout(Err(err), cwd(), |_| true);
        match l {
            Layout::Checkout { cwd: c, why } => {
                assert_eq!(c, cwd());
                assert!(why.as_deref().is_some_and(|w| !w.is_empty()), "a reason is recorded: {why:?}");
            }
            other => panic!("expected Checkout, got {other:?}"),
        }
    }

    #[test]
    fn case1_symlinked_exe_resolves_to_the_targets_prefix() {
        // /real/0.1.0/bin/restactd with /real/0.1.0/share/restactd, reached through a symlink in a
        // directory that has no share dir of its own.
        let root = tempfile::tempdir().expect("tempdir");
        let root_path = root.path().canonicalize().expect("canonical root");
        let real = root_path.join("opt/0.1.0");
        std::fs::create_dir_all(real.join("bin")).unwrap();
        std::fs::create_dir_all(real.join("share/restactd")).unwrap();
        std::fs::write(real.join("bin/restactd"), b"x").unwrap();
        let link_dir = root_path.join("usr/local/bin");
        std::fs::create_dir_all(&link_dir).unwrap();
        let link = link_dir.join("restactd");
        std::os::unix::fs::symlink(real.join("bin/restactd"), &link).unwrap();

        let l = detect_layout(Ok(link), root_path.clone());
        assert_eq!(l, Layout::Installed { share: real.join("share/restactd") });
    }

    #[test]
    fn case1_a_symlink_into_a_dir_without_share_is_checkout() {
        let root = tempfile::tempdir().expect("tempdir");
        let root_path = root.path().canonicalize().expect("canonical root");
        std::fs::create_dir_all(root_path.join("bin")).unwrap();
        std::fs::write(root_path.join("bin/restactd"), b"x").unwrap();
        let l = detect_layout(Ok(root_path.join("bin/restactd")), root_path.clone());
        assert!(matches!(l, Layout::Checkout { .. }), "{l:?}");
    }

    #[test]
    fn case1_an_exe_that_cannot_be_canonicalized_is_checkout_with_a_reason() {
        let l = detect_layout(Ok(PathBuf::from("/definitely/not/here/bin/restactd")), cwd());
        match l {
            Layout::Checkout { why, .. } => assert!(why.is_some(), "the failure is explained"),
            other => panic!("expected Checkout, got {other:?}"),
        }
    }

    // ---- case 2: runner_choice ------------------------------------------------------------

    fn installed() -> Layout {
        Layout::Installed { share: PathBuf::from("/opt/restactd/share/restactd") }
    }

    fn checkout() -> Layout {
        Layout::Checkout { cwd: cwd(), why: None }
    }

    #[test]
    fn case2_unset_empty_and_whitespace_mean_default() {
        for tier in [Tier::Js, Tier::Py] {
            for layout in [installed(), checkout()] {
                let unset = runner_choice(tier, None, &layout);
                assert!(matches!(unset, RunnerChoice::Default(_)), "{unset:?}");
                for blank in ["", " ", "\t\n "] {
                    assert_eq!(runner_choice(tier, Some(blank), &layout), unset, "{blank:?} is unset");
                }
            }
        }
    }

    #[test]
    fn case2_off_in_any_case_and_padding_means_off() {
        for tier in [Tier::Js, Tier::Py] {
            for layout in [installed(), checkout()] {
                for v in ["off", "OFF", " off ", "Off", "\toff\n"] {
                    assert_eq!(runner_choice(tier, Some(v), &layout), RunnerChoice::Off, "{v:?}");
                }
            }
        }
    }

    #[test]
    fn case2_any_other_value_is_an_explicit_path_in_either_layout() {
        for tier in [Tier::Js, Tier::Py] {
            for layout in [installed(), checkout()] {
                assert_eq!(
                    runner_choice(tier, Some("/x/custom.wasm"), &layout),
                    RunnerChoice::Explicit(PathBuf::from("/x/custom.wasm"))
                );
                // Not `off`: a path that merely starts with it is a path.
                assert_eq!(
                    runner_choice(tier, Some("offline.wasm"), &layout),
                    RunnerChoice::Explicit(PathBuf::from("offline.wasm"))
                );
            }
        }
    }

    #[test]
    fn case2_installed_defaults_live_under_share_runners() {
        assert_eq!(
            runner_choice(Tier::Js, None, &installed()),
            RunnerChoice::Default(PathBuf::from("/opt/restactd/share/restactd/runners/js_runner.wasm"))
        );
        assert_eq!(
            runner_choice(Tier::Py, None, &installed()),
            RunnerChoice::Default(PathBuf::from("/opt/restactd/share/restactd/runners/py_runner.wasm"))
        );
    }

    #[test]
    fn case2_checkout_defaults_are_todays_cwd_relative_paths() {
        let js = runner_choice(Tier::Js, None, &checkout());
        let py = runner_choice(Tier::Py, None, &checkout());
        match (js, py) {
            (RunnerChoice::Default(js), RunnerChoice::Default(py)) => {
                assert!(js.ends_with("examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm"), "{js:?}");
                assert!(py.ends_with("examples/py-runner/target/wasm32-wasip2/release/py_runner.wasm"), "{py:?}");
                // Never the share directory.
                assert!(!js.to_string_lossy().contains("share/restactd"), "{js:?}");
            }
            other => panic!("expected defaults, got {other:?}"),
        }
    }

    // ---- case 3: effective_pin / Pin::matches ---------------------------------------------

    const BAKED: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

    #[test]
    fn case3_env_wins_over_baked() {
        match effective_pin(Some("abcd"), Some(BAKED)) {
            Pin::Env(v) => assert_eq!(v.trim(), "abcd"),
            other => panic!("expected Env, got {other:?}"),
        }
    }

    #[test]
    fn case3_empty_or_blank_env_falls_through_to_baked() {
        for blank in ["", "  ", "\t"] {
            assert_eq!(effective_pin(Some(blank), Some(BAKED)), Pin::Release(BAKED), "{blank:?}");
        }
        assert_eq!(effective_pin(None, Some(BAKED)), Pin::Release(BAKED));
    }

    #[test]
    fn case3_no_env_and_no_baked_is_none() {
        assert_eq!(effective_pin(None, None), Pin::None);
        assert_eq!(effective_pin(Some(" "), None), Pin::None);
    }

    #[test]
    fn case3_env_pin_without_a_baked_pin_is_env() {
        assert!(matches!(effective_pin(Some("abcd"), None), Pin::Env(_)));
    }

    #[test]
    fn case3_matching_is_case_insensitive_on_hex() {
        assert!(Pin::Env("ABCDEF0123".into()).matches("abcdef0123"));
        assert!(Pin::Env("abcdef0123".into()).matches("ABCDEF0123"));
        assert!(Pin::Release(BAKED).matches(&BAKED.to_uppercase()));
        assert!(Pin::None.matches("anything at all"));
    }

    #[test]
    fn case3_a_different_hash_does_not_match() {
        assert!(!Pin::Env("abcdef0123".into()).matches("abcdef0124"));
        assert!(!Pin::Release(BAKED).matches(&"c".repeat(64)));
        assert!(!Pin::Env("abcdef0123".into()).matches(""), "an empty hash satisfies no pin");
    }

    // ---- case 4: bootstrap_default --------------------------------------------------------
    // Deleted with `bootstrap_default` (ADR-0193: no layout picks seed paths).

    const DEMO_DEFAULT: &str = "examples/demo/target/wasm32-wasip1/release/demo.wasm";

    #[test]
    fn case4_installed_and_unset_is_none() {
        assert_eq!(bootstrap_default(&installed(), None, DEMO_DEFAULT), None);
    }

    #[test]
    fn case4_installed_and_set_is_that_path() {
        assert_eq!(
            bootstrap_default(&installed(), Some("/srv/demo.wasm"), DEMO_DEFAULT),
            Some(PathBuf::from("/srv/demo.wasm"))
        );
    }

    #[test]
    fn case4_checkout_and_unset_is_todays_default() {
        let p = bootstrap_default(&checkout(), None, DEMO_DEFAULT).expect("checkout keeps its default");
        assert!(p.ends_with(DEMO_DEFAULT), "{p:?}");
    }

    #[test]
    fn case4_checkout_and_set_is_that_path() {
        assert_eq!(
            bootstrap_default(&checkout(), Some("/srv/demo.wasm"), DEMO_DEFAULT),
            Some(PathBuf::from("/srv/demo.wasm"))
        );
    }
}
