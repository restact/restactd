//! Where the two runner components come from. Every test reaches them through here, so a change to
//! the file names or the build output directory touches this module alone.
use std::path::PathBuf;

pub const COMPILER_FILE: &str = "wasm_compiler.wasm";
pub const RUNNER_FILE: &str = "wasm_runner.wasm";

/// `WASM_RUNNER_DIR`, else `examples/wasm-runner/target/wasm-runner`.
pub fn dir() -> PathBuf {
    match std::env::var_os("WASM_RUNNER_DIR") {
        Some(d) if !d.is_empty() => PathBuf::from(d),
        _ => PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../target/wasm-runner"),
    }
}

/// The bytes of one component, or a message that says what to build and where to look.
pub fn load(file: &str) -> Result<Vec<u8>, String> {
    let path = dir().join(file);
    std::fs::read(&path).map_err(|e| {
        format!(
            "wasm-runner component {file} not found at {} ({e}); build the pair into that directory \
             or point WASM_RUNNER_DIR at it",
            path.display()
        )
    })
}
