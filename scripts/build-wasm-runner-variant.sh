#!/usr/bin/env bash
# Build the wasm-runner's compiler component without its pool-parity check, so that the calibration can
# measure what the check costs (`translation_cost` in calibration/results.json). For measuring only: the
# variant accepts components that restactd refuses.
#
# The check has no switch in the crate, so this removes its one call from a copy of the tracked sources and
# runs build-wasm-runner.sh in the copy, which gives the variant the flags of the real build. The copy lives
# under target/, where rustup still finds the repository's toolchain file.
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
TARGET="$ROOT/examples/wasm-runner/target"
COPY="$TARGET/no-pool-parity-src"
OUT="$TARGET/wasm-runner-no-pool-parity"
CALL='    pool_parity::check(bytes)?;'

cd "$ROOT"
rm -rf "$COPY" "$OUT"
mkdir -p "$COPY" "$OUT"
git ls-files -z -- examples/wasm-runner wit host/src/wasm_exec/component_count.rs scripts/build-wasm-runner.sh |
  tar --null -T - -cf - | tar -xf - -C "$COPY"

compile="$COPY/examples/wasm-runner/src/compile.rs"
found="$(grep -cxF -- "$CALL" "$compile" || true)"
if [ "$found" != 1 ]; then
  echo "build-wasm-runner-variant: expected the pool-parity call once in src/compile.rs, found it $found times; update CALL" >&2
  exit 1
fi
grep -vxF -- "$CALL" "$compile" >"$compile.new"
mv "$compile.new" "$compile"

# Its output names the real pair's files, so only cargo's messages, on stderr, are shown.
"$COPY/scripts/build-wasm-runner.sh" >/dev/null
cp "$COPY/examples/wasm-runner/target/wasm-runner/wasm_compiler.wasm" "$OUT/"
if command -v sha256sum >/dev/null 2>&1; then sum="$(sha256sum "$OUT/wasm_compiler.wasm")"; else sum="$(shasum -a 256 "$OUT/wasm_compiler.wasm")"; fi
echo "built the variant: examples/wasm-runner/target/wasm-runner-no-pool-parity/wasm_compiler.wasm (no pool-parity check)"
echo "sha256: ${sum%% *}"
