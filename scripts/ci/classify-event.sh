#!/usr/bin/env bash
# classify-event.sh EVENT BASE_SHA HEAD_SHA [DRAFT [REF]] — the `classify` job's decision: `heavy=true|false`
# then the per-job gates `otel= postgres= plugins_e2e= mcp=` (classify-jobs.sh).
# Manual runs, a push to any ref but refs/heads/main, a missing SHA, an all-zero BASE_SHA (new branch
# or force push) and a failed diff are all heavy with every gate true. Light (heavy=false, every gate
# false, like a draft) is a pull_request, or a push to refs/heads/main (BASE_SHA = the push's `before`),
# whose every changed path is on classify-changes.sh's skip-list; a PR diffs BASE...HEAD (merge base),
# a push diffs BASE..HEAD (restact#675). A draft PR
# (DRAFT is exactly `true`; anything else is NOT draft) is heavy=false with every gate false, so heavy
# CI starts at ready_for_review. Never exits non-zero on a classification problem: the answer
# degrades to everything running.
set -u
event="${1:-}"; base="${2:-}"; head="${3:-}"; draft="${4:-}"; ref="${5:-}"
here="$(cd "$(dirname "$0")" && pwd)"
ALL="otel=true
postgres=true
plugins_e2e=true
mcp=true"
if [ "$event" = pull_request ] && [ "$draft" = true ]; then
  printf 'heavy=false\notel=false\npostgres=false\nplugins_e2e=false\nmcp=false\n'; exit 0
fi
range="$base...$head"
if [ "$event" = push ] && [ "$ref" = refs/heads/main ]; then range="$base..$head"
elif [ "$event" != pull_request ]; then echo "heavy=true"; echo "$ALL"; exit 0; fi
case "$base" in ''|*[!0-9a-fA-F]*|0000000000000000000000000000000000000000|0000000000000000000000000000000000000000000000000000000000000000) base="" ;; esac
if [ -z "$base" ] || [ -z "$head" ]; then
  echo "heavy=true"; echo "$ALL"; exit 0
fi
# --no-renames: a file moved out of a heavy path lists both ends. quotepath=off: no git-quoting.
if ! changed="$(git -c core.quotepath=off diff --name-only --no-renames "$range" 2>/dev/null)"; then
  echo "::warning::git diff failed; treating the change as heavy" >&2
  echo "heavy=true"; echo "$ALL"; exit 0
fi
echo "changed paths:" >&2; printf '%s\n' "$changed" >&2
verdict="$(printf '%s\n' "$changed" | "$here/classify-changes.sh")" || verdict="heavy=true"
echo "$verdict"
if [ "$event" = push ]; then   # a push is all-or-nothing: no per-job gating
  if [ "$verdict" = heavy=false ]; then printf 'otel=false\npostgres=false\nplugins_e2e=false\nmcp=false\n'; else echo "$ALL"; fi
else
  printf '%s\n' "$changed" | "$here/classify-jobs.sh" || echo "$ALL"
fi
