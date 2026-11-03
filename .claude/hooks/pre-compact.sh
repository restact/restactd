#!/bin/bash
# PreCompact hook (matcher: auto). Two jobs, in THIS order:
#   1. Gate: refuse auto-compaction while THIS SESSION's handoff is missing or stale (>30 min), so
#      the session rewrites it first. The handoff is resolved per session (handoff-lib.sh); a
#      session no handoff names falls back to the shared .claude/HANDOFF.md.
#   2. Snapshot: once the gate passes, archive that handoff + the session transcript into
#      .claude/handoffs/ (gitignored) and prune that directory to a fixed cap.
# The gate must be able to open on its own. A PreCompact block reason is shown to the HUMAN only;
# the model never sees it (hooks docs; reproduced 2026-09-29). The model learns its handoff is
# stale from handoff-nudge.sh (PostToolUse, which does reach it), and the gate fails open after
# HANDOFF_MAX_BLOCK seconds of continuous blocking. Until 2026-09-29 it gated on the shared
# pointer index, which nobody rewrites, and blocked every auto-compaction for ~22 h while sessions
# grew to 657K tokens. Subagents keep no handoff and are never gated.
# Gate before snapshot: until 2026-09-15 the snapshot ran first, and every blocked retry copied a
# 20-40 MB transcript again (4,600 files / 50 GB).
set -u
INPUT=$(cat)
ROOT="${CLAUDE_PROJECT_DIR:-$PWD}"
. "$(dirname "$0")/handoff-lib.sh"
SNAP="$ROOT/.claude/handoffs"
KEEP_TRANSCRIPTS=${HANDOFF_KEEP_TRANSCRIPTS:-20}
KEEP_HANDOFFS=${HANDOFF_KEEP_HANDOFFS:-100}
MAX_BLOCK=${HANDOFF_MAX_BLOCK:-900}
SID=$(echo "$INPUT" | jq -r '.session_id // empty')
AGENT=$(echo "$INPUT" | jq -r '.agent_id // empty')
# Paths under $SNAP matching a glob, newest mtime first (find, not ls: no alias/locale surprises).
newest_first() { find "$SNAP" -maxdepth 1 -name "$1" -printf '%T@ %p\n' 2>/dev/null | sort -rn | cut -d' ' -f2-; }

HANDOFF=$(handoff_for_session "$ROOT" "$SID")
HANDOFF=${HANDOFF:-$ROOT/.claude/HANDOFF.md}

# 1. Gate (main thread only). The streak file's mtime is when this stale spell's first block
#    happened; it is cleared whenever compaction proceeds.
STREAK="$SNAP/.gate/${SID:-unknown}"
AGE=$(handoff_age "$HANDOFF")
if [ -z "$AGENT" ] && [ "$AGE" -gt "$HANDOFF_MAX_AGE" ]; then
  mkdir -p "$SNAP/.gate"
  [ -e "$STREAK" ] || touch "$STREAK"
  BLOCKED=$(( $(date +%s) - $(file_mtime "$STREAK") ))
  if [ "$BLOCKED" -le "$MAX_BLOCK" ]; then
    echo "Auto-compaction held: this session's handoff $(rel "$ROOT" "$HANDOFF") is ${AGE}s old (limit ${HANDOFF_MAX_AGE}s). The session is told via a PostToolUse reminder; compaction retries, and proceeds anyway after ${MAX_BLOCK}s." >&2
    exit 2
  fi
  echo "Auto-compaction proceeding with a stale handoff ($(rel "$ROOT" "$HANDOFF"), ${AGE}s old): held ${BLOCKED}s, past the ${MAX_BLOCK}s cap." >&2
fi
rm -f "$STREAK"

# 2. Snapshot handoff + transcript (lossless archive of what compaction will summarize) — only
#    now that compaction is actually going to happen, and never a byte-identical repeat.
mkdir -p "$SNAP"
TS=$(date +%Y%m%d-%H%M%S)
[ -f "$HANDOFF" ] && cp "$HANDOFF" "$SNAP/HANDOFF-$TS.md"
TRANSCRIPT=$(echo "$INPUT" | jq -r '.transcript_path // empty')
if [ -n "$TRANSCRIPT" ] && [ -f "$TRANSCRIPT" ]; then
  LAST=$(newest_first "transcript-*.jsonl" | head -1)
  if [ -z "$LAST" ] || ! cmp -s "$TRANSCRIPT" "$LAST"; then
    cp "$TRANSCRIPT" "$SNAP/transcript-$TS.jsonl"
  fi
fi

# 3. Retention: keep the newest N of each kind, delete the rest (mtime order).
newest_first "transcript-*.jsonl" | tail -n +$((KEEP_TRANSCRIPTS + 1)) | xargs -r rm -f --
newest_first "HANDOFF-*.md" | tail -n +$((KEEP_HANDOFFS + 1)) | xargs -r rm -f --
exit 0
