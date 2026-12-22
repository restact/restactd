//! ADR-0119 D1 + D7 -- static pins over the host crate's NON-TEST source.
//!
//! - wasmtime's own cache is never configured (`Cache::from_file`, `.cache(Some(`), so
//!   `$HOME/.config/wasmtime/config.toml` cannot redirect or feed restactd's compiled code;
//! - every compile goes through the one function in `compile_cache.rs`: `Component::from_binary(`
//!   (and its siblings `Component::new(`, `Component::from_file(`) appear nowhere else;
//! - the host crate never deserializes: `Component::deserialize*` and `unsafe` belong to
//!   `host/cwasm` alone (the crate keeps `unsafe_code = "forbid"`);
//! - the root `Cargo.toml` keeps the Cranelift compile path optimized in dev builds, and every
//!   crate it names still exists in `Cargo.lock` (a renamed crate would otherwise leave the
//!   override matching nothing, with only a cargo warning);
//! - every suite that boots a runner host on the default compile cache (itself or through a `#[path]` helper; a
//!   spawn with `current_dir(` counts, since the working directory picks the checkout runners) takes the lock at
//!   each of its own spawn lines (`common/shared_compile_cache.rs`, restactd#1967), or sits in `LOCK_EXEMPT` with
//!   a reason the guard re-checks.
//!
//! The scan is deliberately independent of the host crate's API, so it runs rather than failing
//! to compile.
//! Run with `cargo test -p restactd --test static_guards -- adr0119_compile_cache_static::`.

use std::path::{Path, PathBuf};

fn rs_files(dir: &Path, out: &mut Vec<PathBuf>) {
    for e in std::fs::read_dir(dir).unwrap() {
        let p = e.unwrap().path();
        if p.is_dir() {
            rs_files(&p, out);
        } else if p.extension().is_some_and(|x| x == "rs") {
            out.push(p);
        }
    }
}

/// `text` with comments and the contents of string/char literals blanked (newlines kept), so a
/// needle or a brace inside either can neither match nor unbalance the module skipper.
fn blank_comments_and_literals(text: &str) -> String {
    blank_source(text, false)
}

/// `text` with comments blanked and, when `keep_literals`, string and char literals left as written; every
/// character keeps its position, so line numbers still line up with `text`.
fn blank_source(text: &str, keep_literals: bool) -> String {
    let c: Vec<char> = text.chars().collect();
    let mut out = String::with_capacity(text.len());
    let blank = |out: &mut String, ch: char| out.push(if ch == '\n' { '\n' } else { ' ' });
    let lit = |out: &mut String, ch: char| if keep_literals { out.push(ch) } else { blank(out, ch) };
    let mut i = 0;
    while i < c.len() {
        let rest_is = |s: &str, at: usize| {
            let mut iter = c[at..].iter();
            s.chars().all(|ch| iter.next() == Some(&ch))
        };
        if rest_is("//", i) {
            while i < c.len() && c[i] != '\n' {
                out.push(' ');
                i += 1;
            }
        } else if rest_is("/*", i) {
            let mut depth = 0;
            while i < c.len() {
                if rest_is("/*", i) {
                    depth += 1;
                    out.push_str("  ");
                    i += 2;
                } else if rest_is("*/", i) {
                    depth -= 1;
                    out.push_str("  ");
                    i += 2;
                    if depth == 0 {
                        break;
                    }
                } else {
                    blank(&mut out, c[i]);
                    i += 1;
                }
            }
        } else if c[i] == 'r' && (i == 0 || !(c[i - 1].is_alphanumeric() || c[i - 1] == '_')) && {
            let mut j = i + 1;
            while j < c.len() && c[j] == '#' {
                j += 1;
            }
            j < c.len() && c[j] == '"'
        } {
            let mut hashes = 0;
            let mut j = i + 1;
            while c[j] == '#' {
                hashes += 1;
                j += 1;
            }
            let close: String = std::iter::once('"').chain(std::iter::repeat_n('#', hashes)).collect();
            j += 1;
            while j < c.len() && !rest_is(&close, j) {
                j += 1;
            }
            let end = (j + close.len()).min(c.len());
            for &ch in &c[i..end] {
                lit(&mut out, ch);
            }
            i = end;
        } else if c[i] == '"' {
            let mut j = i + 1;
            while j < c.len() && c[j] != '"' {
                j += if c[j] == '\\' { 2 } else { 1 };
            }
            let end = (j + 1).min(c.len());
            for &ch in &c[i..end] {
                lit(&mut out, ch);
            }
            i = end;
        } else if c[i] == '\'' {
            // A char literal ('x', '\n', '\u{..}') is blanked; a lifetime ('a) is left alone.
            let end = if i + 1 < c.len() && c[i + 1] == '\\' {
                let mut j = i + 2;
                while j < c.len() && c[j] != '\'' {
                    j += 1;
                }
                Some(j + 1)
            } else if i + 2 < c.len() && c[i + 2] == '\'' {
                Some(i + 3)
            } else {
                None
            };
            match end {
                Some(e) => {
                    for &ch in &c[i..e.min(c.len())] {
                        lit(&mut out, ch);
                    }
                    i = e.min(c.len());
                }
                None => {
                    out.push('\'');
                    i += 1;
                }
            }
        } else {
            out.push(c[i]);
            i += 1;
        }
    }
    out
}

