#!/usr/bin/env bash
# Contract test for scripts/quickjs-differential-gate.sh (ADR-0182): the cost gate judges each row on the median over the
# heap offsets and name counts, with the budgets, the named limits and the exact controls. Driven by fixture tables; builds no runner.
set -u
here="$(cd "$(dirname "$0")" && pwd)"
gate="$here/quickjs-differential-gate.sh"
tmp="$(mktemp -d "${TMPDIR:-/tmp}/quickjs-differential-selftest.XXXXXX")"
trap 'rm -rf "$tmp"' EXIT
fail=0
ok()  { echo "ok   - $1"; }
bad() { echo "FAIL - $1"; fail=1; }

[ -x "$gate" ] || { echo "FAIL - $gate is missing or not executable"; exit 1; }

# fx DIR ROW PCT...: one row, its overhead at each offset in turn (offsets 0, 16, 32, ...); pristine fuel is 1,000,000
fx() {
  local d="$1" row="$2" off=0; shift 2
  mkdir -p "$d"
  for pct in "$@"; do
    printf '%s\t%s\n' "$row" 1000000 >>"$d/cost-pristine-$off.tsv"
    awk -v r="$row" -v p="$pct" 'BEGIN { printf "%s\t%d\n", r, 1000000 + p * 10000 + (p < 0 ? -0.5 : 0.5) }' >>"$d/cost-patched-$off.tsv"
    off=$((off + 16))
  done
}
# check DESC EXPECT-RC PATTERN DIR [ENV...]: the gate's exit code, and a line of its output that matches
check() {
  local desc="$1" want="$2" pat="$3" d="$4" out rc; shift 4
  out="$(env "$@" "$gate" "$d" 2>&1)"; rc=$?
  if [ "$rc" = "$want" ] && { [ -z "$pat" ] || grep -qE -- "$pat" <<<"$out"; }; then ok "$desc"
  else bad "$desc (exit $rc, wanted $want; pattern '$pat')"; printf '%s\n' "$out" | sed 's/^/       /'; fi
}
none=QUICKJS_DIFF_EXCEPTION_LIMITS=

# fxv DIR ROW PRISTINE-FUEL,... PATCHED-FUEL,...: a row with explicit fuel at each offset
fxv() {
  local d="$1" row="$2" off=0 i; local -a p q
  IFS=, read -ra p <<<"$3"; IFS=, read -ra q <<<"$4"
  mkdir -p "$d"
  for i in "${!p[@]}"; do
    printf '%s\t%s\n' "$row" "${p[$i]}" >>"$d/cost-pristine-$off.tsv"; printf '%s\t%s\n' "$row" "${q[$i]}" >>"$d/cost-patched-$off.tsv"
    off=$((off + 16))
  done
}

# the median decides: one bad offset of eight passes, a bad median fails although the minimum is fine
d="$tmp/a"; fx "$d" string_repeat/2047 1.0 1.2 1.4 1.5 1.6 1.8 2.9 3.5
check "one offset over budget, median within it: pass, and the table shows the median and the min and max of each side" 0 'string_repeat/2047 +median +\+1\.55% +pristine 1000000\.\.1000000 +patched 1010000\.\.1035000 +budget 2%' "$d" $none
d="$tmp/b"; fx "$d" string_repeat/2047 1.0 2.1 2.2 2.3 2.4 2.5 2.6 2.7
check "median over budget with a low minimum: fail, naming the row" 1 'FAIL: over the cost budget' "$d" $none
d="$tmp/b1"; fx "$d" string_repeat/2047 2.2
check "a single offset is one layout: 2.2% fails the 2% budget" 1 'FAIL: over the cost budget' "$d" $none
d="$tmp/b2"; fx "$d" string_repeat/2047 1.9
check "a single offset within budget passes" 0 '' "$d" $none

# the sides are judged on their own medians, not on pair by pair ratios: here the pairs' median overhead is 0%
d="$tmp/j1"; fxv "$d" row_a/2047 1000,1000,1000,1100,1100 1030,1030,1000,1090,1090
check "per-side medians 1000 and 1030 (+3%) fail although the paired median is 0%" 1 'row_a/2047 +median +\+3\.00% +pristine 1000\.\.1100 +patched 1000\.\.1090' "$d" $none
d="$tmp/j2"; fxv "$d" row_a/2047 1000,1100,1100,1000,900 1000,1000,1000,1000,1000
check "per-side medians 1000 and 1000 pass although the pairs differ by up to 11%" 0 'median +\+0\.00%' "$d" $none

