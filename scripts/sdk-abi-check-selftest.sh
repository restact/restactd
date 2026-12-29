#!/usr/bin/env bash
# Self-test of `sdk-abi-check.sh --goldens`: a missing golden and a golden with no example are refused, without
# building anything. The script derives its root from its own location, so each row copies it into a throwaway tree.
set -u
here="$(cd "$(dirname "$0")" && pwd)"
tmp="$(mktemp -d "${TMPDIR:-/tmp}/sdk-abi-check-selftest.XXXXXX")"; trap 'rm -rf "$tmp"' EXIT
fail=0; ok() { echo "ok   - $1"; }; bad() { echo "FAIL - $1"; fail=1; }
# Only the tools a CI runner has: no wasm-tools, cargo-component or rg.
bin="$tmp/bin"; mkdir "$bin"
for t in bash dirname basename sed grep sort; do ln -s "$(command -v "$t")" "$bin/$t"; done
n=0
example() { # name dependency
  mkdir -p "$D/examples/$1"; printf '[dependencies]\n%s = "0"\n' "$2" >"$D/examples/$1/Cargo.toml"; }
tree() { n=$((n+1)); D="$tmp/t$n"; G="$D/sdk/rust/abi-golden"; mkdir -p "$D/scripts" "$G"
  cp "$here/sdk-abi-check.sh" "$D/scripts/"
  example a-sdk restact-sdk; example b wit-bindgen-rt; example js-runner wit-bindgen-rt; example other serde
  touch "$G/a-sdk.wit" "$G/b.wit"; }
run() { OUT="$(SDK_ABI_RUNNERS=0 PATH="$bin" "$bin/bash" "$D/scripts/sdk-abi-check.sh" --goldens 2>&1)"; RC=$?; }
want_ok() { if [ "$RC" -eq 0 ]; then ok "$1: accepted"; else bad "$1: wanted exit 0; rc=$RC out: $OUT"; fi; }
want_fail() { # label needle
  if [ "$RC" -eq 1 ] && grep -qF -- "$2" <<<"$OUT"; then ok "$1: refused, names $2"
  else bad "$1: wanted exit 1 naming '$2'; rc=$RC out: $OUT"; fi; }

tree; run; want_ok "one golden per example"
tree; rm "$G/a-sdk.wit"; run; want_fail "SDK example without a golden" "a-sdk: no golden"
tree; rm "$G/b.wit"; run; want_fail "cargo-component example without a golden" "b: no golden"
tree; touch "$G/a.wit"; run; want_fail "golden with no example, its name part of another's" "a.wit: no example"
tree; touch "$G/js-runner.wit"; run; want_ok "a runner's optional golden"
tree; mkdir -p "$D/examples/left-sdk/target"; run; want_ok "a leftover build directory is no example"
tree; rm -r "$D/examples/a-sdk"; run; want_fail "no SDK example found" "found no SDK example"
tree; rm -r "$D/examples/b" "$D/examples/js-runner"; run; want_fail "no cargo-component example found" "found no cargo-component example"
exit "$fail"
