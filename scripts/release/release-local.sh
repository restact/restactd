#!/usr/bin/env bash
# Build the release tarballs on this machine (make release-local VERSION=x.y.z), release.md 4.1, 16.1.
#   release-local.sh VERSION      VERSION is the crate version (e.g. 0.1.0), a nightly label of it (see build-target.sh) or a `*-dev` label (e.g. 0.0.0-dev)
# Writes into dist/ (override: OUT=dir):
#   restactd-vV-T.tar.gz  restactd-full-vV-T.tar.gz  restact-vV-T.tar.gz  restact-conformance-vV-T.tar.gz
#   restactd-runners-vV.tar.gz  checksums.txt  assets/ (the tarballs hard-linked, where the verify stage runs)
# The per-target build is scripts/release/build-target.sh (binaries, the four tarballs, the smoke), the same script the
# release workflow's build legs run. Then the verify stage runs the scripts the workflow's verify job runs: checksums.sh
# (the exact asset set, written as checksums.txt; Linux x86_64 only, the one target a local run can complete),
# check-calibrated-pair.sh --warn (the wasm-runner pair against the calibration), the third-party notices (make check-notices first,
# before anything builds; make notices-verify after packing on Linux, or the graph check on a Mac), notes.sh (the release notes render) and update-restact-pins.sh --checksums-file, the pins parse (only when all three targets are present, which a local run never has).
#   Linux x86_64:  binaries are built in the pinned manylinux_2_28 container (needs Docker) and every ELF is
#                  checked against the glibc 2.28 floor. Runners and fixtures come from Docker builds too.
#   Linux aarch64: binaries are built natively in the aarch64 manylinux_2_28 container (no emulation, no cross build) with the
#                  same glibc floor. Runners and fixtures are x86_64 builds (the runner wasm bytes are the x86_64-built ones), so
#                  name them as on macOS: RUNNERS_TARBALL or RUNNERS_DIR, and FIXTURES_DIR.
#   macOS:         binaries are built natively (`cargo build --profile dist`), no Docker. Fixtures build natively
#                  too when cargo-component is installed (and the wasm32-wasip2 target, for the three SDK fixtures). Runners are built on Linux only, so name them: RUNNERS_TARBALL=<restactd-runners-v*.tar.gz> (or RUNNERS_DIR=<dir
#                  with js_runner.wasm py_runner.wasm SHA256SUMS wasm-runner/>); FIXTURES_DIR=<dir with demo.wasm word_count.wasm
#                  netizen.wasm http_probe.wasm http_probe_query.wasm obj_probe_wscope_sdk.wasm obj_probe_sdk.wasm bytes_sdk.wasm counter.js> skips the fixture build, e.g. unpacked from a Linux build's conformance tarball.
# A *-dev VERSION builds without RESTACT_RELEASE_VERSION (the version token is `dev`). Any other VERSION must be the
# crate version in Cargo.toml, as the build requires, or a nightly label of it. Env: RESTACT_TEST_PORT (smoke port), SKIP_SMOKE=1, IMAGES=1 (then build the slim and -full images from the tarballs, scripts/release/images-local.sh;
# Linux x86_64, OUT=dist).
set -euo pipefail
ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
cd "$ROOT"
V="${1:-}"
case "$V" in ''|v*|*[!0-9A-Za-z.+-]*) echo "usage: release-local.sh VERSION   (no leading v, e.g. 0.1.0 or 0.0.0-dev)" >&2; exit 2 ;; esac
OUT="${OUT:-$ROOT/dist}"; mkdir -p "$OUT"; OUT="$(cd "$OUT" && pwd)"
os="$(uname -s)"; arch="$(uname -m)"
case "$os:$arch" in
  Linux:x86_64) T=x86_64-unknown-linux-gnu ;;
  Linux:aarch64|Linux:arm64) T=aarch64-unknown-linux-gnu ;;
  Darwin:arm64) T=aarch64-apple-darwin ;;
  Darwin:x86_64) T=x86_64-apple-darwin ;;
  *) echo "release-local: unsupported build host $os $arch" >&2; exit 2 ;;
esac
bash scripts/release/build-target.sh --check "$T" "$V" || exit $?   # a bad VERSION fails now, not after the runners build
make check-notices   # stale or missing third-party notices fail now, not after the builds
SOURCE_DATE_EPOCH="${SOURCE_DATE_EPOCH:-$(git log -1 --format=%ct)}"; export SOURCE_DATE_EPOCH
step() { printf '\033[1;34m==>\033[0m %s\n' "$*"; }

