#!/usr/bin/env bash
# Opt-in (not in make ci): the T5a corpus (host/tests/data/quickjs-differential) must give the same output on the
# pristine runner (the crate pinned in SOURCE, no C patches) and the patched one (ADR-0182), and the cost corpus must stay
# within budget. Two cold QuickJS builds, then an incremental rebuild of each per heap offset.
#
#   scripts/quickjs-differential.sh            check both runners against the goldens, so against each other
#   UPDATE=1 scripts/quickjs-differential.sh   rewrite the goldens from the PRISTINE build, then check the patched one
#   PLANT=1 scripts/quickjs-differential.sh    the gate's own test on real runners: one more poll is planted in the path of each
#                                              control of the patched runner, at one offset, and the gate must name all three
#   QUICKJS_DIFF_OFFSETS="0 16 32"             the heap offsets (bytes of .bss pad, default 0 16 ... 112); one gives a single layout
#
# The cost corpus (host/tests/js_runner_cost.rs) measures the fuel of each patched builtin on ordinary inputs, pristine
# against patched (ADR-0182, design section 4). QuickJS hashes heap addresses, so one layout moves a row's fuel and its
# overhead by about 1 to 1.5 points with no code change. Both runners are therefore built at each offset, the same pad
# appended to the same quickjs.c in both, and scripts/quickjs-differential-gate.sh gates each row on the overhead of the
# per-side median fuel over the offsets and name counts, with the budgets, the named exceptions and the exact controls it describes.
# Keep the offsets contiguous at a stride of 16, which the median needs. The cost is
# marginal (fuel of K2 calls minus K1 calls, the empty loop removed), so setup cancels. The correctness corpus runs once
# per runner, on the first offset: it checks output, not cost.
set -euo pipefail
ROOT="$(cd "$(dirname "$0")/.." && pwd -P)"
cd "$ROOT"
. scripts/lib/mono.sh
OFFSETS="${QUICKJS_DIFF_OFFSETS:-0 16 32 48 64 80 96 112}"
[ -n "${OFFSETS// /}" ] || { echo "quickjs-differential: QUICKJS_DIFF_OFFSETS is empty" >&2; exit 2; }
norm=""
for off in $OFFSETS; do
  case "$off" in ''|*[!0-9]*) echo "quickjs-differential: heap offset '$off' is not a number of bytes" >&2; exit 2 ;; esac
  off=$((10#$off))
  case " $norm " in *" $off "*) echo "quickjs-differential: heap offset $off is listed twice" >&2; exit 2 ;; esac
  norm="$norm $off"
done
OFFSETS="${norm# }"
[ "${PLANT:-0}" != 1 ] || OFFSETS="${OFFSETS%% *}"
# cargo-component installs this target when it is missing. The two builds start at once, so both would download it to the
# same file, and one would fail.
grep -qx wasm32-wasip1 <<<"$(rustup target list --installed)" \
  || { echo "quickjs-differential: the Rust target wasm32-wasip1 is not installed (rustup target add wasm32-wasip1)" >&2; exit 2; }
W="$(mktemp -d "${TMPDIR:-/tmp}/quickjs-differential.XXXXXX")"
if [ "${KEEP:-0}" = 1 ]; then echo "work dir kept: $W"; else trap 'rm -rf "$W"' EXIT; fi
mkdir -p "$W/wasm" "$W/cost"

# Both runners are built the way the runner is: the same layout (scripts/build-js-runner.sh, the manifest and lock,
# the vendored crate path), run from the same relative directories, in scratch trees whose paths have the same length
# ($W/p and $W/q). Fuel on a layout-sensitive row moves by over 1% with the length of a build path that reaches the
# data segment, so a baseline built any other way would depend on where it is built. The pristine tree vendors the crate
# as published, less the excluded files, with no C patches; the patched one is the vendored tree as it stands.
layout() { # $1 = tree: everything but the vendored crate
  mkdir -p "$1/scripts" "$1/examples/js-runner/quickjs/patches"
  cp -R wit "$1/wit"
  cp scripts/build-js-runner.sh "$1/scripts/"
  [ -f release/versions.env ] && { mkdir -p "$1/release"; cp release/versions.env "$1/release/"; }
  cp -R examples/js-runner/src examples/js-runner/Cargo.toml examples/js-runner/Cargo.lock examples/js-runner/build.rs "$1/examples/js-runner/"
}
QC=examples/js-runner/quickjs/rquickjs-sys/quickjs/quickjs.c
P="$W/p"; Q="$W/q"
echo "== pristine tree (the vendored layout with no C patches)"
layout "$P"
{ cat examples/js-runner/quickjs/SOURCE; echo ALLOW_EMPTY_SERIES=1; } >"$P/examples/js-runner/quickjs/SOURCE"
# The crate-level series carries the build.rs change that makes cargo rescan the crate when quickjs.c changes; without it
# the padded source is never rebuilt after the first offset.
cp -R examples/js-runner/quickjs/crate-patches "$P/examples/js-runner/quickjs/"
# The vendor script joins a patch path onto the working directory, so the tree is given relative to it.
QUICKJS_VENDOR_DIR="$(python3 -I -c 'import os, sys; print(os.path.relpath(sys.argv[1], sys.argv[2]))' "$P/examples/js-runner/quickjs" "$ROOT")" QUICKJS_VENDOR_MANIFEST="$P/examples/js-runner" ./scripts/quickjs-vendor.sh --write \
  >"$W/pristine-vendor.log" 2>&1 || { tail -n 30 "$W/pristine-vendor.log" >&2; echo "quickjs-differential: the pristine crate could not be vendored" >&2; exit 1; }
# The runner reads the overflow flag patch 0033 adds and the refusal flag patch 0102 adds; the unpatched engine never
# overflows (no stack limit on wasm32) and the runner's own allocator records refusals, so stubs that say so let the same
# runner source link against it. The exports of patches 0121 and 0122 get the stubs that behave as the engine did without
# them: a lazy global is defined at once, a charge is free, a concatenation is the engine's own, and a native error prototype
# is the engine's own field.
cat >>"$P/$QC" <<'STUBS'

bool JS_HasStackOverflowed(JSRuntime *rt) { return false; }
bool JS_HasHeapRefused(JSRuntime *rt) { return false; }
int JS_DefineLazyGlobal(JSContext *ctx, const char *name, JSValue (*init)(JSContext *, void *), void *opaque, int flags)
{
    JSValue v = init(ctx, opaque), g;
    int ret;
    if (JS_IsException(v))
        return -1;
    g = JS_GetGlobalObject(ctx);
    ret = JS_DefinePropertyValueStr(ctx, g, name, v, flags);
    JS_FreeValue(ctx, g);
    return ret < 0 ? -1 : 0;
}
int JS_ChargeInterrupt(JSContext *ctx, int64_t units) { return 0; }
JSValue JS_ConcatStringsOwned(JSContext *ctx, JSValue a, JSValue b) { return JS_ConcatString(ctx, a, b); }
JSValue JS_GetNativeErrorProto(JSContext *ctx, int error_num) { return js_dup(ctx->native_error_proto[error_num]); }
STUBS
echo "== patched tree (the vendored crate and its series)"
layout "$Q"
cp -R examples/js-runner/quickjs/. "$Q/examples/js-runner/quickjs/"
cp "$P/$QC" "$W/quickjs.c.pristine"
cp "$Q/$QC" "$W/quickjs.c.patched"
if [ "${PLANT:-0}" = 1 ]; then
  echo "== planted polls: OP_mul (control_arithmetic), OP_call_method (control_property_calls), OP_put_array_el (control_array_index)"
  awk '/^        CASE\(OP_(mul|call_method|put_array_el)\):$/ { want = 1 } { print }
    want && /^            \{$/ { print "                if (js_poll_interrupts(ctx)) goto exception;"; want = 0; n++ } END { exit n != 3 }' \
    "$Q/$QC" >"$W/quickjs.c.patched" || { echo "quickjs-differential: a planted poll found no place" >&2; exit 1; }
fi

# build LABEL TREE OFFSET: the runner of one side at one offset. The pad is a zero-initialised array, so it lands in .bss
# after all the data and moves the .bss that follows it and the heap start; the code is the same at every offset, and
# the build directory is reused, so only quickjs.c and the link rebuild. A runner byte-identical to the previous
# offset's means the pad did not reach the build.
build() {
  local label="$1" tree="$2" off="$3"
  cp "$W/quickjs.c.$label" "$tree/$QC" || return 1
  if [ "$off" -ne 0 ]; then
    printf '\nchar restact_heap_pad[%s] __attribute__((aligned(16), used));\n' "$off" >>"$tree/$QC" || return 1
  fi
  ( cd "$tree" && env -u CARGO_TARGET_DIR ./scripts/build-js-runner.sh ) >"$W/build-$label-$off.log" 2>&1 \
    || { tail -n 30 "$W/build-$label-$off.log" >&2; echo "quickjs-differential: the $label build failed at offset $off" >&2; return 1; }
  cp "$tree/examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm" "$W/wasm/$label-$off.wasm" \
    || { echo "quickjs-differential: no $label runner at offset $off" >&2; return 1; }
  if [ -n "${prev_off:-}" ] && cmp -s "$W/wasm/$label-$off.wasm" "$W/wasm/$label-$prev_off.wasm"; then
    echo "quickjs-differential: the $label runner at offset $off is byte-identical to the one at offset $prev_off; the pad did not reach the build" >&2; return 1
  fi
}
# measure LABEL TREE OFFSET: build, then run the cost corpus on the runner
measure() {
  build "$1" "$2" "$3" || return 1
  QUICKJS_COST_OUT="$W/cost/cost-$1-$3.tsv" QUICKJS_DIFFERENTIAL_WASM="$W/wasm/$1-$3.wasm" cargo test -p restactd --test js_runner_cost >"$W/cost-$1-$3.log" 2>&1 \
    || { tail -n 30 "$W/cost-$1-$3.log" >&2; echo "quickjs-differential: the cost run failed on the $1 runner at offset $3" >&2; return 1; }
  [ -s "$W/cost/cost-$1-$3.tsv" ] || { echo "quickjs-differential: the cost run wrote no table (the $1 runner, offset $3)" >&2; return 1; }
}
run() { # $1 = runner, $2 = label
  echo "== T5a corpus on the $2 runner"
  QUICKJS_DIFFERENTIAL_WASM="$1" RESTACT_REQUIRE_JS=1 cargo test -p restactd --test js_runner_differential
}

first=1
prev_off=""
start=$(mono_s)
for off in $OFFSETS; do
  t0=$(mono_s)
  echo "== cost corpus at heap offset $off (both runners built, fuel per builtin call)"
  measure pristine "$P" "$off" & pp=$!
  measure patched "$Q" "$off" & pq=$!
  rc=0; wait "$pp" || rc=1; wait "$pq" || rc=1
  [ "$rc" = 0 ] || exit 1
  echo "   offset $off: $(( $(mono_s) - t0 )) s"
  if [ "$first" = 1 ]; then
    first=0
    if cmp -s "$W/wasm/pristine-$off.wasm" "$W/wasm/patched-$off.wasm"; then
      echo "quickjs-differential: the pristine and the patched runner are byte-identical; the patches are not in the build" >&2; exit 1
    fi
    if [ "${PLANT:-0}" != 1 ]; then
      run "$W/wasm/pristine-$off.wasm" pristine
      UPDATE='' run "$W/wasm/patched-$off.wasm" patched
    fi
  fi
  prev_off="$off"
done
echo "== cost corpus: $(echo "$OFFSETS" | wc -w) heap offsets in $(( $(mono_s) - start )) s"
if [ "${PLANT:-0}" = 1 ]; then
  ./scripts/quickjs-differential-gate.sh "$W/cost" >"$W/gate.log" || true
  grep -A1 '^control_' "$W/gate.log" || true
  for c in control_arithmetic control_property_calls control_array_index; do
    grep -A1 "^$c " "$W/gate.log" | grep -qE 'FAIL: an interpreter-only control changed \(offset [0-9]+: 0 of [0-9]+ pristine and 0 of [0-9]+ patched' \
      || { echo "quickjs-differential: the gate missed the poll planted in $c" >&2; exit 1; }
  done
  echo "== quickjs-differential: ok (the gate named every planted poll)"
  exit 0
fi
./scripts/quickjs-differential-gate.sh "$W/cost" || { echo "quickjs-differential: the cost corpus is over budget" >&2; exit 1; }
echo "== quickjs-differential: ok (pristine and patched runners agree on the corpus)"
