#!/usr/bin/env bash
# Build the two runner components (js_runner.wasm, py_runner.wasm) from the pinned inputs in
# release/versions.env, inside release/build.Dockerfile (stage `runners`). Writes the two files and a
# SHA256SUMS into OUT (default dist/runners), plus the WebAssembly runner pair in OUT/wasm-runner/ with
# its own SHA256SUMS, and prints both sums.
#   RESTACT_RUNNERS_NO_CACHE=1   rebuild every layer (use for the reproducibility double build)
# Usage: build-runners.sh [OUT]
set -euo pipefail
ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
cd "$ROOT"
# shellcheck source=/dev/null
. release/versions.env
OUT="${1:-dist/runners}"
mkdir -p "$OUT"
args=(--platform linux/amd64 --file release/build.Dockerfile --target runners-export --output "type=local,dest=$OUT"
      --build-arg "CARGO_COMPONENT_VERSION=$CARGO_COMPONENT_VERSION"
      --build-arg "WASI_SDK_VERSION=$WASI_SDK_VERSION"
      --build-arg "WASI_SDK_SHA256_X86_64=$WASI_SDK_SHA256_X86_64")
[ -z "${RESTACT_RUNNERS_NO_CACHE:-}" ] || args+=(--no-cache)
DOCKER_BUILDKIT=1 docker build "${args[@]}" .
echo "runners in $OUT:"
cat "$OUT/SHA256SUMS"
echo "wasm-runner in $OUT/wasm-runner:"
cat "$OUT/wasm-runner/SHA256SUMS"
