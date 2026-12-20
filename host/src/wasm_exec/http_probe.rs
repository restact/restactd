//! The HTTP-verb probe component the in-crate tests install, built by `scripts/build-examples.sh`.

const PROBE_REL: &str = "../examples/http-probe/target/wasm32-wasip1/release/http_probe.wasm";

pub(crate) fn probe_bytes() -> Vec<u8> {
    let p = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(PROBE_REL);
    std::fs::read(&p).unwrap_or_else(|e| {
        panic!("examples/http-probe is not built ({}: {e}): run `scripts/build-examples.sh`", p.display())
    })
}

/// The probe that also sends the ops `verb-http-handler` does not imply (`publish`, `set-bytes-at`, `set-at-if`,
/// `remove`, `remove-at`, `request.query`): the host tests that need them install it, the conformance fixture never does.
const GATED_PROBE_REL: &str = "../examples/http-probe-gated/target/wasm32-wasip1/release/http_probe_gated.wasm";

pub(crate) fn gated_probe_bytes() -> Vec<u8> {
    let p = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(GATED_PROBE_REL);
    std::fs::read(&p).unwrap_or_else(|e| {
        panic!("examples/http-probe-gated is not built ({}: {e}): run `scripts/build-examples.sh`", p.display())
    })
}

/// The probe that also reads `request.query` and `query-all`: the conformance fixture of the `verb-http-query` checks.
const QUERY_PROBE_REL: &str = "../examples/http-probe-query/target/wasm32-wasip1/release/http_probe_query.wasm";

pub(crate) fn query_probe_bytes() -> Vec<u8> {
    let p = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(QUERY_PROBE_REL);
    std::fs::read(&p).unwrap_or_else(|e| {
        panic!("examples/http-probe-query is not built ({}: {e}): run `scripts/build-examples.sh`", p.display())
    })
}
