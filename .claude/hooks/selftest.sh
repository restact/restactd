#!/bin/bash
# Selftest for the session-continuity hooks (pre-compact.sh, session-start.sh, handoff-nudge.sh).
# Run: bash .claude/hooks/selftest.sh   — builds a throwaway project dir per case, pipes the hook
# the JSON Claude Code would send, and asserts on exit code / stdout / stderr.
#
# The 2026-09-29 incident this pins: the gate keyed on the SHARED .claude/HANDOFF.md, which had
# become a pointer index nobody rewrites, so every auto-compaction exited 2 for ~22 h. A PreCompact
# block reason reaches the human only — never the model — so the block could never self-clear.
set -u
HOOKS=$(cd "$(dirname "$0")" && pwd)
PASS=0 FAIL=0
SID=abcdef12-3456-7890-abcd-ef1234567890
OTHER=99998888-0000-0000-0000-000000000000

ok()   { PASS=$((PASS + 1)); echo "ok   - $1"; }
bad()  { FAIL=$((FAIL + 1)); echo "FAIL - $1"; }
check() { if [ "$2" = "$3" ]; then ok "$1"; else bad "$1 (want $3, got $2)"; fi; }
has()  { if printf '%s' "$2" | grep -qF -- "$3"; then ok "$1"; else bad "$1 (missing: $3)"; fi; }
hasnt() { if printf '%s' "$2" | grep -qF -- "$3"; then bad "$1 (unexpected: $3)"; else ok "$1"; fi; }

# fresh project: shared pointer index (stale), and a program handoff owned by $SID.
mkproj() {
  D=$(mktemp -d); mkdir -p "$D/.claude" "$D/.superpowers/sdd/prog"
  printf '# HANDOFF pointer index\nsee per-program files\n' > "$D/.claude/HANDOFF.md"
  touch -d '3 hours ago' "$D/.claude/HANDOFF.md"
  printf '# HANDOFF prog\nSession %s. Rewritten just now.\nbody-marker-own\n' "${SID:0:8}" \
    > "$D/.superpowers/sdd/prog/HANDOFF.md"
  printf '# HANDOFF other\nsession %s\n\nmentions session %s only below line 3\nbody-marker-other\n' \
    "${OTHER:0:8}" "${SID:0:8}" > "$D/.claude/HANDOFF-other.md"
  echo "$D"
}
# transcript whose last main-thread assistant turn used $1 context tokens
mktranscript() {
  local f="$1/t.jsonl"
  printf '{"type":"assistant","isSidechain":false,"message":{"usage":{"input_tokens":10,"cache_read_input_tokens":%d,"cache_creation_input_tokens":0}}}\n' 1000 > "$f"
  printf '{"type":"user","message":{"content":"x"}}\n' >> "$f"
  printf '{"type":"assistant","isSidechain":false,"message":{"usage":{"input_tokens":10,"cache_read_input_tokens":%d,"cache_creation_input_tokens":5}}}\n' "$2" >> "$f"
  echo "$f"
}
run() { # hook project json -> sets RC OUT ERR
  local out err; out=$(mktemp); err=$(mktemp)
  printf '%s' "$3" | CLAUDE_PROJECT_DIR="$2" "$HOOKS/$1" >"$out" 2>"$err"; RC=$?
  OUT=$(cat "$out"); ERR=$(cat "$err"); rm -f "$out" "$err"
}
pc() { printf '{"session_id":"%s","hook_event_name":"PreCompact","trigger":"auto","transcript_path":"%s"%s}' "$1" "$2" "${3:-}"; }

echo "# pre-compact.sh"
P=$(mkproj); T=$(mktranscript "$P" 1000)
run pre-compact.sh "$P" "$(pc $SID "$T")"
check "own handoff fresh, shared index stale -> compaction proceeds" "$RC" 0
check "snapshot copies the session's OWN handoff" \
  "$(cat "$P"/.claude/handoffs/HANDOFF-*.md 2>/dev/null | grep -c body-marker-own)" 1

