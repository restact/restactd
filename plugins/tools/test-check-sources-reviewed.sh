#!/usr/bin/env bash
# test-check-sources-reviewed.sh — check-sources-reviewed.sh against throwaway git
# repos: a mapped doc changed in a range needs a mapped cheat-sheet changed in the
# same range or a Plugins-Reviewed trailer on a commit in it, and anything
# unreadable fails closed (exit 2), never green.
#
# Contract under test: check-sources-reviewed.sh RANGE, run with the repo to check
# as the working directory; it reads plugins/tools/distilled-sources.map of that
# repo's top level. Exit 0 reviewed or nothing mapped changed, 1 unreviewed
# (output names each source, its sheets and both ways out), 2 cannot decide.
set -euo pipefail

REPO_ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
CHECK="$REPO_ROOT/plugins/tools/check-sources-reviewed.sh"
TMP="$(mktemp -d "${TMPDIR:-/tmp}/sources-reviewed.XXXXXX")"
trap 'rm -rf "$TMP"' EXIT
unset GIT_DIR GIT_INDEX_FILE GIT_WORK_TREE
fails=0
fail() { echo "FAIL: $*" >&2; fails=$((fails + 1)); }

n=0
# new_repo: a repo at $R whose base commit holds two mapped docs, their sheets,
# an unmapped sheet and the map.
new_repo() {
  n=$((n + 1))
  R="$TMP/r$n"
  mkdir -p "$R/docs" "$R/plugins/x" "$R/plugins/tools"
  git init --quiet "$R"
  git -C "$R" config user.email t@example.invalid
  git -C "$R" config user.name sources-reviewed-test
  git -C "$R" config commit.gpgsign false
  git -C "$R" config core.hooksPath /dev/null
  for f in docs/a.md docs/b.md plugins/x/a1.md plugins/x/a2.md plugins/x/b1.md plugins/x/other.md; do
    echo "$f v1" >"$R/$f"
  done
  cat >"$R/plugins/tools/distilled-sources.map" <<'EOF'
# fixture map

docs/a.md -> plugins/x/a1.md plugins/x/a2.md
docs/b.md -> plugins/x/b1.md
EOF
  git -C "$R" add -A
  git -C "$R" commit --quiet -m base
  BASE="$(git -C "$R" rev-parse HEAD)"
}

# touch_commit MSG FILE...: append a line to each FILE and commit with MSG.
touch_commit() {
  local msg="$1"; shift
  local f
  for f in "$@"; do echo "edit $n $RANDOM" >>"$R/$f"; done
  git -C "$R" add -A
  git -C "$R" commit --quiet -m "$msg"
}

# run RANGE: run the check in $R; sets RC and OUT.
run() {
  OUT="$(cd "$R" && "$CHECK" "$1" 2>&1)" && RC=0 || RC=$?
}

expect() { # NAME WANT_RC
  if [ "$RC" != "$2" ]; then
    fail "$1: exit $RC, want $2: $(printf '%s' "$OUT" | head -5 | tr '\n' '|')"
    return 1
  fi
}

if [ ! -x "$CHECK" ]; then
  fail "check-sources-reviewed.sh is missing or not executable"
fi

echo "== source changed with a mapped sheet changed passes"
new_repo; touch_commit edit docs/a.md plugins/x/a2.md
run "$BASE..HEAD"; expect "mapped sheet" 0 && echo ok

echo "== three-dot range (pull_request form) behaves the same"
new_repo; touch_commit edit docs/a.md plugins/x/a1.md
run "$BASE...HEAD"; expect "three-dot" 0 && echo ok

echo "== sheet changed in a different commit of the range passes"
new_repo; touch_commit src docs/a.md; touch_commit sheet plugins/x/a1.md
run "$BASE..HEAD"; expect "split commits" 0 && echo ok

echo "== source changed with only an unmapped sheet changed fails"
new_repo; touch_commit edit docs/a.md plugins/x/other.md
run "$BASE..HEAD"
if expect "unmapped sheet" 1; then
  for want in docs/a.md plugins/x/a1.md plugins/x/a2.md Plugins-Reviewed; do
    case "$OUT" in *"$want"*) ;; *) fail "output lacks '$want': $OUT" ;; esac
  done
  case "$OUT" in *docs/b.md*) fail "output names the unchanged source docs/b.md" ;; esac
  echo ok
fi

echo "== a sheet of ANOTHER source does not review this one"
new_repo; touch_commit edit docs/a.md plugins/x/b1.md
run "$BASE..HEAD"; expect "other source's sheet" 1 && echo ok

echo "== Plugins-Reviewed trailer on a commit in the range passes"
new_repo; touch_commit "edit