# an even count takes the mean of the two middle values
d="$tmp/c1"; fx "$d" row_a/2047 1.5 1.8 2.1 5.0
check "four offsets, middle pair 1.8 and 2.1 (mean 1.95): pass" 0 '\+1\.95%' "$d" $none
d="$tmp/c2"; fx "$d" row_a/2047 1.5 1.9 2.2 5.0
check "four offsets, middle pair 1.9 and 2.2 (mean 2.05): fail" 1 'FAIL: over the cost budget' "$d" $none
# a negative overhead is a faster patched build, never a failure
d="$tmp/c3"; fx "$d" row_a/2047 -3.0 -1.0 -2.0
check "a negative median passes" 0 '' "$d" $none

# budgets: a /16 row 2.5%, a COST_EXCEPTIONS row and regexp_replace_delete 3%, any other row 2%
d="$tmp/d1"; fx "$d" row_a/16 2.4 2.4 2.4
check "a /16 row at 2.4%: pass" 0 'budget 2\.5%' "$d" $none
d="$tmp/d2"; fx "$d" row_a/16 2.6 2.6 2.6
check "a /16 row at 2.6%: fail" 1 'FAIL: over the cost budget' "$d" $none
d="$tmp/d3"; fx "$d" row_a/2047 2.4 2.4 2.4
check "a larger row at 2.4%: fail" 1 'FAIL: over the cost budget' "$d" $none
d="$tmp/d4"; fx "$d" str_cmp/2047 2.9 2.9 2.9
check "a row COST_EXCEPTIONS does not match, at 2.9%: fail" 1 'FAIL' "$d" $none
check "the same row under COST_EXCEPTIONS: pass at the 3% budget" 0 'budget 3%' "$d" $none 'COST_EXCEPTIONS=^str_cmp/'
d="$tmp/d5"; fx "$d" regexp_replace_delete/2047 2.9 2.9 2.9
check "regexp_replace_delete at 2.9%: pass (3%)" 0 'budget 3%' "$d" $none
d="$tmp/d6"; fx "$d" regexp_replace_delete/2047 3.1 3.1 3.1
check "regexp_replace_delete at 3.1%: fail" 1 'FAIL' "$d" $none

# a named limit replaces the budget, up or down
lim='QUICKJS_DIFF_EXCEPTION_LIMITS=named_row/16=3.0 tight_row/2047=1.5'
d="$tmp/e1"; fx "$d" named_row/16 2.9 2.9 2.9
check "a named row at 2.9% under limit 3.0: pass" 0 'budget 3%' "$d" "$lim"
d="$tmp/e2"; fx "$d" named_row/16 3.1 3.1 3.1
check "a named row at 3.1% under limit 3.0: fail" 1 'FAIL' "$d" "$lim"
d="$tmp/e3"; fx "$d" tight_row/2047 1.6 1.6 1.6
check "a named limit below the default budget binds: 1.6% under 1.5 fails" 1 'FAIL' "$d" "$lim"
d="$tmp/e4"; fx "$d" named_row/16 3.5 3.5 3.5 1.0 1.0 1.0 1.0
check "a named row is judged on its median too" 0 '' "$d" "$lim"

# precedence: a named limit beats COST_EXCEPTIONS and the regexp_replace_delete budget, and a control stays exact
d="$tmp/h1"; fx "$d" tight_row/2047 1.6 1.6 1.6
check "a named row also matched by COST_EXCEPTIONS keeps its named limit" 1 'FAIL' "$d" "$lim" 'COST_EXCEPTIONS=^tight_row'
d="$tmp/h2"; fx "$d" regexp_replace_delete/2047 2.5 2.5 2.5
check "a named limit on regexp_replace_delete beats its 3% budget" 1 'FAIL' "$d" 'QUICKJS_DIFF_EXCEPTION_LIMITS=regexp_replace_delete/2047=2.0'
d="$tmp/h3"; fx "$d" control_loop/2047 0.5 0.5 0.5
check "a control named in the limits list stays exact" 1 'FAIL: an interpreter-only control changed' "$d" 'QUICKJS_DIFF_EXCEPTION_LIMITS=control_loop/2047=1.0'
d="$tmp/h4"; fx "$d" control_loop/2047 0.5 0.5 0.5
check "the environment cannot loosen the control tolerance" 1 'FAIL: an interpreter-only control changed' "$d" $none CONTROL_TOLERANCE_PCT=5

# the shipped limits: each passes just under its limit and fails just over it
n=0
for row in proxy_own_keys_non_extensible/16=3.0:2.9:3.1 proxy_own_keys/16=2.6:2.5:2.7 \
           json_parse/2047=2.5:2.4:2.6 json_parse/2049=2.5:2.4:2.6 json_parse/100000=2.7:2.6:2.8; do
  name="${row%%=*}"; IFS=: read -r lim under over <<<"${row#*=}"
  n=$((n + 1)); d="$tmp/s${n}u"; fx "$d" "$name" "$under" "$under" "$under"
  check "$name at $under% passes its shipped limit $lim" 0 "budget $(awk -v l="$lim" 'BEGIN { printf "%.3g", l }')%" "$d"
  d="$tmp/s${n}o"; fx "$d" "$name" "$over" "$over" "$over"
  check "$name at $over% fails its shipped limit $lim" 1 'FAIL: over the cost budget' "$d"
