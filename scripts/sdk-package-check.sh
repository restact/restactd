#!/usr/bin/env bash
# Packaging check for restact-sdk (restact#497, #233).
#
# 1. `cargo publish --dry-run` on sdk/rust (verifies the packaged crate builds for wasm32-wasip2).
# 2. Unpacks the resulting .crate and builds word-count-sdk and summarize-sdk against the UNPACKED
#    crate in place of the path dependency, so a crate that works only from a repository checkout
#    (WIT outside the package, a path-only include) fails here the way it would for a crates.io user.
#
# Nothing is uploaded. Extra args go to `cargo publish` (CI's clean tree needs none; a dirty local
# tree needs --allow-dirty).
# CI's lint-test job and `make ci` run it (make sdk-package-check).
set -euo pipefail
cd "$(dirname "$0")/.."

root=$PWD
tmp=$(mktemp -d "${TMPDIR:-/tmp}/sdk-package-check.XXXXXX")
trap 'rm -rf "$tmp"' EXIT

echo "==> step 1: cargo publish --dry-run (sdk/rust)"
( cd sdk/rust && cargo publish --dry-run --target wasm32-wasip2 "$@" ) \
  || { echo "sdk-package-check: step 1 FAILED: cargo publish --dry-run on sdk/rust"; exit 1; }

# A dry run packs into a temporary directory and removes it, so make the .crate that step 2 unpacks.
( cd sdk/rust && cargo package --no-verify --target wasm32-wasip2 "$@" ) \
  || { echo "sdk-package-check: step 1 FAILED: cargo package on sdk/rust"; exit 1; }

crate=$(find sdk/rust/target/package -maxdepth 1 -name "restact-sdk-*.crate" -printf "%T@ %p\n" 2>/dev/null | sort -rn | head -1 | cut -d" " -f2- || true)
[ -n "$crate" ] || { echo "sdk-package-check: step 1 FAILED: no restact-sdk-*.crate under sdk/rust/target/package"; exit 1; }

echo "==> step 2: unpack $crate"
mkdir -p "$tmp/pkg"
tar -xzf "$crate" -C "$tmp/pkg"
unpacked=$(find "$tmp/pkg" -mindepth 1 -maxdepth 1 -type d | head -1)
[ -f "$unpacked/Cargo.toml" ] || { echo "sdk-package-check: step 2 FAILED: no Cargo.toml in the unpacked crate"; exit 1; }

for ex in word-count-sdk summarize-sdk; do
  echo "==> step 3: build $ex against the packaged crate"
  dest="$tmp/examples/$ex"
  mkdir -p "$dest"
  cp -r "$root/examples/$ex/Cargo.toml" "$root/examples/$ex/src" "$dest/"
  [ -f "$root/examples/$ex/Cargo.lock" ] && cp "$root/examples/$ex/Cargo.lock" "$dest/"
  grep -q 'path = "../../sdk/rust"' "$dest/Cargo.toml" \
    || { echo "sdk-package-check: step 3 FAILED: $ex no longer depends on ../../sdk/rust by path"; exit 1; }
  sed -i "s|path = \"../../sdk/rust\"|path = \"$unpacked\"|" "$dest/Cargo.toml"
  ( cd "$dest" && CARGO_TARGET_DIR="$tmp/target" cargo build --release --target wasm32-wasip2 ) \
    || { echo "sdk-package-check: step 3 FAILED: $ex does not build against the packaged crate"; exit 1; }
  [ -f "$tmp/target/wasm32-wasip2/release/${ex//-/_}.wasm" ] \
    || { echo "sdk-package-check: step 3 FAILED: $ex produced no component"; exit 1; }
done
echo "sdk-package-check: ok"