Plugins-Reviewed: checked the errors table" docs/a.md
run "$BASE..HEAD"; expect "trailer" 0 && echo ok

echo "== trailer on an earlier commit of the range covers a later source change"
new_repo; touch_commit "note

Plugins-Reviewed: checked the config table" plugins/x/other.md
touch_commit src docs/a.md
run "$BASE..HEAD"; expect "trailer on other commit" 0 && echo ok

echo "== empty Plugins-Reviewed trailer fails"
new_repo; touch_commit "edit

Plugins-Reviewed:
Co-Authored-By: someone <s@example.invalid>" docs/a.md
run "$BASE..HEAD"; expect "empty trailer" 1 && echo ok

echo "== the same trailer text in the body, not the trailer block, fails"
new_repo; touch_commit "edit

Plugins-Reviewed: pasted mid-body

more prose after it, so the line is not in the trailer block" docs/a.md
run "$BASE..HEAD"; expect "body line" 1 && echo ok

echo "== trailer on a commit outside the range fails"
new_repo; touch_commit "earlier

Plugins-Reviewed: checked it before the range" plugins/x/other.md
EARLIER="$(git -C "$R" rev-parse HEAD)"
touch_commit src docs/a.md
run "$EARLIER..HEAD"; expect "trailer outside range" 1 && echo ok

echo "== a deleted source counts as changed"
new_repo; git -C "$R" rm --quiet docs/a.md; git -C "$R" commit --quiet -m rm
run "$BASE..HEAD"; expect "deleted source" 1 && echo ok

echo "== a deleted source with its sheet changed passes"
new_repo; git -C "$R" rm --quiet docs/a.md; echo more >>"$R/plugins/x/a1.md"
git -C "$R" add -A; git -C "$R" commit --quiet -m rm
run "$BASE..HEAD"; expect "deleted source + sheet" 0 && echo ok

echo "== a renamed source counts as changed"
new_repo; git -C "$R" mv docs/a.md docs/a-renamed.md; git -C "$R" commit --quiet -m mv
run "$BASE..HEAD"; expect "renamed source" 1 && echo ok

echo "== no mapped source changed passes"
new_repo; touch_commit edit plugins/x/other.md
run "$BASE..HEAD"; expect "nothing mapped" 0 && echo ok

echo "== an empty range (no commits) passes"
new_repo
run "$BASE..HEAD"; expect "empty diff" 0 && echo ok

echo "== two sources changed, one reviewed by its sheet: only the other is named"
new_repo; touch_commit edit docs/a.md docs/b.md plugins/x/a1.md
run "$BASE..HEAD"
if expect "mixed" 1; then
  case "$OUT" in *docs/b.md*) ;; *) fail "output does not name docs/b.md: $OUT" ;; esac
  case "$OUT" in *docs/a.md*) fail "output names the reviewed source docs/a.md: $OUT" ;; esac
  echo ok
fi

echo "== a trailer reviews every source in the range"
new_repo; touch_commit "edit

Plugins-Reviewed: both tables re-read" docs/a.md docs/b.md
run "$BASE..HEAD"; expect "trailer both" 0 && echo ok

echo "== fail closed: the map names a missing source"
new_repo
echo "docs/nope.md -> plugins/x/a1.md" >>"$R/plugins/tools/distilled-sources.map"
git -C "$R" add -A; git -C "$R" commit --quiet -m map
touch_commit edit docs/a.md plugins/x/a1.md
run "$BASE..HEAD"; expect "missing source" 2 && echo ok

echo "== fail closed: the map names a missing sheet"
new_repo
echo "docs/b.md -> plugins/x/b1.md plugins/x/nope.md" >"$R/plugins/tools/distilled-sources.map"
git -C "$R" add -A; git -C "$R" commit --quiet -m map
touch_commit edit docs/a.md
run "$BASE..HEAD"; expect "missing sheet" 2 && echo ok

echo "== fail closed: a malformed map line"
for bad in "docs/a.md plugins/x/a1.md" "docs/a.md ->" "-> plugins/x/a1.md" "docs/a.md => plugins/x/a1.md"; do
  new_repo
  printf '%s\n' "$bad" >"$R/plugins/tools/distilled-sources.map"
  git -C "$R" add -A; git -C "$R" commit --quiet -m map
  touch_commit edit docs/a.md plugins/x/a1.md
  run "$BASE..HEAD"; expect "malformed '$bad'" 2 && echo "ok ($bad)"
done

echo "== fail closed: no map at all"
new_repo; git -C "$R" rm --quiet plugins/tools/distilled-sources.map
git -C "$R" commit --quiet -m nomap
touch_commit edit docs/a.md plugins/x/a1.md
run "$BASE..HEAD"; expect "no map" 2 && echo ok