# ---- runners -------------------------------------------------------------------------------------
if [ -n "${RUNNERS_TARBALL:-}" ]; then
  RUNNERS_DIR="$OUT/runners-in"; rm -rf "$RUNNERS_DIR"; mkdir -p "$RUNNERS_DIR/x"
  tar -xzf "$RUNNERS_TARBALL" -C "$RUNNERS_DIR/x"
  for d in "$RUNNERS_DIR"/x/*/share/restactd/runners; do mv "$d"/* "$RUNNERS_DIR/"; done
  rm -rf "$RUNNERS_DIR/x"
elif [ -z "${RUNNERS_DIR:-}" ]; then
  [ "$os:$arch" = Linux:x86_64 ] || { echo "release-local: on $os $arch set RUNNERS_TARBALL or RUNNERS_DIR (runners are built on Linux x86_64)" >&2; exit 2; }
  step "runners (Docker)"; bash scripts/release/build-runners.sh "$OUT/runners"; RUNNERS_DIR="$OUT/runners"
fi
for f in js_runner.wasm py_runner.wasm SHA256SUMS wasm-runner/SHA256SUMS; do [ -s "$RUNNERS_DIR/$f" ] || { echo "release-local: $RUNNERS_DIR/$f missing" >&2; exit 1; }; done
# ---- fixtures ------------------------------------------------------------------------------------
if [ -z "${FIXTURES_DIR:-}" ] && [ "$os" = Linux ] && [ "$arch" != x86_64 ]; then
  echo "release-local: on Linux $arch set FIXTURES_DIR (fixtures are built on Linux x86_64; unpack a conformance tarball's share/restact-conformance/fixtures)" >&2; exit 2
fi
if [ -z "${FIXTURES_DIR:-}" ]; then step "conformance fixtures"; bash scripts/release/build-fixtures.sh "$OUT/fixtures"; FIXTURES_DIR="$OUT/fixtures"; fi
# ---- binaries, the four per-target tarballs, the smoke ---------------------------------------------
find "$OUT" -maxdepth 1 -name '*.tar.gz' -delete
rm -rf "$OUT/assets" "$OUT/SHA256SUMS"
export RUNNERS_DIR FIXTURES_DIR OUT
bash scripts/release/build-target.sh "$T" "$V"
# ---- the runners tarball (packed once, whatever the targets) ----------------------------------------
step "runners tarball"
bash scripts/release/package.sh --product restactd-runners --version "v$V" --out "$OUT" --runners "$RUNNERS_DIR" --docs "$ROOT" --notices release/notices >/dev/null
# The committed notices must be what the generator writes now (Linux has the toolchain; the Mac checks its graph).
if [ "$os" = Linux ]; then step "third-party notices (regenerate and compare)"; make notices-verify
else step "third-party notices (graph)"; make notices-graph-check TARGET="$T"; fi
# ---- verify: the workflow's verify job, through the same scripts --------------------------------------
step "verify"
mkdir -p "$OUT/assets"
for f in "$OUT"/*.tar.gz; do ln -f "$f" "$OUT/assets/$(basename "$f")" 2>/dev/null || cp "$f" "$OUT/assets/$(basename "$f")"; done
if [ "$T" = x86_64-unknown-linux-gnu ]; then
  bash scripts/release/checksums.sh --x86-only "$OUT/assets" "$V"
  cp "$OUT/assets/checksums.txt" "$OUT/checksums.txt"
  cat "$OUT/checksums.txt"
else
  echo "release-local: checksums.sh needs the whole asset set of a target; only x86_64-unknown-linux-gnu can complete one locally (skipped on $T)"
fi
bash scripts/release/check-calibrated-pair.sh --warn --sums "$RUNNERS_DIR/wasm-runner/SHA256SUMS" --results examples/wasm-runner/calibration/results.json
bash scripts/release/notes.sh --tag "v$V" --runner-sums "$RUNNERS_DIR/SHA256SUMS" --wasm-runner-sums "$RUNNERS_DIR/wasm-runner/SHA256SUMS" --no-images --dispatch >/dev/null
if [ -f "$OUT/assets/checksums.txt" ] && [ "$(ls "$OUT"/assets/restact-v"${V}"-*.tar.gz 2>/dev/null | wc -l)" -eq 3 ]; then
  plugins/tools/update-restact-pins.sh "v$V" --rev "$(git rev-parse HEAD)" --checksums-file "$OUT/assets/checksums.txt" --pins-file "$OUT/restact-pins.env"
else
  echo "release-local: the pins parse (update-restact-pins.sh) needs checksums.txt and the restact tarball of all three targets (skipped)"
fi
if [ -n "${IMAGES:-}" ]; then
  [ "$OUT" = "$ROOT/dist" ] || { echo "release-local: IMAGES=1 needs OUT=dist" >&2; exit 2; }
  step "release images (linux/amd64)"; bash scripts/release/images-local.sh "$V"
fi
step "release-local $V done: $OUT"
