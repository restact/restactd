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
# Ten rows are named exceptions with their own limit, each its measured figure rounded up (EXCEPTION_LIMITS below).
# Every size is judged: the cost is marginal (fuel of K2 calls minus K1 calls, the empty loop removed), which cancels the
# two builds' different data layouts.
set -euo pipefail
ROOT="$(cd "$(dirname "$0")/.." && pwd -P)"
cd "$ROOT"
W="$(mktemp -d "${TMPDIR:-/tmp}/quickjs-differential.XXXXXX")"
[ "${KEEP:-0}" = 1 ] && echo "work dir kept: $W" || trap 'rm -rf "$W"' EXIT

echo "== patched runner"
./scripts/build-js-runner.sh >"$W/patched.log" 2>&1 || { tail -n 30 "$W/patched.log" >&2; echo "quickjs-differential: the patched build failed" >&2; exit 1; }
patched="$ROOT/examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm"
cp "$patched" "$W/patched.wasm"

# The pristine build is the same crate sources with the [patch] and exclude removed, so cargo takes rquickjs-sys
# from the registry; the committed lock fixes every other version.
echo "== pristine runner (rquickjs-sys from the registry)"
mkdir -p "$W/p/examples"
cp -R wit "$W/p/wit"
mkdir "$W/p/examples/js-runner"
cp -R examples/js-runner/src examples/js-runner/Cargo.lock "$W/p/examples/js-runner/"
# rquickjs-core asks for a caret `rquickjs-sys`, so the exact pin from SOURCE goes in as a direct dependency, and the
# resolved lock entry is checked against SOURCE's crate hash below.
src() { sed -n "s/^$1=//p" examples/js-runner/quickjs/SOURCE | head -n1; }
VERSION="$(src VERSION)"; SHA="$(src SHA256)"
[ -n "$VERSION" ] && [ -n "$SHA" ] || { echo "quickjs-differential: SOURCE needs VERSION and SHA256" >&2; exit 1; }
awk -v pin="rquickjs-sys = \"=$VERSION\"" '/^# The vendored rquickjs-sys/{skip=1} !skip{print} /^\[dependencies\]/{print pin}' \
  examples/js-runner/Cargo.toml >"$W/p/examples/js-runner/Cargo.toml"
printf '\n[workspace]\n' >>"$W/p/examples/js-runner/Cargo.toml"
( cd "$W/p/examples/js-runner" && CARGO_TARGET_DIR="$W/p/target" cargo component build --release --target wasm32-wasip2 ) \
  >"$W/pristine.log" 2>&1 || { tail -n 30 "$W/pristine.log" >&2; echo "quickjs-differential: the pristine build failed" >&2; exit 1; }
blk="$(awk '/^name = "rquickjs-sys"$/{s=1;next} s&&/^(\[\[|$)/{exit} s{print}' "$W/p/examples/js-runner/Cargo.lock")"
if ! printf '%s\n' "$blk" | grep -qx "version = \"$VERSION\"" || ! printf '%s\n' "$blk" | grep -qx "checksum = \"$SHA\""; then
  echo "quickjs-differential: the pristine build did not resolve rquickjs-sys $VERSION with checksum $SHA (SOURCE); it is not the pinned crate" >&2
  printf '%s\n' "$blk" >&2; exit 1
fi
pristine="$W/p/target/wasm32-wasip2/release/js_runner.wasm"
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
# Named exceptions, each the measured figure rounded up:
# - bigint_parse_hex/16 (+2.50%): the per-call charge and the windowed digit scan, fixed work a 16-digit literal cannot spread.
# - proxy_own_keys_non_extensible/16 (+2.63%): the ownKeys checks charge each key, and each key's atom pays the hash check.
# - map_has_short_keys/16 and /100000 (+2.66%): every key pays the hash charge's length check and the stop test after it.
# - map_has_rope/16 (+5.35%): a rope key is hashed leaf by leaf with each leaf charged, so a deep rope polls within one call.
# - map_has_short_keys/2047 and /2049 (+4.64%): the same per-key check, at sizes where it falls on a poll the pristine build lacks.
# - set_union_setlike/2047 and /2049 (+2.33%) and /100000 (+2.40%): the per-key check on top of 0022's number-key mix, which
#   costs this row 0.6% alone.
EXCEPTION_LIMITS="bigint_parse_hex/16=2.6 proxy_own_keys_non_extensible/16=2.7 map_has_short_keys/16=2.7 map_has_short_keys/100000=2.7 map_has_rope/16=5.4 map_has_short_keys/2047=4.7 map_has_short_keys/2049=4.7 set_union_setlike/2047=2.4 set_union_setlike/2049=2.4 set_union_setlike/100000=2.5"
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
