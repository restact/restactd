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
printf 'a-test.sh %s 0\nb-test.sh %s 0\n' "$base" "$base" >"$fl"
expect pass "a fixture at its floors" --root "$T/t"
printf 'a-test.sh %s 0\nb-test.sh %s 0\n' "$base" "$((base + 1))" >"$fl"
expect fail "a suite below its floor" --root "$T/t"
printf 'a-test.sh %s 0\n' "$base" >"$fl"
out="$(bash "$CHECK" --root "$T/t" 2>&1)"
case "$out" in *"scripts/b-test.sh has no floor"*"Add the line 'b-test.sh $base'"*) pass "a suite with no floor is refused with the line to add" ;; *) flunk "no-floor message: $out" ;; esac
printf 'a-test.sh %s 0\nb-test.sh %s 0\ngone-test.sh 3 0\n' "$base" "$base" >"$fl"
expect fail "a floor for a suite that no longer exists" --root "$T/t"
printf 'a-test.sh %s 0\nb-test.sh lots 0\n' "$base" >"$fl"
expect fail "a non-numeric floor" --root "$T/t"

# --update raises, adds, and keeps a stale line; --prune drops it
printf 'a-test.sh 99 0\ngone-test.sh 3 0\n' >"$fl"
bash "$CHECK" --update --root "$T/t" >/dev/null 2>&1
if grep -qx 'a-test.sh 99 0' "$fl" && grep -qx "b-test.sh $base 0" "$fl" && grep -qx 'gone-test.sh 3 0' "$fl"; then pass "--update adds floors, never lowers one and never drops one"
else flunk "--update: $(tr '\n' '|' <"$fl")"; fi
bash "$CHECK" --update --prune --root "$T/t" >/dev/null 2>&1
if ! grep -q 'gone-test.sh' "$fl" && grep -qx 'a-test.sh 99 0' "$fl"; then pass "--update --prune drops only a floor whose suite is gone"
else flunk "--prune: $(tr '\n' '|' <"$fl")"; fi

# a suite with no countable site: --update refuses to write a zero floor
printf '#!/usr/bin/env bash\necho nothing\n' >"$T/t/scripts/c-test.sh"
cp "$fl" "$T/fl.before"
if bash "$CHECK" --update --root "$T/t" >/dev/null 2>&1; then flunk "--update accepted a suite with no countable site"; else
  cmp -s "$fl" "$T/fl.before" && pass "--update refuses a suite with no countable site and writes nothing" || flunk "--update wrote despite the refusal"; fi
rm -f "$T/t/scripts/c-test.sh"

# an empty count (the counter printed nothing) fails the check instead of slipping through the -lt test
mkdir -p "$T/shim"
printf '#!/bin/sh\nexit 0\n' >"$T/shim/python3"; chmod +x "$T/shim/python3"
printf 'a-test.sh %s 0\nb-test.sh %s 0\n' "$base" "$base" >"$fl"
out="$(PATH="$T/shim:$PATH" bash "$CHECK" --root "$T/t" 2>&1)"; rc=$?
if [ "$rc" -ne 0 ] && case "$out" in *"not a number"*) true ;; *) false ;; esac; then pass "an empty count fails the check"; else flunk "empty count passed (rc=$rc): $out"; fi

# ---- quoting that can blind a hand lexer: a quote inside a command substitution inside a double-quoted string ----
N="$T/nest-test.sh"
cat >"$N" <<'SUITE'
x="$(printf '%s' "$y" | sed -n 's/.*"id":"\([^"]*\)".*/\1/p')"
ok "a"
ok "b"
SUITE
if [ "$(count "$N")" = 2 ]; then pass "a sed program with double quotes inside \"\$(...)\" does not hide the calls after it"; else flunk "nested quoting: want 2, got $(count "$N")"; fi
cat >"$N" <<'SUITE'
v="$(curl -gs "$B/act/a" | jq -r '.["x"]' | tr -d "'")"
w="a $(echo "b $(echo "c" | sed 's/"/\\"/')") d"
y=`echo "q"`
cat <<EOF
ok "inside a heredoc"
EOF
n=$(( 1 + 2 ))
[ "${z:-"ok"}" = 1 ] && ok "c"
case "$g" in *"$want"*) ok "d";; *) bad "e";; esac
body "f" x <<<"$out"
ok "g"
SUITE
printf 'body() { ok "x"; }\n' >>"$N"
n="$(count "$N")"
# ok c, ok d, bad e, the body "f" call, ok g and the ok inside body(): the heredoc line is not a call
want=6
if [ "$n" = "$want" ]; then pass "nested substitutions, backticks, arithmetic, heredocs and here-strings keep the state ($n)"; else flunk "mixed nesting: want $want, got $n"; fi
printf 'x="never closes\nok "a"\n' >"$N"
if python3 -I scripts/ci/suite-sites.py "$N" >/dev/null 2>&1; then flunk "an unbalanced file was counted"; else pass "an unbalanced file is refused, not miscounted"; fi