P=$(mkproj); T=$(mktranscript "$P" 1000); touch -d '2 hours ago' "$P/.superpowers/sdd/prog/HANDOFF.md"
run pre-compact.sh "$P" "$(pc $SID "$T")"
check "own handoff stale -> blocked" "$RC" 2
has "block reason names the session's own file" "$ERR" ".superpowers/sdd/prog/HANDOFF.md"
run pre-compact.sh "$P" "$(pc $SID "$T")"
check "still blocked on a retry inside the block cap" "$RC" 2
touch -d '20 minutes ago' "$P/.claude/handoffs/.gate/$SID"
run pre-compact.sh "$P" "$(pc $SID "$T")"
check "blocked longer than the cap -> fails open" "$RC" 0
check "fail-open clears the block streak" "$([ -e "$P/.claude/handoffs/.gate/$SID" ] && echo y || echo n)" n

P=$(mkproj); T=$(mktranscript "$P" 1000); touch -d '2 hours ago' "$P/.superpowers/sdd/prog/HANDOFF.md"
run pre-compact.sh "$P" "$(pc $SID "$T" ',"agent_id":"a1","agent_type":"Explore"')"
check "subagent compaction is never gated" "$RC" 0

P=$(mkproj); T=$(mktranscript "$P" 1000); NOBODY=11112222-0000-0000-0000-000000000000
run pre-compact.sh "$P" "$(pc $NOBODY "$T")"
check "no handoff names the session, shared file stale -> blocked" "$RC" 2
touch "$P/.claude/HANDOFF.md"
run pre-compact.sh "$P" "$(pc $NOBODY "$T")"
check "no handoff names the session, shared file fresh -> proceeds (legacy)" "$RC" 0

echo "# session-start.sh"
P=$(mkproj)
run session-start.sh "$P" "{\"session_id\":\"$SID\",\"hook_event_name\":\"SessionStart\",\"source\":\"compact\"}"
check "session-start exits 0" "$RC" 0
has "prints the session's own handoff" "$OUT" "body-marker-own"
has "names its path" "$OUT" ".superpowers/sdd/prog/HANDOFF.md"
hasnt "does not print a handoff that only mentions the session below line 3" "$OUT" "body-marker-other"
run session-start.sh "$P" "{\"session_id\":\"$NOBODY\",\"hook_event_name\":\"SessionStart\",\"source\":\"clear\"}"
has "unowned session is told how to claim a handoff" "$OUT" "session ${NOBODY:0:8}"

echo "# handoff-nudge.sh"
unset HANDOFF_NUDGE_TOKENS   # pin the built-in 200000 default: 190K stays silent, 210K nudges
pt() { printf '{"session_id":"%s","hook_event_name":"PostToolUse","tool_name":"Bash","transcript_path":"%s"%s}' "$1" "$2" "${3:-}"; }
P=$(mkproj); T=$(mktranscript "$P" 210000); touch -d '2 hours ago' "$P/.superpowers/sdd/prog/HANDOFF.md"
run handoff-nudge.sh "$P" "$(pt $SID "$T")"
check "nudge exits 0" "$RC" 0
check "big context + stale handoff -> additionalContext" \
  "$(printf '%s' "$OUT" | jq -r '.hookSpecificOutput.hookEventName' 2>/dev/null)" PostToolUse
has "nudge names the file to rewrite" "$OUT" ".superpowers/sdd/prog/HANDOFF.md"
run handoff-nudge.sh "$P" "$(pt $SID "$T")"
check "nudge is rate-limited" "$OUT" ""
P=$(mkproj); T=$(mktranscript "$P" 190000); touch -d '2 hours ago' "$P/.superpowers/sdd/prog/HANDOFF.md"
run handoff-nudge.sh "$P" "$(pt $SID "$T")"
check "just under the 200K default -> silent" "$OUT" ""
P=$(mkproj); T=$(mktranscript "$P" 210000)
run handoff-nudge.sh "$P" "$(pt $SID "$T")"
check "fresh handoff -> silent" "$OUT" ""
P=$(mkproj); T=$(mktranscript "$P" 210000); touch -d '2 hours ago' "$P/.superpowers/sdd/prog/HANDOFF.md"
run handoff-nudge.sh "$P" "$(pt $SID "$T" ',"agent_id":"a1"')"
check "subagent -> silent" "$OUT" ""
P=$(mkproj); T=$(mktranscript "$P" 210000)
run handoff-nudge.sh "$P" "$(pt $NOBODY "$T")"
has "unowned session with big context is told to write one" "$OUT" "session ${NOBODY:0:8}"

echo "# $PASS passed, $FAIL failed"
[ "$FAIL" -eq 0 ]
