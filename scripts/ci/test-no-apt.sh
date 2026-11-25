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
row fail "playwright install-deps"       "pnpm exec playwright install-deps chromium"
row fail "playwright install --with-deps" "npx playwright install --with-deps chromium"
row fail "apt-get dist-upgrade"           "sudo apt-get dist-upgrade -y"
row fail "apt-get full-upgrade"          "sudo apt-get full-upgrade -y"
row fail "apt-get build-dep"              "sudo apt-get build-dep x"
row fail "apk add"                        "apk add --no-cache x"
n=$((n+1)); D="$tmp/t$n"; mkdir -p "$D/.github/workflows"
printf 'jobs:\n  a:\n    steps:\n      - uses: awalsh128/cache-apt-pkgs-action@v1\n' > "$D/.github/workflows/x.yml"
"$guard" "$D" >/dev/null 2>&1 && { echo "FAIL - cache-apt-pkgs-action"; fail=1; } || echo "ok   - cache-apt-pkgs-action"
# A multi-line run block, a whole-line comment, and a missing workflows directory.
n=$((n+1)); D="$tmp/t$n"; mkdir -p "$D/.github/workflows"
printf 'jobs:\n  a:\n    steps:\n      - run: |\n          set -eu\n          sudo apt-get install -y x\n' > "$D/.github/workflows/x.yml"
"$guard" "$D" >/dev/null 2>&1 && { echo "FAIL - apt on a later line of a run block"; fail=1; } || echo "ok   - apt on a later line of a run block"
n=$((n+1)); D="$tmp/t$n"; mkdir -p "$D/.github/workflows"
printf 'jobs:\n  a:\n    steps:\n      # sudo apt-get install -y x\n      - run: echo hi\n' > "$D/.github/workflows/x.yml"
"$guard" "$D" >/dev/null 2>&1 && echo "ok   - a whole-line comment passes" || { echo "FAIL - a whole-line comment passes"; fail=1; }
n=$((n+1)); D="$tmp/t$n"; mkdir -p "$D"
"$guard" "$D" >/dev/null 2>&1 && { echo "FAIL - no workflows directory"; fail=1; } || echo "ok   - no workflows directory fails"
"$guard" || fail=1
exit "$fail"
