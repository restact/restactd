//! Pure logic for the build scripts of `host` and `cli` (restact#478). Included by the build script and by
//! `host/tests/build_info_478.rs` with `#[path]`, so it must stay dependency-free.
#![allow(dead_code)]

use std::path::{Path, PathBuf};

const HEX_LEN: usize = 12;

fn is_hex(s: &str) -> bool {
    s.chars().all(|c| matches!(c, '0'..='9' | 'a'..='f'))
}

/// `RESTACT_BUILD_COMMIT`: empty means unset; 7 to 40 lowercase hex digits with an optional
/// `-dirty` suffix is truncated to 12 digits; anything else is an error naming the variable.
pub fn parse_override(raw: &str) -> Result<Option<String>, String> {
    if raw.is_empty() {
        return Ok(None);
    }
    let (hex, dirty) = match raw.strip_suffix("-dirty") {
        Some(h) => (h, true),
        None => (raw, false),
    };
    if !(7..=40).contains(&hex.len()) || !is_hex(hex) {
        return Err(format!(
            "RESTACT_BUILD_COMMIT must be 7 to 40 lowercase hex digits, optionally followed by -dirty; got {raw:?}"
        ));
    }
    let short = &hex[..hex.len().min(HEX_LEN)];
    Ok(Some(if dirty { format!("{short}-dirty") } else { short.to_string() }))
}

/// A full commit id from `git rev-parse HEAD`, shortened; `None` when it is not 40 hex digits.
pub fn short_sha(full: &str) -> Option<String> {
    let t = full.trim();
    (t.len() == 40 && is_hex(t)).then(|| t[..HEX_LEN].to_string())
}

/// Parse cargo's `.cargo_vcs_info.json` with a tolerant scan (no serde in a build script).
pub fn parse_vcs_info(json: &str) -> Option<String> {
    let key = json.find("\"sha1\"")?;
    let rest = json[key + 6..].trim_start().strip_prefix(':')?.trim_start().strip_prefix('"')?;
    let sha = &rest[..rest.find('"')?];
    let short = short_sha(sha)?;
    let dirty = json.find("\"dirty\"").is_some_and(|i| {
        json[i + 7..].trim_start().strip_prefix(':').is_some_and(|v| v.trim_start().starts_with("true"))
    });
    Some(if dirty { format!("{short}-dirty") } else { short })
}

/// `CARGO_FEATURE_*` variable names to the sorted, comma-joined feature list; `default` is
/// excluded and an empty list is `none`.
pub fn format_features<I: IntoIterator<Item = String>>(env_names: I) -> String {
    let mut v: Vec<String> = env_names
        .into_iter()
        .filter_map(|n| n.strip_prefix("CARGO_FEATURE_").map(|f| f.to_lowercase().replace('_', "-")))
        .filter(|f| f != "default")
        .collect();
    v.sort();
    v.dedup();
    if v.is_empty() {
        "none".to_string()
    } else {
        v.join(",")
    }
}

/// True when git's toplevel is the directory above the manifest (canonicalized), which keeps
/// a copy unpacked inside some other repository from reporting that repository's commit.
pub fn toplevel_matches(toplevel: &Path, manifest_parent: &Path) -> bool {
    match (toplevel.canonicalize(), manifest_parent.canonicalize()) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    }
}

fn is_numeric_id(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()) && (s == "0" || !s.starts_with('0'))
}

/// `MAJOR.MINOR.PATCH` with an optional `-pre` of dot-separated alphanumeric/hyphen identifiers.
/// No leading `v`, no `+build`, no leading zeros in the numbers, no empty pre-release.
fn is_release_shape(s: &str) -> bool {
    let (core, pre) = match s.split_once('-') {
        Some((c, p)) => (c, Some(p)),
        None => (s, None),
    };
    let nums: Vec<&str> = core.split('.').collect();
    if nums.len() != 3 || !nums.iter().all(|n| is_numeric_id(n)) {
        return false;
    }
    pre.is_none_or(|p| {
        !p.is_empty()
            && p.split('.').all(|id| !id.is_empty() && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-'))
    })
}

/// The version token for `--version` (restact#478, restact#523). `release` is
/// `RESTACT_RELEASE_VERSION`: unset or empty gives `dev`; a well-formed value equal to the
/// package version gives that version; anything else is an error naming the variable.
/// `packaged` is a crate built from `cargo package` output (it carries `.cargo_vcs_info.json`): published
/// only from a release tag, so it reports the package version even with the variable unset (ADR-0124 D2).
pub fn version_token(release: Option<&str>, pkg: &str, packaged: bool) -> Result<String, String> {
    let rel = match release {
        None | Some("") if packaged => {
            if !is_release_shape(pkg) {
                return Err(format!(
                    "the packaged crate version {pkg:?} must be MAJOR.MINOR.PATCH with an optional -prerelease, no leading v"
                ));
            }
            return Ok(pkg.to_string());
        }
        None | Some("") => return Ok("dev".to_string()),
        Some(r) => r,
    };
    if !is_release_shape(rel) {
        return Err(format!(
            "RESTACT_RELEASE_VERSION must be MAJOR.MINOR.PATCH with an optional -prerelease, no leading v; got {rel:?}"
        ));
    }
    if rel != pkg {
        return Err(format!(
            "RESTACT_RELEASE_VERSION is {rel} but the crate version is {pkg}; bump the version in the root Cargo.toml with scripts/release/bump-version.sh, or fix the tag"
        ));
    }
    Ok(rel.to_string())
}

/// Resolve the output of `git -C <dir> rev-parse --git-path <what>`: git prints a path relative to
/// the directory it ran in unless the path lives elsewhere (a linked worktree's common dir).
pub fn resolve_git_path(dir: &Path, git_output: &str) -> PathBuf {
    let p = PathBuf::from(git_output.trim());
    if p.is_absolute() {
        p
    } else {
        dir.join(p)
    }
}

/// `RESTACT_BUILD_{JS,PY}_RUNNER_SHA` (design release.md 5.2): the runner hashes a release build bakes in.
/// Empty means unset; each is exactly 64 lowercase hex digits; both or neither. Returns the pair when
/// stamped, `None` when neither is set, and an error naming the variable otherwise.
pub fn parse_runner_pins(js: &str, py: &str) -> Result<Option<(String, String)>, String> {
    const JS: &str = "RESTACT_BUILD_JS_RUNNER_SHA";
    const PY: &str = "RESTACT_BUILD_PY_RUNNER_SHA";
    for (name, v) in [(JS, js), (PY, py)] {
        if !v.is_empty() && !(v.len() == 64 && is_hex(v)) {
            return Err(format!("{name} must be 64 lowercase hex digits; got {v:?}"));
        }
    }
    match (js.is_empty(), py.is_empty()) {
        (true, true) => Ok(None),
        (false, false) => Ok(Some((js.to_string(), py.to_string()))),
        (false, true) => {
            Err(format!("{PY} must be set together with {JS}: a release build bakes both runner hashes or neither"))
        }
        (true, false) => {
            Err(format!("{JS} must be set together with {PY}: a release build bakes both runner hashes or neither"))
        }
    }
}
