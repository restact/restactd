#!/usr/bin/env bash
# pr-draft.sh [N] — print `true` if PR N is a draft RIGHT NOW, else `false` (restact#445). Always exits 0.
# classify reads the live flag, not the event payload: a push to a draft PR followed by `gh pr ready`
# leaves a synchronize run whose payload still says draft, which would skip every heavy job.
# Fail-open: a missing or non-numeric N, an API error, or any output but exactly `true` prints `false`
# (not draft, so heavy CI runs). PR_DRAFT_CMD overrides the API call (the self-test stubs it); the
# default needs GH_TOKEN and GITHUB_REPOSITORY.
set -u
n="${1:-}"
case "$n" in ''|*[!0-9]*) echo false; exit 0 ;; esac
# gh's stderr stays visible: a failed lookup must be diagnosable from the job log.
rc=0
if [ -n "${PR_DRAFT_CMD:-}" ]; then
  out="$("$PR_DRAFT_CMD" "$n")" || rc=$?
else
  out="$(gh api "repos/${GITHUB_REPOSITORY:-}/pulls/$n" --jq .draft)" || rc=$?
fi
case "$rc:$out" in
  0:true) echo true ;;
  0:false) echo false ;;
  *) echo "::warning::live draft lookup for PR #$n failed (rc=$rc); treating as not draft" >&2; echo false ;;
esac
exit 0
