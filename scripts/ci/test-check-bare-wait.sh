#!/usr/bin/env bash
# Self-test of scripts/ci/check-bare-wait.sh (restactd#2022); the rule and its limits are in that script's header.
# Each testdata/bare-wait/*.fixture file marks its offending line with `# OFFENSE`; the lint is run on explicit
# files (fixtures end in .fixture so the default scan of *.sh never sees them).
set -u
cd "$(dirname "$0")/../.." || exit 2
lint=scripts/ci/check-bare-wait.sh
fx=scripts/ci/testdata/bare-wait
fail=0
[ -f "$lint" ] || { echo "FAIL $lint is missing"; exit 1; }

for f in "$fx"/*.fixture; do
  b="$(basename "$f")"
  case "$b" in
    passing.fixture)
      out="$(bash "$lint" "$f" 2>&1)"; rc=$?
      if [ "$rc" -eq 0 ]; then echo "ok   $b passes"; else echo "FAIL $b: want exit 0, got $rc"; printf '%s\n' "$out"; fail=1; fi ;;
    *)
      want="$(grep -n '# OFFENSE' "$f" | head -1 | cut -d: -f1)"
      [ -n "$want" ] || { echo "FAIL $b: fixture has no # OFFENSE marker"; fail=1; continue; }
      # `# OFFENSE-N`: the command starts N lines above the marker (a comment cannot follow a backslash)
      up="$(grep -o '# OFFENSE-[0-9]*' "$f" | head -1 | cut -d- -f2)"; want=$((want - ${up:-0}))
      out="$(bash "$lint" "$f" 2>&1)"; rc=$?
      if [ "$rc" -ne 1 ]; then echo "FAIL $b: want exit 1, got $rc"; fail=1
      elif ! grep -q "$f:$want:" <<<"$out"; then echo "FAIL $b: output does not name $f:$want:"; printf '%s\n' "$out"; fail=1
      else echo "ok   $b is flagged at line $want"; fi ;;
  esac
done

# a flagged file among clean ones still fails the run, and the clean ones are not named
out="$(bash "$lint" "$fx/passing.fixture" "$fx/top-level.fixture" 2>&1)"; rc=$?
if [ "$rc" -eq 1 ] && ! grep -q 'passing.fixture:' <<<"$out"; then echo "ok   a mixed run fails and names only the offender"
else echo "FAIL mixed run: rc=$rc"; printf '%s\n' "$out"; fail=1; fi

# the rule has no exceptions in the tree: the two helpers' waits and every other script
for f in scripts/ci/test-run-dir.sh scripts/postgres-test.sh; do
  out="$(bash "$lint" "$f" 2>&1)"; rc=$?
  if [ "$rc" -eq 0 ]; then echo "ok   $f has no bare wait"; else echo "FAIL $f: want exit 0, got $rc"; printf '%s\n' "$out" | tail -5; fail=1; fi
done
out="$(bash "$lint" 2>&1)"; rc=$?
if [ "$rc" -eq 0 ]; then echo "ok   the default scan of the tracked scripts is clean"; else echo "FAIL default scan: want exit 0, got $rc"; printf '%s\n' "$out" | tail -8; fail=1; fi

if [ "$fail" -eq 0 ]; then echo "check-bare-wait selftest: ok"; else echo "check-bare-wait selftest: FAILED"; fi
exit "$fail"
