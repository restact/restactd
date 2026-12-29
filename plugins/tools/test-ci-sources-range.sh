#!/usr/bin/env bash
# test-ci-sources-range.sh — ci-sources-range.sh against throwaway git repos: the
# event picks the range the sources-reviewed gate checks, and any doubt exits 2
# with nothing on stdout so the gate can never run on a wrong range.
#
# Contract under test: env EVENT (and PR_HEAD_SHA for pull_request), run in the
# checked-out repo; prints one range line, exit 0, else exit 2 with a message on
# stderr.
set -euo pipefail

REPO_ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
RANGE_SH="$REPO_ROOT/plugins/tools/ci-sources-range.sh"
CHECK="$REPO_ROOT/plugins/tools/check-sources-reviewed.sh"
TMP="$(mktemp -d "${TMPDIR:-/tmp}/ci-sources-range.XXXXXX")"
trap 'rm -rf "$TMP"' EXIT
unset GIT_DIR GIT_INDEX_FILE GIT_WORK_TREE
fails=0
fail() { echo "FAIL: $*" >&2; fails=$((fails + 1)); }

if [ ! -x "$RANGE_SH" ]; then
  fail "ci-sources-range.sh is missing or not executable"
fi

n=0
new_repo() {
  n=$((n + 1))
  R="$TMP/r$n"
  mkdir -p "$R/docs" "$R/plugins/x" "$R/plugins/tools"
  git init --quiet -b main "$R"
  git -C "$R" config user.email t@example.invalid
  git -C "$R" config user.name ci-range-test
  git -C "$R" config commit.gpgsign false
  git -C "$R" config core.hooksPath /dev/null
  echo v1 >"$R/docs/a.md"
  echo v1 >"$R/plugins/x/a1.md"
  echo v1 >"$R/other.txt"
  printf 'docs/a.md -> plugins/x/a1.md\n' >"$R/plugins/tools/distilled-sources.map"
  git -C "$R" add -A
  git -C "$R" commit --quiet -m base
}

commit() { # MSG FILE...
  local msg="$1"; shift
  local f
  for f in "$@"; do echo "edit $n $RANDOM" >>"$R/$f"; done
  git -C "$R" add -A
  git -C "$R" commit --quiet -m "$msg"
}

sha() { git -C "$R" rev-parse "$1"; }

# run EVENT PR_HEAD_SHA: sets RC, OUT (stdout) and ERR (stderr).
run() {
  local errf="$TMP/err"
  OUT="$(cd "$R" && EVENT="$1" PR_HEAD_SHA="${2:-}" "$RANGE_SH" 2>"$errf")" && RC=0 || RC=$?
  ERR="$(cat "$errf")"
}

# refuses NAME: exit 2, an stderr message, empty stdout.
refuses() {
  if [ "$RC" != 2 ]; then fail "$1: exit $RC, want 2 (stdout: $OUT)"; return; fi
  [ -z "$OUT" ] || fail "$1: stdout not empty: $OUT"
  [ -n "$ERR" ] || fail "$1: no message on stderr"
}

prints() { # NAME WANT
  if [ "$RC" != 0 ]; then fail "$1: exit $RC, want 0 ($ERR)"; return 1; fi
  [ "$OUT" = "$2" ] || { fail "$1: printed '$OUT', want '$2'"; return 1; }
}

# --- pull_request: the merge commit's parents, never the event's base sha.
new_repo
commit "pr edits a doc" docs/a.md
PRHEAD="$(sha HEAD)"
git -C "$R" checkout --quiet -b side "$(sha HEAD~1)"
# main moved on and carries a reviewed trailer commit
commit "main work

Plugins-Reviewed: main reviewed something else" other.txt
git -C "$R" checkout --quiet main
git -C "$R" checkout --quiet -b merge-pr side
git -C "$R" merge --quiet --no-ff -m "merge pr" "$PRHEAD"
P1="$(sha HEAD^1)"; P2="$(sha HEAD^2)"
run pull_request "$PRHEAD"
if prints "pull_request range" "$P1...$P2"; then
  # the trailer on main must not satisfy the check for the PR's unreviewed edit
  set +e
  (cd "$R" && "$CHECK" "$OUT" >/dev/null 2>&1)
  crc=$?
  set -e
  [ "$crc" = 1 ] || fail "pull_request range piped into the check: exit $crc, want 1 (base trailer counted)"
fi

run pull_request "$(sha HEAD^1)"
refuses "pull_request with PR_HEAD_SHA not the second parent"
run pull_request ""
refuses "pull_request with empty PR_HEAD_SHA"

# HEAD not a merge commit
new_repo
commit "plain" docs/a.md
run pull_request "$(sha HEAD)"
refuses "pull_request on a non-merge HEAD"

# --- push: first parent to HEAD.
new_repo
commit "second" other.txt
run push ""
prints "push range" "$(sha HEAD^1)..$(sha HEAD)" || true

new_repo
run push ""
refuses "push on a root commit"

# --- workflow_dispatch: merge-base with origin/main to HEAD.
new_repo
git -C "$R" update-ref refs/remotes/origin/main "$(sha HEAD)"
git -C "$R" checkout --quiet -b feat
commit "feat work" docs/a.md
run workflow_dispatch ""
prints "workflow_dispatch range" "$(sha origin/main)..$(sha HEAD)" || true

new_repo
run workflow_dispatch ""
refuses "workflow_dispatch without origin/main"

# --- unknown events.
new_repo
run schedule ""
refuses "unsupported event"
run "" ""
refuses "empty event"

[ "$fails" = 0 ] || { echo "$fails failure(s)" >&2; exit 1; }
echo "ok"
