#!/usr/bin/env bash
# classify-event.sh EVENT BASE_SHA HEAD_SHA [DRAFT [REF [BASE_REF]]] — the `classify` job's decision: `heavy=true|false`,
# `compile=true|false` (the `gate` job), then the per-job gates `otel= postgres= plugins_e2e= mcp= wasm_runner= quickjs_asan=` (classify-jobs.sh).
# Manual and scheduled runs, a push to any ref but refs/heads/main, a missing or all-zero BASE_SHA, a push base that
# is not an ancestor of HEAD_SHA and a failed diff are all heavy with every gate true. Light
# (heavy=false, every gate false, like a draft) is a pull_request into `main`, or a push to refs/heads/main, whose
# every changed path is on classify-changes.sh's skip-list. A PR diffs BASE...HEAD (merge base). For a
# push, BASE_SHA is the head_sha of the newest SUCCESSFUL main push run (last-green-main.sh), never the
# push's `before`: a docs-only merge that replaces a queued code merge must still be diffed against the
# last tree a heavy run vouched for (restact#675). A non-draft pull_request whose BASE_REF (the PR's base
# branch name) is not exactly `main`, empty included, is heavy with every gate true: retargeting a PR
# starts no new run, so a skip classified against another base would follow it to main (restactd#2045).
# A draft PR (DRAFT is exactly `true`; anything else is NOT draft) is heavy=false with every gate false, so heavy
# CI starts at ready_for_review. `compile` equals heavy, except on a draft, where classify-changes.sh decides it
# from BASE...HEAD whatever the base branch; no diff is compile=true. Never exits non-zero on a classification problem: the answer
# degrades to everything running.
set -u
event="${1:-}"; base="${2:-}"; head="${3:-}"; draft="${4:-}"; ref="${5:-}"; base_ref="${6:-}"
here="$(cd "$(dirname "$0")" && pwd)"
ALL="otel=true
postgres=true
plugins_e2e=true
mcp=true
wasm_runner=true
quickjs_asan=true"
NONE="${ALL//=true/=false}"
all_heavy() { echo "heavy=true"; echo "compile=true"; echo "$ALL"; exit 0; }
# --no-renames: a file moved out of a heavy path lists both ends. quotepath=off: no git-quoting.
changed_paths() { git -c core.quotepath=off diff --name-only --no-renames "$1" 2>/dev/null; }
if [ "$event" = pull_request ] && [ "$draft" = true ]; then
  compile=true
  # An empty SHA would make git diff the range against HEAD.
  if [ -n "$base" ] && [ -n "$head" ] && changed="$(changed_paths "$base...$head")"; then
    echo "changed paths:" >&2; printf '%s\n' "$changed" >&2
    [ "$(printf '%s\n' "$changed" | "$here/classify-changes.sh")" = heavy=false ] && compile=false
  else
    echo "::warning::no diff for this draft; running the compile gate" >&2
  fi
  echo "heavy=false"; echo "compile=$compile"; echo "$NONE"; exit 0
fi
if [ "$event" = pull_request ] && [ "$base_ref" != main ]; then all_heavy; fi
range="$base...$head"
if [ "$event" = push ] && [ "$ref" = refs/heads/main ]; then range="$base..$head"
elif [ "$event" != pull_request ]; then all_heavy; fi
case "$base" in ''|*[!0-9a-fA-F]*|0000000000000000000000000000000000000000|0000000000000000000000000000000000000000000000000000000000000000) base="" ;; esac
if [ -z "$base" ] || [ -z "$head" ]; then
  all_heavy
fi
if [ "$event" = push ] && ! git merge-base --is-ancestor "$base" "$head" 2>/dev/null; then
  echo "::warning::push base is not an ancestor of HEAD (or unfetchable); treating the change as heavy" >&2
  all_heavy
fi
if ! changed="$(changed_paths "$range")"; then
  echo "::warning::git diff failed; treating the change as heavy" >&2
  all_heavy
fi
echo "changed paths:" >&2; printf '%s\n' "$changed" >&2
verdict="$(printf '%s\n' "$changed" | "$here/classify-changes.sh")" || verdict="heavy=true"
echo "$verdict"; echo "compile=${verdict#heavy=}"
if [ "$event" = push ]; then   # a push is all-or-nothing: no per-job gating
  if [ "$verdict" = heavy=false ]; then echo "$NONE"; else echo "$ALL"; fi
else
  printf '%s\n' "$changed" | "$here/classify-jobs.sh" || echo "$ALL"
fi
