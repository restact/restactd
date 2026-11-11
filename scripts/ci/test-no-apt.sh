#!/usr/bin/env bash
# Self-test for check-no-apt.sh, then the guard on this tree.
set -u
here="$(cd "$(dirname "$0")" && pwd)"
guard="$here/check-no-apt.sh"
tmp="$(mktemp -d "${TMPDIR:-/tmp}/test-no-apt.XXXXXX")"
trap 'rm -rf "$tmp"' EXIT
fail=0
n=0
# row <pass|fail> <label> <run line>
row() {
  n=$((n+1)); D="$tmp/t$n"; mkdir -p "$D/.github/workflows"
  printf 'jobs:\n  a:\n    steps:\n      - run: %s\n' "$3" > "$D/.github/workflows/x.yml"
  OUT="$("$guard" "$D" 2>&1)"; RC=$?
  if [ "$1" = pass ] && [ "$RC" -eq 0 ]; then echo "ok   - $2"
  elif [ "$1" = fail ] && [ "$RC" -ne 0 ] && printf '%s' "$OUT" | grep -q 'x.yml:'; then echo "ok   - $2"
  else echo "FAIL - $2 (rc=$RC: $OUT)"; fail=1; fi
}
row pass "a pip install"                  "python -m pip install -r r.txt"
row pass "the word apt in a path"         "cat docs/apt-notes.md"
row fail "sudo apt-get install"           "sudo apt-get install -y x"
row fail "apt-get with options, update"   "sudo apt-get -o Acquire::Retries=3 update -q"
row fail "apt install"                    "apt install -y x"
"$guard" || fail=1
exit "$fail"
