#!/usr/bin/env bash
# Compile the release binaries natively with the `dist` profile (release.md 4.1): both server flavours,
# the `restact` client (which carries `restact mcp`) and the conformance runner, all `--locked`.
#   build-binaries.sh --out DIR --runners DIR [--commit HEX] [--release-version X.Y.Z]
# DIR receives restactd (slim, default features), restactd-full (openbao,otel,postgres), restact,
# restact-conformance. --runners names the runners' SHA256SUMS, stamped into both servers as
# RESTACT_BUILD_{JS,PY}_RUNNER_SHA (so a tarball's runners are pinned to this build). --release-version
# sets RESTACT_RELEASE_VERSION (must equal the crate version; omitted => the version token is `dev`).
# Run on the host for macOS, and inside the manylinux container by build-linux.sh for Linux.
set -euo pipefail
ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
out=""; runners=""; commit=""; relver=""
while [ $# -gt 0 ]; do
  [ $# -ge 2 ] || { echo "usage: build-binaries.sh --out DIR --runners DIR [--commit HEX] [--release-version X.Y.Z]" >&2; exit 2; }
  case "$1" in --out) out="$2" ;; --runners) runners="$2" ;; --commit) commit="$2" ;; --release-version) relver="$2" ;;
    *) echo "build-binaries.sh: unknown argument $1" >&2; exit 2 ;; esac
  shift 2
done
[ -n "$out" ] && [ -n "$runners" ] || { echo "usage: build-binaries.sh --out DIR --runners DIR [--commit HEX] [--release-version X.Y.Z]" >&2; exit 2; }
sum_of() { awk -v f="$1" '{n=$2; sub(/^\*/,"",n)} n==f{print $1}' "$runners/SHA256SUMS"; }
js="$(sum_of js_runner.wasm)"; py="$(sum_of py_runner.wasm)"
[ -n "$js" ] && [ -n "$py" ] || { echo "build-binaries.sh: $runners/SHA256SUMS lacks js_runner.wasm or py_runner.wasm" >&2; exit 1; }
export RESTACT_BUILD_JS_RUNNER_SHA="$js" RESTACT_BUILD_PY_RUNNER_SHA="$py"
if [ -n "$commit" ]; then export RESTACT_BUILD_COMMIT="$commit"; fi
if [ -n "$relver" ]; then export RESTACT_RELEASE_VERSION="$relver"; else unset RESTACT_RELEASE_VERSION; fi
mkdir -p "$out"
cd "$ROOT"
tdir="${CARGO_TARGET_DIR:-$ROOT/target}"
cb() { echo "==> cargo build --profile dist --locked $*"; cargo build --profile dist --locked "$@"; }
cb -p restactd;                                     cp "$tdir/dist/restactd" "$out/restactd"
cb -p restactd --features openbao,otel,postgres;    cp "$tdir/dist/restactd" "$out/restactd-full"
cb -p restact;                                      cp "$tdir/dist/restact" "$out/restact"
cb -p restact-conformance;                          cp "$tdir/dist/restact-conformance" "$out/restact-conformance"
ls -l "$out"
