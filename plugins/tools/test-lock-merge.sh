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

unset GIT_DIR GIT_INDEX_FILE GIT_WORK_TREE
git clone --quiet --shared "$REPO_ROOT" "$TMP/w"
cd "$TMP/w"
git config user.email t@example.invalid
git config user.name lock-merge-test
git config commit.gpgsign false
git config core.hooksPath /dev/null
# Test the working tree's tool and lock, not just the committed HEAD.
cp "$REPO_ROOT/plugins/tools/sync-vendored.sh" plugins/tools/sync-vendored.sh
cp "$REPO_ROOT/plugins/tools/sources.lock" plugins/tools/sources.lock
./plugins/tools/sync-vendored.sh --update-lock >/dev/null
git add -A
git commit --quiet --allow-empty -m "base: working-tree tool and lock"
base="$(git rev-parse HEAD)"

# edit_and_bless BRANCH DOC TEXT [prepend]: branch off base, append (or
# prepend) TEXT to DOC, re-bless.
edit_and_bless() {
  git checkout --quiet -B "$1" "$base"
  if [ "${4:-}" = prepend ]; then
    { printf '%s\n\n' "$3"; cat "$2"; } >"$2.new" && mv "$2.new" "$2"
  else
    printf '\n%s\n' "$3" >>"$2"
  fi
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
if git merge --no-ff --no-edit side-b >"$TMP/merge1.log" 2>&1; then
  if ./plugins/tools/sync-vendored.sh --check-lock >"$TMP/check1.log" 2>&1; then
    echo "ok"
  else
    fail "merged tree fails --check-lock: $(tail -3 "$TMP/check1.log")"
  fi
else
  fail "unrelated doc updates conflict: $(grep -i conflict "$TMP/merge1.log" | head -3 | tr '\n' ' ')"
  git merge --abort >/dev/null 2>&1 || true
fi

echo "== same doc still conflicts in the lock"
# The doc edits are at opposite ends, so the doc itself merges; only the lock
# entry can conflict.
edit_and_bless same-a "$DOC_A" "lock-merge test edit one" prepend
edit_and_bless same-b "$DOC_A" "lock-merge test edit two"
check_same() {
  git checkout --quiet -f same-a
  if git merge --no-ff --no-edit same-b >"$TMP/merge2.log" 2>&1; then
    fail "two edits to the same doc merged without a conflict"
  else
    local u
    u="$(git diff --name-only --diff-filter=U)"
    if [ "$u" = "plugins/tools/sources.lock" ]; then echo "ok"; else
      fail "expected only sources.lock to conflict, got: $(echo "$u" | tr '\n' ' ')"
    fi
    git merge --abort >/dev/null 2>&1 || true
  fi
}
check_same

echo "== a union merge driver on the lock must fail that check"
printf 'plugins/tools/sources.lock merge=union\n' >>.git/info/attributes
before=$fails
check_same >/dev/null 2>&1
if [ "$fails" -eq "$before" ]; then fail "same-doc check passes even with merge=union (vacuous)"; else fails=$before; echo "ok"; fi
: >.git/info/attributes

echo "== --check-lock rejects a malformed lock"
git checkout --quiet -f "$base"
cp plugins/tools/sources.lock "$TMP/good"
expect_bad() { # NAME, content via stdin
  cat >plugins/tools/sources.lock
  if ./plugins/tools/sync-vendored.sh --check-lock >/dev/null 2>&1; then fail "--check-lock passed: $1"; else echo "ok  $1"; fi
  git checkout --quiet -- plugins/tools/sources.lock
}
g="$TMP/good"
expect_bad "empty lock" < <(printf '')
expect_bad "first stanza missing" < <(tail -n +4 "$g")
expect_bad "last stanza missing" < <(sed '$d' "$g" | sed '$d' | sed '$d')
expect_bad "header without hash" < <(sed '2d' "$g")
expect_bad "duplicate stanza" < <(head -n 3 "$g"; cat "$g")
expect_bad "reordered stanzas" < <(sed -n '4,6p' "$g"; sed -n '1,3p' "$g"; tail -n +7 "$g")
expect_bad "missing trailing blank line" < <(sed '$d' "$g")
expect_bad "last hash without newline" < <(printf '%s' "$(cat "$g")")

[ "$fails" -eq 0 ] || { echo "test-lock-merge: $fails failure(s)" >&2; exit 1; }
echo "test-lock-merge: ok"
