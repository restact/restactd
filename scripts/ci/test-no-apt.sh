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
# The one allowed install: the exact marker comment on the line directly above it, and nothing else.
MK='# installed here until the runner image ships clang'
mk() { # label want(pass|fail) lines...
  local label="$1" want="$2"; shift 2
  n=$((n+1)); D="$tmp/t$n"; mkdir -p "$D/.github/workflows"
  { printf 'jobs:\n  a:\n    steps:\n      - run: |\n'; printf '          %s\n' "$@"; } > "$D/.github/workflows/x.yml"
  if "$guard" "$D" >/dev/null 2>&1; then rc=pass; else rc=fail; fi
  if [ "$rc" = "$want" ]; then echo "ok   - $label"; else echo "FAIL - $label (wanted $want)"; fail=1; fi
}
mk "install under the marker passes" pass "$MK" "sudo apt-get update && sudo apt-get install -y --no-install-recommends clang libclang-rt-dev"
mk "a different comment above fails" fail "# needed for tests" "sudo apt-get install -y x"
mk "the marker two lines above fails" fail "$MK" "echo hi" "sudo apt-get install -y x"
mk "the marker above an unrelated install in the same block fails" fail "$MK" "sudo apt-get install -y clang" "sudo apt-get install -y other"
mk "no marker fails" fail "sudo apt-get install -y x"
"$guard" || fail=1
exit "$fail"
