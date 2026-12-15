//! Behavioural pins for the first-compile lock helper (restactd#1967, ADR-0119 D2): the lock serializes and fails
//! open, each tier has its own warm marker, and the cache dir resolves as the host does.

use crate::shared_compile_cache;

use shared_compile_cache::{env_runners, first_compile_lock, first_compile_lock_in, resolve_dir};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::time::{Duration, Instant};

const BOUND: Duration = Duration::from_secs(60);
const JS: &str = "javascript: /r/js.wasm sha256 abc\n";
const PY: &str = "python: /r/py.wasm sha256 def\n";

fn scratch(name: &str) -> PathBuf {
    let d = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("shared_compile_cache_selftest-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn runners(dir: &Path) -> Vec<(&'static str, PathBuf)> {
    let (js, py) = (dir.join("js.wasm"), dir.join("py.wasm"));
    std::fs::write(&js, "js").unwrap();
    std::fs::write(&py, "py").unwrap();
    vec![("javascript", js), ("python", py)]
}

fn files(dir: &Path) -> Vec<String> {
    let mut v: Vec<String> =
        std::fs::read_dir(dir).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
    v.sort();
    v
}

fn a_second_taker_waits_while_the_first_holds() {
    let root = scratch("serialize");
    let cache = root.join("cache");
    let rs = runners(&root);
    let first = first_compile_lock_in(Some(cache.clone()), &rs, BOUND);
    assert!(first.holds_lock(), "a cold cache hands the lock to the first taker");
    let (tx, rx) = mpsc::channel();
    let (c2, r2) = (cache.clone(), rs.clone());
    let second = std::thread::spawn(move || {
        let fc = first_compile_lock_in(Some(c2), &r2, BOUND);
        tx.send(fc.holds_lock()).unwrap();
        fc
    });
    assert!(
        rx.recv_timeout(Duration::from_millis(500)).is_err(),
        "the second taker must wait while the first holds the lock"
    );
    drop(first);
    let got = rx.recv_timeout(Duration::from_secs(10)).expect("the second taker proceeds once the first lets go");
    assert!(got, "the cache is still cold, so the second taker now holds the lock");
    second.join().unwrap();
}

fn a_wedged_holder_is_waited_for_only_up_to_the_bound() {
    let root = scratch("bound");
    let cache = root.join("cache");
    let rs = runners(&root);
    let _first = first_compile_lock_in(Some(cache.clone()), &rs, BOUND);
    let t = Instant::now();
    let second = first_compile_lock_in(Some(cache), &rs, Duration::from_millis(300));
    assert!(t.elapsed() >= Duration::from_millis(300), "it waited out the bound");
    assert!(t.elapsed() < Duration::from_secs(10), "and no longer");
    assert!(!second.holds_lock(), "past the bound it boots unlocked");
    second.warmed(&format!("{JS}{PY}"));
}

fn an_unusable_cache_dir_or_lock_file_means_no_lock_and_no_marker() {
    let root = scratch("failopen");
    let rs = runners(&root);
    // A file where the dir should be.
    let blocker = root.join("blocker");
    std::fs::write(&blocker, "x").unwrap();
    let fc = first_compile_lock_in(Some(blocker.join("cache")), &rs, BOUND);
    assert!(!fc.holds_lock());
    fc.warmed(&format!("{JS}{PY}"));
    // A directory where the lock file should be.
    let cache = root.join("cache");
    std::fs::create_dir_all(cache.join("first-compile.lock")).unwrap();
    let fc = first_compile_lock_in(Some(cache.clone()), &rs, BOUND);
    assert!(!fc.holds_lock());
    fc.warmed(&format!("{JS}{PY}"));
    assert!(files(&cache) == ["first-compile.lock"], "no lock, no marker");
    // The cache is off.
    assert!(!first_compile_lock_in(None, &rs, BOUND).holds_lock());
}

fn a_tiers_marker_is_written_only_when_that_tier_printed_its_registered_line() {
    let root = scratch("marker");
    let rs = runners(&root);
    for (case, out, want) in [
        ("only javascript", JS.to_string(), vec!["first-compile.lock", "first-compile.warm.javascript"]),
        ("only python", PY.to_string(), vec!["first-compile.lock", "first-compile.warm.python"]),
        (
            "python off",
            format!("{JS}python: off (no runner)\n"),
            vec!["first-compile.lock", "first-compile.warm.javascript"],
        ),
        (
            "a registered line without a digest",
            format!("{JS}python: /r/py.wasm\n"),
            vec!["first-compile.lock", "first-compile.warm.javascript"],
        ),
        ("no lines", String::new(), vec!["first-compile.lock"]),
    ] {
        let cache = root.join(format!("cache-{}", case.replace(' ', "-")));
        let fc = first_compile_lock_in(Some(cache.clone()), &rs, BOUND);
        assert!(fc.holds_lock());
        fc.warmed(&out);
        assert_eq!(files(&cache), want, "{case}");
    }
    let cache = root.join("cache-all");
    let fc = first_compile_lock_in(Some(cache.clone()), &rs, BOUND);
    fc.warmed(&format!("{JS}{PY}"));
    assert_eq!(
        files(&cache),
        ["first-compile.lock", "first-compile.warm.javascript", "first-compile.warm.python"],
        "every tier printed: both markers, and no temp file is left behind"
    );
    let next = first_compile_lock_in(Some(cache), &rs, BOUND);
    assert!(!next.holds_lock(), "a warm cache needs no lock");
}

fn a_javascript_only_boot_and_a_javascript_python_boot_leave_each_others_marker_warm() {
    let root = scratch("tiers");
    let rs = runners(&root);
    let cache = root.join("cache");
    first_compile_lock_in(Some(cache.clone()), &rs, BOUND).warmed(&format!("{JS}{PY}"));
    assert!(!first_compile_lock_in(Some(cache.clone()), &rs[..1], BOUND).holds_lock(), "javascript alone is warm");
    assert!(!first_compile_lock_in(Some(cache.clone()), &rs[1..], BOUND).holds_lock(), "python alone is warm");
    let js_only = first_compile_lock_in(Some(cache.clone()), &rs[..1], BOUND);
    js_only.warmed(JS);
    assert!(
        !first_compile_lock_in(Some(cache.clone()), &rs, BOUND).holds_lock(),
        "a javascript-only boot did not unmark python"
    );
    // A cache warmed for javascript alone still owes the python compile.
    let cold_py = scratch("tiers-cold-python").join("cache");
    first_compile_lock_in(Some(cold_py.clone()), &rs[..1], BOUND).warmed(JS);
    let both = first_compile_lock_in(Some(cold_py.clone()), &rs, BOUND);
    assert!(both.holds_lock(), "a boot naming python waits for its compile");
    both.warmed(&format!("{JS}{PY}"));
    assert!(!first_compile_lock_in(Some(cold_py), &rs, BOUND).holds_lock());
}

fn a_changed_runner_makes_the_marker_stale() {
    let root = scratch("stale");
    let rs = runners(&root);
    let cache = root.join("cache");
    first_compile_lock_in(Some(cache.clone()), &rs, BOUND).warmed(&format!("{JS}{PY}"));
    std::fs::write(&rs[0].1, "a different, longer runner").unwrap();
    assert!(first_compile_lock_in(Some(cache), &rs, BOUND).holds_lock(), "new bytes compile again under the lock");
}

fn a_marker_that_cannot_be_published_leaves_no_temp_file_and_does_not_panic() {
    let root = scratch("publish");
    let rs = runners(&root);
    let cache = root.join("cache");
    std::fs::create_dir_all(cache.join("first-compile.warm.javascript")).unwrap();
    let fc = first_compile_lock_in(Some(cache.clone()), &rs, BOUND);
    assert!(fc.holds_lock());
    fc.warmed(&format!("{JS}{PY}"));
    assert_eq!(files(&cache), ["first-compile.lock", "first-compile.warm.javascript", "first-compile.warm.python"]);
}

fn lookup<'a>(pairs: &'a [(&'a str, &'a str)]) -> impl Fn(&str) -> Option<OsString> + 'a {
    move |k| pairs.iter().find(|(n, _)| *n == k).map(|(_, v)| OsString::from(*v))
}

