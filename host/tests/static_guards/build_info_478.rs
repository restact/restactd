//! restact#478 T-8: the pure build-info logic in `host/build/buildinfo.rs`. Signatures:
//!
//!   pub fn parse_override(raw: &str) -> Result<Option<String>, String>
//!       "" -> Ok(None); valid -> Ok(Some(<=12 hex, "-dirty" kept)); invalid -> Err naming
//!       RESTACT_BUILD_COMMIT.
//!   pub fn parse_vcs_info(json: &str) -> Option<String>
//!   pub fn format_features<I: IntoIterator<Item = String>>(env_names: I) -> String
//!       env_names are `CARGO_FEATURE_*` variable names.
//!   pub fn toplevel_matches(toplevel: &std::path::Path, manifest_parent: &std::path::Path) -> bool

use crate::private_tempdir;

use crate::buildinfo;

const SHA: &str = "2c46581a1b2c3d4e5f60718293a4b5c6d7e8f901";

fn override_accepts_7_12_and_40_hex_truncated_to_12() {
    assert_eq!(buildinfo::parse_override(&SHA[..7]).unwrap(), Some(SHA[..7].to_string()));
    assert_eq!(buildinfo::parse_override(&SHA[..12]).unwrap(), Some(SHA[..12].to_string()));
    assert_eq!(buildinfo::parse_override(SHA).unwrap(), Some(SHA[..12].to_string()));
}

fn override_keeps_dirty_and_treats_empty_as_unset() {
    assert_eq!(buildinfo::parse_override(&format!("{SHA}-dirty")).unwrap(), Some(format!("{}-dirty", &SHA[..12])));
    assert_eq!(buildinfo::parse_override("").unwrap(), None);
}

fn override_rejects_bad_values_naming_the_variable() {
    let bad = [
        "2C46581A1B2C".to_string(),
        "zzzzzzzzzzzz".to_string(),
        SHA[..6].to_string(),
        format!("{SHA}0"),
        "-dirty".to_string(),
        "2c46581a1b2c -dirty".to_string(),
        " 2c46581a1b2c".to_string(),
        "2c46581a1b2c\n".to_string(),
        "2c46581\na1b2c".to_string(),
    ];
    for b in bad {
        let e = buildinfo::parse_override(&b).expect_err(&format!("{b:?} must be rejected"));
        assert!(e.contains("RESTACT_BUILD_COMMIT"), "{b:?}: error names the variable: {e}");
    }
}

