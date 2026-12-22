// Declares the linear-memory maximum on the runner's exported memory so an embedder with no store
// limiter stops a runaway call at this size (ADR-0171 D9). The value is pinned by
// `js_heap_cap_tests.rs`, which reads it back from the built artifact.
const MAX_MEMORY_BYTES: u64 = 160 * 1024 * 1024;

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    // Native builds (unit tests, clippy) link no wasm memory.
    if std::env::var("CARGO_CFG_TARGET_ARCH").as_deref() == Ok("wasm32") {
        println!("cargo:rustc-link-arg-cdylib=--max-memory={MAX_MEMORY_BYTES}");
    }
}
