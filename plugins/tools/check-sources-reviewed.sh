#!/usr/bin/env bash
# check-sources-reviewed.sh RANGE — fail when a canonical doc behind a hand-distilled
# cheat-sheet changed in RANGE and nobody reviewed the sheets.
#
# plugins/tools/distilled-sources.map lists each such doc and its sheets. A changed doc
# passes when RANGE also changes one of its sheets, or when any commit in RANGE carries
# a non-empty `Plugins-Reviewed:` trailer (the author read the sheets and found them
# still accurate). Anything the check cannot decide (a bad map, a missing path, an
# unusable range, a git error) exits 2: never green.
#
#   exit 0  reviewed, or no mapped doc changed
#   exit 1  a mapped doc changed with no review
#   exit 2  cannot decide
#
# RANGE is a git revision range, A..B or A...B. Run it from inside the repo to check.
set -euo pipefail
unset GIT_DIR GIT_INDEX_FILE GIT_WORK_TREE

die() { echo "check-sources-reviewed: $*" >&2; exit 2; }

[ "$#" -eq 1 ] || die "usage: check-sources-reviewed.sh RANGE (a git revision range, e.g. origin/main..HEAD)"
RANGE="$1"
[ -n "$RANGE" ] || die "empty RANGE"
case "$RANGE" in
  *..*) ;;
  *) die "RANGE must be a range like A..B or A...B, got: $RANGE" ;;
esac

TOP="$(git rev-parse --show-toplevel 2>/dev/null)" || die "not inside a git repository"
MAP="$TOP/plugins/tools/distilled-sources.map"
[ -f "$MAP" ] || die "missing $MAP"

# Commits in the range: A...B means B's side only, like a pull request's own commits.
LOG_RANGE="${RANGE/.../..}"
LEFT="${RANGE%%..*}"
if [ -z "$LEFT" ]; then
  START=HEAD
elif [[ "$RANGE" == *...* ]]; then
  RIGHT="${RANGE#*...}"
  START="$(git merge-base "$LEFT" "${RIGHT:-HEAD}" 2>/dev/null)" || die "no merge base for $RANGE"
else
  START="$LEFT"
fi

CHANGED="$(git -C "$TOP" diff --name-only --no-renames "$RANGE" --)" || die "git diff failed for $RANGE"
TRAILERS="$(git -C "$TOP" log --format='%(trailers:key=Plugins-Reviewed,valueonly)' "$LOG_RANGE" --)" || die "git log failed for $RANGE"

reviewed_by_trailer=0
if printf '%s\n' "$TRAILERS" | grep -q '[^[:space:]]'; then
  reviewed_by_trailer=1
fi

exists_somewhere() {
  [ -e "$TOP/$1" ] \
    || git -C "$TOP" cat-file -e "HEAD:$1" 2>/dev/null \
    || git -C "$TOP" cat-file -e "$START:$1" 2>/dev/null
}

is_changed() { printf '%s\n' "$CHANGED" | grep -qxF -- "$1"; }

unreviewed=()
lineno=0
while IFS= read -r line || [ -n "$line" ]; do
  lineno=$((lineno + 1))
  line="${line%$'\r'}"
  case "$line" in ''|\#*) continue ;; esac
  [[ "$line" == *" -> "* ]] || die "$MAP:$lineno: expected '<source> -> <sheet> [<sheet>...]'"
  src="${line%% -> *}"
  sheets_str="${line#* -> }"
  [[ "$sheets_str" != *" -> "* ]] || die "$MAP:$lineno: more than one ' -> '"
  [ -n "$src" ] && [[ "$src" != *[[:space:]]* ]] || die "$MAP:$lineno: bad source path"
  read -r -a sheets <<<"$sheets_str"
  [ "${#sheets[@]}" -gt 0 ] || die "$MAP:$lineno: no sheets for $src"
  exists_somewhere "$src" || die "$MAP:$lineno: source does not exist: $src"
  sheet_changed=0
  for s in "${sheets[@]}"; do
    [ -e "$TOP/$s" ] || die "$MAP:$lineno: sheet does not exist: $s"
    if is_changed "$s"; then sheet_changed=1; fi
  done
  if is_changed "$src" && [ "$sheet_changed" -eq 0 ] && [ "$reviewed_by_trailer" -eq 0 ]; then
    unreviewed+=("$src -> ${sheets[*]}")
  fi
done <"$MAP"

if [ "${#unreviewed[@]}" -eq 0 ]; then
  echo "check-sources-reviewed: ok ($RANGE)"
  exit 0
fi

{
  echo "check-sources-reviewed: a canonical doc changed and its distilled cheat-sheets were not reviewed:"
  for u in "${unreviewed[@]}"; do echo "  $u"; done
  echo "Either:"
  echo "  1. update at least one of the listed cheat-sheets in this change, or"
  echo "  2. read the sheets, find them still accurate, and add a trailer to a commit message:"
  echo "       Plugins-Reviewed: <what you checked>"
} >&2
exit 1
