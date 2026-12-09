#!/usr/bin/env bash
# The cost gate of scripts/quickjs-differential.sh (ADR-0182, Consequences): judges the fuel tables of the cost corpus
# (name<TAB>fuel) of the pristine and the patched runner.
#
#   quickjs-differential-gate.sh DIR
#
# DIR holds cost-pristine-<offset>.tsv and cost-patched-<offset>.tsv, one pair per heap offset. A row is gated on the
# overhead of the per-side median fuel over the offsets, against its budget (2%, 2.5% for /16, 3% for COST_EXCEPTIONS rows
# and regexp_replace_delete, or its limit in EXCEPTION_LIMITS); a control must match at every offset, pair by pair, within
# CONTROL_TOLERANCE_PCT; a row on one side only fails. QUICKJS_DIFF_EXCEPTION_LIMITS replaces the list (the self-test).
set -euo pipefail
dir="${1:?usage: quickjs-differential-gate.sh DIR}"
# Fuel counts wasm instructions, so a control's figure is exact, but the allocator patch 0020 moves the arena rebuilds its
# setup pays (63 fuel of 108M); a poll in a control would be far above it. Fixed, so no environment can loosen it.
CONTROL_TOLERANCE_PCT=0.001

# The named rows, their medians and their causes are in ADR-0182 (Consequences and Approval).
EXCEPTION_LIMITS="${QUICKJS_DIFF_EXCEPTION_LIMITS-proxy_own_keys_non_extensible/16=3.0 proxy_own_keys/16=2.6 json_parse/2047=2.4 json_parse/2049=2.4 json_parse/100000=2.7 string_trim_few/2047=2.1 string_trim_few/2049=2.1 string_trim_few/100000=2.1 string_is_well_formed/16=2.6}"

shopt -s nullglob
pairs=0
joined="$(mktemp "${TMPDIR:-/tmp}/quickjs-differential-gate.XXXXXX")"
trap 'rm -f "$joined"' EXIT
for pr in "$dir"/cost-pristine-*.tsv; do
  off="${pr##*/cost-pristine-}"; off="${off%.tsv}"
  pa="$dir/cost-patched-$off.tsv"
  [ -s "$pr" ] && [ -s "$pa" ] || { echo "quickjs-differential: offset $off has no pristine and patched table" >&2; exit 1; }
  # name, pristine fuel, patched fuel; either is empty when that side's table has no such row
  awk -F'\t' 'NR == FNR { base[$1] = $2; next } { print $1 "\t" base[$1] "\t" $2; seen[$1] = 1 }
    END { for (n in base) if (!(n in seen)) print n "\t" base[n] "\t" }' "$pr" "$pa" >>"$joined"
  pairs=$((pairs + 1))
done
for pa in "$dir"/cost-patched-*.tsv; do
  off="${pa##*/cost-patched-}"; off="${off%.tsv}"
  [ -s "$dir/cost-pristine-$off.tsv" ] || { echo "quickjs-differential: offset $off has no pristine and patched table" >&2; exit 1; }
done
[ "$pairs" -gt 0 ] || { echo "quickjs-differential: no cost tables in $dir" >&2; exit 1; }

awk -F'\t' -v tol="$CONTROL_TOLERANCE_PCT" -v exc="${COST_EXCEPTIONS:-^$}" -v named="$EXCEPTION_LIMITS" -v pairs="$pairs" '
  function sortv(v, m,   j, q, x) { for (j = 2; j <= m; j++) { x = v[j]; for (q = j - 1; q >= 1 && v[q] > x; q--) v[q + 1] = v[q]; v[q + 1] = x } }
  function med(v, m) { return (m % 2) ? v[(m + 1) / 2] : (v[m / 2] + v[m / 2 + 1]) / 2 }
  function pct(pr, pa) { return pr > 0 ? (pa - pr) * 100 / pr : (pa > 0 ? 100 : 0) }
  function abs(x) { return x < 0 ? -x : x }
  BEGIN { n = split(named, e, " "); for (i = 1; i <= n; i++) { split(e[i], kv, "="); lim[kv[1]] = kv[2] } }
  { name = $1
    if (!(name in seen)) { seen[name] = 1; order[++rows] = name }
    if ($2 == "" || $3 == "") { nofig[name] = 1; next }
    k = ++cnt[name]; pr[name, k] = $2; pa[name, k] = $3 }
  END {
    for (i = 1; i <= rows; i++) {
      name = order[i]
      if (name in nofig) { printf "%-32s no pristine or no patched figure\n  FAIL: a row is on one side only\n", name; bad = 1; continue }
      m = cnt[name]
      if (m != pairs) { printf "%-32s measured at %d of %d offsets\n  FAIL: a row is missing from a table\n", name, m, pairs; bad = 1; continue }
      ctl = 0
      for (j = 1; j <= m; j++) { a[j] = pr[name, j]; b[j] = pa[name, j]; d = abs(pct(a[j], b[j])); if (d > ctl) ctl = d }
      sortv(a, m); sortv(b, m)
      ratio = pct(med(a, m), med(b, m))
      if (name ~ /^control_/) budget = tol
      else if (name in lim) budget = lim[name]
      else budget = (name ~ exc || name ~ /^regexp_replace_delete\//) ? 3 : (name ~ /\/16$/ ? 2.5 : 2)
      printf "%-32s median %+7.2f%%  pristine %d..%d  patched %d..%d  budget %.3g%%\n", name, ratio, a[1], a[m], b[1], b[m], budget
      if (name ~ /^control_/) { if (ctl > tol) { print "  FAIL: an interpreter-only control changed"; bad = 1 } }
      else if (ratio > budget) { print "  FAIL: over the cost budget"; bad = 1 }
    }
    printf "%d heap offsets\n", pairs
    exit bad }' "$joined"
