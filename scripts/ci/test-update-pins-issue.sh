#!/usr/bin/env bash
# Self-test for scripts/ci/update-pins-issue.sh, with a stubbed `gh` on PATH that records its argv.
#
#   update-pins-issue.sh REPORT-FILE [PRODUCER-EXIT]
#     REPORT-FILE    what check-pins-current.sh printed (BEHIND / DIFF / SKIPPED lines).
#     PRODUCER-EXIT  the producer's exit status (default 0). A non-zero status means the report is
#                    not trustworthy.
# Rules under test: the tracking issue is closed, and the body says "Nothing is behind", only when
# the report is empty AND the producer succeeded. A SKIPPED line (a registry lookup failed) or a
# failed producer means "could not check", which never closes the issue.
set -u
here="$(cd "$(dirname "$0")" && pwd)"
script="$here/update-pins-issue.sh"
tmp="$(mktemp -d "${TMPDIR:-/tmp}/test-update-pins-issue.XXXXXX")"
trap 'rm -rf "$tmp"' EXIT
fail=0
ok()  { echo "ok   - $1"; }
bad() { echo "FAIL - $1"; fail=1; }

[ -x "$script" ] || { echo "FAIL - $script is missing or not executable"; exit 1; }

mkdir -p "$tmp/bin"
cat > "$tmp/bin/gh" <<'STUB'
#!/bin/sh
echo "$*" >> "$GH_LOG"
case "$1 $2" in
  "issue list") [ "${GH_NO_ISSUE:-}" = 1 ] || echo 42 ;;
  "issue view") echo "${GH_STATE:-OPEN}" ;;
