#!/bin/bash
# PostToolUse hook (all tools, main thread only): the ONE channel that tells the model its handoff
# needs rewriting before auto-compaction. A PreCompact block reason reaches only the human, so the
# gate in pre-compact.sh cannot ask for a rewrite itself. When the context passes
# HANDOFF_NUDGE_TOKENS and this session's handoff is stale (or none names the session), inject a
# reminder, at most once per HANDOFF_NUDGE_EVERY seconds. Runs after every tool call, so the common
# path is one short backwards scan of the transcript and an exit.
set -u
INPUT=$(cat)
[ -n "$(echo "$INPUT" | jq -r '.agent_id // empty')" ] && exit 0
ROOT="${CLAUDE_PROJECT_DIR:-$PWD}"
. "$(dirname "$0")/handoff-lib.sh"
WARN_AT=${HANDOFF_NUDGE_TOKENS:-200000}
EVERY=${HANDOFF_NUDGE_EVERY:-600}
SID=$(echo "$INPUT" | jq -r '.session_id // empty')
TRANSCRIPT=$(echo "$INPUT" | jq -r '.transcript_path // empty')
[ -n "$SID" ] && [ -f "$TRANSCRIPT" ] || exit 0

# Context size = the last main-thread assistant turn's input side (read from the end).
TOKENS=$(reverse "$TRANSCRIPT" 2>/dev/null | grep -m 20 '"type":"assistant"' \
  | jq -r 'select((.isSidechain // false) | not) | .message.usage // empty
           | (.input_tokens // 0) + (.cache_read_input_tokens // 0) + (.cache_creation_input_tokens // 0)' \
    2>/dev/null | head -1)
[ -n "$TOKENS" ] && [ "$TOKENS" -ge "$WARN_AT" ] || exit 0

OWN=$(handoff_for_session "$ROOT" "$SID")
if [ -n "$OWN" ]; then
  AGE=$(handoff_age "$OWN")
  [ "$AGE" -gt "$HANDOFF_MAX_AGE" ] || exit 0
  WHAT="Your handoff $(rel "$ROOT" "$OWN") is ${AGE}s old."
else
  WHAT="No handoff file names this session (session ${SID:0:8})."
fi

STAMP="$ROOT/.claude/handoffs/.nudge/$SID"
if [ -e "$STAMP" ] && [ $(( $(date +%s) - $(file_mtime "$STAMP") )) -lt "$EVERY" ]; then exit 0; fi
mkdir -p "$(dirname "$STAMP")" && touch "$STAMP"

MSG="Context is ~$((TOKENS / 1000))K tokens; auto-compaction is close and is held until this session's handoff is under $((HANDOFF_MAX_AGE / 60)) min old. ${WHAT} Rewrite it now (current task, decisions, active agents, next step), keeping \"session ${SID:0:8}\" in its first 3 lines — or, if this session keeps no program handoff, write the shared .claude/HANDOFF.md instead."
jq -n --arg m "$MSG" '{hookSpecificOutput: {hookEventName: "PostToolUse", additionalContext: $m}}'
exit 0