/// The production part of one source file: comment and literal text blanked, every
/// `#[cfg(test)] mod x;` declaration and `#[cfg(test)] mod y { .. }` block (brace matched,
/// nested modules included) skipped, and scanning continues after each.
fn production_text(text: &str) -> String {
    let blanked = blank_comments_and_literals(text);
    let lines: Vec<&str> = blanked.lines().collect();
    let mut kept = String::new();
    let mut i = 0;
    while i < lines.len() {
        if lines[i].trim() == "#[cfg(test)]" {
            let mut j = i + 1;
            while j < lines.len() && lines[j].trim_start().starts_with("#[") {
                j += 1;
            }
            let decl = lines
                .get(j)
                .map(|l| l.trim_start().trim_start_matches("pub(crate) ").trim_start_matches("pub "))
                .unwrap_or("");
            if decl.starts_with("mod ") {
                let mut depth = 0i32;
                let mut opened = false;
                let mut k = j;
                'skip: while k < lines.len() {
                    for ch in lines[k].chars() {
                        match ch {
                            '{' => {
                                depth += 1;
                                opened = true;
                            }
                            '}' => depth -= 1,
                            ';' if !opened => break 'skip,
                            _ => {}
                        }
                    }
                    if opened && depth <= 0 {
                        break;
                    }
                    k += 1;
                }
                i = k + 1;
                continue;
            }
        }
        kept.push_str(lines[i]);
        kept.push('\n');
        i += 1;
    }
    kept
}

/// Whether `text` holds `needle`; a needle starting with an identifier character must start at an
/// identifier boundary, so `Cache::new` does not match `LruCache::new`.
fn has(text: &str, needle: &str) -> bool {
    let ident = |c: char| c.is_alphanumeric() || c == '_';
    let starts_ident = needle.chars().next().is_some_and(ident);
    text.match_indices(needle).any(|(at, _)| !starts_ident || !text[..at].chars().next_back().is_some_and(ident))
}

/// Non-test source: skips `*_tests.rs` files and, per file, the bodies of `#[cfg(test)]` modules
/// (production code before and after them is kept), with comments and literals blanked. Returns
/// (path relative to host/src, cleaned text).
fn non_test_sources() -> Vec<(String, String)> {
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut files = Vec::new();
    rs_files(&src, &mut files);
    files.sort();
    let mut out = Vec::new();
    for f in files {
        let rel = f.strip_prefix(&src).unwrap().to_string_lossy().replace('\\', "/");
        let name = f.file_name().unwrap().to_string_lossy().into_owned();
        if name.ends_with("_tests.rs") || name == "tests.rs" {
            continue;
        }
        let text = std::fs::read_to_string(&f).unwrap();
        let kept = production_text(&text);
        out.push((rel, kept));
    }
    assert!(out.len() > 20, "the scan found the host sources");
    out
}

fn offenders(needle: &str, allow: &[&str]) -> Vec<String> {
    non_test_sources()
        .into_iter()
        .filter(|(rel, text)| has(text, needle) && !allow.contains(&rel.as_str()))
        .map(|(rel, _)| rel)
        .collect()
}

fn wasmtimes_own_cache_is_never_configured() {
    assert_eq!(offenders("Cache::from_file", &[]), Vec::<String>::new(), "wasmtime::Cache::from_file");
    assert_eq!(offenders("Cache::new", &[]), Vec::<String>::new(), "wasmtime::Cache::new");
    assert_eq!(offenders(".cache(Some(", &[]), Vec::<String>::new(), "Config::cache(Some(..))");
    assert_eq!(offenders("cache_config_load", &[]), Vec::<String>::new(), "Config::cache_config_load*");
    assert_eq!(offenders("use wasmtime::Cache as", &[]), Vec::<String>::new(), "wasmtime::Cache aliased in");
    assert_eq!(offenders(".cache(", &[]), Vec::<String>::new(), "Config::cache(..) on a wasmtime Config");
    assert_eq!(offenders("enable_incremental_compilation", &[]), Vec::<String>::new(), "incremental compilation cache");
}

fn only_compile_cache_rs_compiles_components() {
    for needle in ["Component::from_binary(", "Component::new(", "Component::from_file("] {
        assert_eq!(
            offenders(needle, &["compile_cache.rs"]),
            Vec::<String>::new(),
            "{needle} must appear only in compile_cache.rs (ADR-0119 D1)"
        );
    }
    // And the one function really is there: the pin cannot pass by the file not existing.
    let present =
        non_test_sources().iter().any(|(rel, t)| rel == "compile_cache.rs" && t.contains("Component::from_binary("));
    assert!(present, "compile_cache.rs exists and holds the single Component::from_binary( call");
}

