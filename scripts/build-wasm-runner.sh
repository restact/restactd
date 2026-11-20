#!/usr/bin/env bash
# Build the wasm-runner pair (ADR-0162): the compiler component (Cranelift, VALIDATE) and the
# runtime component (no Cranelift, RUN), both from examples/wasm-runner, with cargo.
#
# Both builds write the same cdylib file name, so each output is copied, renamed, into
# examples/wasm-runner/target/wasm-runner/ before the next build starts. The sha256 of each is printed.
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
CRATE="$ROOT/examples/wasm-runner"
OUT="$CRATE/target/wasm-runner"
BUILT="$CRATE/target/wasm32-wasip2/release/wasm_runner.wasm"

cd "$CRATE"
rustc --version
rm -rf "$OUT"
mkdir -p "$OUT"

# 1024 MiB: restactd's default compile ceiling (ADR-0162 D12).
cargo rustc --locked --release --target wasm32-wasip2 -- -C link-arg=--max-memory=1073741824
cp "$BUILT" "$OUT/wasm_compiler.wasm"
# 2112 MiB: inner memory's doubling growth peaks under 4 x MAX_INNER_MEMORY, plus 64 MiB of the runner's own (ADR-0162 D12).
cargo rustc --locked --release --target wasm32-wasip2 --no-default-features -- -C link-arg=--max-memory=2214592512
cp "$BUILT" "$OUT/wasm_runner.wasm"

for f in wasm_compiler.wasm wasm_runner.wasm; do
  if command -v sha256sum >/dev/null 2>&1; then sum="$(sha256sum "$OUT/$f")"; else sum="$(shasum -a 256 "$OUT/$f")"; fi
  echo "built: examples/wasm-runner/target/wasm-runner/$f ($(wc -c <"$OUT/$f") bytes)"
  echo "sha256: ${sum%% *}  $f"
done
