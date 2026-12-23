#!/usr/bin/env bash
# Build the eight conformance wasm fixtures (demo.wasm, word_count.wasm, netizen.wasm, http_probe.wasm, http_probe_query.wasm, obj_probe_wscope_sdk.wasm,
# obj_probe_sdk.wasm, bytes_sdk.wasm) and copy counter.js next to them, into OUT (default dist/fixtures). They are target-independent, so one build serves every
# conformance tarball. On Linux with Docker they are built in release/build.Dockerfile (stage `fixtures`, the
# same pinned toolchain as the runners); otherwise natively with cargo-component and the wasm32-wasip2 target (macOS).
# Usage: build-fixtures.sh [OUT]
set -euo pipefail
ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
cd "$ROOT"
OUT="${1:-dist/fixtures}"
mkdir -p "$OUT"
if [ "$(uname -s)" = Linux ] && command -v docker >/dev/null 2>&1; then
  # shellcheck source=/dev/null
  . release/versions.env
  DOCKER_BUILDKIT=1 docker build --platform linux/amd64 --file release/build.Dockerfile --target fixtures-export \
    --output "type=local,dest=$OUT" \
    --build-arg "CARGO_COMPONENT_VERSION=$CARGO_COMPONENT_VERSION" --build-arg "WASI_SDK_VERSION=$WASI_SDK_VERSION" \
    --build-arg "WASI_SDK_SHA256_X86_64=$WASI_SDK_SHA256_X86_64" .
else
  command -v cargo-component >/dev/null 2>&1 || { echo "build-fixtures.sh: cargo-component is required (./scripts/bootstrap.sh installs the pinned version)" >&2; exit 1; }
  bash scripts/release/fixtures-inner.sh "$OUT"
fi
cp examples/playground/examples/counter.js "$OUT/counter.js"
ls -l "$OUT"
