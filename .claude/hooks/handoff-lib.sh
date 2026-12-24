#!/bin/bash
# Shared by the session-continuity hooks. Several sessions run in this checkout at once, each
# keeping ITS OWN handoff file; .claude/HANDOFF.md is only the shared pointer index. A handoff
# belongs to a session when one of its FIRST 3 LINES says "session <first 8 hex of the id>"
# (e.g. "Session f8c51a80." / "(session 4ee4fcc1, name …)"). Candidates: .claude/HANDOFF*.md and
# .superpowers/sdd/*/HANDOFF*.md. Newest wins if several claim the same session.

HANDOFF_MAX_AGE=${HANDOFF_MAX_AGE:-1800} # a handoff older than this is stale (seconds)

# file_mtime FILE -> last-write time in epoch seconds. GNU stat first: on Linux `stat -f` means
# file-system status, while macOS's BSD stat rejects -c with no output and falls through.
file_mtime() { stat -c %Y "$1" 2>/dev/null || stat -f %m "$1"; }

# newest_first DIR GLOB -> paths in DIR matching GLOB, newest mtime first. The stat dialect is probed once: a
# fallback per call would mix two outputs when a file goes away in between.
newest_first() {
  local dir=$1 glob=$2
  # shellcheck disable=SC2086 # the glob must expand
  set -- "$dir"/$glob
  [ -e "$1" ] || return 0
  if stat -c %Y / >/dev/null 2>&1; then stat -c '%Y %n' -- "$@"; else stat -f '%m %N' -- "$@"; fi 2>/dev/null \
    | sort -rn | cut -d' ' -f2-
}

# reverse [FILE] -> its lines, last first, read from the end. macOS has tail -r and no tac.
reverse() { if tail -r /dev/null >/dev/null 2>&1; then tail -r "$@"; else tac "$@"; fi; }

# handoff_for_session ROOT SESSION_ID -> prints the owning file's path, or nothing.
handoff_for_session() {
  local root=$1 sid8=${2:0:8} f best="" best_m=0 m
  [[ "$sid8" =~ ^[0-9a-fA-F]{8}$ ]] || return 0
  for f in "$root"/.claude/HANDOFF*.md "$root"/.superpowers/sdd/*/HANDOFF*.md; do
    [ -f "$f" ] || continue
    head -n 3 "$f" | grep -qiE "session[^0-9a-f]{0,3}${sid8}" || continue
    m=$(file_mtime "$f")
    if [ "$m" -gt "$best_m" ]; then best=$f best_m=$m; fi
  done
  [ -n "$best" ] && echo "$best"
  return 0
}

# handoff_age FILE -> seconds since last write (huge if missing)
handoff_age() {
  if [ -f "$1" ]; then echo $(($(date +%s) - $(file_mtime "$1"))); else echo 999999999; fi
}

# rel ROOT PATH -> PATH relative to ROOT, for messages
rel() { echo "${2#"$1"/}"; }