fn the_host_crate_never_deserializes_compiled_code_and_has_no_unsafe() {
    for needle in ["Component::deserialize", "deserialize_file", "deserialize_open_file", "Module::deserialize"] {
        assert_eq!(offenders(needle, &[]), Vec::<String>::new(), "{needle} belongs to restact-cwasm alone (D7)");
    }
    for (rel, text) in non_test_sources() {
        for (n, line) in text.lines().enumerate() {
            let l = line.trim_start();
            let is_unsafe = l.starts_with("unsafe ")
                || l.contains(" unsafe {")
                || l.contains(" unsafe fn")
                || l.contains("(unsafe {");
            assert!(!is_unsafe, "{rel}:{}: unsafe in the host crate: {line}", n + 1);
        }
    }
}

fn the_host_manifest_still_inherits_the_workspace_lints() {
    let manifest = std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("Cargo.toml")).unwrap();
    let mut in_lints = false;
    let mut inherits = false;
    for line in manifest.lines() {
        let l = line.trim();
        if l.starts_with('[') {
            in_lints = l == "[lints]";
        } else if in_lints && l.replace(' ', "") == "workspace=true" {
            inherits = true;
        }
    }
    assert!(inherits, "host/Cargo.toml must keep `[lints] workspace = true` so unsafe_code = forbid holds");
    let code: String = manifest.lines().filter(|l| !l.trim_start().starts_with('#')).collect::<Vec<_>>().join("\n");
    assert!(!code.contains("unsafe_code"), "the host manifest must not override unsafe_code");
}

// ---- the scanner itself (review finding, restact#323): it must see ALL production code

fn the_scanner_keeps_production_code_after_a_test_module_declaration_and_block() {
    let src = "\
fn before() { MARK_BEFORE }
#[cfg(test)]
mod declared_elsewhere;
fn after_decl() { MARK_AFTER_DECL }
#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod inline {
    fn hidden() { HIDDEN_IN_TEST_MODULE }
    mod nested {
        fn deeper() { HIDDEN_NESTED }
    }
}
fn after_block() { MARK_AFTER_BLOCK }
";
    let kept = production_text(src);
    for m in ["MARK_BEFORE", "MARK_AFTER_DECL", "MARK_AFTER_BLOCK"] {
        assert!(kept.contains(m), "production code ({m}) after a #[cfg(test)] mod must still be scanned:\n{kept}");
    }
    for h in ["HIDDEN_IN_TEST_MODULE", "HIDDEN_NESTED"] {
        assert!(!kept.contains(h), "the test-module body ({h}) must be skipped:\n{kept}");
    }
}

// sse.rs keeps `event_to_sse_frame_tests` above `sse_subscribe`, so it is a real file whose production
// code sits below an inline `#[cfg(test)]` module.
fn the_scan_covers_production_code_below_an_inline_test_module_in_the_real_sse_rs() {
    let sse = non_test_sources().into_iter().find(|(rel, _)| rel == "sse.rs").expect("sse.rs is scanned").1;
    assert!(
        sse.contains("fn sse_subscribe("),
        "sse.rs is scanned past its inline #[cfg(test)] mod, through sse_subscribe()"
    );
}

// ---- compile-time guarantees behind D1 (re-review R4, restact#323; also #384). The substring
// scans above stay as backstops; these pin the mechanisms that make a bypass a build error.

fn manifest_lines(rel: &str) -> Vec<String> {
    let p = Path::new(env!("CARGO_MANIFEST_DIR")).join(rel);
    std::fs::read_to_string(&p)
        .unwrap()
        .lines()
        .map(|l| l.split('#').next().unwrap_or("").trim().to_string())
        .filter(|l| !l.is_empty())
        .collect()
}

fn wasmtime_is_built_without_its_cache_feature_in_every_manifest() {
    for rel in ["Cargo.toml", "cwasm/Cargo.toml"] {
        let lines = manifest_lines(rel);
        let dep: Vec<&String> =
            lines.iter().filter(|l| l.starts_with("wasmtime ") || l.starts_with("wasmtime=")).collect();
        assert!(!dep.is_empty(), "{rel}: found the wasmtime dependency line");
        for l in dep {
            let flat = l.replace(' ', "");
            assert!(
                flat.contains("default-features=false"),
                "{rel}: wasmtime must set default-features = false (its default features include `cache`): {l}"
            );
            assert!(!flat.contains("\"cache\""), "{rel}: wasmtime must not enable the `cache` feature: {l}");
        }
    }
}

