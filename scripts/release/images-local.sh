#!/usr/bin/env bash
# Build the two release images (slim and -full) on this machine from the tarballs release-local.sh wrote
# into dist/ (restact#485 T8): `make release-images VERSION=x.y.z`, or `make release-local VERSION=x.y.z IMAGES=1`.
#   images-local.sh VERSION
# linux/amd64 only (stage-images.sh --amd64-only): no arm64 binary exists on this machine. Linux x86_64 only.
# Links the tarballs into dist/tarballs, then runs stage-images.sh: two builds per flavour with a fresh
# builder each, the manifest digests compared, the loaded image checked against the archive and smoked.
# Leaves a-<flavour>.tar (the archive publish would push) and b-<flavour>.tar in the repository root.
# Nothing is pushed.
set -euo pipefail
ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
cd "$ROOT"
V="${1:-}"
case "$V" in ''|v*|*[!0-9A-Za-z.+-]*) echo "usage: images-local.sh VERSION   (no leading v, e.g. 0.1.0)" >&2; exit 2 ;; esac
[ "$(uname -s):$(uname -m)" = Linux:x86_64 ] || { echo "images-local: Linux x86_64 only" >&2; exit 2; }
T=x86_64-unknown-linux-gnu
mkdir -p dist/tarballs
for p in restactd restactd-full; do
  f="dist/$p-v$V-$T.tar.gz"
  [ -f "$f" ] || { echo "images-local: $f is missing (run: make release-local VERSION=$V)" >&2; exit 2; }
  ln -f "$f" "dist/tarballs/$(basename "$f")"
done
[ -s dist/runners/SHA256SUMS ] || { echo "images-local: dist/runners is missing (run: make release-local VERSION=$V)" >&2; exit 2; }
exec bash scripts/release/stage-images.sh "$V" "$(git rev-parse HEAD)" --amd64-only
