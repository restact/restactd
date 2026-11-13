//! `Fingerprint::of` covers `memory_guaranteed_dense_image_size`.
//!
//! The setting sits outside Wasmtime's compatibility hash yet changes the compiled artifact, so two
//! engines that differ only in it must not share cache entries: the fingerprint has to differ.
//!
//! Run with `cargo test -p restact-cwasm --test fingerprint_dense_image`.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use restact_cwasm::Fingerprint;
use wasmtime::{Config, Engine};

fn engine(dense: Option<u64>) -> Engine {
    let mut c = Config::new();
    c.wasm_component_model(true);
    if let Some(n) = dense {
        c.memory_guaranteed_dense_image_size(n);
    }
    Engine::new(&c).expect("engine")
}

#[test]
fn engines_that_differ_only_in_the_dense_image_guarantee_have_different_fingerprints() {
    let one_mib = Fingerprint::of(&engine(Some(1 << 20)));
    let sixteen_mib = Fingerprint::of(&engine(Some(16 << 20)));
    assert_ne!(one_mib, sixteen_mib, "an artifact compiled under 16 MiB must not open under a 1 MiB engine");
    assert_ne!(Fingerprint::of(&engine(Some(0))), one_mib);
}

#[test]
fn the_same_setting_gives_the_same_fingerprint() {
    assert_eq!(Fingerprint::of(&engine(Some(1 << 20))), Fingerprint::of(&engine(Some(1 << 20))));
    assert_eq!(Fingerprint::of(&engine(None)), Fingerprint::of(&engine(Some(16 << 20))), "16 MiB is wasmtime's default");
}
