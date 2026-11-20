#!/usr/bin/env bash
# Build the wasm-runner pair inside the release container and write DIR/{wasm_compiler.wasm,
# wasm_runner.wasm, wasm-runner.json, SHA256SUMS}. Run from the source root, with cargo on PATH.
# SHA256SUMS is written from inside DIR with bare names in C-locale order, so `sha256sum -c` passes
# in any copy of the directory; the two wasm names are fixed because jco names its core modules after them.
set -euo pipefail
export LC_ALL=C
DIR="${1:?usage: wasm-runner-inner.sh DIR}"
MANIFEST=examples/wasm-runner/Cargo.toml
BUILT=examples/wasm-runner/target/wasm32-wasip2/release/wasm_runner.wasm
mkdir -p "$DIR"

# Both builds write the same cdylib name, so each output is copied before the next build.
# 1024 MiB: restactd's default compile ceiling (ADR-0162 D12).
cargo rustc --locked --release --target wasm32-wasip2 --manifest-path "$MANIFEST" -- -C link-arg=--max-memory=1073741824
cp "$BUILT" "$DIR/wasm_compiler.wasm"
# 2112 MiB: inner memory's doubling growth peaks under 4 x MAX_INNER_MEMORY, plus 64 MiB of the runner's own.
cargo rustc --locked --release --target wasm32-wasip2 --manifest-path "$MANIFEST" --no-default-features -- -C link-arg=--max-memory=2214592512
cp "$BUILT" "$DIR/wasm_runner.wasm"
cp examples/wasm-runner/wasm-runner.json "$DIR/wasm-runner.json"
cd "$DIR"
sha256sum wasm-runner.json wasm_compiler.wasm wasm_runner.wasm > SHA256SUMS