fn vcs_info_gives_commit_with_and_without_dirty() {
    let dirty = format!(r#"{{"git":{{"sha1":"{SHA}","dirty":true}},"path_in_vcs":"host"}}"#);
    let clean = format!(r#"{{"git":{{"sha1":"{SHA}"}},"path_in_vcs":"host"}}"#);
    assert_eq!(buildinfo::parse_vcs_info(&dirty), Some(format!("{}-dirty", &SHA[..12])));
    assert_eq!(buildinfo::parse_vcs_info(&clean), Some(SHA[..12].to_string()));
    let explicit_clean = format!(r#"{{"git":{{"sha1":"{SHA}","dirty":false}},"path_in_vcs":"host"}}"#);
    assert_eq!(buildinfo::parse_vcs_info(&explicit_clean), Some(SHA[..12].to_string()));
}

fn vcs_info_malformed_or_missing_sha_gives_none() {
    for j in ["", "not json", r#"{"git":{}}"#, r#"{"git":{"sha1":"xyz"}}"#, r#"{"git":{"sha1":""}}"#] {
        assert_eq!(buildinfo::parse_vcs_info(j), None, "{j:?}");
    }
}

fn features_are_sorted_lowercase_and_exclude_default() {
    let v = ["CARGO_FEATURE_POSTGRES", "CARGO_FEATURE_DEFAULT", "CARGO_FEATURE_OTEL"].map(String::from);
    assert_eq!(buildinfo::format_features(v), "otel,postgres");
    assert_eq!(buildinfo::format_features(["CARGO_FEATURE_FOO_BAR".to_string()]), "foo-bar");
    assert_eq!(buildinfo::format_features(Vec::<String>::new()), "none");
    assert_eq!(buildinfo::format_features(["CARGO_FEATURE_DEFAULT".to_string()]), "none");
}

fn toplevel_guard_requires_the_manifest_parent_to_be_the_toplevel() {
    let t = private_tempdir::private_tempdir();
    let root = t.path().join("repo");
    let host = root.join("host");
    std::fs::create_dir_all(&host).unwrap();
    assert!(buildinfo::toplevel_matches(&root, &root), "equal paths");
    assert!(buildinfo::toplevel_matches(&root.join("host/.."), &root), "canonicalized before compare");
    assert!(!buildinfo::toplevel_matches(t.path(), &root), "an enclosing repository is refused");
}

// ---- the dev/release version token (restact#478 follow-up, restact#523) ----
//
//   pub fn version_token(release: Option<&str>, pkg: &str, packaged: bool) -> Result<String, String>
//       release is the value of RESTACT_RELEASE_VERSION (None when the variable is absent);
//       packaged is true when .cargo_vcs_info.json sits beside the manifest (a `cargo package` crate).
//       Unpackaged: None or "" -> Ok("dev"); equal to pkg -> Ok(pkg); a MAJOR.MINOR.PATCH[-pre] value that
//       differs from pkg -> Err naming both values; a malformed value -> Err naming
//       RESTACT_RELEASE_VERSION.
//   pub fn resolve_git_path(dir: &std::path::Path, git_output: &str) -> std::path::PathBuf
//       the output of `git -C <dir> rev-parse --git-path <what>`: absolute is kept, relative
//       is joined to `dir`.

fn version_token_is_dev_when_release_unset_or_empty() {
    assert_eq!(buildinfo::version_token(None, "0.1.0", false).unwrap(), "dev");
    assert_eq!(buildinfo::version_token(Some(""), "0.1.0", false).unwrap(), "dev");
}

fn version_token_is_the_release_value_when_it_matches_the_package() {
    assert_eq!(buildinfo::version_token(Some("0.1.0"), "0.1.0", false).unwrap(), "0.1.0");
    assert_eq!(buildinfo::version_token(Some("12.34.567"), "12.34.567", false).unwrap(), "12.34.567");
}

fn version_token_accepts_a_matching_prerelease() {
    assert_eq!(buildinfo::version_token(Some("0.1.0-rc.1"), "0.1.0-rc.1", false).unwrap(), "0.1.0-rc.1");
}

fn version_token_mismatch_fails_naming_both_values() {
    for (rel, pkg) in [("0.2.0", "0.1.0"), ("0.1.0-rc.1", "0.1.0"), ("0.1.0", "0.1.0-rc.1"), ("0.1.1", "0.1.0")] {
        let e = buildinfo::version_token(Some(rel), pkg, false).expect_err(&format!("{rel} vs {pkg} must fail"));
        assert!(e.contains(rel) && e.contains(pkg), "{rel} vs {pkg}: error names both values: {e}");
        assert!(e.contains("RESTACT_RELEASE_VERSION"), "error names the variable: {e}");
    }
}

fn version_token_rejects_malformed_values() {
    for bad in [
        "v0.1.0",
        "0.1",
        "1",
        "0.1.0.0",
        "0.1.x",
        "01.2.3",
        " 0.1.0",
        "0.1.0\n",
        "0.1.0-",
        "latest",
        "dev",
        "0.1.0+build",
    ] {
        // pkg equal to the value, so only the shape check can reject it.
        let e = buildinfo::version_token(Some(bad), bad, false).expect_err(&format!("{bad:?} must be rejected"));
        assert!(e.contains("RESTACT_RELEASE_VERSION"), "{bad:?}: error names the variable: {e}");
    }
}

fn version_token_of_a_packaged_crate_is_the_package_version() {
    assert_eq!(buildinfo::version_token(None, "0.1.0", true).unwrap(), "0.1.0");
    assert_eq!(buildinfo::version_token(Some(""), "0.1.0", true).unwrap(), "0.1.0");
    assert_eq!(buildinfo::version_token(Some("0.1.0"), "0.1.0", true).unwrap(), "0.1.0");
    assert_eq!(buildinfo::version_token(None, "0.1.0-rc.1", true).unwrap(), "0.1.0-rc.1");
}

fn version_token_of_a_packaged_crate_still_checks_the_release_variable() {
    let e = buildinfo::version_token(Some("0.2.0"), "0.1.0", true).expect_err("a differing value must fail");
    assert!(e.contains("0.2.0") && e.contains("0.1.0") && e.contains("RESTACT_RELEASE_VERSION"), "{e}");
    let e = buildinfo::version_token(Some("v0.1.0"), "0.1.0", true).expect_err("a malformed value must fail");
    assert!(e.contains("RESTACT_RELEASE_VERSION"), "{e}");
}

fn version_token_of_a_packaged_crate_rejects_a_package_version_that_is_not_release_shaped() {
    for bad in ["0.1", "01.2.3", "0.1.0+build", "0.1.0-"] {
        let e = buildinfo::version_token(None, bad, true).expect_err(&format!("{bad:?} must be rejected"));
        assert!(e.contains(bad), "{bad:?}: error names the version: {e}");
    }
}

fn git(dir: &std::path::Path, args: &[&str]) -> String {
    let o = std::process::Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_AUTHOR_NAME", "t")
        .env("GIT_AUTHOR_EMAIL", "t@example.com")
        .env("GIT_COMMITTER_NAME", "t")
        .env("GIT_COMMITTER_EMAIL", "t@example.com")
        .output()
        .expect("spawn git");
    assert!(o.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&o.stderr));
    String::from_utf8_lossy(&o.stdout).trim().to_string()
}

fn resolve_git_path_keeps_absolute_and_joins_relative() {
    let d = std::path::Path::new("/some/dir");
    assert_eq!(buildinfo::resolve_git_path(d, "/abs/.git/HEAD"), std::path::PathBuf::from("/abs/.git/HEAD"));
    assert_eq!(buildinfo::resolve_git_path(d, ".git/HEAD"), std::path::PathBuf::from("/some/dir/.git/HEAD"));
}

/// In a linked worktree `.git` is a file; HEAD lives under the main repo's `.git/worktrees/<n>/`
/// while the branch ref lives in the common dir. Both must resolve to files that exist.
fn resolve_git_path_finds_head_and_branch_ref_in_a_linked_worktree() {
    let t = private_tempdir::private_tempdir();
    let main = t.path().join("main");
    std::fs::create_dir(&main).unwrap();
    git(&main, &["init", "-q", "-b", "trunk"]);
    git(&main, &["commit", "-q", "--allow-empty", "-m", "c"]);
    let wt = t.path().join("wt");
    git(&main, &["worktree", "add", "-q", "-b", "feat", wt.to_str().unwrap()]);
    assert!(wt.join(".git").is_file(), "linked worktree has a .git file");

    let head = buildinfo::resolve_git_path(&wt, &git(&wt, &["rev-parse", "--git-path", "HEAD"]));
    assert!(head.is_file(), "HEAD path exists: {head:?}");
    assert!(head.to_string_lossy().contains("worktrees"), "HEAD is the per-worktree one: {head:?}");

    let branch = git(&wt, &["symbolic-ref", "-q", "HEAD"]);
    assert_eq!(branch, "refs/heads/feat");
    let r = buildinfo::resolve_git_path(&wt, &git(&wt, &["rev-parse", "--git-path", &branch]));
    assert!(r.is_file(), "branch ref path exists: {r:?}");
    assert!(
        r.canonicalize().unwrap().starts_with(main.join(".git").canonicalize().unwrap()),
        "branch ref lives in the main repo's git dir: {r:?}"
    );
}

#[test]
fn build_info_478_batch_01() {
    batch!(
        override_accepts_7_12_and_40_hex_truncated_to_12,
        override_keeps_dirty_and_treats_empty_as_unset,
        override_rejects_bad_values_naming_the_variable,
        vcs_info_gives_commit_with_and_without_dirty,
        vcs_info_malformed_or_missing_sha_gives_none,
        features_are_sorted_lowercase_and_exclude_default,
    );
}

#[test]
fn build_info_478_batch_02() {
    batch!(
        toplevel_guard_requires_the_manifest_parent_to_be_the_toplevel,
        version_token_is_dev_when_release_unset_or_empty,
        version_token_is_the_release_value_when_it_matches_the_package,
        version_token_accepts_a_matching_prerelease,
        version_token_mismatch_fails_naming_both_values,
        version_token_rejects_malformed_values,
        version_token_of_a_packaged_crate_is_the_package_version,
        version_token_of_a_packaged_crate_still_checks_the_release_variable,
        version_token_of_a_packaged_crate_rejects_a_package_version_that_is_not_release_shaped,
    );
}

#[test]
fn build_info_478_batch_03() {
    batch!(
        resolve_git_path_keeps_absolute_and_joins_relative,
        resolve_git_path_finds_head_and_branch_ref_in_a_linked_worktree,
    );
}
