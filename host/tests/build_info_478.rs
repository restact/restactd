//! restact#478 T-8: the pure build-info logic in `host/build/buildinfo.rs`. Signatures:
//!
//!   pub fn parse_override(raw: &str) -> Result<Option<String>, String>
//!       "" -> Ok(None); valid -> Ok(Some(<=12 hex, "-dirty" kept)); invalid -> Err naming
//!       RESTACT_BUILD_COMMIT.
//!   pub fn parse_vcs_info(json: &str) -> Option<String>
//!   pub fn format_features<I: IntoIterator<Item = String>>(env_names: I) -> String
//!       env_names are `CARGO_FEATURE_*` variable names.
//!   pub fn toplevel_matches(toplevel: &std::path::Path, manifest_parent: &std::path::Path) -> bool
#![allow(dead_code, clippy::unwrap_used, clippy::expect_used, clippy::panic)]

#[path = "../build/buildinfo.rs"]
mod buildinfo;

const SHA: &str = "2c46581a1b2c3d4e5f60718293a4b5c6d7e8f901";

#[test]
fn override_accepts_7_12_and_40_hex_truncated_to_12() {
    assert_eq!(buildinfo::parse_override(&SHA[..7]).unwrap(), Some(SHA[..7].to_string()));
    assert_eq!(buildinfo::parse_override(&SHA[..12]).unwrap(), Some(SHA[..12].to_string()));
    assert_eq!(buildinfo::parse_override(SHA).unwrap(), Some(SHA[..12].to_string()));
}

#[test]
fn override_keeps_dirty_and_treats_empty_as_unset() {
    assert_eq!(
        buildinfo::parse_override(&format!("{SHA}-dirty")).unwrap(),
        Some(format!("{}-dirty", &SHA[..12]))
    );
    assert_eq!(buildinfo::parse_override("").unwrap(), None);
}

#[test]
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

#[test]
fn vcs_info_gives_commit_with_and_without_dirty() {
    let dirty = format!(r#"{{"git":{{"sha1":"{SHA}","dirty":true}},"path_in_vcs":"host"}}"#);
    let clean = format!(r#"{{"git":{{"sha1":"{SHA}"}},"path_in_vcs":"host"}}"#);
    assert_eq!(buildinfo::parse_vcs_info(&dirty), Some(format!("{}-dirty", &SHA[..12])));
    assert_eq!(buildinfo::parse_vcs_info(&clean), Some(SHA[..12].to_string()));
    let explicit_clean = format!(r#"{{"git":{{"sha1":"{SHA}","dirty":false}},"path_in_vcs":"host"}}"#);
    assert_eq!(buildinfo::parse_vcs_info(&explicit_clean), Some(SHA[..12].to_string()));
}

#[test]
fn vcs_info_malformed_or_missing_sha_gives_none() {
    for j in ["", "not json", r#"{"git":{}}"#, r#"{"git":{"sha1":"xyz"}}"#, r#"{"git":{"sha1":""}}"#] {
        assert_eq!(buildinfo::parse_vcs_info(j), None, "{j:?}");
    }
}

#[test]
fn features_are_sorted_lowercase_and_exclude_default() {
    let v = ["CARGO_FEATURE_POSTGRES", "CARGO_FEATURE_DEFAULT", "CARGO_FEATURE_OTEL"]
        .map(String::from);
    assert_eq!(buildinfo::format_features(v), "otel,postgres");
    assert_eq!(buildinfo::format_features(["CARGO_FEATURE_FOO_BAR".to_string()]), "foo-bar");
    assert_eq!(buildinfo::format_features(Vec::<String>::new()), "none");
    assert_eq!(buildinfo::format_features(["CARGO_FEATURE_DEFAULT".to_string()]), "none");
}

#[test]
fn toplevel_guard_requires_the_manifest_parent_to_be_the_toplevel() {
    let t = tempfile::tempdir().unwrap();
    let root = t.path().join("repo");
    let host = root.join("host");
    std::fs::create_dir_all(&host).unwrap();
    assert!(buildinfo::toplevel_matches(&root, &root), "equal paths");
    assert!(buildinfo::toplevel_matches(&root.join("host/.."), &root), "canonicalized before compare");
    assert!(!buildinfo::toplevel_matches(t.path(), &root), "an enclosing repository is refused");
}
