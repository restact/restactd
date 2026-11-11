//! Layout guard: test modules live under `src/tests/`, and the crate root declares exactly one
//! test module (`tests`). A new `*_tests.rs` at the top of `src/` or a second `#[cfg(test)] mod`
//! in lib.rs fails here, instead of waiting for a reviewer to notice.

use std::path::PathBuf;

fn src() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("src")
}

#[test]
fn no_tests_file_sits_directly_under_src() {
    let mut stray: Vec<String> = std::fs::read_dir(src())
        .expect("read src/")
        .filter_map(Result::ok)
        .filter(|e| e.path().is_file())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n.ends_with("_tests.rs"))
        .collect();
    stray.sort();
    assert!(stray.is_empty(), "move these under src/tests/ and declare them in src/tests.rs: {stray:?}");
}

/// `Some(name)` when the trimmed line declares a module, with any `pub`/`pub(crate)` prefix.
fn mod_name(line: &str) -> Option<&str> {
    let rest = line.strip_prefix("#[cfg(test)]").map_or(line, str::trim_start);
    let rest = rest.strip_prefix("pub(crate) ").or_else(|| rest.strip_prefix("pub ")).unwrap_or(rest);
    let name = rest.strip_prefix("mod ")?;
    Some(name.split([';', ' ', '{']).next().unwrap_or(""))
}

#[test]
fn lib_rs_declares_exactly_one_cfg_test_mod() {
    let text = std::fs::read_to_string(src().join("lib.rs")).expect("read src/lib.rs");
    let lines: Vec<&str> = text.lines().map(str::trim).collect();
    let mut test_mods: Vec<&str> = Vec::new();
    for (i, line) in lines.iter().enumerate() {
        let Some(name) = mod_name(line) else { continue };
        // The `#[cfg(test)]` is on this line or on an attribute/doc line directly above it.
        let gated = line.starts_with("#[cfg(test)]")
            || lines[..i].iter().rev().take_while(|p| p.starts_with("#[") || p.starts_with("///")).any(|p| *p == "#[cfg(test)]");
        if gated {
            test_mods.push(name);
        }
    }
    assert_eq!(test_mods, ["tests"], "lib.rs must declare only `#[cfg(test)] mod tests;`");
}
