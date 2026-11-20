#!/usr/bin/env bash
# Keep ONE tracking issue, "Pins behind the cooldown rule", in step with the report that
# scripts/ci/check-pins-current.sh printed. Creates it when missing, edits its body otherwise,
# closes it only when the check was complete and nothing is behind, and reopens it when something
# is, or when the check was incomplete. Opens no PRs. Exits non-zero after updating the issue when the
# check was incomplete, so the nightly run goes red.
#   update-pins-issue.sh REPORT-FILE [PRODUCER-EXIT]   (needs gh and GH_TOKEN with issues: write)
# A non-zero PRODUCER-EXIT, or any SKIPPED line (a registry lookup failed), means the check was
# incomplete: the issue is never closed and the body never says "Nothing is behind".
set -eu
report="${1:?usage: update-pins-issue.sh REPORT-FILE [PRODUCER-EXIT]}"
rc="${2:-0}"
title="Pins behind the cooldown rule"
repo="${GITHUB_REPOSITORY:-stackumi/restactd}"
body="$(mktemp "${TMPDIR:-/tmp}/update-pins-issue.XXXXXX")"
trap 'rm -f "$body"' EXIT
incomplete=0
if [ "$rc" != 0 ] || grep -q '^SKIPPED ' "$report"; then incomplete=1; fi
behind=0
if grep -qE '^(BEHIND|DIFF) ' "$report"; then behind=1; fi
{
  echo "Pins that Dependabot cannot see (mise.toml, tool lists in the workflows) and that are behind the newest"
  echo "release past its cooldown (patch 3 days, minor 5, major 7). Maintained by the nightly workflow; edits are overwritten."
  echo
  if [ -s "$report" ]; then
    echo '```'; cat "$report"; echo '```'
  fi
  if [ "$incomplete" = 1 ]; then
    echo
    echo "The check was incomplete (producer exit status ${rc}); pins whose lookup was skipped are listed as SKIPPED above."
    echo "This issue is not closed until a complete check finds nothing behind."
  elif [ ! -s "$report" ]; then
    echo "Nothing is behind."
  fi
  echo
  echo "Last checked: $(date -u +%Y-%m-%dT%H:%MZ), run: ${GITHUB_SERVER_URL:-https://github.com}/${repo}/actions/runs/${GITHUB_RUN_ID:-0}"
} > "$body"
num="$(gh issue list -R "$repo" --state all --limit 200 --author app/github-actions --search "\"$title\" in:title" --json number,title \
  --jq "[.[] | select(.title == \"$title\")][0].number // empty")"
if [ -z "$num" ]; then
  { [ -s "$report" ] || [ "$incomplete" = 1 ]; } || { echo "update-pins-issue: nothing behind and no tracking issue; done"; exit 0; }
  gh issue create -R "$repo" --title "$title" --body-file "$body" --label debt --label area:ci
else
  gh issue edit "$num" -R "$repo" --body-file "$body"
  state="$(gh issue view "$num" -R "$repo" --json state --jq .state)"
  if { [ "$behind" = 1 ] || [ "$incomplete" = 1 ]; } && [ "$state" = CLOSED ]; then gh issue reopen "$num" -R "$repo"; fi
  if [ "$incomplete" = 0 ] && [ ! -s "$report" ] && [ "$state" = OPEN ]; then gh issue close "$num" -R "$repo" --reason completed; fi
fi
# An incomplete check must not look clean: the issue is updated above, then the run goes red.
if [ "$incomplete" = 1 ]; then echo "update-pins-issue: the pins check was incomplete" >&2; exit 1; fi
