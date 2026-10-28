#!/usr/bin/env bash
# Self-test for scripts/check-toolchain-pin.sh (restact P1, workstream 0b).
#
# The guard derives its root from its own location, so each row copies it into a throwaway tree
# next to synthetic mise.toml / rust-toolchain.toml / Cargo.toml / Dockerfile files.
# New rule under test: the Dockerfile builder stage `FROM rust:<X.Y.Z>-... AS builder` must carry
# exactly mise.toml's Rust version (a floating `rust:1-bookworm` or any other version is drift).
set -u
here="$(cd "$(dirname "$0")" && pwd)"
real="$(cd "$here/.." && pwd)"
tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT
fail=0
ok()  { echo "ok   - $1"; }
bad() { echo "FAIL - $1"; fail=1; }
DG="sha256:$(printf 'c%.0s' $(seq 64))"
n=0
# tree <builder-FROM-line>: a consistent 1.99.1 tree whose Dockerfile builder is the given line.
tree() {
  n=$((n+1)); D="$tmp/t$n"; mkdir -p "$D/scripts"; cp "$here/check-toolchain-pin.sh" "$D/scripts/"
  printf '[tools]\nrust = { version = "1.99.1", components = "rustfmt,clippy" }\n' > "$D/mise.toml"
  printf '[toolchain]\nchannel = "1.99.1"\n' > "$D/rust-toolchain.toml"
  printf '[workspace.package]\nrust-version = "1.99"\n' > "$D/Cargo.toml"
  printf '%s\nRUN true\nFROM debian:bookworm-slim@%s AS runtime\n' "$1" "$DG" > "$D/Dockerfile"
}
run() { OUT="$("$D/scripts/check-toolchain-pin.sh" 2>&1)"; RC=$?; }

tree "FROM rust:1.99.1-bookworm@$DG AS builder"; run
[ "$RC" -eq 0 ] && ok "builder == mise.toml version: accepted" || bad "matching builder refused: $OUT"

tree "FROM rust:1.99.0-bookworm@$DG AS builder"; run
if [ "$RC" -ne 0 ] && printf '%s' "$OUT" | grep -qi 'dockerfile'; then ok "builder 1.99.0 vs mise 1.99.1: refused, names the Dockerfile"
else bad "differing builder version must fail naming the Dockerfile; rc=$RC out: $OUT"; fi

tree "FROM rust:1-bookworm AS builder"; run
if [ "$RC" -ne 0 ] && printf '%s' "$OUT" | grep -qi 'dockerfile'; then ok "floating rust:1-bookworm builder: refused"
else bad "floating builder must fail naming the Dockerfile; rc=$RC out: $OUT"; fi

tree "FROM --platform=\$BUILDPLATFORM rust:1.99.1-bookworm@$DG AS builder"; run
[ "$RC" -eq 0 ] && ok "builder with --platform and matching version: accepted" || bad "--platform builder refused: $OUT"

# The real tree: mise.toml says 1.99.0 and the Dockerfile says rust:1-bookworm today.
OUT="$("$real/scripts/check-toolchain-pin.sh" 2>&1)"; RC=$?
if [ "$RC" -ne 0 ] || ! printf '%s' "$OUT" | grep -q 'ok'; then
  [ "$RC" -eq 0 ] && ok "this repository passes" || bad "this repository's own pins fail: $OUT"
else
  # Guard exits 0 on the real tree: it only counts if the Dockerfile really pins the mise version.
  mv_="$(sed -nE 's/^rust = \{ version = "([^"]+)".*/\1/p' "$real/mise.toml")"
  grep -qE "^FROM .*rust:${mv_//./\\.}-" "$real/Dockerfile" && ok "this repository passes with a pinned builder" \
    || bad "guard passes the real tree although the Dockerfile builder is not rust:$mv_ (guard does not read the Dockerfile)"
fi

exit "$fail"
