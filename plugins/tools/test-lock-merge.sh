#!/usr/bin/env bash
# test-lock-merge.sh — sources.lock must not turn unrelated doc changes into
# merge conflicts.
#
# Two branches that each change a DIFFERENT canonical doc behind the plugin
# cheat-sheets, each re-blessed with `sync-vendored.sh --update-lock`, must
# merge with a plain `git merge` and pass `--check-lock`. Two branches that
# change the SAME doc must still conflict. Runs in a throwaway clone.
set -euo pipefail

REPO_ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
TMP="$(mktemp -d "${TMPDIR:-/tmp}/lock-merge.XXXXXX")"
trap 'rm -rf "$TMP"' EXIT
fails=0
fail() { echo "FAIL: $*" >&2; fails=$((fails + 1)); }

git clone --quiet --local "$REPO_ROOT" "$TMP/w"
cd "$TMP/w"
git config user.email t@example.invalid
git config user.name lock-merge-test
git config commit.gpgsign false
git config core.hooksPath /dev/null
base="$(git rev-parse HEAD)"

# edit_and_bless BRANCH DOC TEXT: branch off base, append TEXT to DOC, re-bless.
edit_and_bless() {
  git checkout --quiet -B "$1" "$base"
  printf '\n%s\n' "$3" >>"$2"
  ./plugins/tools/sync-vendored.sh --update-lock >/dev/null
  git add -A
  git commit --quiet -m "$1"
}

# Neighbouring docs on purpose: the worst case for a line-oriented lock.
DOC_A=docs/http-api.md
DOC_B=docs/authoring-verbs.md

echo "== different docs merge cleanly"
edit_and_bless side-a "$DOC_A" "lock-merge test edit A"
edit_and_bless side-b "$DOC_B" "lock-merge test edit B"
git checkout --quiet side-a
if git merge --no-edit side-b >"$TMP/merge1.log" 2>&1; then
  if ./plugins/tools/sync-vendored.sh --check-lock >"$TMP/check1.log" 2>&1; then
    echo "ok"
  else
    fail "merged tree fails --check-lock: $(tail -3 "$TMP/check1.log")"
  fi
else
  fail "unrelated doc updates conflict: $(grep -i conflict "$TMP/merge1.log" | head -3 | tr '\n' ' ')"
  git merge --abort >/dev/null 2>&1 || true
fi

echo "== same doc still conflicts"
edit_and_bless same-a "$DOC_A" "lock-merge test edit one"
edit_and_bless same-b "$DOC_A" "lock-merge test edit two"
git checkout --quiet same-a
if git merge --no-edit same-b >"$TMP/merge2.log" 2>&1; then
  fail "two edits to the same doc merged without a conflict"
else
  echo "ok"
  git merge --abort >/dev/null 2>&1 || true
fi

[ "$fails" -eq 0 ] || { echo "test-lock-merge: $fails failure(s)" >&2; exit 1; }
echo "test-lock-merge: ok"
