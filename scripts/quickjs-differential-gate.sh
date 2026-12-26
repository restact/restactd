#!/usr/bin/env bash
# The cost gate of scripts/quickjs-differential.sh (ADR-0182, Consequences): judges the fuel tables of the cost corpus
# (name<TAB>fuel) of the pristine and the patched runner.
#
#   quickjs-differential-gate.sh DIR
#
# DIR holds cost-pristine-<offset>.tsv and cost-patched-<offset>.tsv, one pair per heap offset. A row named name@count is
# one figure of the row `name`, measured with that many unused names before the script. A row is gated on the overhead of the
# per-side median fuel over the offsets and name counts, against its budget (2%, 2.5% for /16, 3% for COST_EXCEPTIONS rows and
# regexp_replace_delete, or its limit in EXCEPTION_LIMITS). A control moves between a few exact figures with the names made
# before it, so at every offset more than half of each side's figures must have an equal, within CONTROL_TOLERANCE_PCT, among
# the other side's, and the highest patched figure may be at most CONTROL_MAX_PCT above the highest pristine one. A row on one side only, a repeated one and a figure that is not a positive whole number fail.
# QUICKJS_DIFF_EXCEPTION_LIMITS replaces the list (the self-test).
set -euo pipefail
dir="${1:?usage: quickjs-differential-gate.sh DIR}"
# Fuel counts wasm instructions, so a control's figure is exact, but the allocator patch 0020 moves the arena rebuilds its
# setup pays (63 fuel of 108M); a poll in a control would be far above it. Fixed, so no environment can loosen it.
CONTROL_TOLERANCE_PCT=0.001
# The majority alone passes a cost that shows at fewer than half of the name counts (ADR-0182, Named cost rows and controls). Fixed as well.
CONTROL_MAX_PCT=2.5

# The named rows, their medians and their causes are in ADR-0182 (Consequences, and Named cost rows and controls).
EXCEPTION_LIMITS="${QUICKJS_DIFF_EXCEPTION_LIMITS-proxy_own_keys_non_extensible/16=3.0 proxy_own_keys/16=2.6 json_parse/2047=2.5 json_parse/2049=2.5 json_parse/100000=2.7 string_trim_few/2047=2.1 string_trim_few/2049=2.1 string_trim_few/100000=2.1 string_is_well_formed/16=2.6}"

shopt -s nullglob
pairs=0
joined="$(mktemp "${TMPDIR:-/tmp}/quickjs-differential-gate.XXXXXX")"
trap 'rm -f "$joined" "$joined.one"' EXIT
for pr in "$dir"/cost-pristine-*.tsv; do
  off="${pr##*/cost-pristine-}"; off="${off%.tsv}"
  pa="$dir/cost-patched-$off.tsv"
  [ -s "$pr" ] && [ -s "$pa" ] || { echo "quickjs-differential: offset $off has no pristine and patched table" >&2; exit 1; }
  # name, pristine fuel, patched fuel, offset; a fuel is empty when that side's table has no such row
  awk -F'\t' -v off="$off" '
    function refuse(why) { print "quickjs-differential: offset " off ": row " $1 " " why " in " FILENAME; stop = 1; exit 1 }
    $2 !~ /^[1-9][0-9]*$/ { refuse("has no positive whole figure") }
    (FILENAME, $1) in had { refuse("is listed twice") }
    { had[FILENAME, $1] = 1 }
    NR == FNR { base[$1] = $2; next } { print $1 "\t" base[$1] "\t" $2 "\t" off; seen[$1] = 1 }
    END { if (!stop) for (n in base) if (!(n in seen)) print n "\t" base[n] "\t\t" off }' "$pr" "$pa" >"$joined.one" \
    || { tail -n 1 "$joined.one" >&2; exit 1; }
  cat "$joined.one" >>"$joined"
  pairs=$((pairs + 1))
done
for pa in "$dir"/cost-patched-*.tsv; do
  off="${pa##*/cost-patched-}"; off="${off%.tsv}"
  [ -s "$dir/cost-pristine-$off.tsv" ] || { echo "quickjs-differential: offset $off has no pristine and patched table" >&2; exit 1; }
done
[ "$pairs" -gt 0 ] || { echo "quickjs-differential: no cost tables in $dir" >&2; exit 1; }