done

# controls match at every offset, so the median does not excuse one
d="$tmp/f1"; fx "$d" control_loop/2047 0 0 0 0
check "a control that matches at every offset: pass" 0 'control_loop/2047 +median +\+0\.00%' "$d" $none
d="$tmp/f2"; fx "$d" control_loop/2047 0 0 0.01 0 0
check "a control 0.01% off at one offset of five: fail" 1 'FAIL: an interpreter-only control changed' "$d" $none
d="$tmp/f3"; fx "$d" control_loop/2047 0 0 -0.01 0 0
check "a control 0.01% under at one offset: fail" 1 'FAIL: an interpreter-only control changed' "$d" $none
d="$tmp/f4"; fx "$d" control_loop/2047 0 0.0005 0
check "a control 0.0005% off (inside CONTROL_TOLERANCE_PCT): pass" 0 '' "$d" $none

# a row measured behind several counts of unused names (name@count); the figures are the engine's own
# fxn DIR OFFSET ROW COUNT:PRISTINE:PATCHED...
fxn() {
  local d="$1" off="$2" row="$3" v pr pa; shift 3
  mkdir -p "$d"
  for v in "$@"; do
    IFS=: read -r v pr pa <<<"$v"
    printf '%s@%s\t%s\n' "$row" "$v" "$pr" >>"$d/cost-pristine-$off.tsv"; printf '%s@%s\t%s\n' "$row" "$v" "$pa" >>"$d/cost-patched-$off.tsv"
  done
}
d="$tmp/n1"; fxn "$d" 0 control_calls 0:87203306:89303441 7:89303306:87203441 14:87203306:87203441
check "a control whose sides collide at different counts: pass" 0 'control_calls ' "$d" $none
d="$tmp/n2"; fxn "$d" 0 control_array 0:78211048:77473019 7:78211048:78211291 14:78211048:78211291
check "a control with a cheaper patched figure beside the common one: pass" 0 '' "$d" $none
d="$tmp/n3"; fxn "$d" 0 control_calls 0:87203306:87754526 7:89303306:89854526
check "a poll that moves every figure: fail" 1 'FAIL: an interpreter-only control changed \(offset 0: 0 of 2 pristine and 0 of 2 patched figures have an equal\)' "$d" $none
d="$tmp/n4"; fxn "$d" 0 control_calls 0:87203306:89303441 7:89303306:91403441
check "a poll that costs what a collision does shares a figure, but only with half of them: fail" 1 'offset 0: 1 of 2 pristine and 1 of 2 patched' "$d" $none
d="$tmp/n10"; fxn "$d" 0 control_calls 0:87202410:87203441 7:87203306:87203350 14:87203306:87203441
check "a cheaper pristine figure that the patched side lacks: pass" 0 '' "$d" $none
d="$tmp/n11"; fxn "$d" 0 control_calls 0:100000000:100000000 7:101000000:100000000 14:102000000:100000000
check "only the patched side has a majority: fail" 1 'offset 0: 1 of 3 pristine and 3 of 3 patched' "$d" $none
d="$tmp/n12"; fxn "$d" 0 control_calls 0:100000000:100000000 7:100000000:101000000 14:100000000:102000000
check "only the pristine side has a majority: fail" 1 'offset 0: 3 of 3 pristine and 1 of 3 patched' "$d" $none
d="$tmp/n13"; fxn "$d" 0 control_calls 0:100000000:102400000 7:100000000:100000000 14:100000000:100000000
check "a patched figure 2.4% above the highest pristine one, at one count of three: pass" 0 '0:3/2' "$d" $none
d="$tmp/n14"; fxn "$d" 0 control_calls 0:100000000:102600000 7:100000000:100000000 14:100000000:100000000
check "a patched figure 2.6% above the highest pristine one, at one count of three: fail" 1 'changed \(offset 0: the highest patched figure is 2\.60% above' "$d" $none
check "the environment cannot loosen the control maximum" 1 'the highest patched figure is 2\.60% above' "$d" $none CONTROL_MAX_PCT=50
d="$tmp/n15"; fxn "$d" 0 control_calls 0:110000000:110000000 7:100000000:100000000 14:100000000:100000000
fxn "$d" 16 control_calls 0:100000000:110000000 7:100000000:100000000 14:100000000:100000000
check "the control maximum is judged at each offset: fail" 1 'changed \(offset 16: the highest patched figure is 10\.00% above' "$d" $none
d="$tmp/n5"; fxn "$d" 0 control_calls 0:87203306:87203441; fxn "$d" 16 control_calls 0:87203306:87754526
check "a control with a common figure at one offset of two: fail, naming the other" 1 'changed \(offset 16: 0 of 1 pristine and 0 of 1 patched figures have an equal\)$' "$d" $none
d="$tmp/n6"; fxn "$d" 0 row_a/2047 0:1000000:1025000 7:1000000:1019000 14:1000000:1018000
check "the median is over the name counts: 2.5, 1.9 and 1.8% pass the 2% budget" 0 'row_a/2047 +median +\+1\.90%' "$d" $none
d="$tmp/n7"; fxn "$d" 0 row_a/2047 0:1000000:1019000 7:1000000:1025000 14:1000000:1024000
check "a median over the name counts of 2.4%: fail" 1 'FAIL: over the cost budget' "$d" $none
d="$tmp/n8"; fxn "$d" 0 row_a/2047 0:1000:1000 7:1000:1000; sed -i.bak '/@7/d' "$d/cost-patched-0.tsv"
check "a name count on one side only: fail" 1 'FAIL: a row is on one side only' "$d" $none
d="$tmp/n9"; fxn "$d" 0 row_a/2047 0:1000:1000 7:1000:1000; fxn "$d" 16 row_a/2047 0:1000:1000
check "a name count missing at one offset: fail" 1 'measured at 3 of 4 offsets and name counts' "$d" $none

