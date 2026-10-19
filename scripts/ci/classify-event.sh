#!/usr/bin/env bash
# classify-event.sh EVENT BASE_SHA HEAD_SHA [DRAFT] — the `classify` job's decision: `heavy=true|false`
# then the per-job gates `otel= postgres= plugins_e2e= mcp=` (classify-jobs.sh).
# Pushes, manual runs, a missing SHA and a failed diff are all heavy with every gate true; only a
# pull_request whose every changed path is on classify-changes.sh's skip-list is light. A draft PR
# (DRAFT is exactly `true`; anything else is NOT draft) is heavy=false with every gate false, so heavy
# CI starts at ready_for_review. Never exits non-zero on a classification problem: the answer
# degrades to everything running.
set -u
event="${1:-}"; base="${2:-}"; head="${3:-}"; draft="${4:-}"
here="$(cd "$(dirname "$0")" && pwd)"
ALL="otel=true
postgres=true
plugins_e2e=true
mcp=true"
if [ "$event" = pull_request ] && [ "$draft" = true ]; then
  printf 'heavy=false\notel=false\npostgres=false\nplugins_e2e=false\nmcp=false\n'; exit 0
fi
if [ "$event" != pull_request ] || [ -z "$base" ] || [ -z "$head" ]; then
  echo "heavy=true"; echo "$ALL"; exit 0
fi
# --no-renames: a file moved out of a heavy path lists both ends. quotepath=off: no git-quoting.
if ! changed="$(git -c core.quotepath=off diff --name-only --no-renames "$base...$head" 2>/dev/null)"; then
  echo "::warning::git diff failed; treating the change as heavy" >&2
  echo "heavy=true"; echo "$ALL"; exit 0
fi
echo "changed paths:" >&2; printf '%s\n' "$changed" >&2
printf '%s\n' "$changed" | "$here/classify-changes.sh" || echo "heavy=true"
printf '%s\n' "$changed" | "$here/classify-jobs.sh" || echo "$ALL"
