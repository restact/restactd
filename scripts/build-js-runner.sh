#!/usr/bin/env bash
# Build the embedded-QuickJS JS runner component (ADR-0024).
#
# ONE trusted artifact, reused for every `text/javascript` verb: the host stores
# a user's JavaScript as the verb's source and interprets it through this runner
# (no per-upload compilation). Kept separate from build-examples.sh because the
# rquickjs `bundled` build fetches a WASI SDK and compiles QuickJS from C — it is
# heavier and network-dependent. A fresh checkout that skips this just starts
# without the JavaScript tier (discovery omits it; PUT text/javascript -> 415).
#
# Requires cargo-component + the wasm32-wasip2 target (see scripts/bootstrap.sh).
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT/examples/js-runner"
cargo component build --release --target wasm32-wasip2
echo "built: examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm"
echo "(set RESTACT_JS_RUNNER_WASM to override the bootstrap path)"
