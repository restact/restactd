//! Two fresh compiler instances give the same artifact bytes whatever their clocks and random
//! seeds are (ADR-0162 D10).
use wasm_runner_harness::fixtures;
use wasm_runner_harness::frame::sha256;
use wasm_runner_harness::{Env, Pair};

#[test]
fn fresh_compilers_under_different_seeds_and_clocks_give_identical_artifacts() {
    let a = Env { seed: 1, wall_ns: 1_700_000_000_000_000_000, mono_ns: 1_000_000_000, ..Env::default() };
    let b = Env { seed: 0xdead_beef, wall_ns: 1_900_000_000_000_000_000, mono_ns: 77_000_000_000, ..Env::default() };
    for (name, wasm) in [
        ("demo", fixtures::demo()),
        ("word_count", fixtures::word_count()),
        ("probe", fixtures::probe()),
        ("http_probe", fixtures::http_probe()),
        ("padded", fixtures::padded_by_data(100_000)),
    ] {
        let one = Pair::get().validate_in(&wasm, &a).unwrap_or_else(|e| panic!("{name}: {}: {}", e.code, e.message));
        let two = Pair::get().validate_in(&wasm, &b).unwrap_or_else(|e| panic!("{name}: {}: {}", e.code, e.message));
        assert!(one.artifact == two.artifact, "{name}: the artifact differs between two compiler instances");
        assert_eq!(one.sha256, two.sha256, "{name}");
        assert_eq!(one.sha256, sha256(&one.artifact), "{name}: the envelope hash is not the sha256 of its artifact");
        assert_eq!(one.imports, two.imports, "{name}");
    }
}
