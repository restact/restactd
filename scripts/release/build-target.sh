#!/usr/bin/env bash
# Build, package and smoke one release target (restact#485, PR-3 review C1). The one script behind the
# release-build composite action and `make release-local`, so a local run and a CI leg execute the same code.
#
#   build-target.sh TARGET VERSION          TARGET is a Rust triple, VERSION has no leading v
#   build-target.sh --check TARGET VERSION  validate the arguments only, then exit 0
#
# TARGET must be this machine's own target: release binaries are built natively, never cross.
# VERSION is the crate version (stamped in as RESTACT_RELEASE_VERSION, which the build requires to equal it), a nightly
# label of it (`<crate>-nightly.YYYYMMDD[.N]`, or `<crate>.nightly.YYYYMMDD[.N]` when the crate version is X.Y.Z-rc.N;
# stamped with the crate version, the tarballs carry the full label) or a `*-dev` label (built without it, so the
# version token is `dev`).
# Inputs, from the environment:
#   RUNNERS_DIR   js_runner.wasm py_runner.wasm SHA256SUMS            (default dist/runners)
#   FIXTURES_DIR  demo.wasm word_count.wasm netizen.wasm http_probe.wasm http_probe_query.wasm obj_probe_wscope_sdk.wasm obj_probe_sdk.wasm bytes_sdk.wasm counter.js   (default dist/fixtures)
#   OUT           where the tarballs go; binaries are built into OUT/bin   (default dist)
#   SKIP_SMOKE=1  skip the smoke;  RESTACT_TEST_PORT  the smoke's port (default 9351)
# Steps: the binaries (Linux: build-linux.sh in the pinned manylinux_2_28 container, which also checks the glibc
# floor; macOS: build-binaries.sh natively), then package.sh (with the committed release/notices) for restactd, restactd-full, restact and
# restact-conformance, then smoke.sh on the slim tarball (with the restact and conformance tarballs) and on the full one.
# The runners tarball is not per target: it is packed once, by the verify stage.
# Failure: non-zero, `build-target: <reason>` on stderr. Usage: exit 2. Bash 3.2 clean (macOS).
set -euo pipefail
ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
cd "$ROOT"
die() { printf 'build-target: %s\n' "$*" >&2; exit 1; }
usage() { echo "usage: build-target.sh [--check] TARGET VERSION   (VERSION without a leading v, e.g. 0.1.0 or 0.0.0-dev)" >&2; exit 2; }
CHECK=""
if [ "${1:-}" = --check ]; then CHECK=1; shift; fi
[ $# -eq 2 ] || usage
T="$1"; V="$2"
case "$V" in ''|v*|*[!0-9A-Za-z.+-]*) usage ;; esac
case "$T" in ''|*[!0-9A-Za-z._-]*) usage ;; esac

os="$(uname -s)"; arch="$(uname -m)"
case "$os:$arch" in
  Linux:x86_64) host=x86_64-unknown-linux-gnu ;;
  Linux:aarch64|Linux:arm64) host=aarch64-unknown-linux-gnu ;;
  Darwin:arm64) host=aarch64-apple-darwin ;;
  Darwin:x86_64) host=x86_64-apple-darwin ;;
  *) echo "build-target: unsupported build host $os $arch" >&2; exit 2 ;;
esac
[ "$T" = "$host" ] || die "target $T is not this host's ($host); release binaries are built natively, never cross"
crate="$(awk '/^\[workspace.package\]/{p=1;next} /^\[/{p=0} p&&/^version *=/{gsub(/[" ]/,"",$0); sub(/version=/,"",$0); print; exit}' Cargo.toml)"
relver=""
# A nightly of an rc joins with a dot, so it sorts between rc.N and rc.N+1.
case "$crate" in *-rc.*) join=. ;; *) join=- ;; esac
case "$V" in
  *-dev) ;;
  "$crate") relver="$V" ;;
  # A nightly is the crate version it was built from, so the binaries print the crate version.
  "$crate$join"nightly.*) [[ "$V" =~ ^"$crate$join"nightly\.[0-9]{8}(\.[1-9][0-9]*)?$ ]] || die "VERSION $V is not $crate${join}nightly.YYYYMMDD[.N]"; relver="$crate" ;;
  *) die "VERSION $V is not the crate version ($crate), $crate${join}nightly.YYYYMMDD[.N] or a *-dev label" ;;
