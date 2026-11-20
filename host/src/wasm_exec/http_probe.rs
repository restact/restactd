//! The HTTP-verb probe component the in-crate tests install, built by `scripts/build-examples.sh`.

const PROBE_REL: &str = "../examples/http-probe/target/wasm32-wasip1/release/http_probe.wasm";

pub(crate) fn probe_bytes() -> Vec<u8> {
    let p = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(PROBE_REL);
    std::fs::read(&p).unwrap_or_else(|e| {
        panic!("examples/http-probe is not built ({}: {e}): run `scripts/build-examples.sh`", p.display())
    })
}