fn wasmtimes_cache_crate_is_not_in_the_resolved_dependency_graph() {
    // `cargo tree -i` exits non-zero with "did not match any packages" when the crate is not in
    // the graph. Over the whole workspace, so a future member that re-enables the feature (cargo
    // unifies features across members) is caught. Any other failure is a broken probe, not a pass.
    // Not `--offline`: a CI job that built only some members has not fetched every member's
    // dependencies, so the probe must be able to fetch (restact#403). `--locked` keeps it read-only.
    // `--target all` so a cache crate pulled in only for another platform is seen too.
    let cargo = std::env::var("CARGO").unwrap_or_else(|_| "cargo".to_string());
    let out = std::process::Command::new(&cargo)
        .args([
            "tree",
            "--locked",
            "--target",
            "all",
            "-e",
            "normal,build",
            "--workspace",
            "-i",
            "wasmtime-internal-cache",
        ])
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .output()
        .expect("run cargo tree");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success(), "the workspace still links wasmtime's cache (wasmtime-internal-cache):\n{stdout}");
    assert!(
        stderr.contains("did not match any packages"),
        "cargo tree failed for another reason, so this proves nothing:\n{stderr}"
    );
}

fn clippy_forbids_every_direct_component_compile_outside_the_one_allowed_site() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    let text = std::fs::read_to_string(root.join("clippy.toml")).expect("clippy.toml at the workspace root");
    let doc = text.replace(char::is_whitespace, "");
    assert!(doc.contains("disallowed-methods"), "clippy.toml has a disallowed-methods table");
    for path in [
        "wasmtime::component::Component::from_binary",
        "wasmtime::component::Component::new",
        "wasmtime::component::Component::from_file",
        "wasmtime::CodeBuilder::compile_component",
    ] {
        assert!(
            doc.contains(&format!("\"{path}\"")) || doc.contains(&format!("path=\"{path}\"")),
            "clippy.toml disallows {path} (the implementer allows the single call in compile_cache.rs)"
        );
    }
}

/// Cold start: the root `Cargo.toml` keeps the Cranelift compile path optimized in dev and test
/// builds. Without it several cold-cache hosts compiling at once in a debug build miss the 30s the
/// harnesses wait for the boot line (`adr0119_compile_cache_boot` shows it live; this pins the cause).
fn dev_profile_opt_level(manifest: &str, krate: &str) -> Option<u32> {
    let header = format!("[profile.dev.package.{krate}]");
    let mut lines = manifest.lines().map(str::trim);
    lines.find(|l| *l == header)?;
    for l in lines {
        if l.starts_with('[') {
            return None;
        }
        if let Some(v) = l.strip_prefix("opt-level") {
            return v.trim_start().strip_prefix('=')?.trim().parse().ok();
        }
    }
    None
}

fn the_cranelift_compile_path_stays_optimized_in_dev_builds() {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../Cargo.toml");
    let manifest = std::fs::read_to_string(&path).unwrap();
    for krate in ["cranelift-codegen", "regalloc2", "wasmtime-internal-cranelift"] {
        let lvl = dev_profile_opt_level(&manifest, krate);
        assert!(
            lvl.is_some_and(|l| l >= 2),
            "root Cargo.toml needs [profile.dev.package.{krate}] opt-level >= 2 (found {lvl:?}); \
             see adr0119_compile_cache_boot's cold-start test"
        );
    }
}

/// Every `[profile.dev.package.<crate>]` override in the root manifest names a crate that is in
/// `Cargo.lock`. If a wasmtime bump renames one, cargo only warns that the spec matches no
/// package, and the opt-level pin above would stay green over an override that does nothing.
fn every_dev_profile_override_names_a_crate_in_cargo_lock() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    let manifest = std::fs::read_to_string(root.join("Cargo.toml")).unwrap();
    let lock = std::fs::read_to_string(root.join("Cargo.lock")).unwrap();
    let crates: Vec<&str> = manifest
        .lines()
        .map(str::trim)
        .filter_map(|l| l.strip_prefix("[profile.dev.package.")?.strip_suffix(']'))
        .collect();
    assert!(crates.len() >= 3, "harness: found no [profile.dev.package.*] overrides to check: {crates:?}");
    for krate in crates {
        assert!(
            lock.lines().any(|l| l.trim() == format!("name = \"{krate}\"")),
            "root Cargo.toml overrides [profile.dev.package.{krate}], but Cargo.lock has no such package"
        );
    }
}

/// Names a runner a host boots from: the env override or the built artifact.
const RUNNER_NEEDLES: &[&str] =
    &["RESTACT_JS_RUNNER_WASM", "RESTACT_PY_RUNNER_WASM", "js_runner.wasm", "py_runner.wasm"];

/// A working directory picks the runners too: the checkout default is a path relative to the host's cwd
/// (`install_layout.rs` `runner_choice`), so a host started with `current_dir(` boots both runners though no
/// line names one. A spawn that never sets one starts in host/, where that path resolves to nothing.
const CWD_NEEDLE: &str = "current_dir(";

/// Written on a spawn line, or the line above it, that starts a restactd which boots no runner (an offline
/// command, a `sh -c` wrapper), with the reason after the colon; the guard does not count that line as a host spawn.
const OPT_OUT: &str = "no-first-compile-lock:";