awk -F'\t' -v tol="$CONTROL_TOLERANCE_PCT" -v top="$CONTROL_MAX_PCT" -v exc="${COST_EXCEPTIONS:-^$}" -v named="$EXCEPTION_LIMITS" -v pairs="$pairs" '
  function sortv(v, m,   j, q, x) { for (j = 2; j <= m; j++) { x = v[j]; for (q = j - 1; q >= 1 && v[q] > x; q--) v[q + 1] = v[q]; v[q + 1] = x } }
  function med(v, m) { return (m % 2) ? v[(m + 1) / 2] : (v[m / 2] + v[m / 2 + 1]) / 2 }
  function pct(pr, pa) { return pr > 0 ? (pa - pr) * 100 / pr : (pa > 0 ? 100 : 0) }
  function abs(x) { return x < 0 ? -x : x }
  BEGIN { n = split(named, e, " "); for (i = 1; i <= n; i++) { split(e[i], kv, "="); lim[kv[1]] = kv[2] } }
  # why control NAME (m figures a side) changed, or "": judged at each offset over its name counts; tally says how many matched
  function control(name, m,   i, o, j, q, k, x, y, a, b, hr, ha, why) {
    tally = ""
    for (i = 1; i <= noffs; i++) {
      o = offlist[i]
      k = a = b = hr = ha = 0
      for (j = 1; j <= m; j++) if (at[name, j] == o) {
        k++; x = y = 0
        if (pr[name, j] > hr) hr = pr[name, j]
        if (pa[name, j] > ha) ha = pa[name, j]
        for (q = 1; q <= m; q++) if (at[name, q] == o) {
          if (abs(pct(pr[name, j], pa[name, q])) <= tol) x = 1
          if (abs(pct(pr[name, q], pa[name, j])) <= tol) y = 1
        }
        a += x; b += y
      }
      tally = tally " " o ":" a "/" b
      if (2 * a <= k || 2 * b <= k) why = why " (offset " o ": " a " of " k " pristine and " b " of " k " patched figures have an equal)"
      if (pct(hr, ha) > top) why = why sprintf(" (offset %s: the highest patched figure is %.2f%% above the highest pristine one)", o, pct(hr, ha))
    }
    return why
  }
  { full = $1; name = full; sub(/@[0-9]+$/, "", name)
    if (!(name in seen)) { seen[name] = 1; order[++rows] = name }
    if ($2 == "" || $3 == "") { nofig[name] = 1; next }
    if (!($4 in offs)) { offs[$4] = 1; offlist[++noffs] = $4 }
    if (!((name, full) in known)) { known[name, full] = 1; variants[name]++ }
    k = ++cnt[name]; pr[name, k] = $2 + 0; pa[name, k] = $3 + 0; at[name, k] = $4 }
  END {
    for (i = 1; i <= rows; i++) {
      name = order[i]
      if (name in nofig) { printf "%-32s no pristine or no patched figure\n  FAIL: a row is on one side only\n", name; bad = 1; continue }
      m = cnt[name]
      if (m != pairs * variants[name]) { printf "%-32s measured at %d of %d offsets and name counts\n  FAIL: a row is missing from a table\n", name, m, pairs * variants[name]; bad = 1; continue }
      for (j = 1; j <= m; j++) { a[j] = pr[name, j]; b[j] = pa[name, j] }
      sortv(a, m); sortv(b, m)
      ratio = pct(med(a, m), med(b, m))
      if (name ~ /^control_/) budget = tol
      else if (name in lim) budget = lim[name]
      else budget = (name ~ exc || name ~ /^regexp_replace_delete\//) ? 3 : (name ~ /\/16$/ ? 2.5 : 2)
      printf "%-32s median %+7.2f%%  pristine %d..%d  patched %d..%d  budget %.3g%%\n", name, ratio, a[1], a[m], b[1], b[m], budget
      if (name ~ /^control_/) { why = control(name, m); print "  figures with an equal, pristine/patched of " m / pairs " at each offset:" tally; if (why != "") { print "  FAIL: an interpreter-only control changed" why; bad = 1 } }
      else if (ratio > budget) { print "  FAIL: over the cost budget"; bad = 1 }
    }
    printf "%d heap offsets\n", pairs
    exit bad }' "$joined"