esac
while [ $# -gt 0 ]; do
  if [ "$1" = --body-file ]; then cp "$2" "$GH_BODY.$$" && cat "$GH_BODY.$$" >> "$GH_BODY"; rm -f "$GH_BODY.$$"; fi
  shift
done
exit 0
STUB
chmod +x "$tmp/bin/gh"

n=0
# go <state> <producer-exit|-> <report-text>: runs the script; sets RC, LOG, BODY.
go() {
  n=$((n+1)); local r="$tmp/r$n"; printf '%s' "$3" > "$r"
  export GH_LOG="$tmp/log$n" GH_BODY="$tmp/body$n" GH_STATE="$1"; : > "$GH_LOG"; : > "$GH_BODY"
  if [ "$2" = - ]; then PATH="$tmp/bin:$PATH" "$script" "$r" >"$tmp/out$n" 2>&1; RC=$?
  else PATH="$tmp/bin:$PATH" "$script" "$r" "$2" >"$tmp/out$n" 2>&1; RC=$?; fi
  LOG="$(cat "$GH_LOG")"; BODY="$(cat "$GH_BODY")"
}
closed()   { printf '%s\n' "$LOG" | grep -q '^issue close'; }
reopened() { printf '%s\n' "$LOG" | grep -q '^issue reopen'; }
nothing()  { printf '%s' "$BODY" | grep -q 'Nothing is behind'; }
edited()   { printf '%s\n' "$LOG" | grep -q '^issue edit'; }

go OPEN 0 ""
{ [ "$RC" -eq 0 ] && edited; } && ok "empty report, producer ok: the stub gh was driven (issue edit seen)" || bad "intercept: no 'issue edit' recorded; rc=$RC log: $LOG"
closed && ok "empty report, producer ok: open issue is closed" || bad "empty clean report must close the open issue; log: $LOG"
nothing && ok "empty report, producer ok: body says Nothing is behind" || bad "clean body lacks 'Nothing is behind': $BODY"

go OPEN 0 "BEHIND pnpm 12.11.2 -> 12.14.0
"
closed && bad "a BEHIND report must not close the issue" || ok "BEHIND report: issue stays open"
nothing && bad "a BEHIND report body says Nothing is behind" || ok "BEHIND report: body lists the line, not 'Nothing is behind'"
printf '%s' "$BODY" | grep -q 'BEHIND pnpm' && ok "BEHIND report: body carries the report" || bad "report missing from body: $BODY"

go CLOSED 0 "BEHIND pnpm 12.11.2 -> 12.14.0
"
reopened && ok "BEHIND report on a closed issue: reopened" || bad "closed issue with BEHIND lines must be reopened; log: $LOG"

go OPEN 0 "SKIPPED cargo-deny registry unreachable
"
closed && bad "a SKIPPED line is 'could not check': the issue must not be closed" || ok "SKIPPED only: issue not closed"
nothing && bad "a SKIPPED line is present: body must not say Nothing is behind" || ok "SKIPPED only: body does not claim Nothing is behind"
printf '%s' "$BODY" | grep -q 'SKIPPED cargo-deny' && ok "SKIPPED only: body carries the SKIPPED line" || bad "SKIPPED line missing from body: $BODY"

go OPEN 0 "BEHIND pnpm 12.11.2 -> 12.14.0
SKIPPED cargo-deny registry unreachable
"
{ ! closed && ! nothing; } && ok "BEHIND plus SKIPPED: open, no 'Nothing is behind'" || bad "BEHIND+SKIPPED mishandled; log: $LOG body: $BODY"

go OPEN 1 ""
closed && bad "empty report with a failing producer (exit 1): must not close the issue" || ok "empty report, producer exit 1: issue not closed"
nothing && bad "empty report with a failing producer: body must not say Nothing is behind" || ok "empty report, producer exit 1: body does not claim Nothing is behind"

go OPEN 0 ""
closed && ok "control: the same empty report with exit 0 does close (the exit status is what differs)" || bad "control lost: $LOG"

# No tracking issue yet: a failed producer or a SKIPPED-only report must not invent a clean state, and a
# clean report creates nothing.
export GH_NO_ISSUE=1
go OPEN 0 ""
printf '%s\n' "$LOG" | grep -q '^issue create' && bad "clean report, no issue: must not create one" || ok "clean report, no issue: nothing created"
go OPEN 0 "BEHIND pnpm 12.11.2 -> 12.14.0
"
printf '%s\n' "$LOG" | grep -q '^issue create' && ok "BEHIND, no issue: one is created" || bad "BEHIND with no issue must create it; log: $LOG"
unset GH_NO_ISSUE

# An incomplete check on a CLOSED tracking issue: reopen it, say so in the body, and exit non-zero so the
# nightly run goes red instead of looking clean.
go CLOSED 0 "SKIPPED cargo-deny registry unreachable
"
{ edited && printf '%s\n' "$LOG" | grep -q '^issue list'; } && ok "intercept: SKIPPED on a closed issue drove the stub gh (list + edit seen)" || bad "intercept: no list/edit recorded; log: $LOG"
reopened && ok "SKIPPED on a closed issue: reopened" || bad "closed issue with a SKIPPED line must be reopened; log: $LOG"
printf '%s' "$BODY" | grep -qi 'incomplete' && ok "SKIPPED on a closed issue: body says the check was incomplete" || bad "body lacks 'incomplete': $BODY"
[ "$RC" -ne 0 ] && ok "SKIPPED on a closed issue: exits non-zero (rc=$RC)" || bad "incomplete check must exit non-zero; rc=$RC"

go CLOSED 1 ""
reopened && ok "producer exit 1 on a closed issue: reopened" || bad "closed issue with a failed producer must be reopened; log: $LOG"
printf '%s' "$BODY" | grep -qi 'incomplete' && ok "producer exit 1 on a closed issue: body says the check was incomplete" || bad "body lacks 'incomplete': $BODY"
[ "$RC" -ne 0 ] && ok "producer exit 1 on a closed issue: exits non-zero (rc=$RC)" || bad "failed producer must exit non-zero; rc=$RC"

# Controls: a complete check stays green and does not reopen.
go CLOSED 0 ""
{ ! reopened && [ "$RC" -eq 0 ]; } && ok "control: complete empty report on a closed issue: not reopened, exit 0" || bad "complete clean report on a closed issue mishandled; rc=$RC log: $LOG"
go OPEN 0 "BEHIND pnpm 12.11.2 -> 12.14.0
"
[ "$RC" -eq 0 ] && ok "control: a complete BEHIND report exits 0 (only an incomplete check goes red)" || bad "complete BEHIND report must exit 0; rc=$RC"

# An incomplete check goes red on an OPEN tracking issue too, and on the create path (no issue yet).
go OPEN 0 "SKIPPED cargo-deny registry unreachable
"
[ "$RC" -ne 0 ] && ok "SKIPPED on an open issue: exits non-zero (rc=$RC)" || bad "incomplete check on an open issue must exit non-zero; rc=$RC"
go OPEN 1 ""
[ "$RC" -ne 0 ] && ok "producer exit 1 on an open issue: exits non-zero (rc=$RC)" || bad "failed producer on an open issue must exit non-zero; rc=$RC"
export GH_NO_ISSUE=1
go OPEN 0 "SKIPPED cargo-deny registry unreachable
"
{ printf '%s\n' "$LOG" | grep -q '^issue list' && [ "$RC" -ne 0 ]; } && ok "SKIPPED, no issue: exits non-zero (rc=$RC)" || bad "incomplete check on the create path must exit non-zero; rc=$RC log: $LOG"
go OPEN 1 ""
[ "$RC" -ne 0 ] && ok "producer exit 1, no issue: exits non-zero (rc=$RC)" || bad "failed producer on the create path must exit non-zero; rc=$RC"
go OPEN 0 "BEHIND pnpm 12.11.2 -> 12.14.0
SKIPPED cargo-deny registry unreachable
"
[ "$RC" -ne 0 ] && ok "BEHIND plus SKIPPED, no issue: exits non-zero (rc=$RC)" || bad "BEHIND+SKIPPED on the create path must exit non-zero; rc=$RC"
unset GH_NO_ISSUE

# The lookup finds the issue by its bot author, so a look-alike issue by someone else is never edited.
go OPEN 0 ""
printf '%s\n' "$LOG" | grep '^issue list' | grep -qE -- '--author[ =]app/github-actions' && ok "issue lookup is restricted to --author app/github-actions" || bad "lookup argv lacks --author app/github-actions; log: $LOG"

exit "$fail"
