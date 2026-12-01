#!/usr/bin/env bash
# Builds the vendored QuickJS with AddressSanitizer plus memlimit-asan.c and runs each memory-limit cell in
# its own process. A cell passes when the process exits 0 with no ASan report; any other outcome fails it.
# __SANITIZE_ADDRESS__ makes the engine take small blocks from the backing allocator so ASan sees each one.
# Usage: run.sh [cell ...]   (default: every cell)   Env: CC (default clang)
set -u
here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
src="$here/../../rquickjs-sys/quickjs"
cc="${CC:-clang}"
work="$(mktemp -d "${TMPDIR:-/tmp}/memlimit-asan.XXXXXX")"
trap 'rm -rf "$work"' EXIT
bin="$work/memlimit-asan"

"$cc" -g -O1 -fno-omit-frame-pointer -fsanitize=address,undefined -fno-sanitize=alignment \
  -D__SANITIZE_ADDRESS__=1 -D_GNU_SOURCE -DCONFIG_VERSION='"memlimit"' -I"$src" \
  -o "$bin" "$here/memlimit-asan.c" "$src/quickjs.c" "$src/libregexp.c" "$src/libunicode.c" "$src/dtoa.c" \
  -lm -lpthread || { echo "BUILD FAILED"; exit 2; }

if [ "$#" -gt 0 ]; then cells=("$@"); else mapfile -t cells < <("$bin" --list); fi
fail=0
for c in "${cells[@]}"; do
  if out="$(ASAN_OPTIONS=detect_leaks=1:abort_on_error=0 timeout 600 "$bin" "$c" 2>&1)"; then
    echo "PASS $c"
  else
    echo "FAIL $c: $(printf '%s\n' "$out" | grep -m1 -E 'ERROR: AddressSanitizer|runtime error|Assertion|LeakSanitizer|no such cell' || echo "exit $?")"
    fail=1
  fi
done
exit $fail
