#!/usr/bin/env bash
# Opt-in (not in `make ci`): the T5a corpus (host/tests/data/quickjs-differential) must give the same output on the
# pristine runner (the crate pinned in SOURCE, no patches) and the patched one (ADR-0182). Two cold QuickJS builds.
#
#   scripts/quickjs-differential.sh            check both runners against the goldens, so against each other
#   UPDATE=1 scripts/quickjs-differential.sh   rewrite the goldens from the PRISTINE build, then check the patched one
#
# It also runs the cost corpus (host/tests/js_runner_cost.rs): the fuel of each patched builtin on ordinary inputs,
# pristine against patched (ADR-0182, design section 4). An interpreter-only control must cost the same fuel within
# CONTROL_TOLERANCE_PCT (fuel counts wasm instructions, so a figure is exact, but the allocator patch 0020 moves the
# arena rebuilds its setup pays); a patched builtin may cost at most 2% more (ADR-0182
# Consequences), 3% for string comparison and short-needle search (COST_EXCEPTIONS, a regexp over case names, names
# the cases; it defaults to none) and for a global regexp replace with an empty replacement (below).
# A size-16 case may cost 2.5%: on a tiny input the fixed per-call work outweighs the work the checks bound.
# Sixteen rows are named exceptions with their own limit, each its measured figure rounded up (EXCEPTION_LIMITS below).
# Every size is judged: the cost is marginal (fuel of K2 calls minus K1 calls, the empty loop removed), so setup cancels;
# the baseline below holds the layout equal.
set -euo pipefail
ROOT="$(cd "$(dirname "$0")/.." && pwd -P)"
cd "$ROOT"
W="$(mktemp -d "${TMPDIR:-/tmp}/quickjs-differential.XXXXXX")"
[ "${KEEP:-0}" = 1 ] && echo "work dir kept: $W" || trap 'rm -rf "$W"' EXIT

echo "== patched runner"
./scripts/build-js-runner.sh >"$W/patched.log" 2>&1 || { tail -n 30 "$W/patched.log" >&2; echo "quickjs-differential: the patched build failed" >&2; exit 1; }
patched="$ROOT/examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm"
cp "$patched" "$W/patched.wasm"

# The baseline is built the way the runner is: the same layout (scripts/build-js-runner.sh, the manifest and lock, the
# vendored crate path) with the series emptied, so the vendored tree is the pinned crate as published, less the excluded files, and the same
# path maps, run from the same relative directories. Fuel on a layout-sensitive row moves by over 1% with the length of
# a build path that reaches the data segment, so a baseline built any other way would depend on where it is built.
echo "== pristine runner (the vendored layout with an empty series)"
P="$W/p"
mkdir -p "$P/scripts" "$P/examples/js-runner/quickjs/patches"
cp -R wit "$P/wit"
cp scripts/build-js-runner.sh "$P/scripts/"
[ -f release/versions.env ] && { mkdir -p "$P/release"; cp release/versions.env "$P/release/"; }
cp -R examples/js-runner/src examples/js-runner/Cargo.toml examples/js-runner/Cargo.lock examples/js-runner/build.rs "$P/examples/js-runner/"
{ cat examples/js-runner/quickjs/SOURCE; echo ALLOW_EMPTY_SERIES=1; } >"$P/examples/js-runner/quickjs/SOURCE"
QUICKJS_VENDOR_DIR="$P/examples/js-runner/quickjs" QUICKJS_VENDOR_MANIFEST="$P/examples/js-runner" ./scripts/quickjs-vendor.sh --write \
  >"$W/pristine-vendor.log" 2>&1 || { tail -n 30 "$W/pristine-vendor.log" >&2; echo "quickjs-differential: the pristine crate could not be vendored" >&2; exit 1; }
# The runner reads the overflow flag patch 0033 adds; the unpatched engine never overflows (no stack limit on wasm32),
# so a stub that says so lets the same runner source link against it.
printf '\nbool JS_HasStackOverflowed(JSRuntime *rt) { return false; }\n' >>"$P/examples/js-runner/quickjs/rquickjs-sys/quickjs/quickjs.c"
( cd "$P" && env -u CARGO_TARGET_DIR ./scripts/build-js-runner.sh ) >"$W/pristine.log" 2>&1 \
  || { tail -n 30 "$W/pristine.log" >&2; echo "quickjs-differential: the pristine build failed" >&2; exit 1; }
pristine="$P/examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm"
[ -f "$pristine" ] || { echo "quickjs-differential: no pristine runner at $pristine" >&2; exit 1; }
if cmp -s "$pristine" "$W/patched.wasm"; then
  echo "quickjs-differential: the pristine and the patched runner are byte-identical; the patches are not in the build" >&2; exit 1
fi

run() { # $1 = runner, $2 = label
  echo "== T5a corpus on the $2 runner"
  QUICKJS_DIFFERENTIAL_WASM="$1" RESTACT_REQUIRE_JS=1 cargo test -p restactd --test js_runner_differential
}
run "$pristine" pristine
UPDATE= run "$W/patched.wasm" patched
echo "== cost corpus (fuel per builtin call; setup cancels)"
for r in pristine patched; do
  wasm="$pristine"; [ "$r" = patched ] && wasm="$W/patched.wasm"
  QUICKJS_COST_OUT="$W/cost-$r.tsv" QUICKJS_DIFFERENTIAL_WASM="$wasm" cargo test -p restactd --test js_runner_cost >"$W/cost-$r.log" 2>&1 \
    || { tail -n 30 "$W/cost-$r.log" >&2; echo "quickjs-differential: the cost run failed on the $r runner" >&2; exit 1; }
  [ -s "$W/cost-$r.tsv" ] || { echo "quickjs-differential: the cost run wrote no table (the $r runner)" >&2; exit 1; }
