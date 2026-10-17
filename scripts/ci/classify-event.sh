#!/usr/bin/env bash
# classify-event.sh EVENT BASE_SHA HEAD_SHA — the `classify` job's decision, as `heavy=true|false`.
# Pushes, manual runs, a missing SHA and a failed diff are all heavy; only a pull_request whose
# every changed path is on classify-changes.sh's skip-list is light. Never exits non-zero on a
# classification problem: the answer degrades to heavy=true.
set -u
event="${1:-}"; base="${2:-}"; head="${3:-}"
here="$(cd "$(dirname "$0")" && pwd)"
if [ "$event" != pull_request ] || [ -z "$base" ] || [ -z "$head" ]; then
  echo "heavy=true"; exit 0
fi
# --no-renames: a file moved out of a heavy path lists both ends. quotepath=off: no git-quoting.
if ! changed="$(git -c core.quotepath=off diff --name-only --no-renames "$base...$head" 2>/dev/null)"; then
  echo "::warning::git diff failed; treating the change as heavy" >&2
  echo "heavy=true"; exit 0
fi
echo "changed paths:" >&2; printf '%s\n' "$changed" >&2
printf '%s\n' "$changed" | "$here/classify-changes.sh" || echo "heavy=true"
