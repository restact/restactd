#!/usr/bin/env bash
# check-sources-reviewed.sh RANGE — fail when a canonical doc behind a hand-distilled
# cheat-sheet changed in RANGE and nobody reviewed the sheets.
#
# plugins/tools/distilled-sources.map lists each such doc and its sheets. A changed doc
# passes when RANGE also changes one of its sheets, or when any commit in RANGE carries
# a non-empty `Plugins-Reviewed:` trailer (the author read the sheets and found them
# still accurate). A change to the map itself passes only on the trailer: a PR must not
# loosen the list it is checked against without a reviewer saying so. Anything the check
# cannot decide (a bad map, a missing path, an unusable range, a git error) exits 2:
# never green.
#
#   exit 0  reviewed, or no mapped doc changed
#   exit 1  a mapped doc changed with no review
#   exit 2  cannot decide
#
# RANGE is A..B or A...B with both sides resolving to commits. Run it from inside the
# repo to check.
set -euo pipefail
unset GIT_DIR GIT_INDEX_FILE GIT_WORK_TREE
# The C locale keeps the byte-wise path pattern ASCII-only, so a map path is matched or
# refused the same way under every locale; core.quotePath=false (below) has git print
# non-ASCII changed paths unquoted, so they compare as written.
export LC_ALL=C

die() { echo "check-sources-reviewed: $*" >&2; exit 2; }

[ "$#" -eq 1 ] || die "usage: check-sources-reviewed.sh RANGE (a git revision range, e.g. origin/main..HEAD)"
RANGE="$1"
[ -n "$RANGE" ] || die "empty RANGE"

TOP="$(git rev-parse --show-toplevel 2>/dev/null)" || die "not inside a git repository"
MAP_REL="plugins/tools/distilled-sources.map"
MAP="$TOP/$MAP_REL"
[ -f "$MAP" ] || die "missing $MAP"

# An empty side would make git read the range against HEAD, so each side must resolve on its own.
if [[ "$RANGE" == *...* ]]; then SEP="..."; else SEP=".."; fi
case "$RANGE" in
  *"$SEP"*) ;;
  *) die "RANGE must be a range like A..B or A...B, got: $RANGE" ;;
esac
LEFT="${RANGE%%"$SEP"*}"
RIGHT="${RANGE#*"$SEP"}"
resolve() { # SIDE -> commit sha
  [ -n "$1" ] || die "RANGE has an empty side: $RANGE"
  case "$1" in -*) die "RANGE side may not start with '-': $1" ;; esac
  git -C "$TOP" rev-parse --verify --quiet "$1^{commit}" 2>/dev/null || die "RANGE side does not name a commit: $1"
}
LEFT_SHA="$(resolve "$LEFT")"
RIGHT_SHA="$(resolve "$RIGHT")"

# Commits in the range are the right side's own, for A...B too: that is a pull request's commits.
if [ "$SEP" = "..." ]; then
  START="$(git -C "$TOP" merge-base "$LEFT_SHA" "$RIGHT_SHA" 2>/dev/null)" || die "no merge base for $RANGE"
else
  START="$LEFT_SHA"
fi

CHANGED="$(git -C "$TOP" -c core.quotePath=false diff --name-only --no-renames "$LEFT_SHA$SEP$RIGHT_SHA" --)" || die "git diff failed for $RANGE"
TRAILERS="$(git -C "$TOP" log --no-show-signature --format='%(trailers:key=Plugins-Reviewed,valueonly)' "$LEFT_SHA..$RIGHT_SHA" --)" || die "git log failed for $RANGE"

# An old git prints the unknown format back verbatim, which would read as a trailer.
case "$TRAILERS" in *'%('*) die "this git does not expand %(trailers:key=...,valueonly); upgrade git" ;; esac

# Here-strings, not a pipe: grep -q exiting early would SIGPIPE a big writer and read as "no match".
reviewed_by_trailer=0
if grep -q '[^[:space:]]' <<<"$TRAILERS"; then
  reviewed_by_trailer=1
fi

is_changed() { grep -qxF -- "$1" <<<"$CHANGED"; }

is_blob() { # REV PATH
  [ "$(git -C "$TOP" cat-file -t "$1:$2" 2>/dev/null)" = blob ]
}