echo "== fail closed: empty RANGE"
new_repo; touch_commit edit docs/a.md plugins/x/a1.md
run ""; expect "empty range" 2 && echo ok

echo "== fail closed: no RANGE argument"
OUT="$(cd "$R" && "$CHECK" 2>&1)" && RC=0 || RC=$?
expect "no argument" 2 && echo ok

echo "== fail closed: RANGE naming an unknown commit"
run "0123456789abcdef0123456789abcdef01234567..HEAD"; expect "unknown commit" 2 && echo ok

echo "== fail closed: outside a git repository"
mkdir "$TMP/notgit"
OUT="$(cd "$TMP/notgit" && GIT_CEILING_DIRECTORIES="$TMP" "$CHECK" "a..b" 2>&1)" && RC=0 || RC=$?
expect "not a repo" 2 && echo ok

echo "== a large diff cannot hide an unreviewed source (pipe-buffer size)"
new_repo
echo "edit $n" >>"$R/docs/a.md"
mkdir -p "$R/zzz"
for i in $(seq 1 3000); do
  : >"$R/zzz/$(printf 'padding-name-%05d-xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx' "$i")"
done
git -C "$R" add -A; git -C "$R" commit --quiet -m big
run "$BASE..HEAD"; expect "large diff" 1 && echo ok

echo "== fail closed: a RANGE with an empty or unresolvable side"
new_repo; touch_commit edit docs/a.md
H="$(git -C "$R" rev-parse HEAD)"
NOPE=0123456789abcdef0123456789abcdef01234567
for r in "..$H" "...$H" "$BASE.." "$BASE..." ".." "..." "$BASE..$NOPE" "$NOPE..$H" "$BASE...$NOPE" "$NOPE...$H"; do
  run "$r"; expect "range '$r'" 2 && echo "ok ($r)"
done

echo "== fail closed: a map path that is not canonical, or a sheet that is also a source"
bad_map() { # NAME MAPTEXT
  new_repo
  printf '%b' "$2" >"$R/plugins/tools/distilled-sources.map"
  git -C "$R" add -A; git -C "$R" commit --quiet -m map
  touch_commit edit docs/a.md
  run "$BASE..HEAD"; expect "$1" 2 && echo "ok ($1)" || true
}
bad_map "dot-slash source" './docs/a.md -> plugins/x/a1.md\n'
bad_map "double slash source" 'docs//a.md -> plugins/x/a1.md\n'
bad_map "dotdot source" 'docs/../docs/a.md -> plugins/x/a1.md\n'
bad_map "dot-slash sheet" 'docs/a.md -> ./plugins/x/a1.md\n'
bad_map "source as its own sheet" 'docs/a.md -> docs/a.md\n'
bad_map "source among its sheets" 'docs/a.md -> plugins/x/a1.md docs/a.md\n'
bad_map "sheet that is another source" 'docs/a.md -> plugins/x/a1.md\ndocs/b.md -> docs/a.md\n'
bad_map "duplicate source" 'docs/a.md -> plugins/x/a1.md\ndocs/a.md -> plugins/x/a2.md\n'

echo "== a pull request that merged main does not inherit main's trailer (merge-commit parent form)"
new_repo; MAINB="$(git -C "$R" symbolic-ref --short HEAD)"
git -C "$R" checkout -q -b pr "$BASE"
touch_commit "pr edit" docs/a.md
git -C "$R" checkout -q "$MAINB"
touch_commit "other pr

Plugins-Reviewed: reviewed elsewhere" plugins/x/other.md
MAINTIP="$(git -C "$R" rev-parse HEAD)"
git -C "$R" checkout -q pr
git -C "$R" merge --quiet --no-edit "$MAINB" >/dev/null
PRHEAD="$(git -C "$R" rev-parse HEAD)"
run "$MAINTIP...$PRHEAD"; expect "merged main, three-dot" 1 && echo ok
run "$MAINTIP..$PRHEAD"; expect "merged main, two-dot" 1 && echo ok

echo "== a trailer only on the base side of a three-dot range does not count"
new_repo; MAINB="$(git -C "$R" symbolic-ref --short HEAD)"
git -C "$R" checkout -q -b pr "$BASE"
touch_commit "pr edit" docs/a.md
PRHEAD="$(git -C "$R" rev-parse HEAD)"
git -C "$R" checkout -q "$MAINB"
touch_commit "main only

Plugins-Reviewed: reviewed elsewhere" plugins/x/other.md
MAINTIP="$(git -C "$R" rev-parse HEAD)"
run "$MAINTIP...$PRHEAD"; expect "base-only trailer" 1 && echo ok

