#!/bin/bash
# SessionStart hook (compact|clear|resume): put the session's state back in front of it. Prints
# THIS session's own handoff first (handoff-lib.sh), then a short pointer to the shared index.
# Claude Code replaces hook output over 10,000 chars with a file path and a preview of only the
# first 2,000 chars (restact#504), so the WHOLE output is kept under 10,000: the own handoff is
# capped (head + its "Next" section, middle trimmed at line boundaries), the index is a few
# lines, and every line is length-bounded. The caps are constants on purpose; do not make them
# overridable, since a larger value pushes the output past the limit.
set -u
# A UTF-8 locale, so that cut -c counts characters and never splits one. Older macOS has no C.UTF-8.
for l in C.UTF-8 en_US.UTF-8; do
  if [ "$(printf '\342\200\224' | LC_ALL=$l wc -m 2>/dev/null | tr -d ' ')" = 1 ]; then export LC_ALL=$l; break; fi
done
INPUT=$(cat)
SRC=$(echo "$INPUT" | jq -r '.source // "unknown"')
SID=$(echo "$INPUT" | jq -r '.session_id // empty')
ROOT="${CLAUDE_PROJECT_DIR:-$PWD}"
. "$(dirname "$0")/handoff-lib.sh"
INDEX="$ROOT/.claude/HANDOFF.md"
OWN=$(handoff_for_session "$ROOT" "$SID")
LINE_MAX=800   # characters kept per own-handoff line, a multiple of 100; a longer line is cut and marked
WHOLE_MAX=5800 # an own handoff up to this many characters is printed whole
HEAD_MAX=1800  # characters of the head kept when trimming
TAIL_MAX=4800  # characters of the Next section (or file tail) kept when trimming
INDEX_LINES=8

# valid: stdin without its invalid UTF-8 sequences, at which macOS sed and cut stop.
valid() { if command -v iconv >/dev/null; then iconv -c -f UTF-8 -t UTF-8 2>/dev/null; else cat; fi; }

# count -l|-m: wc of stdin without the padding BSD wc adds.
count() { wc "$1" | tr -d ' '; }

# budget MAX: copy whole lines from stdin while the running count stays within MAX; status 1 when it left some out.
# macOS awk counts bytes, not characters, so only budget itself knows whether it stopped early.
budget() { awk -v max="$1" '{ n += length($0) + 1; if (n > max) exit 1; print }'; }

# print_own FILE REL: the capped own-handoff body.
print_own() {
  local f=$1 r=$2 tmp total hend anchor start
  tmp=$(mktemp "${TMPDIR:-/tmp}/session-start.XXXXXX") || return
  # BSD, macOS and musl regex libraries cap a repeat count at 255, so LINE_MAX is matched in 100s.
  # A failing sed must not lose the handoff: cut bounds the lines without the mark.
  valid <"$f" | sed -E "s/^((.{100}){$((LINE_MAX / 100))}).+\$/\\1 […line cut]/" >"$tmp" \
    || valid <"$f" | cut -c1-"$LINE_MAX" >"$tmp"
  total=$(count -l <"$tmp")
  if [ "$(count -m <"$tmp")" -le "$WHOLE_MAX" ]; then
    cat "$tmp"
    rm -f "$tmp"
    return
  fi
  hend=$(budget "$HEAD_MAX" <"$tmp" | count -l)
  [ "$hend" -ge 1 ] || hend=1
  head -n "$hend" "$tmp"
  # The real Next section: the FIRST heading or bold label; else the last bare "Next" line.
  anchor=$(grep -niE '^(#+[[:space:]]*|\*\*)next([^[:alnum:]_]|$)' "$tmp" | head -1 | cut -d: -f1)
  [ -n "$anchor" ] || anchor=$(grep -niE '^[#*[:space:]-]*next([^[:alnum:]_]|$)' "$tmp" | tail -1 | cut -d: -f1)
  if [ -n "$anchor" ]; then
    start=$anchor
    [ "$start" -gt "$hend" ] || start=$((hend + 1))
    [ "$start" -le $((hend + 1)) ] || echo "[... handoff trimmed: lines $((hend + 1))-$((start - 1)) of $total omitted; the whole file is $r ...]"
    tail -n +"$start" "$tmp" | budget "$TAIL_MAX" || echo "[... handoff trimmed: the rest is in $r ...]"
  else
    echo "[... handoff trimmed: no Next section found; last lines shown, the whole file is $r ...]"
    reverse "$tmp" | budget "$TAIL_MAX" | reverse
  fi
  rm -f "$tmp"
}

echo "Context was reset (source: $SRC). This session: ${SID:0:8}."
if [ -n "$OWN" ]; then
  R=$(rel "$ROOT" "$OWN")
  echo "--- YOUR handoff: $R ($(handoff_age "$OWN")s old) — resume from this ---"
  print_own "$OWN" "$R"
  echo "--- end $R ---"
else
  echo "No handoff names this session. If you own a program's handoff, make one of its first 3 lines say \"session ${SID:0:8}\" so the compaction gate and this re-read find it."
fi
if [ -f "$INDEX" ] && [ "$OWN" != "$INDEX" ]; then
  echo "--- .claude/HANDOFF.md (shared index; first $INDEX_LINES lines, read the file for the rest) ---"
  head -n "$INDEX_LINES" "$INDEX" | valid | cut -c1-160
  echo "--- end shared index ---"
fi
echo "Recent commits:"
git -C "$ROOT" log --oneline -5 2>/dev/null | valid | cut -c1-160
exit 0