esac
[ -z "$CHECK" ] || exit 0

RUNNERS_DIR="${RUNNERS_DIR:-$ROOT/dist/runners}"
FIXTURES_DIR="${FIXTURES_DIR:-$ROOT/dist/fixtures}"
for f in js_runner.wasm py_runner.wasm SHA256SUMS; do [ -s "$RUNNERS_DIR/$f" ] || die "$RUNNERS_DIR/$f is missing"; done
for f in demo.wasm word_count.wasm netizen.wasm http_probe.wasm http_probe_query.wasm obj_probe_wscope_sdk.wasm obj_probe_sdk.wasm bytes_sdk.wasm counter.js; do [ -s "$FIXTURES_DIR/$f" ] || die "$FIXTURES_DIR/$f is missing"; done
# The committed notices (make notices) are packed into every archive: fail before the build, not after it.
for p in restactd restactd-full restact restact-conformance; do [ -s "release/notices/$p-$T.txt" ] || die "release/notices/$p-$T.txt is missing (run make notices; a target without notices cannot be packaged)"; done
OUT="${OUT:-$ROOT/dist}"; mkdir -p "$OUT"; OUT="$(cd "$OUT" && pwd)"
commit="$(git rev-parse HEAD 2>/dev/null | cut -c1-7 || true)"
if [ -n "$(git status --porcelain --untracked-files=no 2>/dev/null)" ]; then commit="${commit}-dirty"; fi
SOURCE_DATE_EPOCH="${SOURCE_DATE_EPOCH:-$(git log -1 --format=%ct)}"; export SOURCE_DATE_EPOCH
step() { printf '\033[1;34m==>\033[0m %s\n' "$*"; }

BIN="$OUT/bin"; rm -rf "$BIN"; mkdir -p "$BIN"
step "binaries for $T (dist profile, --locked)"
if [ "$os" = Linux ]; then
  command -v docker >/dev/null 2>&1 || die "Docker is required on Linux"
  bash scripts/release/build-linux.sh --arch "${T%%-*}" --out "$BIN" --runners "$RUNNERS_DIR" --commit "$commit" ${relver:+--release-version "$relver"}
else
  bash scripts/release/build-binaries.sh --out "$BIN" --runners "$RUNNERS_DIR" --commit "$commit" ${relver:+--release-version "$relver"}
fi

step "tarballs"
rm -f "$OUT"/restactd-v"$V"-"$T".tar.gz "$OUT"/restactd-full-v"$V"-"$T".tar.gz "$OUT"/restact-v"$V"-"$T".tar.gz "$OUT"/restact-conformance-v"$V"-"$T".tar.gz
pk() { bash scripts/release/package.sh --version "v$V" --target "$T" --out "$OUT" --docs "$ROOT" --notices release/notices "$@" >/dev/null; }
pk --product restactd --bin "$BIN/restactd" --runners "$RUNNERS_DIR"
pk --product restactd-full --bin "$BIN/restactd-full" --runners "$RUNNERS_DIR"
pk --product restact --bin "$BIN/restact"
pk --product restact-conformance --bin "$BIN/restact-conformance" --fixtures "$FIXTURES_DIR"

if [ -z "${SKIP_SMOKE:-}" ]; then
  export RESTACT_TEST_PORT="${RESTACT_TEST_PORT:-9351}"
  step "smoke: restactd (slim, with the restact and conformance tarballs)"
  bash scripts/release/smoke.sh "$OUT/restactd-v$V-$T.tar.gz" --flavour slim --commit "$commit" --client "$OUT/restact-v$V-$T.tar.gz" "$OUT/restact-conformance-v$V-$T.tar.gz"
  step "smoke: restactd-full"
  bash scripts/release/smoke.sh "$OUT/restactd-full-v$V-$T.tar.gz" --flavour full --commit "$commit"
fi
step "build-target $T $V done: $OUT"