done
CONTROL_TOLERANCE_PCT=0.001 # 63 fuel of 108M moved by the allocator patch (0020); a poll in a control would be far above it
# Named exceptions, each the measured figure rounded up; the cause of each row is its own, listed here:
# - proxy_own_keys_non_extensible/16 (+2.92%): the ownKeys checks charge each key, and each key's atom pays the hash check
#   (+2.63%); 0035 adds a flag test and an item-weight choice to every call, and the returned
#   list's charge and chunked release, which a list of 16 names does not amortise. No sort runs: the keys are not integers.
# - proxy_own_keys/16 (+2.55%): 0038's out-of-memory check on each key's atom allocation, 50 fuel a key, which a
#   16-key list cannot spread; the /2047 row stays within budget.
# - map_has_short_keys/2047 and /2049 (+4.06%): 0024's check, 3 fuel a call as at /16, 64 from 0005 to 0008 and 0020, and a
#   step of 1,831 that arrives with 0018 and that its code does not explain (it touches no Map, hash or string
#   comparison); the rest of the figure is runner-source layout (ADR-0186 D8).
# - map_has_string/16 (+2.89%): 0024's check, 3 fuel a call, plus 0018's layout step of 2,248.
# - map_has_rope/16 (+3.74%): a rope key is hashed leaf by leaf with each leaf charged, 56 fuel a call.
# - string_trim_both_run/16 (+3.05%): 0018's 94 fuel a call (the per-character count in the trim scan and one combined
#   charge for 32 spaces); 0023 to 0025 add nothing.
# - ab_resize/2047 and /2049 (+2.36%): 0017's +1.6%, plus 14 fuel a resize call from 0027 (the instructions of the moved
#   test and of the fold; ceil(2047/800) is 3 units with or without it); the rest of the figure is runner-source layout
#   (ADR-0186 D8).
# - ta_copywithin/2047 and /2049 (+2.28%): data layout. Rows that touch no stack, typed-array copy or Map code of the
#   series move by about 2% in either direction with the runner build, while every interpreter-only control stays within
#   0.001%. Patch 0033 moves none of the rows above (the series without it, with the same runner source, measures the same fuel).
# - json_parse/2047 and /2049 (+2.40%) and /100000 (+2.69%): the number lexer keeps the mantissa end and tests for a token
#   over 16 characters or with an exponent, about 9 fuel on every plain number; such a token is charged for its conversion
#   out of line (json_number_finish), so a document of many costly numbers cannot run one stretch past the tick bound.
# - ab_transfer/2047 and /2049 (+2.01%): data layout. Patch 0092 moves the row by +970 fuel and 0090 by -839, and both
#   change only the parser, which the marginal cost cancels; each adds or removes an engine string literal, which moves
#   the heap addresses QuickJS's shape hash depends on.
EXCEPTION_LIMITS="proxy_own_keys_non_extensible/16=3.0 proxy_own_keys/16=2.6 map_has_short_keys/2047=4.1 map_has_short_keys/2049=4.1 map_has_string/16=2.9 map_has_rope/16=3.8 string_trim_both_run/16=3.1 ab_resize/2047=2.4 ab_resize/2049=2.4 ta_copywithin/2047=2.3 ta_copywithin/2049=2.3 json_parse/2047=2.4 json_parse/2049=2.4 json_parse/100000=2.7 ab_transfer/2047=2.1 ab_transfer/2049=2.1"
awk -F'\t' -v tol="$CONTROL_TOLERANCE_PCT" -v exc="${COST_EXCEPTIONS:-^$}" -v named="$EXCEPTION_LIMITS" '
  BEGIN { n = split(named, e, " "); for (i = 1; i <= n; i++) { split(e[i], kv, "="); lim[kv[1]] = kv[2] } }
  NR == FNR { base[$1] = $2; next }
  { pr = base[$1]; pa = $2
    if (pr == "") { printf "%-32s no pristine figure\n", $1; bad = 1; next }
    ratio = pr > 0 ? (pa - pr) * 100 / pr : (pa > 0 ? 100 : 0)
    printf "%-32s pristine %12d  patched %12d  %+7.2f%%\n", $1, pr, pa, ratio
    if ($1 ~ /^control_/) { if ((ratio < 0 ? -ratio : ratio) > tol) { print "  FAIL: an interpreter-only control changed"; bad = 1 } }
    # regexp_replace_delete: each match is a poll unpatched QuickJS never made (about 16 fuel of 1,000 a match), and a coarser
    # charge breaks the 10M ceiling of control_regexp_backtracking
    else if (ratio > ($1 in lim ? lim[$1] : ($1 ~ exc || $1 ~ /^regexp_replace_delete\// ? 3 : ($1 ~ /\/16$/ ? 2.5 : 2)))) { print "  FAIL: over the cost budget"; bad = 1 } }
  END { exit bad }' "$W/cost-pristine.tsv" "$W/cost-patched.tsv" \
  || { echo "quickjs-differential: the cost corpus is over budget" >&2; exit 1; }
echo "== quickjs-differential: ok (pristine and patched runners agree on the corpus)"
