#!/usr/bin/env bash
# ci-sources-range.sh — print the git range the distilled-sources review gate checks for
# the running CI event; exit 2, with nothing on stdout, when it cannot be pinned down.
#
# Run in the checked-out repo. Env: EVENT (the event name) and, for pull_request,
# PR_HEAD_SHA (the pull request's head sha).
#   pull_request       the checkout is the merge of base and head, so its two parents are the
#                      base tip GitHub merged onto and the head: HEAD^1...HEAD^2. The event's
#                      own base sha is not used: it can predate a later merge of main into the
#                      PR, which would pull main's Plugins-Reviewed trailers into the range.
#   push               the first-parent step: HEAD^1..HEAD (main takes PRs as merge commits)
#   workflow_dispatch  everything since the merge base with origin/main
set -euo pipefail
unset GIT_DIR GIT_INDEX_FILE GIT_WORK_TREE

die() { echo "ci-sources-range: $*" >&2; exit 2; }

rev() { git rev-parse --verify --quiet "$1^{commit}" 2>/dev/null; }

case "${EVENT:-}" in
  pull_request)
    [ -n "${PR_HEAD_SHA:-}" ] || die "PR_HEAD_SHA is empty"
    head2="$(rev HEAD^2)" || die "HEAD is not a merge commit, so this is not the pull request's merge ref"
    base1="$(rev HEAD^1)" || die "HEAD has no first parent"
    [ "$head2" = "$PR_HEAD_SHA" ] || die "HEAD^2 ($head2) is not the pull request head ($PR_HEAD_SHA)"
    echo "$base1...$head2" ;;
  push)
    first="$(rev HEAD^1)" || die "HEAD has no parent to compare against"
    echo "$first..$(rev HEAD)" ;;
  workflow_dispatch)
    origin="$(rev origin/main)" || die "no origin/main (fetch it, or check out with full history)"
    base="$(git merge-base "$origin" HEAD 2>/dev/null)" || die "no merge base between origin/main and HEAD"
    echo "$base..$(rev HEAD)" ;;
  *) die "no range for event '${EVENT:-}'" ;;
esac