# One repo-relative spelling per path, so the exact match against git's output cannot be dodged.
PATH_RE='^[A-Za-z0-9_][A-Za-z0-9_.-]*(/[A-Za-z0-9_][A-Za-z0-9_.-]*)*$'

# First pass: parse and validate the whole map.
srcs=()
sheets_of=()
lineno=0
while IFS= read -r line || [ -n "$line" ]; do
  lineno=$((lineno + 1))
  line="${line%$'\r'}"
  case "$line" in ''|\#*) continue ;; esac
  [[ "$line" == *" -> "* ]] || die "$MAP:$lineno: expected '<source> -> <sheet> [<sheet>...]'"
  src="${line%% -> *}"
  sheets_str="${line#* -> }"
  [[ "$sheets_str" != *" -> "* ]] || die "$MAP:$lineno: more than one ' -> '"
  [[ "$src" =~ $PATH_RE ]] || die "$MAP:$lineno: source is not a normalised repo-relative path: $src"
  read -r -a sheets <<<"$sheets_str"
  [ "${#sheets[@]}" -gt 0 ] || die "$MAP:$lineno: no sheets for $src"
  for prior in ${srcs[@]+"${srcs[@]}"}; do
    [ "$prior" != "$src" ] || die "$MAP:$lineno: duplicate source: $src"
  done
  is_blob HEAD "$src" || is_blob "$START" "$src" || is_blob "$RIGHT_SHA" "$src" \
    || die "$MAP:$lineno: source is not a file: $src"
  for s in "${sheets[@]}"; do
    [[ "$s" =~ $PATH_RE ]] || die "$MAP:$lineno: sheet is not a normalised repo-relative path: $s"
    [[ "$s" == plugins/* ]] || die "$MAP:$lineno: sheet is not under plugins/: $s"
    [ "$s" != "$src" ] || die "$MAP:$lineno: $src lists itself as a sheet"
    [ -f "$TOP/$s" ] || die "$MAP:$lineno: sheet does not exist: $s"
  done
  srcs+=("$src")
  sheets_of+=("${sheets[*]}")
done <"$MAP"

# A sheet that is another source would let one doc's edit review a different doc.
for sheets in ${sheets_of[@]+"${sheets_of[@]}"}; do
  for s in $sheets; do
    for src in "${srcs[@]}"; do
      [ "$s" != "$src" ] || die "$MAP: $s is both a source and a sheet"
    done
  done
done

# Second pass: decide.
unreviewed=()
i=0
for src in ${srcs[@]+"${srcs[@]}"}; do
  sheets="${sheets_of[$i]}"
  i=$((i + 1))
  is_changed "$src" || continue
  [ "$reviewed_by_trailer" -eq 0 ] || continue
  sheet_changed=0
  for s in $sheets; do
    if is_changed "$s"; then sheet_changed=1; fi
  done
  [ "$sheet_changed" -eq 1 ] || unreviewed+=("$src -> $sheets")
done

map_unreviewed=0
if is_changed "$MAP_REL" && [ "$reviewed_by_trailer" -eq 0 ]; then
  map_unreviewed=1
fi

if [ "${#unreviewed[@]}" -eq 0 ] && [ "$map_unreviewed" -eq 0 ]; then
  echo "check-sources-reviewed: ok ($RANGE)"
  exit 0
fi

{
  if [ "${#unreviewed[@]}" -gt 0 ]; then
    echo "check-sources-reviewed: a canonical doc changed and its distilled cheat-sheets were not reviewed:"
    for u in "${unreviewed[@]}"; do echo "  $u"; done
  fi
  if [ "$map_unreviewed" -eq 1 ]; then
    echo "check-sources-reviewed: $MAP_REL changed; only a Plugins-Reviewed: trailer reviews the list itself."
  fi
  echo "Either:"
  echo "  1. update at least one of the listed cheat-sheets in this change (not for the map itself), or"
  echo "  2. read the sheets, find them still accurate, and add a trailer to a commit message,"
  echo "     in the message's last paragraph (git ignores a trailer-looking line anywhere else):"
  echo "       Plugins-Reviewed: <what you checked>"
} >&2
exit 1