echo "== a change to the map itself needs the trailer, a sheet edit is not enough"
new_repo
echo "# note" >>"$R/plugins/tools/distilled-sources.map"
git -C "$R" add -A; git -C "$R" commit --quiet -m map
run "$BASE..HEAD"
if expect "map edit" 1; then
  case "$OUT" in *distilled-sources.map*) ;; *) fail "output does not name the map: $OUT" ;; esac
  echo ok
fi
new_repo
echo "# note" >>"$R/plugins/tools/distilled-sources.map"
touch_commit "map and sheets" plugins/x/a1.md plugins/x/a2.md plugins/x/b1.md
run "$BASE..HEAD"; expect "map edit with every sheet edited" 1 && echo ok
new_repo
echo "# note" >>"$R/plugins/tools/distilled-sources.map"
git -C "$R" add -A
git -C "$R" commit --quiet -m "map

Plugins-Reviewed: the new line lists the right sheets"
run "$BASE..HEAD"; expect "map edit with trailer" 0 && echo ok

echo "== the exit-1 message says where the trailer goes"
new_repo; touch_commit edit docs/a.md
run "$BASE..HEAD"
if expect "hint" 1; then
  case "$OUT" in *"last paragraph"*) echo ok ;; *) fail "hint does not say the trailer goes in the last paragraph: $OUT" ;; esac
fi

echo "== the repo's real map parses and every path in it exists"
MAP="$REPO_ROOT/plugins/tools/distilled-sources.map"
if [ ! -f "$MAP" ]; then
  fail "plugins/tools/distilled-sources.map does not exist"
else
  entries=0
  while IFS= read -r line; do
    case "$line" in ''|\#*) continue ;; esac
    case "$line" in
      *' -> '*) ;;
      *) fail "malformed map line: $line"; continue ;;
    esac
    src="${line%% -> *}"; sheets="${line#* -> }"
    [ -n "$src" ] && [ -n "$sheets" ] || { fail "malformed map line: $line"; continue; }
    entries=$((entries + 1))
    [ -f "$REPO_ROOT/$src" ] || fail "map source does not exist: $src"
    for s in $sheets; do
      [ -f "$REPO_ROOT/$s" ] || fail "map sheet of $src does not exist: $s"
    done
  done <"$MAP"
  [ "$entries" -gt 0 ] || fail "the real map has no entries"
  # The sources the hand-distilled sheets are derived from.
  for want in docs/http-api.md docs/authoring-verbs.md docs/configuration.md \
    docs/building-applications.md conformance/README.md sdk/README.md docker-compose.postgres.yml; do
    grep -q "^$want -> " "$MAP" || fail "real map lacks source $want"
  done
  echo "ok ($entries entries)"
fi

echo "== no lock or second source list remains"
[ ! -e "$REPO_ROOT/plugins/tools/sources.lock" ] || fail "plugins/tools/sources.lock still exists"
if grep -q -e '--update-lock' -e '--check-lock' -e 'DISTILLED_SOURCES' "$REPO_ROOT/plugins/tools/sync-vendored.sh"; then
  fail "sync-vendored.sh still carries the lock or its own source list"
fi
[ ! -e "$REPO_ROOT/plugins/tools/test-lock-merge.sh" ] || fail "test-lock-merge.sh still exists"

echo "== a non-ASCII map path is refused under a UTF-8 collation locale"
new_repo
printf 'docs/\303\251.md -> plugins/x/a1.md\n' >>"$R/plugins/tools/distilled-sources.map"
printf 'x\n' >"$R/docs/$(printf '\303\251').md"
git -C "$R" add -A; git -C "$R" commit --quiet -m "non-ascii source"
OUT="$(cd "$R" && LC_ALL=en_US.UTF-8 "$CHECK" "$BASE..HEAD" 2>&1)" && RC=0 || RC=$?
expect "non-ascii map path" 2 && echo ok

echo "== a git that prints the trailers placeholder back is refused"
new_repo; touch_commit edit docs/a.md
SHIM="$TMP/shim$n"; mkdir -p "$SHIM"
REAL_GIT="$(command -v git)"
cat >"$SHIM/git" <<EOF
#!/usr/bin/env bash
for a in "\$@"; do
  if [ "\$a" = log ]; then echo '%(trailers:key=Plugins-Reviewed,valueonly)'; exit 0; fi
done
exec "$REAL_GIT" "\$@"
EOF
chmod +x "$SHIM/git"
OUT="$(cd "$R" && PATH="$SHIM:$PATH" "$CHECK" "$BASE..HEAD" 2>&1)" && RC=0 || RC=$?
expect "old git placeholder" 2 && echo ok

if [ "$fails" -gt 0 ]; then
  echo "$fails failure(s)" >&2
  exit 1
fi
echo "all ok"
