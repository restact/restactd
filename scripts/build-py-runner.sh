#!/usr/bin/env bash
# Build the embedded-monty Python runner component (ADR-0025).
#
# ONE trusted artifact, reused for every `text/x-python` verb: the host stores a
# user's Python as the verb's source and interprets it through this runner (no
# per-upload compilation). Unlike build-js-runner.sh this is PURE RUST — no
# WASI-SDK / C cross-compile — but the first build fetches the pinned monty git
# dependency (and the Ruff parser fork it vendors), so it is network-dependent.
# A fresh checkout that skips this just starts without the Python tier (discovery
# omits it; PUT text/x-python -> 415).
#
# Requires cargo-component + the wasm32-wasip2 target (see scripts/bootstrap.sh).
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT/examples/py-runner"
cargo component build --release --target wasm32-wasip2

WASM="target/wasm32-wasip2/release/py_runner.wasm"
# NOTE: no wasm-opt pass — Binaryen does not yet support wasm *components*
# (WebAssembly/binaryen#6728), and the release profile (opt-level="z" + LTO +
# strip) already does the size reduction.

echo "built: examples/py-runner/$WASM"
if command -v shasum >/dev/null 2>&1; then
  echo "sha256: $(shasum -a 256 "$WASM" | cut -d' ' -f1)  (pin via RESTACT_PY_RUNNER_SHA)"
fi
echo "(set RESTACT_PY_RUNNER_WASM to override the bootstrap path)"
