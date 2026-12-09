#!/usr/bin/env bash
# The JS runner component must build byte-identical whatever path the checkout lives at: rquickjs-sys
# compiles QuickJS from C and `__FILE__` bakes the absolute build path into the wasm. Slow and opt-in
# (two cold rquickjs builds); `make js-runner-repro`.
#   KEEP=1  keep the two copies (and their targets) for inspection
set -uo pipefail
# Each copy builds into its own target; a caller-set shared target would defeat the comparison.
unset CARGO_TARGET_DIR
# Host CFLAGS must never reach the runner's C compile; clang rejects -march for wasm32, so a leak fails the build.
export CFLAGS="-DRESTACT_REPRO_HOST_FLAG -march=native"
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
. "$ROOT/scripts/lib/monotonic.sh"
mkdir -p "$ROOT/target"
WORK="$(mktemp -d "$ROOT/target/js-runner-repro.XXXXXX")"
cleanup() { [ "${KEEP:-0}" = 1 ] && echo "kept: $WORK" || rm -rf "$WORK"; }
trap cleanup EXIT

# Two copies at paths of different lengths, holding only what the build reads.
mkcopy() { # name
  local d="$WORK/$1"
  mkdir -p "$d/scripts" "$d/release" "$d/examples"
  cp "$ROOT/scripts/build-js-runner.sh" "$d/scripts/"
  cp "$ROOT/release/versions.env" "$d/release/"
  cp -R "$ROOT/wit" "$d/wit"
  tar -C "$ROOT/examples" --exclude=target -cf - js-runner | tar -C "$d/examples" -xf -
}
build() { # name [run-dir] -> prints sum; run-dir defaults to the copy, a symlink to it exercises the physical-root mapping
  local d="$WORK/$1" t0 t1
  t0=$(mono_now)
  if ! (cd "${2:-$d}" && bash scripts/build-js-runner.sh >"$WORK/$1.log" 2>&1); then
    echo "FAIL: build in $1 failed:" >&2; tail -20 "$WORK/$1.log" >&2; return 1
  fi
  t1=$(mono_now)
  echo "build $1: $((t1 - t0))s, target $(du -sh "$d/examples/js-runner/target" | cut -f1)" >&2
  { sha256sum "$d/examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm" 2>/dev/null \
    || shasum -a 256 "$d/examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm"; } | cut -d' ' -f1
}

A=a; B=a-much-longer-directory-name
mkcopy "$A"; mkcopy "$B"
sa="$(build "$A")" || exit 1
ln -s "$WORK/$B" "$WORK/link"
sb="$(build "$B" "$WORK/link")" || exit 1
if [ "$sa" = "$sb" ]; then
  echo "PASS: js_runner.wasm is path-independent, sha256 $sa"
  exit 0
fi
echo "FAIL: js_runner.wasm differs by checkout path"
echo "  $A: $sa"; echo "  $B: $sb"
for n in "$A" "$B"; do
  echo "embedded paths in $n:"
  strings -a "$WORK/$n/examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm" | grep -F "$WORK/$n" | head -3 | sed 's/^/    /'
done
exit 1
