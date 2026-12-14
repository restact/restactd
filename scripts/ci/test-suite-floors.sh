#!/usr/bin/env bash
# Self-test for scripts/ci/check-suite-floors.sh: what is counted (calls of derived assertion helpers in any syntactic
# position, not definitions, comments, quoted text or heredocs), and how the check and --update treat floors.
# Needs no host and no build.
set -u
cd "$(dirname "$0")/../.." || exit 2
fail=0
T="$(mktemp -d "${TMPDIR:-/tmp}/test-suite-floors.XXXXXX")" || exit 2
trap 'rm -rf "$T"' EXIT
CHECK="$PWD/scripts/ci/check-suite-floors.sh"
REALAWK="$(command -v awk)"

pass() { echo "ok   $1"; }
flunk() { echo "FAIL $1"; fail=1; }
expect() { # expect pass|fail DESC [args...]
  local want="$1" desc="$2" rc out; shift 2
  out="$(bash "$CHECK" "$@" 2>&1)"; rc=$?
  if [ "$want" = pass ] && [ "$rc" -eq 0 ]; then pass "$desc"
  elif [ "$want" = fail ] && [ "$rc" -ne 0 ]; then pass "$desc (rejected)"
  else flunk "$desc (want $want, rc=$rc)"; printf '%s\n' "$out"; fi
}
count() { bash "$CHECK" --count "$1"; }

expect pass "the repository meets its floors"

# ---- what is counted ----
S="$T/s-test.sh"
cat >"$S" <<'SUITE'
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
body /two
SUITE
base="$(count "$S")"
# code(): ok + bad; body(): two case arms; two call lines
if [ "$base" = 6 ]; then pass "baseline counts helper bodies and calls ($base)"; else flunk "baseline: want 6, got $base"; fi
delta() { # delta DESC WANT TEXT: the count after appending TEXT to the baseline suite
  local d="$1" want="$2" got
  cp "$S" "$T/m-test.sh"; printf '%s\n' "$3" >>"$T/m-test.sh"
  got="$(( $(count "$T/m-test.sh") - base ))"
  if [ "$got" = "$want" ]; then pass "$d (+$got)"; else flunk "$d: want +$want, got +$got"; fi
}
delta "a helper call line counts"                       1 'body /three'
delta "a derived helper's call counts, not only ok/bad" 1 'code 404 /four'
delta "a case-arm call counts"                          1 'case "$x" in a) ok "c";; esac'
delta "a call after 'then' counts"                      1 'if [ -f /x ]; then ok "t"; fi'
delta "a call after && and || counts"                   2 '[ -f /x ] && ok "a" || bad "b"'
delta "a helper definition that calls nothing is not counted" 0 'newhelper() { true; }'
delta "a multi-line helper definition counts its inner call once, not its header" 1 $'h2() {\n  ok "z"\n}'
delta "a wrapper's definition and its call both count"  2 $'w() { body "x"; }\nw'
delta "a comment is not counted"                        0 '# body /commented'
delta "quoted text is not counted"                      0 'echo "ok body bad"'
delta "an argument named like a helper is not counted"  0 'echo ok'
delta "a heredoc body is not counted"                   0 $'cat <<EOF\nok x\nbody y\nEOF'
# removing one helper call line lowers the count
grep -v '^body /two$' "$S" >"$T/r-test.sh"
if [ "$(count "$T/r-test.sh")" = "$((base - 1))" ]; then pass "removing one helper call line lowers the count by one"; else flunk "removing a call line"; fi

# ---- the check and --update ----
mkdir -p "$T/t/scripts/ci"
cp "$S" "$T/t/scripts/a-test.sh"; cp "$S" "$T/t/scripts/b-test.sh"
fl="$T/t/scripts/ci/suite-floors.txt"
printf 'a-test.sh %s\nb-test.sh %s\n' "$base" "$base" >"$fl"
expect pass "a fixture at its floors" --root "$T/t"
printf 'a-test.sh %s\nb-test.sh %s\n' "$base" "$((base + 1))" >"$fl"
expect fail "a suite below its floor" --root "$T/t"
printf 'a-test.sh %s\n' "$base" >"$fl"
out="$(bash "$CHECK" --root "$T/t" 2>&1)"
case "$out" in *"scripts/b-test.sh has no floor"*"Add the line 'b-test.sh $base'"*) pass "a suite with no floor is refused with the line to add" ;; *) flunk "no-floor message: $out" ;; esac
printf 'a-test.sh %s\nb-test.sh %s\ngone-test.sh 3\n' "$base" "$base" >"$fl"
expect fail "a floor for a suite that no longer exists" --root "$T/t"
printf 'a-test.sh %s\nb-test.sh lots\n' "$base" >"$fl"
expect fail "a non-numeric floor" --root "$T/t"

# --update raises, adds, and keeps a stale line; --prune drops it
printf 'a-test.sh 99\ngone-test.sh 3\n' >"$fl"
bash "$CHECK" --update --root "$T/t" >/dev/null 2>&1
if grep -qx 'a-test.sh 99' "$fl" && grep -qx "b-test.sh $base" "$fl" && grep -qx 'gone-test.sh 3' "$fl"; then pass "--update adds floors, never lowers one and never drops one"
else flunk "--update: $(tr '\n' '|' <"$fl")"; fi
bash "$CHECK" --update --prune --root "$T/t" >/dev/null 2>&1
if ! grep -q 'gone-test.sh' "$fl" && grep -qx 'a-test.sh 99' "$fl"; then pass "--update --prune drops only a floor whose suite is gone"
else flunk "--prune: $(tr '\n' '|' <"$fl")"; fi

# a suite with no countable site: --update refuses to write a zero floor
printf '#!/usr/bin/env bash\necho nothing\n' >"$T/t/scripts/c-test.sh"
cp "$fl" "$T/fl.before"
if bash "$CHECK" --update --root "$T/t" >/dev/null 2>&1; then flunk "--update accepted a suite with no countable site"; else
  cmp -s "$fl" "$T/fl.before" && pass "--update refuses a suite with no countable site and writes nothing" || flunk "--update wrote despite the refusal"; fi
rm -f "$T/t/scripts/c-test.sh"

# an empty count (the counter printed nothing) fails the check instead of slipping through the -lt test
mkdir -p "$T/shim"
printf '#!/bin/sh\ncase "$*" in *" -v "*|"-v "*) exec "%s" "$@" ;; *) exit 0 ;; esac\n' "$REALAWK" >"$T/shim/awk"; chmod +x "$T/shim/awk"
printf 'a-test.sh %s\nb-test.sh %s\n' "$base" "$base" >"$fl"
out="$(PATH="$T/shim:$PATH" bash "$CHECK" --root "$T/t" 2>&1)"; rc=$?
if [ "$rc" -ne 0 ] && case "$out" in *"not a number"*) true ;; *) false ;; esac; then pass "an empty count fails the check"; else flunk "empty count passed (rc=$rc): $out"; fi

if [ "$fail" -eq 0 ]; then echo "test-suite-floors: all ok"; else echo "test-suite-floors: FAILED"; fi
exit "$fail"