fn the_cache_dir_resolves_as_the_host_does() {
    let dir = |p: &[(&str, &str)]| resolve_dir(lookup(p));
    assert_eq!(
        dir(&[("RESTACT_COMPILE_CACHE_DIR", "/c"), ("XDG_CACHE_HOME", "/x"), ("HOME", "/h")]),
        Some("/c".into())
    );
    assert_eq!(dir(&[("RESTACT_COMPILE_CACHE_DIR", "off"), ("HOME", "/h")]), None);
    assert_eq!(dir(&[("RESTACT_COMPILE_CACHE_DIR", "OFF"), ("HOME", "/h")]), None);
    assert_eq!(
        dir(&[("RESTACT_COMPILE_CACHE_DIR", ""), ("XDG_CACHE_HOME", "/x"), ("HOME", "/h")]),
        Some("/x/restactd".into())
    );
    assert_eq!(dir(&[("XDG_CACHE_HOME", "/x"), ("HOME", "/h")]), Some("/x/restactd".into()));
    assert_eq!(
        dir(&[("XDG_CACHE_HOME", "rel/x"), ("HOME", "/h")]),
        Some("/h/.cache/restactd".into()),
        "a relative XDG is skipped"
    );
    assert_eq!(dir(&[("HOME", "/h")]), Some("/h/.cache/restactd".into()));
    assert_eq!(dir(&[("XDG_CACHE_HOME", "rel/x")]), None, "no usable base: the host's cache is off");
    assert_eq!(dir(&[]), None);
}