/// A suite that boots a runner host but takes no shared first-compile lock, with the one-line reason and a
/// needle the file must still contain for the reason to hold.
struct Exempt {
    file: &'static str,
    reason: &'static str,
    proof: &'static str,
}

const LOCK_EXEMPT: &[Exempt] = &[
    Exempt {
        file: "protocol_misc/no_builtin_site.rs",
        reason: "every spawn's cwd is an empty tempdir, so no checkout runner is found and none boots",
        proof: "cwd.path().join(\"docs\")",
    },
    Exempt {
        file: "boot_config/adr0119_compile_cache_boot.rs",
        reason: "its runner-booting spawns name a private RESTACT_COMPILE_CACHE_DIR, and it measures a cold compile a shared lock would hide",
        proof: ".env_remove(\"XDG_CACHE_HOME\")",
    },
    Exempt {
        file: "worker_isolation/parent_dumpable_1517.rs",
        reason: "its one spawn clears the whole environment and sets a private RESTACT_COMPILE_CACHE_DIR, so it shares nothing with other hosts",
        proof: "cmd.env_clear()",
    },
];

/// What the guard reads from one test source: its code (comments blanked, literals kept) and the counts it compares.
struct Facts {
    code: String,
    /// Lines that name the restactd binary or the test binary as an embedding host (an approximation of spawns: a
    /// second spawn of one named path, or a lock call inside a string literal, is not told apart). A
    /// `compile_child_exe(` line only names the binary for the compile child, and an `OPT_OUT` line is not counted.
    sites: usize,
    locks: usize,
    warmed: usize,
}

fn facts(raw: &str) -> Facts {
    let code = blank_source(raw, true);
    let raw_lines: Vec<&str> = raw.lines().collect();
    let opted_out = |i: usize| raw_lines[i].contains(OPT_OUT) || (i > 0 && raw_lines[i - 1].contains(OPT_OUT));
    let sites = code
        .lines()
        .enumerate()
        .filter(|(i, l)| {
            (l.contains("CARGO_BIN_EXE_restactd") || l.contains("current_exe()"))
                && !l.contains("compile_child_exe(")
                && !opted_out(*i)
        })
        .count();
    Facts { sites, locks: code.matches("first_compile_lock(").count(), warmed: code.matches(".warmed(").count(), code }
}

type Files = std::collections::BTreeMap<String, Facts>;

/// Directory of `from_file` joined with `rel`, relative to host/tests, with `..` and `.` folded.
fn join_norm(from_file: &str, rel: &str) -> String {
    let mut parts: Vec<&str> = from_file.split('/').collect();
    parts.pop();
    for seg in rel.split('/') {
        match seg {
            "." | "" => {}
            ".." => {
                if parts.pop().is_none() {
                    parts.push("..");
                }
            }
            s => parts.push(s),
        }
    }
    parts.join("/")
}

/// The files `name` pulls in with `#[path = "..."]` that are themselves in the scan.
fn path_helpers(name: &str, files: &Files) -> Vec<String> {
    files[name]
        .code
        .lines()
        .map(str::trim)
        .filter(|l| l.starts_with("#[path"))
        .filter_map(|l| l.split('"').nth(1))
        .map(|rel| join_norm(name, rel))
        .filter(|h| files.contains_key(h))
        .collect()
}

fn closure(name: &str, files: &Files) -> Vec<String> {
    let mut seen = vec![name.to_string()];
    let mut i = 0;
    while i < seen.len() {
        for h in path_helpers(&seen[i], files) {
            if !seen.contains(&h) {
                seen.push(h);
            }
        }
        i += 1;
    }
    seen
}

/// Every host spawn of the file is covered by a lock: it includes the helper, takes the lock at least as
/// often as it has spawn lines, and marks a host warm somewhere.
fn takes_lock(f: &Facts) -> bool {
    let has_helper = f.code.lines().any(|l| {
        let t = l.trim();
        (t.starts_with("#[path") && t.contains("shared_compile_cache.rs"))
            || (t.starts_with("use crate::") && t.contains("shared_compile_cache"))
    });
    has_helper && f.locks >= f.sites && f.warmed > 0
}

/// A file with spawns of its own is satisfied by locking each of them; one without is satisfied when every
/// #[path] helper that spawns is.
fn satisfied(name: &str, files: &Files, depth: u32) -> bool {
    if files[name].sites > 0 {
        return takes_lock(&files[name]);
    }
    let spawners: Vec<String> = path_helpers(name, files)
        .into_iter()
        .filter(|h| closure(h, files).iter().any(|c| files[c].sites > 0))
        .collect();
    depth < 8 && !spawners.is_empty() && spawners.iter().all(|h| satisfied(h, files, depth + 1))
}

