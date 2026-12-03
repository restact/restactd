#!/usr/bin/env bash
# The cost gate of scripts/quickjs-differential.sh (ADR-0182): judges the fuel tables of the cost corpus
# (host/tests/js_runner_cost.rs, name<TAB>fuel) of the pristine and the patched runner.
#
#   quickjs-differential-gate.sh DIR
#
# DIR holds cost-pristine-<offset>.tsv and cost-patched-<offset>.tsv, one pair per heap offset: the two runners built
# with the same zero-initialised pad (<offset> bytes) appended to quickjs.c, so the code is identical and only the
# heap addresses move. QuickJS hashes heap addresses (the shape hash mixes in the prototype pointer, a Map or Set
# key hashes its object pointer), so one layout moves a row's fuel by up to about 1.5% either way, and the overhead
# by as much, with no code change. A row is judged on the MEDIAN over the offsets of its overhead (patched minus
# pristine, over pristine, each pair taken at one offset, the single measurement the gate made before); the table also
# shows the min and the max.
#
# Budget of a row: 2%; 2.5% for a /16 row (on a tiny input the fixed per-call work outweighs the work the checks
# bound); 3% for a row COST_EXCEPTIONS (a regexp over row names, default none) matches and for
# regexp_replace_delete (each match is a poll unpatched QuickJS never made, about 16 fuel of 1,000 a match, and a
# coarser charge breaks the 10M ceiling of control_regexp_backtracking); the named limit of EXCEPTION_LIMITS for a
# named row. An interpreter-only control (control_*) must cost the same fuel at EVERY offset within CONTROL_TOLERANCE_PCT
# (fuel counts wasm instructions, so a figure is exact, but the allocator patch 0020 moves the arena rebuilds its setup
# pays; a poll in a control would be far above it). QUICKJS_DIFF_EXCEPTION_LIMITS replaces the list (the self-test).
set -euo pipefail
dir="${1:?usage: quickjs-differential-gate.sh DIR}"
CONTROL_TOLERANCE_PCT="${CONTROL_TOLERANCE_PCT:-0.001}"

# Named exceptions, each its median overhead rounded up to 0.1 (the row's own cause):
# - proxy_own_keys_non_extensible/16 (+2.96%): the ownKeys checks charge each key, and each key's atom pays the hash check;
#   0035 adds a flag test and an item-weight choice to every call, and the returned list's charge and chunked release,
#   which a list of 16 names does not amortise. No sort runs: the keys are not integers.
# - proxy_own_keys/16 (+2.55%): 0038's out-of-memory check on each key's atom allocation, 50 fuel a key, which a 16-key
#   list cannot spread; the /2047 row stays within budget.
# - map_has_short_keys/2047 and /2049 (+2.33%, 0.8 to 3.8 across the offsets): 0024's check, 3 fuel a call as at /16, and 64
#   from 0005 to 0008 and 0020. The row is the most layout-sensitive of the corpus, since a Map key hashes its heap
#   address, so its limit is its median, not a bound for any one layout.
# - map_has_rope/16 (+3.74%): a rope key is hashed leaf by leaf with each leaf charged, 56 fuel a call.
# - json_parse/2047 and /2049 (+2.39%, +2.40%) and /100000 (+2.69%): the number lexer keeps the mantissa end and tests for
#   a token over 16 characters or with an exponent, about 9 fuel on every plain number; such a token is charged for its
#   conversion out of line (json_number_finish), so a document of many costly numbers cannot run one stretch past the
#   tick bound.
EXCEPTION_LIMITS="${QUICKJS_DIFF_EXCEPTION_LIMITS-proxy_own_keys_non_extensible/16=3.0 proxy_own_keys/16=2.6 map_has_short_keys/2047=2.4 map_has_short_keys/2049=2.4 map_has_rope/16=3.8 json_parse/2047=2.4 json_parse/2049=2.4 json_parse/100000=2.7}"

shopt -s nullglob
pairs=0
joined="$(mktemp "${TMPDIR:-/tmp}/quickjs-differential-gate.XXXXXX")"
trap 'rm -f "$joined"' EXIT
for pr in "$dir"/cost-pristine-*.tsv; do
  off="${pr##*/cost-pristine-}"; off="${off%.tsv}"
  pa="$dir/cost-patched-$off.tsv"
  [ -s "$pr" ] && [ -s "$pa" ] || { echo "quickjs-differential: offset $off has no pristine and patched table" >&2; exit 1; }
  # name, pristine fuel (empty when the pristine table has no such row), patched fuel
  awk -F'\t' 'NR == FNR { base[$1] = $2; next } { print $1 "\t" base[$1] "\t" $2 }' "$pr" "$pa" >>"$joined"
  pairs=$((pairs + 1))
done
[ "$pairs" -gt 0 ] || { echo "quickjs-differential: no cost tables in $dir" >&2; exit 1; }

awk -F'\t' -v tol="$CONTROL_TOLERANCE_PCT" -v exc="${COST_EXCEPTIONS:-^$}" -v named="$EXCEPTION_LIMITS" -v pairs="$pairs" '
  BEGIN { n = split(named, e, " "); for (i = 1; i <= n; i++) { split(e[i], kv, "="); lim[kv[1]] = kv[2] } }
  { name = $1
    if (!(name in seen)) { seen[name] = 1; order[++rows] = name }
    if ($2 == "") { nobase[name] = 1; next }
    ratio = $2 > 0 ? ($3 - $2) * 100 / $2 : ($3 > 0 ? 100 : 0)
    k = ++cnt[name]; r[name, k] = ratio }
  END {
    for (i = 1; i <= rows; i++) {
      name = order[i]
      if (name in nobase) { printf "%-32s no pristine figure\n", name; bad = 1; continue }
      m = cnt[name]
      if (m != pairs) { printf "%-32s measured at %d of %d offsets\n  FAIL: a row is missing from a table\n", name, m, pairs; bad = 1; continue }
      for (j = 1; j <= m; j++) v[j] = r[name, j]
      for (j = 2; j <= m; j++) { x = v[j]; for (q = j - 1; q >= 1 && v[q] > x; q--) v[q + 1] = v[q]; v[q + 1] = x }
      med = (m % 2) ? v[(m + 1) / 2] : (v[m / 2] + v[m / 2 + 1]) / 2
      if (name ~ /^control_/) budget = tol
      else if (name in lim) budget = lim[name]
      else budget = (name ~ exc || name ~ /^regexp_replace_delete\//) ? 3 : (name ~ /\/16$/ ? 2.5 : 2)
      printf "%-32s median %+7.2f%%  min %+7.2f%%  max %+7.2f%%  budget %.3g%%\n", name, med, v[1], v[m], budget
      if (name ~ /^control_/) {
        if ((v[1] < 0 ? -v[1] : v[1]) > tol || (v[m] < 0 ? -v[m] : v[m]) > tol) { print "  FAIL: an interpreter-only control changed"; bad = 1 }
      } else if (med > budget) { print "  FAIL: over the cost budget"; bad = 1 }
    }
    printf "%d heap offsets\n", pairs
    exit bad }' "$joined"