# ---- deletion experiment: each call line removed from a fixture lowers the count by exactly one ----
D="$T/del-test.sh"
cat >"$D" <<'SUITE'
body() { local g; g="$(curl -gs "$@")"; case "$g" in *"$2"*) ok "$1";; *) bad "$1";; esac; }
matrix() {
  local p="$1"
  y="$(printf '%s' "$z" | sed -n 's/.*"id":"\([^"]*\)".*/\1/p')"
  body "[$p] one" a
  body "[$p] two" b
  [ -n "$y" ] && ok "[$p] three" || bad "[$p] four"
}
matrix "inproc"
matrix "process"
body "tail" c
SUITE
full="$(count "$D")"; dl=0; bad_d=0
for ln in $(grep -nE '^[[:space:]]*(body "|matrix "|\[ -n)' "$D" | cut -d: -f1); do
  sed "${ln}d" "$D" >"$T/del2-test.sh"
  got="$(count "$T/del2-test.sh")"; dl=$((dl + 1))
  want=$((full - 1)); sed -n "${ln}p" "$D" | grep -q '&&' && want=$((full - 2))
  [ "$got" = "$want" ] || { flunk "deleting line $ln: want $want, got $got"; bad_d=1; }
done
[ "$bad_d" = 0 ] && pass "deleting any one call line lowers the count ($dl deletions)"

# ---- more shell forms ----
M="$T/forms-test.sh"
printf 'n=$(( 1 << 2 ))\n(( n = 1 << 3 ))\nok "after arithmetic"\ncat <<EOF\nok "in heredoc"\nEOF\nok "last"\n' >"$M"
if [ "$(count "$M")" = 2 ]; then pass "<< inside arithmetic is not a heredoc"; else flunk "arithmetic heredoc: want 2, got $(count "$M")"; fi
printf 'function h1 { ok "a"; }\nh2() ( ok "b" )\nh1\nh2\n' >"$M"
if [ "$(count "$M")" = 4 ]; then pass "function f { } and f() ( ) helpers are derived and their calls counted"; else flunk "function forms: want 4, got $(count "$M")"; fi
for bad_src in "x=\$'never closes\nok \"a\"\n" 'x=`never closes\nok "a"\n'; do
  printf "$bad_src" >"$M"
  if python3 -I -B scripts/ci/suite-sites.py "$M" >/dev/null 2>&1; then flunk "an unclosed \$' or backtick was counted"; else pass "an unclosed \$' or backtick is refused"; fi
done

# ---- the conformance legs are all rooted ----
C="scripts/conformance-test.sh"
full="$(count "$C")"; dl=0; bad_c=0
for ln in $(grep -nE '^[[:space:]]+(webhook_leg|httpoff_leg|identreal_leg|strict_leg|run_against) +"' "$C" | cut -d: -f1); do
  sed "${ln}d" "$C" >"$T/conf-test.sh"; dl=$((dl + 1))
  [ "$(count "$T/conf-test.sh")" -lt "$full" ] || { flunk "deleting $C:$ln did not lower the count"; bad_c=1; }
done
[ "$bad_c" = 0 ] && [ "$dl" -ge 6 ] && pass "deleting any leg call line of conformance-test.sh lowers the count ($dl deletions)"

# ---- floors: a floor below the count is reported; the isolation floor holds and is never lowered ----
R="$T/root"; mkdir -p "$R/scripts/ci"
printf 'ok() { :; }\nstart RESTACT_ISOLATION=process\nok "a"\nok "b"\nstart RESTACT_ISOLATION=process\n# RESTACT_ISOLATION=process in a comment\n' >"$R/scripts/z-test.sh"
printf 'z-test.sh 1 2\n' >"$R/scripts/ci/suite-floors.txt"
out="$(bash "$CHECK" --root "$R" 2>&1)"; rc=$?
if [ "$rc" = 0 ] && case "$out" in *"note: scripts/z-test.sh holds"*) true ;; *) false ;; esac; then pass "a floor below the count is reported as a note"; else flunk "stale floor not reported (rc=$rc): $out"; fi
printf 'z-test.sh 2 3\n' >"$R/scripts/ci/suite-floors.txt"
out="$(bash "$CHECK" --root "$R" 2>&1)"; rc=$?
if [ "$rc" != 0 ] && case "$out" in *"RESTACT_ISOLATION=process 2 times, its floor is 3"*) true ;; *) false ;; esac; then pass "a backend leg that loses its isolation fails the check"; else flunk "isolation floor not enforced (rc=$rc): $out"; fi
bash "$CHECK" --update --root "$R" >/dev/null 2>&1
if grep -qx 'z-test.sh 2 3' "$R/scripts/ci/suite-floors.txt"; then pass "--update never lowers the isolation floor"; else flunk "--update lowered the isolation floor: $(cat "$R/scripts/ci/suite-floors.txt")"; fi
printf 'z-test.sh 2\n' >"$R/scripts/ci/suite-floors.txt"
out="$(bash "$CHECK" --root "$R" 2>&1)"; rc=$?
if [ "$rc" != 0 ] && case "$out" in *"no isolation floor"*) true ;; *) false ;; esac; then pass "a line without an isolation floor is refused"; else flunk "missing isolation floor passed (rc=$rc): $out"; fi

if [ "$fail" -eq 0 ]; then echo "test-suite-floors: all ok"; else echo "test-suite-floors: FAILED"; fi
exit "$fail"