fn the_runners_a_command_boots_are_the_explicit_files_else_the_checkout_default_and_never_an_off_tier() {
    let root = scratch("env-runners");
    let rs = runners(&root);
    let js_default = root.join("examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm");
    std::fs::create_dir_all(js_default.parent().unwrap()).unwrap();
    std::fs::write(&js_default, "js").unwrap();
    let mut cmd = std::process::Command::new("true");
    cmd.current_dir(&root).env("RESTACT_JS_RUNNER_WASM", &rs[0].1).env_remove("RESTACT_PY_RUNNER_WASM");
    assert_eq!(
        env_runners(&cmd),
        vec![rs[0].clone()],
        "an explicit file; an unset python tier has no default file here"
    );
    cmd.env_remove("RESTACT_JS_RUNNER_WASM");
    assert_eq!(
        env_runners(&cmd),
        vec![("javascript", js_default)],
        "an unset tier boots the checkout default under the working dir"
    );
    cmd.env("RESTACT_JS_RUNNER_WASM", "off").env("RESTACT_PY_RUNNER_WASM", root.join("missing.wasm"));
    assert!(env_runners(&cmd).is_empty(), "an off tier and a missing file boot nothing");
}

fn a_command_that_boots_no_runner_takes_no_lock() {
    let root = scratch("no-runner-no-lock");
    let mut cmd = std::process::Command::new("true");
    cmd.env("RESTACT_COMPILE_CACHE_DIR", root.join("cache"));
    assert!(!first_compile_lock(&cmd, &[]).holds_lock());
    assert!(!root.join("cache").exists(), "no runner, no cache dir touched");
}

#[test]
fn shared_compile_cache_selftest_batch_01() {
    batch!(
        a_second_taker_waits_while_the_first_holds,
        a_wedged_holder_is_waited_for_only_up_to_the_bound,
        an_unusable_cache_dir_or_lock_file_means_no_lock_and_no_marker,
        a_tiers_marker_is_written_only_when_that_tier_printed_its_registered_line,
        a_javascript_only_boot_and_a_javascript_python_boot_leave_each_others_marker_warm,
        a_changed_runner_makes_the_marker_stale,
    );
}

#[test]
fn shared_compile_cache_selftest_batch_02() {
    batch!(
        a_marker_that_cannot_be_published_leaves_no_temp_file_and_does_not_panic,
        the_cache_dir_resolves_as_the_host_does,
        the_runners_a_command_boots_are_the_explicit_files_else_the_checkout_default_and_never_an_off_tier,
        a_command_that_boots_no_runner_takes_no_lock,
    );
}