/// Problems with first-compile-lock coverage over (name relative to host/tests, text) pairs; empty when sound.
/// A file that spawns the host (itself or through a #[path] helper) and names a runner, or sets a working
/// directory (the checkout default runners), must lock each of its own spawns, or sit in `exempt`; a stale
/// exemption is a problem too. The rule counts spawn lines and lock calls rather than pairing them, so a lock
/// taken in the wrong place still satisfies it; the placement is the reviewer's, the count is the guard's.
fn lock_problems(sources: &[(String, String)], exempt: &[Exempt]) -> Vec<String> {
    let files: Files = sources
        .iter()
        .filter(|(n, _)| n != "common/shared_compile_cache.rs" && n != "static_guards/adr0119_compile_cache_static.rs")
        .map(|(n, t)| (n.clone(), facts(t)))
        .collect();
    let needs_lock = |name: &str| {
        let all = closure(name, &files);
        all.iter().any(|c| files[c].sites > 0)
            && all.iter().any(|c| RUNNER_NEEDLES.iter().chain([&CWD_NEEDLE]).any(|n| files[c].code.contains(n)))
    };
    let mut out = Vec::new();
    for name in files.keys() {
        let exempted = exempt.iter().any(|e| e.file == name);
        if needs_lock(name) && !satisfied(name, &files, 0) && !exempted {
            out.push(format!("{name}: boots a runner host on the default compile cache without the first-compile lock at every spawn (restactd#1967)"));
        }
    }
    for e in exempt {
        match files.get(e.file) {
            None => out.push(format!("{}: exemption names a file that does not exist", e.file)),
            Some(f) => {
                if !f.code.contains(e.proof) {
                    out.push(format!(
                        "{}: stale exemption, the file no longer contains {:?} ({})",
                        e.file, e.proof, e.reason
                    ));
                }
                if !needs_lock(e.file) || satisfied(e.file, &files, 0) {
                    out.push(format!(
                        "{}: stale exemption, the file no longer needs one (it takes the lock or boots no runner host)",
                        e.file
                    ));
                }
            }
        }
    }
    out
}

fn host_test_sources() -> Vec<(String, String)> {
    let tests = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests");
    let mut paths = Vec::new();
    rs_files(&tests, &mut paths);
    paths.sort();
    paths
        .into_iter()
        .map(|p| {
            (p.strip_prefix(&tests).unwrap().to_string_lossy().replace('\\', "/"), std::fs::read_to_string(&p).unwrap())
        })
        .collect()
}

fn runner_booting_suites_serialize_their_first_compile() {
    let sources = host_test_sources();
    let helper = &sources
        .iter()
        .find(|(n, _)| n == "common/shared_compile_cache.rs")
        .expect("common/shared_compile_cache.rs, the lock helper")
        .1;
    assert!(helper.contains("pub fn first_compile_lock("), "the helper must expose `first_compile_lock`");
    let problems = lock_problems(&sources, LOCK_EXEMPT);
    assert!(problems.is_empty(), "{}", problems.join("\n"));
}

const SPAWN_NO_LOCK: &str =
    "fn s() { Command::new(env!(\"CARGO_BIN_EXE_restactd\")).env(\"RESTACT_JS_RUNNER_WASM\", r); }";
const SPAWN_LOCKED: &str = "#[path = \"common/shared_compile_cache.rs\"]\nmod shared_compile_cache;\n\
    fn s() { let w = shared_compile_cache::first_compile_lock(&cmd, &r); Command::new(env!(\"CARGO_BIN_EXE_restactd\")).env(\"RESTACT_JS_RUNNER_WASM\", r); w.warmed(&out); }";

fn src(items: &[(&str, &str)]) -> Vec<(String, String)> {
    items.iter().map(|(n, t)| (n.to_string(), t.to_string())).collect()
}

fn lock_rule_flags_a_runner_spawner_without_the_lock() {
    let p = lock_problems(&src(&[("a.rs", SPAWN_NO_LOCK)]), &[]);
    assert_eq!(p.len(), 1, "{p:?}");
    assert!(p[0].starts_with("a.rs:"), "{p:?}");
}

fn lock_rule_passes_a_spawner_that_takes_the_lock() {
    assert!(lock_problems(&src(&[("a.rs", SPAWN_LOCKED)]), &[]).is_empty());
}

fn lock_rule_ignores_commented_needles_and_spawners_without_a_runner() {
    let commented = "// Command::new(env!(\"CARGO_BIN_EXE_restactd\")) RESTACT_JS_RUNNER_WASM\nfn x() {}";
    let no_runner = "fn s() { Command::new(env!(\"CARGO_BIN_EXE_restactd\")); }";
    assert!(lock_problems(&src(&[("a.rs", commented), ("b.rs", no_runner)]), &[]).is_empty());
}

