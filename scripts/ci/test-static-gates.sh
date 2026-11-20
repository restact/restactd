#!/usr/bin/env bash
# Self-test of check-static-gates.sh: the real tree passes, and each way a gate can go missing from the
# static job (or be faked) fails with rc 1.
set -u
cd "$(dirname "$0")/../.." || exit 2
G=scripts/ci/check-static-gates.sh
fail=0
ok()  { echo "ok   $1"; }
bad() { echo "FAIL $1"; fail=1; }
t=$(mktemp -d "${TMPDIR:-/tmp}/test-static-gates.XXXXXX"); trap 'rm -rf "$t"' EXIT

expect() { # name want-rc makefile ci
  bash "$G" "$3" "$4" >/dev/null 2>&1; rc=$?
  [ "$rc" = "$2" ] && ok "$1 (rc $rc)" || bad "$1: rc $rc, want $2"
}

expect "real tree" 0 Makefile .github/workflows/ci.yml

# 1. The gate is named only in a step's `name:`, with no make command.
python3 -I - .github/workflows/ci.yml "$t/name-only.yml" <<'PY'
import sys
s = open(sys.argv[1]).read()
a = "        run: make check-old-name-selftest\n"
assert a in s
n = "      - name: the old-name guard rejects what it should (self-test)\n"
assert n in s
s = s.replace(n, "      - name: make check-old-name-selftest\n")
open(sys.argv[2], "w").write(s.replace(a, "        run: echo skipped\n"))
PY
expect "gate named only in a step name" 1 Makefile "$t/name-only.yml"

# 2. The gate's step moved to another job.
python3 -I - .github/workflows/ci.yml "$t/other-job.yml" <<'PY'
import sys
s = open(sys.argv[1]).read()
step = "      - name: the old-name guard rejects what it should (self-test)\n        run: make check-old-name-selftest\n"
assert step in s
s = s.replace(step, "")
anchor = "  lint-test:\n"
i = s.index(anchor)
j = s.index("    steps:\n", i) + len("    steps:\n")
open(sys.argv[2], "w").write(s[:j] + step + s[j:])
PY
expect "gate moved into another job" 1 Makefile "$t/other-job.yml"

# 3. A gate added with +=.
cp Makefile "$t/Makefile.plus"
printf '\nSTATIC_GATES += brand-new-gate\n' >> "$t/Makefile.plus"
expect "gate added with STATIC_GATES +=" 1 "$t/Makefile.plus" .github/workflows/ci.yml

# 4. A stale raw_ok entry.
printf 'STATIC_GATES := check-version\n' > "$t/Makefile.small"
expect "raw_ok entries missing from STATIC_GATES" 1 "$t/Makefile.small" .github/workflows/ci.yml

exit "$fail"
