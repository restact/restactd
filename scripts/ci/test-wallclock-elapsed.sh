#!/usr/bin/env bash
# Selftest of check-wallclock-elapsed.sh: the bad fixture fires on each wall-clock elapsed form (naming file:line),
# the good one (monotonic sources, token exp, unique tags, comments, reasoned escapes) passes.
# Line 26 of the bad fixture carries a marker on a code line, which must not cover line 27.
set -u
cd "$(dirname "$0")/../.." || exit 2
chk=scripts/ci/check-wallclock-elapsed.sh
bad=scripts/ci/testdata/wallclock-bad.sh
good=scripts/ci/testdata/wallclock-good.sh
fail=0
out="$("$chk" "$bad" 2>&1)"; rc=$?
[ "$rc" -eq 1 ] || { echo "FAIL: bad fixture exited $rc, want 1"; fail=1; }
for ln in 2 3 4 5 6 7 8 11 12 14 16 17 18 19 20 21 22 23 24 25 27 28 29 30; do
  printf '%s\n' "$out" | grep -q "^$bad:$ln:" || { echo "FAIL: bad fixture line $ln not reported"; fail=1; }
done
for ln in 9 10 13 15 26; do
  printf '%s\n' "$out" | grep -q "^$bad:$ln:" && { echo "FAIL: bad fixture line $ln (not wall clock) reported"; fail=1; }
done
out="$("$chk" "$good" 2>&1)"; rc=$?
[ "$rc" -eq 0 ] || { echo "FAIL: good fixture exited $rc, want 0: $out"; fail=1; }
[ "$fail" -eq 0 ] && echo "check-wallclock-elapsed selftest: ok"
exit "$fail"
