#!/usr/bin/env bash
# Build the eight conformance wasm fixtures and copy them into DIR: the five cargo-component examples and the three restact-sdk
# examples (plain cargo, wasm32-wasip2). Runs inside the `fixtures` stage of release/build.Dockerfile (cwd /src);
# build-fixtures.sh is the entry point.
# Usage: fixtures-inner.sh DIR
set -euo pipefail
dir="${1:?usage: fixtures-inner.sh DIR}"
mkdir -p "$dir"
(cd examples/demo && cargo component build --locked --release)
(cd examples/word-count && cargo component build --locked --release)
(cd examples/http-probe && cargo component build --locked --release)
(cd examples/http-probe-query && cargo component build --locked --release)
(cd examples/netizen && cargo component build --locked --release --target wasm32-wasip2)
(cd examples/obj-probe-wscope-sdk && cargo build --locked --release --target wasm32-wasip2)
(cd examples/obj-probe-sdk && cargo build --locked --release --target wasm32-wasip2)
(cd examples/bytes-sdk && cargo build --locked --release --target wasm32-wasip2)
cp examples/demo/target/wasm32-wasip1/release/demo.wasm \
   examples/word-count/target/wasm32-wasip1/release/word_count.wasm \
   examples/http-probe/target/wasm32-wasip1/release/http_probe.wasm \
   examples/http-probe-query/target/wasm32-wasip1/release/http_probe_query.wasm \
   examples/netizen/target/wasm32-wasip2/release/netizen.wasm \
   examples/obj-probe-wscope-sdk/target/wasm32-wasip2/release/obj_probe_wscope_sdk.wasm \
   examples/obj-probe-sdk/target/wasm32-wasip2/release/obj_probe_sdk.wasm \
   examples/bytes-sdk/target/wasm32-wasip2/release/bytes_sdk.wasm "$dir/"