# a table that cannot be judged fails closed
d="$tmp/g1"; fx "$d" row_a/2047 1.0 1.0; printf 'row_b/2047\t5\n' >>"$d/cost-patched-0.tsv"
check "a patched row with no pristine figure: fail" 1 'FAIL: a row is on one side only' "$d" $none
d="$tmp/g1b"; fx "$d" row_a/2047 1.0 1.0; printf 'row_b/2047\t5\n' >>"$d/cost-pristine-0.tsv"
check "a pristine row with no patched figure: fail" 1 'FAIL: a row is on one side only' "$d" $none
d="$tmp/g2"; fx "$d" row_a/2047 1.0 1.0 1.0; printf 'row_b/2047\t5\n' >>"$d/cost-pristine-0.tsv"; printf 'row_b/2047\t5\n' >>"$d/cost-patched-0.tsv"
check "a row missing from some offsets: fail" 1 'measured at 1 of 3 offsets' "$d" $none
d="$tmp/g3"; fx "$d" row_a/2047 1.0 1.0; rm "$d/cost-patched-16.tsv"
check "an offset with no patched table: fail" 1 'offset 16 has no pristine and patched table' "$d" $none
d="$tmp/g3b"; fx "$d" row_a/2047 1.0 1.0; rm "$d/cost-pristine-16.tsv"
check "an offset with no pristine table: fail" 1 'offset 16 has no pristine and patched table' "$d" $none
n=0
for fig in abc nan 0 -5 1.5 ''; do
  for side in pristine patched both; do
    n=$((n + 1)); d="$tmp/junk$n"; fx "$d" row_a/2047 1.0 1.0
    case "$side" in both) sides="pristine patched" ;; *) sides="$side" ;; esac
    for s in $sides; do printf 'row_a/2047\t%s\n' "$fig" >"$d/cost-$s-16.tsv"; done
    check "the figure '$fig' on $side: fail" 1 'offset 16: row row_a/2047 has no positive whole figure' "$d" $none
  done
done
d="$tmp/junk0"; fx "$d" control_loop/2047 0; printf 'control_loop/2047\tERR\n' | tee "$d/cost-pristine-0.tsv" >"$d/cost-patched-0.tsv"
check "a control with no number on either side: fail" 1 'has no positive whole figure' "$d" $none
d="$tmp/g5"; fxn "$d" 0 row_a/2047 0:1000:1000 0:1000:1000; fxn "$d" 16 row_a/2047 0:1000:1000 32:1000:1000
check "a row listed twice at one offset: fail" 1 'offset 0: row row_a/2047@0 is listed twice' "$d" $none
mkdir -p "$tmp/g4"
check "no tables at all: fail" 1 'no cost tables' "$tmp/g4" $none

# the shipped list: name=limit words, each limit a number the gate's awk reads
shipped="$(sed -nE 's/^EXCEPTION_LIMITS="\$\{QUICKJS_DIFF_EXCEPTION_LIMITS-([^}]*)\}"$/\1/p' "$gate")"
if [ -n "$shipped" ] && ! tr ' ' '\n' <<<"$shipped" | grep -qvE '^[a-z_0-9]+/[0-9]+=[0-9]+(\.[0-9]+)?$'; then ok "the shipped EXCEPTION_LIMITS words are name/size=limit"
else bad "the shipped EXCEPTION_LIMITS list is missing or malformed: $shipped"; fi

exit "$fail"
