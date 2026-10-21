//! Pure logic for `host/build.rs` (restact#478). Included by the build script and by
//! `host/tests/build_info_478.rs` with `#[path]`, so it must stay dependency-free.
#![allow(dead_code)]

use std::path::Path;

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
    if v.is_empty() { "none".to_string() } else { v.join(",") }
}

/// True when git's toplevel is the directory above the manifest (canonicalized), which keeps
/// a copy unpacked inside some other repository from reporting that repository's commit.
pub fn toplevel_matches(toplevel: &Path, manifest_parent: &Path) -> bool {
    match (toplevel.canonicalize(), manifest_parent.canonicalize()) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    }
}
