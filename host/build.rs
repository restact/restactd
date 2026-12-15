//! Build info for the `--version` line of the restactd and restact binaries (restact#478): commit, target, profile, features.
//! Emits `RESTACTD_BUILD_INFO`. Never fails the build over git; a bad `RESTACT_BUILD_COMMIT`, a malformed or half-set `RESTACT_BUILD_{JS,PY}_RUNNER_SHA`
//! or a `RESTACT_RELEASE_VERSION` that is malformed or differs from the crate version does fail it
//! (restact#523). Without the release variable the version token is `dev`, unless the crate was unpacked from `cargo package` output (ADR-0124).
#[path = "build/buildinfo.rs"]
mod buildinfo;

use std::path::{Path, PathBuf};
use std::process::Command;

fn git(dir: &Path, args: &[&str]) -> Option<String> {
    let o = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .env("GIT_OPTIONAL_LOCKS", "0")
        .output()
        .ok()?;
    o.status.success().then(|| String::from_utf8_lossy(&o.stdout).trim().to_string())
}

fn watch_git_path(dir: &Path, what: &str) {
    if let Some(p) = git(dir, &["rev-parse", "--git-path", what]) {
        let p = buildinfo::resolve_git_path(dir, &p);
        if p.exists() {
            println!("cargo:rerun-if-changed={}", p.display());
        }
    }
}

fn git_commit(manifest: &Path) -> Option<String> {
    let parent = manifest.parent()?;
    let top = git(manifest, &["rev-parse", "--show-toplevel"])?;
    if !buildinfo::toplevel_matches(Path::new(&top), parent) {
        return None;
    }
    let sha = buildinfo::short_sha(&git(manifest, &["rev-parse", "HEAD"])?)?;
    for p in ["src", "Cargo.toml"] {
        println!("cargo:rerun-if-changed={}", manifest.join(p).display());
    }
    watch_git_path(manifest, "HEAD");
    if let Some(r) = git(manifest, &["symbolic-ref", "-q", "HEAD"]) {
        watch_git_path(manifest, &r);
    }
    watch_git_path(manifest, "packed-refs");
    watch_git_path(manifest, "logs/HEAD");
    let dirty = git(manifest, &["status", "--porcelain", "--untracked-files=no"]).is_some_and(|s| !s.is_empty());
    Some(if dirty { format!("{sha}-dirty") } else { sha })
}

fn manifest_dir() -> PathBuf {
    PathBuf::from(std::env::var_os("CARGO_MANIFEST_DIR").unwrap_or_default())
}

// `cargo package` writes this file and nothing else does, so its presence marks a crate unpacked from a release.
fn vcs_info_file() -> PathBuf {
    manifest_dir().join(".cargo_vcs_info.json")
}

fn commit() -> String {
    println!("cargo:rerun-if-env-changed=RESTACT_BUILD_COMMIT");
    let raw = std::env::var("RESTACT_BUILD_COMMIT").unwrap_or_default();
    match buildinfo::parse_override(&raw) {
        Ok(Some(c)) => return c,
        Ok(None) => {}
        Err(e) => {
            println!("cargo:warning={e}");
            eprintln!("error: {e}");
            std::process::exit(1);
        }
    }
    let vcs = vcs_info_file();
    if vcs.exists() {
        if let Some(c) = std::fs::read_to_string(&vcs).ok().and_then(|s| buildinfo::parse_vcs_info(&s)) {
            return c;
        }
    }
    if let Some(c) = git_commit(&manifest_dir()) {
        return c;
    }
    "unknown".to_string()
}

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=build");
    // Only an existing file is watched: cargo treats a missing watched path as always stale, which would rebuild every source build.
    let vcs = vcs_info_file();
    let packaged = vcs.exists();
    if packaged {
        println!("cargo:rerun-if-changed={}", vcs.display());
    }
    let commit = commit();
    let target = std::env::var("TARGET").unwrap_or_else(|_| "unknown".into());
    let profile = std::env::var("PROFILE").unwrap_or_else(|_| "unknown".into());
    let features = buildinfo::format_features(
        std::env::vars_os().filter_map(|(k, _)| k.into_string().ok()).filter(|k| k.starts_with("CARGO_FEATURE_")),
    );
    println!("cargo:rerun-if-env-changed=RESTACT_RELEASE_VERSION");
    let pkg = std::env::var("CARGO_PKG_VERSION").unwrap_or_default();
    let release = std::env::var("RESTACT_RELEASE_VERSION").ok();
    let version = match buildinfo::version_token(release.as_deref(), &pkg, packaged) {
        Ok(v) => v,
        Err(e) => {
            println!("cargo:warning={e}");
            eprintln!("error: {e}");
            std::process::exit(1);
        }
    };
    println!("cargo:rerun-if-env-changed=RESTACT_BUILD_JS_RUNNER_SHA");
    println!("cargo:rerun-if-env-changed=RESTACT_BUILD_PY_RUNNER_SHA");
    let js = std::env::var("RESTACT_BUILD_JS_RUNNER_SHA").unwrap_or_default();
    let py = std::env::var("RESTACT_BUILD_PY_RUNNER_SHA").unwrap_or_default();
    let pins = match buildinfo::parse_runner_pins(&js, &py) {
        Ok(p) => p,
        Err(e) => {
            println!("cargo:warning={e}");
            eprintln!("error: {e}");
            std::process::exit(1);
        }
    };
    let mut info = format!("{version} commit={commit} target={target} profile={profile} features={features}");
    // One channel (release.md 5.2): `baked_runner_sha` in src/runner_pin.rs reads these two values and the
    // version line is built from the same ones. They are always emitted, empty when the build is not
    // stamped, which also overrides any ambient RESTACT_BAKED_* variable in the build environment.
    let (js, py) = pins.unwrap_or_default();
    println!("cargo:rustc-env=RESTACT_BAKED_JS_RUNNER_SHA={js}");
    println!("cargo:rustc-env=RESTACT_BAKED_PY_RUNNER_SHA={py}");
    if !js.is_empty() {
        info.push_str(&format!(" js-runner={js} py-runner={py}"));
    }
    println!("cargo:rustc-env=RESTACTD_BUILD_INFO={info}");
}