fn lock_rule_accepts_a_suite_whose_spawn_helper_takes_the_lock_and_names_the_unlocked_helper() {
    let caller = "#[path = \"support/host.rs\"]\nmod host;\nconst R: &str = \"RESTACT_JS_RUNNER_WASM\";";
    let ok = lock_problems(&src(&[("a.rs", caller), ("support/host.rs", SPAWN_LOCKED)]), &[]);
    assert!(ok.is_empty(), "{ok:?}");
    let bad = lock_problems(&src(&[("a.rs", caller), ("support/host.rs", SPAWN_NO_LOCK)]), &[]);
    assert_eq!(bad.len(), 2, "the helper and its caller are both named: {bad:?}");
}

fn lock_rule_accepts_an_exempt_suite_and_rejects_a_stale_exemption() {
    let own_dir = "fn s() { Command::new(env!(\"CARGO_BIN_EXE_restactd\")).env(\"RESTACT_JS_RUNNER_WASM\", r).env(\"RESTACT_COMPILE_CACHE_DIR\", d); }";
    let ex = [Exempt { file: "a.rs", reason: "private cache", proof: "RESTACT_COMPILE_CACHE_DIR" }];
    assert!(lock_problems(&src(&[("a.rs", own_dir)]), &ex).is_empty());
    // The reason no longer holds.
    let p = lock_problems(&src(&[("a.rs", SPAWN_NO_LOCK)]), &ex);
    assert!(p.iter().any(|m| m.contains("stale exemption")), "{p:?}");
    // The file now takes the lock, so the exemption is dead weight.
    let locked =
        format!("{SPAWN_LOCKED}// RESTACT_COMPILE_CACHE_DIR\nfn t() {{ let _ = \"RESTACT_COMPILE_CACHE_DIR\"; }}");
    let p = lock_problems(&src(&[("a.rs", &locked)]), &ex);
    assert!(p.iter().any(|m| m.contains("no longer needs")), "{p:?}");
    // The file is gone.
    let p = lock_problems(&src(&[("b.rs", "fn x() {}")]), &ex);
    assert!(p.iter().any(|m| m.contains("does not exist")), "{p:?}");
}

const CWD_SPAWN: &str = "fn s() { Command::new(std::env::current_exe().unwrap()).current_dir(&repo).spawn(); }";
const LOCKED_CWD_SPAWN: &str = "#[path = \"common/shared_compile_cache.rs\"]\nmod shared_compile_cache;\n\
    fn s() { let mut c = Command::new(std::env::current_exe().unwrap()); c.current_dir(&repo); let w = shared_compile_cache::first_compile_lock(&c, &r); c.spawn(); w.warmed(&out); }";

fn lock_rule_flags_a_host_started_in_a_working_directory_though_no_line_names_a_runner() {
    let p = lock_problems(&src(&[("a.rs", CWD_SPAWN)]), &[]);
    assert_eq!(p.len(), 1, "{p:?}");
    let exe = "fn s() { Command::new(env!(\"CARGO_BIN_EXE_restactd\")).current_dir(&repo).spawn(); }";
    assert_eq!(lock_problems(&src(&[("a.rs", exe)]), &[]).len(), 1);
    assert!(lock_problems(&src(&[("a.rs", LOCKED_CWD_SPAWN)]), &[]).is_empty());
    // No working directory, no runner named: it starts in host/, where the checkout default resolves to nothing.
    let plain = "fn s() { Command::new(std::env::current_exe().unwrap()).spawn(); }";
    assert!(lock_problems(&src(&[("a.rs", plain)]), &[]).is_empty());
}

fn lock_rule_wants_a_lock_at_every_spawn_line_of_a_file() {
    let two = "#[path = \"common/shared_compile_cache.rs\"]\nmod shared_compile_cache;\n\
        fn a() { let w = shared_compile_cache::first_compile_lock(&c, &r); Command::new(env!(\"CARGO_BIN_EXE_restactd\")).env(\"RESTACT_JS_RUNNER_WASM\", r); w.warmed(&o); }\n\
        fn b() { Command::new(env!(\"CARGO_BIN_EXE_restactd\")); }";
    let p = lock_problems(&src(&[("a.rs", two)]), &[]);
    assert_eq!(p.len(), 1, "two spawn lines and one lock: {p:?}");
    let both =
        two.replace("fn b() { Command", "fn b() { let _w = shared_compile_cache::first_compile_lock(&c, &r); Command");
    assert!(lock_problems(&src(&[("a.rs", &both)]), &[]).is_empty());
}

fn lock_rule_wants_a_helper_using_suite_to_lock_its_own_spawns() {
    let helper = "#[path = \"support/host.rs\"]\nmod host;\nconst R: &str = \"RESTACT_JS_RUNNER_WASM\";\n\
        fn own() { Command::new(env!(\"CARGO_BIN_EXE_restactd\")).env(\"RESTACT_JS_RUNNER_WASM\", r); }";
    let p = lock_problems(&src(&[("a.rs", helper), ("support/host.rs", SPAWN_LOCKED)]), &[]);
    assert_eq!(p.len(), 1, "{p:?}");
    assert!(p[0].starts_with("a.rs:"), "{p:?}");
}

