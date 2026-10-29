#!/usr/bin/env bash
# Build the release tarballs on this machine (make release-local VERSION=x.y.z), release.md 4.1, 16.1.
#   release-local.sh VERSION      VERSION is the crate version (e.g. 0.1.0) or a `*-dev` label (e.g. 0.0.0-dev)
# Writes into dist/ (override: OUT=dir):
#   restactd-vV-T.tar.gz  restactd-full-vV-T.tar.gz  restact-vV-T.tar.gz  restact-conformance-vV-T.tar.gz
#   restactd-runners-vV.tar.gz  SHA256SUMS
# then smoke-tests the two server tarballs with the conformance tarball (scripts/release/smoke.sh).
#   Linux x86_64:  binaries are built in the pinned manylinux_2_28 container (needs Docker) and every ELF is
#                  checked against the glibc 2.28 floor. Runners and fixtures come from Docker builds too.
#   Linux aarch64: binaries are built natively in the aarch64 manylinux_2_28 container (no emulation, no cross build) with the
#                  same glibc floor. Runners and fixtures are x86_64 builds (the runner wasm bytes are the x86_64-built ones), so
#                  name them as on macOS: RUNNERS_TARBALL or RUNNERS_DIR, and FIXTURES_DIR.
#   macOS:         binaries are built natively (`cargo build --profile dist`), no Docker. Fixtures build natively
#                  too when cargo-component is installed. Runners are built on Linux only, so name them: RUNNERS_TARBALL=<restactd-runners-v*.tar.gz> (or RUNNERS_DIR=<dir
#                  with js_runner.wasm py_runner.wasm SHA256SUMS>); FIXTURES_DIR=<dir with demo.wasm word_count.wasm
#                  netizen.wasm counter.js> skips the fixture build, e.g. unpacked from a Linux build's conformance tarball.
# A *-dev VERSION builds without RESTACT_RELEASE_VERSION (the version token is `dev`). Any other VERSION must equal
# the crate version in Cargo.toml, as the build requires. Env: RESTACT_TEST_PORT (smoke port), SKIP_SMOKE=1, IMAGES=1 (then build the slim and -full images from the tarballs, scripts/release/images-local.sh;
# Linux x86_64, OUT=dist).
set -euo pipefail
ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
cd "$ROOT"
V="${1:-}"
case "$V" in ''|v*|*[!0-9A-Za-z.+-]*) echo "usage: release-local.sh VERSION   (no leading v, e.g. 0.1.0 or 0.0.0-dev)" >&2; exit 2 ;; esac
crate="$(awk '/^\[workspace.package\]/{p=1;next} /^\[/{p=0} p&&/^version *=/{gsub(/[" ]/,"",$0); sub(/version=/,"",$0); print; exit}' Cargo.toml)"
relver=""
case "$V" in
  *-dev) ;;
  "$crate") relver="$V" ;;
  *) echo "release-local: VERSION $V is neither the crate version ($crate) nor a *-dev label" >&2; exit 2 ;;
esac
OUT="${OUT:-$ROOT/dist}"; mkdir -p "$OUT"; OUT="$(cd "$OUT" && pwd)"
os="$(uname -s)"; arch="$(uname -m)"
case "$os:$arch" in
  Linux:x86_64) T=x86_64-unknown-linux-gnu ;;
  Linux:aarch64|Linux:arm64) T=aarch64-unknown-linux-gnu ;;
  Darwin:arm64) T=aarch64-apple-darwin ;;
  Darwin:x86_64) T=x86_64-apple-darwin ;;
  *) echo "release-local: unsupported build host $os $arch" >&2; exit 2 ;;
esac
commit="$(git rev-parse HEAD 2>/dev/null | cut -c1-7 || true)"
[ -z "$(git status --porcelain --untracked-files=no 2>/dev/null)" ] || commit="${commit}-dirty"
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
for f in js_runner.wasm py_runner.wasm SHA256SUMS; do [ -s "$RUNNERS_DIR/$f" ] || { echo "release-local: $RUNNERS_DIR/$f missing" >&2; exit 1; }; done
# ---- fixtures ------------------------------------------------------------------------------------
if [ -z "${FIXTURES_DIR:-}" ] && [ "$os" = Linux ] && [ "$arch" != x86_64 ]; then
  echo "release-local: on Linux $arch set FIXTURES_DIR (fixtures are built on Linux x86_64; unpack a conformance tarball's share/restact-conformance/fixtures)" >&2; exit 2
fi
if [ -z "${FIXTURES_DIR:-}" ]; then step "conformance fixtures"; bash scripts/release/build-fixtures.sh "$OUT/fixtures"; FIXTURES_DIR="$OUT/fixtures"; fi
# ---- binaries ------------------------------------------------------------------------------------
BIN="$OUT/bin"; rm -rf "$BIN"; mkdir -p "$BIN"
step "binaries for $T (dist profile, --locked)"
if [ "$os" = Linux ]; then
  command -v docker >/dev/null 2>&1 || { echo "release-local: Docker is required on Linux" >&2; exit 2; }
  bash scripts/release/build-linux.sh --out "$BIN" --runners "$RUNNERS_DIR" --commit "$commit" ${relver:+--release-version "$relver"}
else
  bash scripts/release/build-binaries.sh --out "$BIN" --runners "$RUNNERS_DIR" --commit "$commit" ${relver:+--release-version "$relver"}
fi
# ---- packages ------------------------------------------------------------------------------------
step "tarballs"
find "$OUT" -maxdepth 1 -name '*.tar.gz' -delete
pk() { bash scripts/release/package.sh --version "v$V" --out "$OUT" --docs "$ROOT" "$@" >/dev/null; }
pk --product restactd --target "$T" --bin "$BIN/restactd" --runners "$RUNNERS_DIR"
pk --product restactd-full --target "$T" --bin "$BIN/restactd-full" --runners "$RUNNERS_DIR"
pk --product restact --target "$T" --bin "$BIN/restact"
pk --product restact-conformance --target "$T" --bin "$BIN/restact-conformance" --fixtures "$FIXTURES_DIR"
pk --product restactd-runners --runners "$RUNNERS_DIR"
( cd "$OUT" && python3 -I - *.tar.gz <<'PY'
import hashlib, sys
for f in sorted(sys.argv[1:]):
    print(hashlib.sha256(open(f, "rb").read()).hexdigest() + "  " + f)
PY
) >"$OUT/SHA256SUMS"
cat "$OUT/SHA256SUMS"
# ---- smoke ---------------------------------------------------------------------------------------
if [ -z "${SKIP_SMOKE:-}" ]; then
  export RESTACT_TEST_PORT="${RESTACT_TEST_PORT:-9351}"
  conf="$OUT/restact-conformance-v$V-$T.tar.gz"
  step "smoke: restactd (slim)"; bash scripts/release/smoke.sh "$OUT/restactd-v$V-$T.tar.gz" --flavour slim --commit "$commit" "$conf"
  step "smoke: restactd-full"; bash scripts/release/smoke.sh "$OUT/restactd-full-v$V-$T.tar.gz" --flavour full --commit "$commit"
fi
if [ -n "${IMAGES:-}" ]; then
  [ "$OUT" = "$ROOT/dist" ] || { echo "release-local: IMAGES=1 needs OUT=dist" >&2; exit 2; }
  step "release images (linux/amd64)"; bash scripts/release/images-local.sh "$V"
fi
step "release-local $V done: $OUT"
