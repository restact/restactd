#!/usr/bin/env bash
# Build the four conformance wasm fixtures with cargo-component and copy them into DIR. Runs inside the
# `fixtures` stage of release/build.Dockerfile (cwd /src); build-fixtures.sh is the entry point.
# Usage: fixtures-inner.sh DIR
set -euo pipefail
dir="${1:?usage: fixtures-inner.sh DIR}"
mkdir -p "$dir"
(cd examples/demo && cargo component build --locked --release)
(cd examples/word-count && cargo component build --locked --release)
(cd examples/http-probe && cargo component build --locked --release)
(cd examples/netizen && cargo component build --locked --release --target wasm32-wasip2)
cp examples/demo/target/wasm32-wasip1/release/demo.wasm \
   examples/word-count/target/wasm32-wasip1/release/word_count.wasm \
   examples/http-probe/target/wasm32-wasip1/release/http_probe.wasm \
   examples/netizen/target/wasm32-wasip2/release/netizen.wasm "$dir/"
