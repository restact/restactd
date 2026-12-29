#!/usr/bin/env bash
# Self-test of check-fmt-skips-pair: putting the wasm-runner crate back in the manifest list must fail it.
set -uo pipefail
cd "$(git rev-parse --show-toplevel)" || exit 2
: "${FMT_MANIFESTS:?the Makefile passes FMT_MANIFESTS}"

out=$(FMT_MANIFESTS="$FMT_MANIFESTS examples/wasm-runner/Cargo.toml" ./scripts/ci/check-fmt-skips-pair.sh 2>&1); rc=$?
if [ "$rc" -ne 1 ] || ! grep -q 'examples/wasm-runner/src/lib.rs' <<<"$out"; then
  echo "test-fmt-skips-pair: FAIL: with the wasm-runner crate listed the guard gave exit $rc:" >&2
  echo "$out" >&2
  exit 1
fi
echo "test-fmt-skips-pair: ok (a listed wasm-runner crate is refused)"
