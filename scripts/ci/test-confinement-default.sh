#!/usr/bin/env bash
# Selftest of lib/confinement-default.sh (the per-OS rule, with the OS passed in so Darwin is testable on Linux) and of
# check-confinement-default.sh (the bad fixture fires, the good, comment-only and allowlisted ones pass, a reasonless entry fails).
set -u
cd "$(dirname "$0")/../.." || exit 2
. scripts/lib/confinement-default.sh
fail=0
ok()  { echo "ok   $1"; }
bad() { echo "FAIL $1"; fail=1; }
eq()  { [ "$2" = "$3" ] && ok "$1" || bad "$1: want '$2', got '$3'"; }

eq "Darwin defaults to off" off "$(confinement_default Darwin)"
eq "Linux has no default (the host's required stands)" "" "$(confinement_default Linux)"
eq "an unknown OS has no default" "" "$(confinement_default '')"
eq "an explicit value beats the Darwin default" best-effort "$(confinement_value Darwin best-effort)"
eq "an explicit value on Linux is kept" required "$(confinement_value Linux required)"
eq "an empty explicit value falls back to the Darwin default" off "$(confinement_value Darwin '')"
eq "an empty explicit value on Linux stays unset" "" "$(confinement_value Linux '')"
eq "apply on Darwin exports off" off "$(unset RESTACT_WORKER_CONFINEMENT; confinement_apply Darwin; printf '%s' "${RESTACT_WORKER_CONFINEMENT-}")"
eq "apply on Darwin keeps an explicit value" required "$(RESTACT_WORKER_CONFINEMENT=required; confinement_apply Darwin; printf '%s' "$RESTACT_WORKER_CONFINEMENT")"
eq "apply on Linux leaves the variable unset" "" "$(unset RESTACT_WORKER_CONFINEMENT; confinement_apply Linux; printf '%s' "${RESTACT_WORKER_CONFINEMENT-}")"
# The exported value reaches a child, which is what a started host sees.
eq "apply on Darwin reaches a child process" off "$(unset RESTACT_WORKER_CONFINEMENT; confinement_apply Darwin; sh -c 'printf %s "$RESTACT_WORKER_CONFINEMENT"')"

chk=scripts/ci/check-confinement-default.sh
d=scripts/ci/testdata
out="$("$chk" "$d/confinement-bad.sh" 2>&1)"; rc=$?
[ "$rc" -eq 1 ] && ok "the bad fixture fails" || bad "the bad fixture exited $rc, want 1"
printf '%s\n' "$out" | grep -q "^$d/confinement-bad.sh:4:" && ok "the bad fixture is named with its line" || bad "no file:4 line for the bad fixture: $out"
for g in confinement-good.sh confinement-comment-only.sh; do
  "$chk" "$d/$g" >/dev/null 2>&1; rc=$?; [ "$rc" -eq 0 ] && ok "$g passes" || bad "$g exited $rc, want 0"
done
"$chk" --allow "$d/confinement-allow.txt" "$d/confinement-bad.sh" >/dev/null 2>&1; rc=$?
[ "$rc" -eq 0 ] && ok "an allowlisted script passes" || bad "an allowlisted script exited $rc, want 0"
"$chk" --allow "$d/confinement-allow-noreason.txt" "$d/confinement-bad.sh" >/dev/null 2>&1; rc=$?
[ "$rc" -eq 1 ] && ok "an allowlist entry without a reason fails" || bad "a reasonless entry exited $rc, want 1"
"$chk" >/dev/null 2>&1; rc=$?
[ "$rc" -eq 0 ] && ok "this tree is clean" || bad "the tree check exited $rc, want 0"
[ "$fail" -eq 0 ] && echo "check-confinement-default selftest: ok"
exit "$fail"
