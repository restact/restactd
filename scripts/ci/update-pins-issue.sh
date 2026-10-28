#!/usr/bin/env bash
# Keep ONE tracking issue, "Pins behind the cooldown rule", in step with the report that
# scripts/ci/check-pins-current.sh printed. Creates it when missing, edits its body otherwise,
# closes it when nothing is behind and reopens it when something is. Opens no PRs.
#   update-pins-issue.sh REPORT-FILE        (needs gh and GH_TOKEN with issues: write)
set -eu
report="${1:?usage: update-pins-issue.sh REPORT-FILE}"
title="Pins behind the cooldown rule"
repo="${GITHUB_REPOSITORY:-stackumi/restactd}"
body="$(mktemp)"
trap 'rm -f "$body"' EXIT
{
  echo "Pins that Dependabot cannot see (mise.toml, tool lists in the workflows) and that are behind the newest"
  echo "release past its cooldown (patch 3 days, minor 5, major 7). Maintained by the nightly workflow; edits are overwritten."
  echo
  if [ -s "$report" ]; then
    echo '```'; cat "$report"; echo '```'
  else
    echo "Nothing is behind."
  fi
  echo
  echo "Last checked: $(date -u +%Y-%m-%dT%H:%MZ), run: ${GITHUB_SERVER_URL:-https://github.com}/${repo}/actions/runs/${GITHUB_RUN_ID:-0}"
} > "$body"
num="$(gh issue list -R "$repo" --state all --limit 200 --search "\"$title\" in:title" --json number,title \
  --jq "[.[] | select(.title == \"$title\")][0].number // empty")"
if [ -z "$num" ]; then
  [ -s "$report" ] || { echo "update-pins-issue: nothing behind and no tracking issue; done"; exit 0; }
  gh issue create -R "$repo" --title "$title" --body-file "$body" --label debt --label area:ci
else
  gh issue edit "$num" -R "$repo" --body-file "$body"
  state="$(gh issue view "$num" -R "$repo" --json state --jq .state)"
  if [ -s "$report" ] && [ "$state" = CLOSED ]; then gh issue reopen "$num" -R "$repo"; fi
  if [ ! -s "$report" ] && [ "$state" = OPEN ]; then gh issue close "$num" -R "$repo" --reason completed; fi
fi
