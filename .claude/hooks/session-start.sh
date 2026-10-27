#!/bin/bash
# SessionStart hook (compact|clear|resume): put the session's state back in front of it. Prints
# THIS session's own handoff first (handoff-lib.sh), then a short pointer to the shared index.
# Claude Code saves hook output over 10,000 chars to a file and shows the model only a preview
# (restact#504), so the own block is capped to keep its header, path and "Next" region inside it.
set -u
INPUT=$(cat)
SRC=$(echo "$INPUT" | jq -r '.source // "unknown"')
SID=$(echo "$INPUT" | jq -r '.session_id // empty')
ROOT="${CLAUDE_PROJECT_DIR:-$PWD}"
. "$(dirname "$0")/handoff-lib.sh"
INDEX="$ROOT/.claude/HANDOFF.md"
OWN=$(handoff_for_session "$ROOT" "$SID")
OWN_MAX=${HANDOFF_OWN_MAX:-6500}    # bytes of the own handoff body shown
INDEX_LINES=${HANDOFF_INDEX_LINES:-8}

echo "Context was reset (source: $SRC). This session: ${SID:0:8}."
if [ -n "$OWN" ] && [ "$OWN" != "$INDEX" ]; then
  R=$(rel "$ROOT" "$OWN")
  echo "--- YOUR handoff: $R ($(handoff_age "$OWN")s old) — resume from this ---"
  SIZE=$(wc -c < "$OWN")
  if [ "$SIZE" -le "$OWN_MAX" ]; then
    cat "$OWN"
  else
    # Keep the head (title, session line), the "Next" section to its end, and trim the middle.
    NEXT_LN=$(grep -niE '^[#*[:space:]-]*next\b' "$OWN" | tail -1 | cut -d: -f1)
    HEAD_B=$((OWN_MAX / 3)); TAIL_B=$((OWN_MAX - HEAD_B))
    head -c "$HEAD_B" "$OWN"; echo
    echo "[... handoff trimmed: $SIZE bytes in all; read the whole file at $R ...]"
    if [ -n "$NEXT_LN" ]; then
      tail -n +"$NEXT_LN" "$OWN" | head -c "$TAIL_B"
    else
      tail -c "$TAIL_B" "$OWN"
    fi
    echo
  fi
  echo "--- end $R ---"
elif [ -z "$OWN" ]; then
  echo "No handoff names this session. If you own a program's handoff, make one of its first 3 lines say \"session ${SID:0:8}\" so the compaction gate and this re-read find it."
fi
if [ -f "$INDEX" ]; then
  echo "--- .claude/HANDOFF.md (shared index; first $INDEX_LINES lines, read the file for the rest) ---"
  head -n "$INDEX_LINES" "$INDEX" | cut -c1-200
  echo "--- end shared index ---"
fi
echo "Recent commits:"
git -C "$ROOT" log --oneline -5 2>/dev/null
exit 0
