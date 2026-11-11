#!/usr/bin/env bash
# Build the wasm-runner pair (ADR-0162): the compiler component (Cranelift, VALIDATE) and the
# runtime component (no Cranelift, RUN), both from examples/wasm-runner, with plain cargo.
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

cargo build --locked --release --target wasm32-wasip2
cp "$BUILT" "$OUT/wasm_compiler.wasm"
# The runner holds the inner verb's linear memory inside its own, so its memory must reach
# MAX_INNER_MEMORY (512 MiB) plus its own use (about 2.3x the artifact, 1x the input, a few MiB of
# state: 64 MiB covers a 10 MiB artifact with a 12 MiB input and output). 576 MiB, a page multiple.
cargo rustc --locked --release --target wasm32-wasip2 --no-default-features -- -C link-arg=--max-memory=603979776
cp "$BUILT" "$OUT/wasm_runner.wasm"

for f in wasm_compiler.wasm wasm_runner.wasm; do
  if command -v sha256sum >/dev/null 2>&1; then sum="$(sha256sum "$OUT/$f")"; else sum="$(shasum -a 256 "$OUT/$f")"; fi
  echo "built: examples/wasm-runner/target/wasm-runner/$f ($(wc -c <"$OUT/$f") bytes)"
  echo "sha256: ${sum%% *}  $f"
done
