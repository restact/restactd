#!/usr/bin/env bash
# Self-test of check-runner-routing.py: the real tree passes; a bare arc runner, a missing refusal
# step and a pull_request_target trigger each fail.
set -u
cd "$(dirname "$0")/../.." || exit 2
G=scripts/ci/check-runner-routing.py
fail=0
ok()  { echo "ok   $1"; }
bad() { echo "FAIL $1"; fail=1; }
t=$(mktemp -d); trap 'rm -rf "$t"' EXIT
expect() { python3 -I "$G" "$2" >/dev/null 2>&1; rc=$?; [ "$rc" = "$3" ] && ok "$1 (rc $rc)" || bad "$1: rc $rc, want $3"; }
fresh() { rm -rf "$t/w"; mkdir -p "$t/w"; cp .github/workflows/*.yml "$t/w/"; }

expect "real tree" .github/workflows 0

fresh
python3 -I - "$t/w/ci.yml" <<'PY'
import re, sys
p = sys.argv[1]; s = open(p).read()
s, n = re.subn(r"(\n    runs-on: )\$\{\{ .*? \}\}( # x)?\n", r"\1arc-light\n", s, count=1)
assert n == 1
open(p, "w").write(s)
PY
expect "bare arc runner on a PR workflow" "$t/w" 1

fresh
python3 -I - "$t/w/ci.yml" <<'PY'
import sys
p = sys.argv[1]; s = open(p).read()
a = "refuse a pull request on a self-hosted runner"
assert a in s
open(p, "w").write(s.replace(a, "something else", 1).replace("exit 1\n", "exit 0\n", 1))
PY
expect "refusal step weakened" "$t/w" 1

fresh
sed -i 's/^  pull_request:$/  pull_request_target:/' "$t/w/docs-site.yml"
expect "pull_request_target" "$t/w" 1

exit "$fail"
