#!/usr/bin/env bash
# last-green-main.sh — print the head_sha of the newest SUCCESSFUL push run of ci.yml on main (the diff
# base for classify-event.sh on a push to main, restact#675), or nothing. Always exits 0. Nothing means
# "no trustworthy base", which classify-event.sh turns into a heavy run: an API error, an empty result
# or an output that is not a commit sha. Only a completed, successful run counts, so an in-progress or
# cancelled run is never a base and a red heavy run makes the next push heavy again.
# LAST_GREEN_CMD overrides the API call (the self-test stubs it); the default needs GH_TOKEN,
# GITHUB_REPOSITORY and `actions: read`. gh's stderr stays visible in the job log.
set -u
rc=0
if [ -n "${LAST_GREEN_CMD:-}" ]; then
  out="$("$LAST_GREEN_CMD")" || rc=$?
else
  out="$(gh api "repos/${GITHUB_REPOSITORY:-}/actions/workflows/ci.yml/runs?branch=main&event=push&status=success&per_page=1" --jq '.workflow_runs[0].head_sha // empty')" || rc=$?
fi
if [ "$rc" -ne 0 ]; then echo "::warning::last-green main lookup failed (rc=$rc); the push will be heavy" >&2; exit 0; fi
case "$out" in
  '') echo "::warning::no successful main run found; the push will be heavy" >&2 ;;
  *[!0-9a-f]*) echo "::warning::last-green main lookup returned a non-sha; the push will be heavy" >&2 ;;
  *) [ "${#out}" -eq 40 ] || [ "${#out}" -eq 64 ] && echo "$out" ;;
esac
exit 0