fn lock_rule_does_not_count_a_lock_named_in_a_trailing_comment() {
    let fake = "#[path = \"common/shared_compile_cache.rs\"]\nmod shared_compile_cache;\n\
        fn s() { Command::new(env!(\"CARGO_BIN_EXE_restactd\")).env(\"RESTACT_JS_RUNNER_WASM\", r); } // first_compile_lock( .warmed(";
    assert_eq!(lock_problems(&src(&[("a.rs", fake)]), &[]).len(), 1);
}

fn lock_rule_skips_an_opted_out_spawn_line_and_a_compile_child_naming() {
    let offline = "#[path = \"common/shared_compile_cache.rs\"]\nmod shared_compile_cache;\n\
        fn run() { // no-first-compile-lock: an offline command\n Command::new(env!(\"CARGO_BIN_EXE_restactd\")); }\n\
        fn b() { let w = shared_compile_cache::first_compile_lock(&c, &r); Command::new(env!(\"CARGO_BIN_EXE_restactd\")).env(\"RESTACT_JS_RUNNER_WASM\", r); w.warmed(&o); }";
    assert!(lock_problems(&src(&[("a.rs", offline)]), &[]).is_empty());
    let above = offline.replace(
        "fn run() { // no-first-compile-lock: an offline command\n",
        "fn run() {\n// no-first-compile-lock: an offline command\n",
    );
    assert!(lock_problems(&src(&[("a.rs", &above)]), &[]).is_empty());
    let unmarked = offline.replace("// no-first-compile-lock: an offline command", "");
    assert_eq!(lock_problems(&src(&[("a.rs", &unmarked)]), &[]).len(), 1);
    let child = "fn b() { HostBuilder::new().compile_child_exe(env!(\"CARGO_BIN_EXE_restactd\")); let _ = \"RESTACT_JS_RUNNER_WASM\"; }";
    assert!(lock_problems(&src(&[("a.rs", child)]), &[]).is_empty(), "naming the compile child is not a spawn");
}

/// An unoptimized sha2 adds about 0.3 s of the compile child's CPU per 10 MiB (restactd#1967); pinned by the manifest, not a timing.
fn the_blob_and_compile_hash_stays_optimized_in_dev_builds() {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../Cargo.toml");
    let manifest = std::fs::read_to_string(&path).unwrap();
    let lvl = dev_profile_opt_level(&manifest, "sha2");
    assert!(
        lvl.is_some_and(|l| l >= 2),
        "root Cargo.toml needs [profile.dev.package.sha2] opt-level >= 2 (found {lvl:?}), beside the cranelift entries; \
         an unoptimized sha2 adds about 0.3 s of CPU to the compile child per 10 MiB blob (restactd#1967)"
    );
}

#[test]
fn adr0119_compile_cache_static_batch_01() {
    batch!(
        wasmtimes_own_cache_is_never_configured,
        only_compile_cache_rs_compiles_components,
        the_host_crate_never_deserializes_compiled_code_and_has_no_unsafe,
        the_host_manifest_still_inherits_the_workspace_lints,
        the_scanner_keeps_production_code_after_a_test_module_declaration_and_block,
        the_scan_covers_production_code_below_an_inline_test_module_in_the_real_sse_rs,
    );
}

#[test]
fn adr0119_compile_cache_static_batch_02() {
    batch!(
        wasmtime_is_built_without_its_cache_feature_in_every_manifest,
        wasmtimes_cache_crate_is_not_in_the_resolved_dependency_graph,
        clippy_forbids_every_direct_component_compile_outside_the_one_allowed_site,
        the_cranelift_compile_path_stays_optimized_in_dev_builds,
        every_dev_profile_override_names_a_crate_in_cargo_lock,
        runner_booting_suites_serialize_their_first_compile,
    );
}

#[test]
fn adr0119_compile_cache_static_batch_03() {
    batch!(
        lock_rule_flags_a_runner_spawner_without_the_lock,
        lock_rule_passes_a_spawner_that_takes_the_lock,
        lock_rule_ignores_commented_needles_and_spawners_without_a_runner,
        lock_rule_accepts_a_suite_whose_spawn_helper_takes_the_lock_and_names_the_unlocked_helper,
        lock_rule_accepts_an_exempt_suite_and_rejects_a_stale_exemption,
        lock_rule_flags_a_host_started_in_a_working_directory_though_no_line_names_a_runner,
    );
}

#[test]
fn adr0119_compile_cache_static_batch_04() {
    batch!(
        lock_rule_wants_a_lock_at_every_spawn_line_of_a_file,
        lock_rule_wants_a_helper_using_suite_to_lock_its_own_spawns,
        lock_rule_does_not_count_a_lock_named_in_a_trailing_comment,
        lock_rule_skips_an_opted_out_spawn_line_and_a_compile_child_naming,
        the_blob_and_compile_hash_stays_optimized_in_dev_builds,
    );
}
