#!/bin/bash
# SessionStart hook (compact|clear|resume): put the session's state back in front of it. Prints
# the shared pointer index, then THIS session's own handoff (handoff-lib.sh), so a session never
# resumes from another program's file or has to chase a pointer to find its own.
set -u
INPUT=$(cat)
SRC=$(echo "$INPUT" | jq -r '.source // "unknown"')
SID=$(echo "$INPUT" | jq -r '.session_id // empty')
ROOT="${CLAUDE_PROJECT_DIR:-$PWD}"
. "$(dirname "$0")/handoff-lib.sh"
INDEX="$ROOT/.claude/HANDOFF.md"
OWN=$(handoff_for_session "$ROOT" "$SID")

echo "Context was reset (source: $SRC). This session: ${SID:0:8}."
if [ -f "$INDEX" ]; then
  echo "--- .claude/HANDOFF.md (shared index) ---"
  cat "$INDEX"
  echo "--- end .claude/HANDOFF.md ---"
fi
if [ -n "$OWN" ] && [ "$OWN" != "$INDEX" ]; then
  echo "--- YOUR handoff: $(rel "$ROOT" "$OWN") ($(handoff_age "$OWN")s old) — resume from this ---"
  cat "$OWN"
  echo "--- end $(rel "$ROOT" "$OWN") ---"
elif [ -z "$OWN" ]; then
  echo "No handoff names this session. If you own a program's handoff, make one of its first 3 lines say \"session ${SID:0:8}\" so the compaction gate and this re-read find it."
fi
echo "Recent commits:"
git -C "$ROOT" log --oneline -5 2>/dev/null
exit 0
