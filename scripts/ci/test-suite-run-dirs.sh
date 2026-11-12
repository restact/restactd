#!/usr/bin/env bash
# Selftest of check-suite-run-dirs.sh: the bad fixture fires on each fixed form (naming file:line), the good one passes.
set -u
cd "$(dirname "$0")/../.." || exit 2
chk=scripts/ci/check-suite-run-dirs.sh
bad=scripts/ci/testdata/suite-run-dirs-bad.sh
good=scripts/ci/testdata/suite-run-dirs-good.sh
fail=0
out="$("$chk" "$bad" 2>&1)"; rc=$?
[ "$rc" -eq 1 ] || { echo "FAIL: bad fixture exited $rc, want 1"; fail=1; }
for ln in 3 4 5 6 7 8 9 10 11; do
  printf '%s\n' "$out" | grep -q "^$bad:$ln:" || { echo "FAIL: bad fixture line $ln not reported"; fail=1; }
done
out="$("$chk" "$good" 2>&1)"; rc=$?
[ "$rc" -eq 0 ] || { echo "FAIL: good fixture exited $rc, want 0: $out"; fail=1; }
[ "$fail" -eq 0 ] && echo "check-suite-run-dirs selftest: ok"
exit "$fail"
