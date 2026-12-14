#!/usr/bin/env bash
# Self-test for scripts/ci/check-suite-floors.sh: the real tree passes, and a fixture tree is refused when a suite
# shrinks, has no floor, or a floor outlives its suite. Needs no host and no build.
set -u
cd "$(dirname "$0")/../.." || exit 2
fail=0
note() { echo "$1"; }
T="$(mktemp -d "${TMPDIR:-/tmp}/test-suite-floors.XXXXXX")" || exit 2
trap 'rm -rf "$T"' EXIT
CHECK="$PWD/scripts/ci/check-suite-floors.sh"

expect() { # expect pass|fail DESC [args...]
  local want="$1" desc="$2" rc out; shift 2
  out="$(bash "$CHECK" "$@" 2>&1)"; rc=$?
  if [ "$want" = pass ] && [ "$rc" -eq 0 ]; then note "ok   $desc"
  elif [ "$want" = fail ] && [ "$rc" -ne 0 ]; then note "ok   $desc (rejected)"
  else note "FAIL $desc (want $want, rc=$rc)"; printf '%s\n' "$out"; fail=1; fi
}

expect pass "the repository meets its floors"

mkdir -p "$T/scripts/ci"
cat >"$T/scripts/a-test.sh" <<'SUITE'
#!/usr/bin/env bash
ok()  { PASS=$((PASS+1)); }
bad() { FAIL=$((FAIL+1)); }
code() { local c; c="$(curl -s "$@")"; [ "$c" = 200 ] && ok "x" || bad "y"; }
body() {
  local g
  g="$(curl -s "$@")"
  case "$g" in *a*) ok "b";; *) bad "b";; esac
}
code 200 /one
code 200 /two
body /three
if code 200 /four; then :; fi
[ -f /x ] && ok "direct"
# code 200 /commented
echo "code 200 not a call"
SUITE
cp "$T/scripts/a-test.sh" "$T/scripts/b-test.sh"
n="$(bash "$CHECK" --count "$T/scripts/a-test.sh")"
if [ "$n" = 6 ]; then note "ok   counts calls of helpers and of helpers' callers, not comments or text ($n)"; else note "FAIL count: want 6, got $n"; fail=1; fi

printf 'a-test.sh 6\nb-test.sh 6\n' >"$T/scripts/ci/suite-floors.txt"
expect pass "a fixture at its floors" --root "$T"
printf 'a-test.sh 6\nb-test.sh 7\n' >"$T/scripts/ci/suite-floors.txt"
expect fail "a suite below its floor" --root "$T"
printf 'a-test.sh 6\n' >"$T/scripts/ci/suite-floors.txt"
expect fail "a suite with no floor" --root "$T"
printf 'a-test.sh 6\nb-test.sh 6\ngone-test.sh 3\n' >"$T/scripts/ci/suite-floors.txt"
expect fail "a floor for a suite that no longer exists" --root "$T"
printf 'a-test.sh 99\n' >"$T/scripts/ci/suite-floors.txt"
bash "$CHECK" --update --root "$T" >/dev/null
if grep -qx 'a-test.sh 99' "$T/scripts/ci/suite-floors.txt" && grep -qx 'b-test.sh 6' "$T/scripts/ci/suite-floors.txt"; then note "ok   --update adds floors and never lowers one"
else note "FAIL --update: $(cat "$T/scripts/ci/suite-floors.txt")"; fail=1; fi

if [ "$fail" -eq 0 ]; then echo "test-suite-floors: all ok"; else echo "test-suite-floors: FAILED"; fi
exit "$fail"
