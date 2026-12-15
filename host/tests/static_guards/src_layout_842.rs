//! Layout guard: test modules live under `src/tests/`, and the crate root declares exactly one
//! test module (`tests`). A new `*_tests.rs` at the top of `src/` or a second `#[cfg(test)] mod`
//! in lib.rs fails here, instead of waiting for a reviewer to notice. Every `.rs` file must also be
//! reached by a `mod` declaration: rustc never reports an undeclared file, so its tests would
//! silently stop running (dropping a line from `src/tests.rs` in a merge is the usual way).

use std::path::PathBuf;

use crate::mod_tree;

fn src() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("src")
}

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

/// True for a `#[cfg(...)]` attribute whose predicate names `test` (`cfg(test)`, `cfg(all(test, feature = "x"))`).
fn is_test_cfg(attr: &str) -> bool {
    attr.starts_with("#[cfg(") && attr.split(|c: char| !(c.is_alphanumeric() || c == '_')).any(|t| t == "test")
}

/// `Some(name)` when the line declares a module, after any same-line attributes and a `pub`/`pub(crate)` prefix.
fn mod_name(line: &str) -> Option<&str> {
    let mut rest = line;
    while rest.starts_with("#[") {
        rest = rest[rest.find(']')? + 1..].trim_start();
    }
    let rest = rest.strip_prefix("pub(crate) ").or_else(|| rest.strip_prefix("pub ")).unwrap_or(rest);
    let name = rest.strip_prefix("mod ")?;
    Some(name.split([';', ' ', '{']).next().unwrap_or(""))
}

fn test_gated_mods(text: &str) -> Vec<&str> {
    let lines: Vec<&str> = text.lines().map(str::trim).collect();
    let mut out = Vec::new();
    for (i, line) in lines.iter().enumerate() {
        let Some(name) = mod_name(line) else { continue };
        // The test cfg is on this line or on an attribute, doc or plain comment line directly above it.
        let same_line = line
            .split_inclusive(']')
            .take_while(|p| p.trim_start().starts_with("#["))
            .any(|p| is_test_cfg(p.trim_start()));
        let above =
            lines[..i].iter().rev().take_while(|p| p.starts_with("#[") || p.starts_with("//")).any(|p| is_test_cfg(p));
        if same_line || above {
            out.push(name);
        }
    }
    out
}

fn lib_rs_declares_exactly_one_cfg_test_mod() {
    let text = std::fs::read_to_string(src().join("lib.rs")).expect("read src/lib.rs");
    assert_eq!(test_gated_mods(&text), ["tests"], "lib.rs must declare only `#[cfg(test)] mod tests;`");
}

fn the_guard_sees_every_shape_of_test_gate() {
    let shapes = [
        "#[cfg(test)]\nmod a;",
        "#[cfg(all(test, feature = \"postgres\"))] mod b;",
        "#[cfg(test)]\n// why\nmod c;",
        "#[cfg(all(test, feature = \"postgres\"))]\npub(crate) mod d {",
    ];
    for (shape, want) in shapes.iter().zip(["a", "b", "c", "d"]) {
        assert_eq!(test_gated_mods(shape), [want], "not recognised as test-gated: {shape}");
    }
    assert!(test_gated_mods("#[cfg(feature = \"testing\")]\nmod e;").is_empty());
    assert!(test_gated_mods("mod f;").is_empty());
}

fn every_src_file_is_declared_by_a_mod() {
    // A src file reached only from an integration test (`#[path]`) is compiled there, so it counts.
    let manifest = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let roots = mod_tree::integration_roots(&manifest.join("tests"));
    let problems = mod_tree::orphans(&src(), &roots);
    assert!(
        problems.is_empty(),
        "declare each file in its parent module (a `mod` line, or `src/tests.rs` for a test module), or delete it:\n{}",
        problems.join("\n")
    );
}

fn every_file_of_the_support_crates_is_declared_by_a_mod() {
    // cwasm is a workspace member; the sdk and the examples (both runner TCBs) are outside it, but a walk needs no build.
    let manifest = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let mut dirs = vec![manifest.join("cwasm/src"), manifest.join("../sdk/rust/src")];
    let examples = manifest.join("../examples");
    dirs.extend(
        std::fs::read_dir(&examples)
            .expect("read examples/")
            .filter_map(Result::ok)
            .map(|e| e.path().join("src"))
            .filter(|p| p.is_dir()),
    );
    assert!(dirs.len() > 10, "expected cwasm, the sdk and the examples: {dirs:?}");
    let problems: Vec<String> = dirs
        .iter()
        .flat_map(|d| mod_tree::orphans(d, &[]).into_iter().map(move |p| format!("{}: {p}", d.display())))
        .collect();
    assert!(problems.is_empty(), "declare each file in its parent module, or delete it:\n{}", problems.join("\n"));
}

/// A `.rs` file in a dir-module test crate that its `main.rs` never declares compiles into nothing, so the
/// cases it holds stop running without a failure. Every integration-test dir of the workspace's
/// host, conformance, sdk and example-harness crates is scanned from its test roots.
fn every_test_file_is_declared_by_a_mod() {
    let manifest = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let mut dirs =
        vec![manifest.join("tests"), manifest.join("../conformance/tests"), manifest.join("../sdk/rust/tests")];
    let examples = manifest.join("../examples");
    dirs.extend(
        std::fs::read_dir(&examples)
            .expect("read examples/")
            .filter_map(Result::ok)
            .map(|e| e.path().join("harness/tests"))
            .filter(|p| p.is_dir()),
    );
    assert!(
        dirs.iter().all(|d| d.is_dir()) && dirs.len() >= 4,
        "expected the host, conformance and sdk test dirs and a harness: {dirs:?}"
    );
    let problems: Vec<String> = dirs
        .iter()
        .flat_map(|d| {
            mod_tree::orphans(d, &mod_tree::integration_roots(d))
                .into_iter()
                .map(move |p| format!("{}: {p}", d.display()))
        })
        .collect();
    assert!(
        problems.is_empty(),
        "declare each file in its test crate's main.rs, or delete it:\n{}",
        problems.join("\n")
    );
}

fn the_orphan_scan_flags_what_it_should() {
    mod_tree::self_check().expect("fixture io");
}

#[test]
fn src_layout_842_batch_01() {
    batch!(
        no_tests_file_sits_directly_under_src,
        lib_rs_declares_exactly_one_cfg_test_mod,
        the_guard_sees_every_shape_of_test_gate,
        every_src_file_is_declared_by_a_mod,
        every_file_of_the_support_crates_is_declared_by_a_mod,
        every_test_file_is_declared_by_a_mod,
        the_orphan_scan_flags_what_it_should,
    );
}
