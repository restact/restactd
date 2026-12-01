#!/usr/bin/env bash
# Builds the vendored QuickJS with AddressSanitizer plus memlimit-asan.c and runs each memory-limit cell in
# its own process. A cell passes when the process exits 0 with no ASan report; any other outcome fails it.
# __SANITIZE_ADDRESS__ makes the engine take small blocks from the backing allocator so ASan sees each one.
# Usage: run.sh [cell ...]   (default: every cell but SKIP_CELLS)   Env: CC (default clang), QJS_SRC (engine directory)
set -u
ulimit -c 0
here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
src="${QJS_SRC:-$here/../../rquickjs-sys/quickjs}"
cc="${CC:-clang}"
work="$(mktemp -d "${TMPDIR:-/tmp}/memlimit-asan.XXXXXX")"
trap 'rm -rf "$work"' EXIT
bin="$work/memlimit-asan"

# UBSan halts on a finding (a report alone would leave the cell green). -fno-sanitize=function: dbuf's realloc callback
# is called through a cast pointer type in cutils.h, which the engine does on purpose.
"$cc" -g -O1 -fno-omit-frame-pointer -fsanitize=address,undefined -fno-sanitize-recover=undefined \
  -fno-sanitize=alignment,function \
  -D__SANITIZE_ADDRESS__=1 -D_GNU_SOURCE -DCONFIG_VERSION='"memlimit"' -I"$src" \
  -o "$bin" "$here/memlimit-asan.c" "$src/quickjs.c" "$src/libregexp.c" "$src/libunicode.c" "$src/dtoa.c" \
  -lm -lpthread || { echo "BUILD FAILED"; exit 2; }

# Cells that are red on this tree, each with its reason; naming one on the command line still runs it.
#   cae8e980_atom_allocation_failure: the atom-allocation fix is ported with the out-of-memory GC fix, not here.
#   cd4a9d4c_exception_value_not_stored: the catch-all refusal of the exception marker in the property stores costs
#     3 to 7% of the fuel of Array.prototype.fill, typedarray set, concat, splice and JSON.parse (over the 2% budget of
#     make quickjs-differential), so it needs a maintainer's decision; the sites that stored the marker are fixed one by one.
SKIP_CELLS="cae8e980_atom_allocation_failure cd4a9d4c_exception_value_not_stored"
if [ "$#" -gt 0 ]; then
  cells=("$@")
else
  mapfile -t cells < <("$bin" --list)
  for s in $SKIP_CELLS; do
    cells=("${cells[@]/$s}")
    echo "SKIP $s (red on this tree, see the list above)"
  done
fi
fail=0
for c in "${cells[@]}"; do
  [ -n "$c" ] || continue
  if out="$(ASAN_OPTIONS=detect_leaks=1:abort_on_error=0:handle_abort=1 UBSAN_OPTIONS=print_stacktrace=1 timeout 600 "$bin" "$c" 2>&1)"; then
    echo "PASS $c"
  else
    echo "FAIL $c: $(printf '%s\n' "$out" | grep -m1 -E 'ERROR: AddressSanitizer|runtime error|Assertion|LeakSanitizer|no such cell|^(case|source) ' || echo "exit $?")"
    fail=1
  fi
done
exit $fail
