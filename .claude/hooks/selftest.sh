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
# Every case dir lives under one root, removed on exit: mkproj runs in a $(...) subshell, so a
# trap set there would fire too early.
TMPROOT=$(mktemp -d "${TMPDIR:-/tmp}/hooks-selftest.XXXXXX") || exit 2
trap 'rm -rf "$TMPROOT"' EXIT

ok() {
  PASS=$((PASS + 1))
  echo "ok   - $1"
}
bad() {
  FAIL=$((FAIL + 1))
  echo "FAIL - $1"
}
check() { if [ "$2" = "$3" ]; then ok "$1"; else bad "$1 (want $3, got $2)"; fi; }
has() { if printf '%s' "$2" | grep -qF -- "$3"; then ok "$1"; else bad "$1 (missing: $3)"; fi; }
hasnt() { if printf '%s' "$2" | grep -qF -- "$3"; then bad "$1 (unexpected: $3)"; else ok "$1"; fi; }

# touch_ago SECONDS FILE: BSD touch and date have no "2 hours ago".
touch_ago() {
  local t=$(($(date +%s) - $1))
  TZ=UTC0 touch -t "$(TZ=UTC0 date -d "@$t" +%Y%m%d%H%M.%S 2>/dev/null || TZ=UTC0 date -r "$t" +%Y%m%d%H%M.%S)" "$2"
}

# fresh project: shared pointer index (stale), and a program handoff owned by $SID.
mkproj() {
  D=$(mktemp -d "$TMPROOT/proj.XXXXXX")
  mkdir -p "$D/.claude" "$D/.superpowers/sdd/prog"
  printf '# HANDOFF pointer index\nsee per-program files\n' >"$D/.claude/HANDOFF.md"
  touch_ago 10800 "$D/.claude/HANDOFF.md"
  printf '# HANDOFF prog\nSession %s. Rewritten just now.\nbody-marker-own\n' "${SID:0:8}" \
    >"$D/.superpowers/sdd/prog/HANDOFF.md"
  printf '# HANDOFF other\nsession %s\n\nmentions session %s only below line 3\nbody-marker-other\n' \
    "${OTHER:0:8}" "${SID:0:8}" >"$D/.claude/HANDOFF-other.md"
  echo "$D"
}
# transcript whose last main-thread assistant turn used $1 context tokens
mktranscript() {
  local f="$1/t.jsonl"
  printf '{"type":"assistant","isSidechain":false,"message":{"usage":{"input_tokens":10,"cache_read_input_tokens":%d,"cache_creation_input_tokens":0}}}\n' 1000 >"$f"
  printf '{"type":"user","message":{"content":"x"}}\n' >>"$f"
  printf '{"type":"assistant","isSidechain":false,"message":{"usage":{"input_tokens":10,"cache_read_input_tokens":%d,"cache_creation_input_tokens":5}}}\n' "$2" >>"$f"
  echo "$f"
}
run() { # hook project json -> sets RC OUT ERR
  local out err
  out=$(mktemp "$TMPROOT/out.XXXXXX")
  err=$(mktemp "$TMPROOT/err.XXXXXX")
  printf '%s' "$3" | CLAUDE_PROJECT_DIR="$2" "$HOOKS/$1" >"$out" 2>"$err"
  RC=$?
  OUT=$(cat "$out")
  ERR=$(cat "$err")
  rm -f "$out" "$err"
}
pc() { printf '{"session_id":"%s","hook_event_name":"PreCompact","trigger":"auto","transcript_path":"%s"%s}' "$1" "$2" "${3:-}"; }

echo "# pre-compact.sh"
P=$(mkproj)
T=$(mktranscript "$P" 1000)
run pre-compact.sh "$P" "$(pc $SID "$T")"
check "own handoff fresh, shared index stale -> compaction proceeds" "$RC" 0
check "snapshot copies the session's OWN handoff" \
  "$(cat "$P"/.claude/handoffs/HANDOFF-*.md 2>/dev/null | grep -c body-marker-own)" 1

P=$(mkproj)
T=$(mktranscript "$P" 1000)
touch_ago 7200 "$P/.superpowers/sdd/prog/HANDOFF.md"
run pre-compact.sh "$P" "$(pc $SID "$T")"
check "own handoff stale -> blocked" "$RC" 2
has "block reason names the session's own file" "$ERR" ".superpowers/sdd/prog/HANDOFF.md"
run pre-compact.sh "$P" "$(pc $SID "$T")"
check "still blocked on a retry inside the block cap" "$RC" 2
touch_ago 1200 "$P/.claude/handoffs/.gate/$SID"
run pre-compact.sh "$P" "$(pc $SID "$T")"
check "blocked longer than the cap -> fails open" "$RC" 0
check "fail-open clears the block streak" "$([ -e "$P/.claude/handoffs/.gate/$SID" ] && echo y || echo n)" n

P=$(mkproj)
T=$(mktranscript "$P" 1000)
touch_ago 7200 "$P/.superpowers/sdd/prog/HANDOFF.md"
run pre-compact.sh "$P" "$(pc $SID "$T" ',"agent_id":"a1","agent_type":"Explore"')"
check "subagent compaction is never gated" "$RC" 0

P=$(mkproj)
T=$(mktranscript "$P" 1000)
NOBODY=11112222-0000-0000-0000-000000000000
run pre-compact.sh "$P" "$(pc $NOBODY "$T")"
check "no handoff names the session, shared file stale -> blocked" "$RC" 2
touch "$P/.claude/HANDOFF.md"
run pre-compact.sh "$P" "$(pc $NOBODY "$T")"
check "no handoff names the session, shared file fresh -> proceeds (legacy)" "$RC" 0

# Snapshots: an identical transcript is not copied again, and only the newest ones are kept.
P=$(mkproj)
T=$(mktranscript "$P" 1000)
mkdir -p "$P/.claude/handoffs"
cp "$T" "$P/.claude/handoffs/transcript-0.jsonl"
run pre-compact.sh "$P" "$(pc $SID "$T")"
check "a transcript equal to the newest snapshot is not copied" "$(cd "$P/.claude/handoffs" && echo transcript-*)" transcript-0.jsonl
P=$(mkproj)
T=$(mktranscript "$P" 1000)
mkdir -p "$P/.claude/handoffs"
for i in 1 2 3 4; do
  echo "$i" >"$P/.claude/handoffs/transcript-old$i.jsonl"
  touch_ago $((i * 3600)) "$P/.claude/handoffs/transcript-old$i.jsonl"
done
HANDOFF_KEEP_TRANSCRIPTS=2 run pre-compact.sh "$P" "$(pc $SID "$T")"
check "retention keeps the newest snapshots" \
  "$(cd "$P/.claude/handoffs" && echo transcript-old*) $(cd "$P/.claude/handoffs" && set -- transcript-* && echo $#)" "transcript-old1.jsonl 2"
for i in 1 2 3; do
  echo "$i" >"$P/.claude/handoffs/HANDOFF-old$i.md"
  touch_ago $((i * 86400)) "$P/.claude/handoffs/HANDOFF-old$i.md"
done
HANDOFF_KEEP_HANDOFFS=2 run pre-compact.sh "$P" "$(pc $SID "$T")"
check "retention keeps the newest handoff copies" \
  "$(cd "$P/.claude/handoffs" && set -- HANDOFF-* && echo $#) $(find "$P/.claude/handoffs" -name 'HANDOFF-old[23]*' | wc -l | tr -d ' ')" "2 0"

echo "# session-start.sh"
P=$(mkproj)
run session-start.sh "$P" "{\"session_id\":\"$SID\",\"hook_event_name\":\"SessionStart\",\"source\":\"compact\"}"
check "session-start exits 0" "$RC" 0
has "prints the session's own handoff" "$OUT" "body-marker-own"
has "names its path" "$OUT" ".superpowers/sdd/prog/HANDOFF.md"
hasnt "does not print a handoff that only mentions the session below line 3" "$OUT" "body-marker-other"
# restact#504: Claude Code saves hook output over 10,000 chars to a file and shows the model only a
# preview. The session's OWN handoff must come first, and its "Next" line must land inside that
# preview even when the handoff is 15 KB and the shared index is large too.
P=$(mkproj)
{
  printf '# HANDOFF prog\nSession %s. Rewritten just now.\n' "${SID:0:8}"
  for i in $(seq 1 300); do printf 'history line %d: lorem ipsum dolor sit amet consectetur adipiscing\n' "$i"; done
  printf 'Next: NEXT-MARKER-resume-here\n'
} >"$P/.superpowers/sdd/prog/HANDOFF.md"
{
  printf '# HANDOFF pointer index\n'
  for i in $(seq 1 200); do printf 'index row %d: pointer to program file number %d under .claude\n' "$i" "$i"; done
} >"$P/.claude/HANDOFF.md"
touch_ago 10800 "$P/.claude/HANDOFF.md"
run session-start.sh "$P" "{\"session_id\":\"$SID\",\"hook_event_name\":\"SessionStart\",\"source\":\"resume\"}"
check "large resume: exits 0" "$RC" 0
own_at=$(printf '%s' "$OUT" | grep -bo 'YOUR handoff' | head -1 | cut -d: -f1)
idx_at=$(printf '%s' "$OUT" | grep -bo 'shared index' | head -1 | cut -d: -f1)
check "large resume: the session's own handoff block is printed before the shared index" \
  "$([ -n "$own_at" ] && { [ -z "$idx_at" ] || [ "$own_at" -lt "$idx_at" ]; } && echo before || echo "after (own=${own_at:-none} idx=${idx_at:-none})")" before
has "large resume: the Next line is inside the 10,000-char preview" "$(printf '%s' "$OUT" | head -c 10000)" "NEXT-MARKER-resume-here"
has "large resume: the own handoff's path is inside the preview" "$(printf '%s' "$OUT" | head -c 10000)" ".superpowers/sdd/prog/HANDOFF.md"
has "large resume: the shared index is still pointed at" "$OUT" ".claude/HANDOFF.md"
hasnt "large resume: the trim message has no padded number" "$OUT" "of  "
hasnt "large resume: the index body is trimmed, not dumped whole" "$OUT" "index row 200:"
# restact#504 (review round 1): the WHOLE output must stay at or under 10,000 chars, since Claude
# Code replaces anything longer with a path plus a 2,000-char preview. Worst case: a big own
# handoff with very long lines, 8 index lines over 200 chars, long commit subjects.
SS="{\"session_id\":\"$SID\",\"hook_event_name\":\"SessionStart\",\"source\":\"resume\"}"
long() { head -c "$1" /dev/zero | tr '\0' 'x'; }
P=$(mkproj)
git -C "$P" init -q
for i in 1 2 3 4 5 6; do git -C "$P" -c user.email=t@t -c user.name=t commit -q --allow-empty -m "commit $i $(long 300)"; done
{
  printf '# HANDOFF prog\nSession %s. Rewritten just now.\n' "${SID:0:8}"
  for i in $(seq 1 400); do printf 'history %d: %s\n' "$i" "$(long 500)"; done
  printf '## Next\nNEXT-WORST-CASE-BODY\n'
} >"$P/.superpowers/sdd/prog/HANDOFF.md"
{
  printf '# HANDOFF pointer index\n'
  for i in $(seq 1 30); do printf 'row %d %s\n' "$i" "$(long 300)"; done
} >"$P/.claude/HANDOFF.md"
touch_ago 10800 "$P/.claude/HANDOFF.md"
run session-start.sh "$P" "$SS"
check "worst case: the whole output is at most 10,000 chars (got ${#OUT})" "$([ ${#OUT} -le 10000 ] && echo yes || echo no)" yes
has "worst case: the Next body survives" "$OUT" "NEXT-WORST-CASE-BODY"
has "worst case: the index is still pointed at" "$OUT" "shared index"

# I1: a real "## Next" early, a decoy "Next ..." log line later: the real section is printed.
P=$(mkproj)
{
  printf '# HANDOFF prog\nSession %s. Rewritten just now.\n' "${SID:0:8}"
  for i in $(seq 1 40); do printf 'early history %d: lorem ipsum dolor sit amet consectetur\n' "$i"; done
  printf '## Next\nREAL-NEXT-BODY do this first\n'
  for i in $(seq 1 80); do printf 'log line %d: lorem ipsum dolor sit amet consectetur adipiscing elit\n' "$i"; done
  printf '  Next 58f616be, In progress 47fc9ee4, Done 98236657\n'
} >"$P/.superpowers/sdd/prog/HANDOFF.md"
run session-start.sh "$P" "$SS"
has "decoy: the real ## Next body is printed" "$OUT" "REAL-NEXT-BODY"

# M3: Next label inside the printed head is not printed twice.
P=$(mkproj)
{
  printf '# HANDOFF prog\nSession %s.\n**Next:** ONCE-ONLY-NEXT-LABEL\n' "${SID:0:8}"
  for i in $(seq 1 200); do printf 'history %d: lorem ipsum dolor sit amet consectetur adipiscing\n' "$i"; done
} >"$P/.superpowers/sdd/prog/HANDOFF.md"
run session-start.sh "$P" "$SS"
check "next label in the head is printed once" "$(printf '%s' "$OUT" | grep -c ONCE-ONLY-NEXT-LABEL)" 1

# M1: the legacy single file (the shared index names the session) is capped as YOUR handoff.
P=$(mkproj)
rm -rf "$P/.superpowers/sdd/prog" "$P/.claude/HANDOFF-other.md"
{
  printf '# HANDOFF legacy\nSession %s.\n' "${SID:0:8}"
  for i in $(seq 1 300); do printf 'history %d: lorem ipsum dolor sit amet consectetur adipiscing\n' "$i"; done
  printf 'Next: LEGACY-NEXT\n'
} >"$P/.claude/HANDOFF.md"
run session-start.sh "$P" "$SS"
has "own == index: labelled YOUR handoff" "$OUT" "YOUR handoff: .claude/HANDOFF.md"
has "own == index: Next is kept" "$OUT" "LEGACY-NEXT"
hasnt "own == index: capped, no second index block" "$OUT" "shared index"
check "own == index: output at most 10,000 chars" "$([ ${#OUT} -le 10000 ] && echo yes || echo no)" yes

# M2: multi-byte text is never split mid-sequence. "x" + 3-byte dashes, so a byte cut at the
# line limit lands inside a sequence (a 4-byte repeat unit would hide a byte-based cut).
P=$(mkproj)
DASHES=$(printf -- '—%.0s' $(seq 1 500))
{
  printf '# HANDOFF prog\nSession %s.\n' "${SID:0:8}"
  for i in $(seq 1 30); do printf 'x%s\n' "$DASHES"; done
} >"$P/.superpowers/sdd/prog/HANDOFF.md"
run session-start.sh "$P" "$SS"
printf '%s' "$OUT" | iconv -f UTF-8 -t UTF-8 >/dev/null 2>&1 && ok "multi-byte handoff: output is valid UTF-8" || bad "multi-byte handoff: output is not valid UTF-8"

# M4: no Next section -> the tail is kept; no index file; fine.
P=$(mkproj)
rm -f "$P/.claude/HANDOFF.md"
{
  printf '# HANDOFF prog\nSession %s.\n' "${SID:0:8}"
  for i in $(seq 1 300); do printf 'history %d: lorem ipsum dolor sit amet consectetur adipiscing\n' "$i"; done
  printf 'LAST-LINE-NO-NEXT\n'
} >"$P/.superpowers/sdd/prog/HANDOFF.md"
run session-start.sh "$P" "$SS"
check "no index file: exits 0" "$RC" 0
has "no Next section: the tail fallback keeps the last line" "$OUT" "LAST-LINE-NO-NEXT"
hasnt "no index file: no index block" "$OUT" "shared index"
run session-start.sh "$P" "{\"session_id\":\"$NOBODY\",\"hook_event_name\":\"SessionStart\",\"source\":\"clear\"}"
has "unowned session is told how to claim a handoff" "$OUT" "session ${NOBODY:0:8}"

echo "# handoff-nudge.sh"
unset HANDOFF_NUDGE_TOKENS # pin the built-in 200000 default: 190K stays silent, 210K nudges
pt() { printf '{"session_id":"%s","hook_event_name":"PostToolUse","tool_name":"Bash","transcript_path":"%s"%s}' "$1" "$2" "${3:-}"; }
P=$(mkproj)
T=$(mktranscript "$P" 210000)
touch_ago 7200 "$P/.superpowers/sdd/prog/HANDOFF.md"
run handoff-nudge.sh "$P" "$(pt $SID "$T")"
check "nudge exits 0" "$RC" 0
check "big context + stale handoff -> additionalContext" \
  "$(printf '%s' "$OUT" | jq -r '.hookSpecificOutput.hookEventName' 2>/dev/null)" PostToolUse
has "nudge names the file to rewrite" "$OUT" ".superpowers/sdd/prog/HANDOFF.md"
run handoff-nudge.sh "$P" "$(pt $SID "$T")"
check "nudge is rate-limited" "$OUT" ""
P=$(mkproj)
T=$(mktranscript "$P" 190000)
touch_ago 7200 "$P/.superpowers/sdd/prog/HANDOFF.md"
run handoff-nudge.sh "$P" "$(pt $SID "$T")"
check "just under the 200K default -> silent" "$OUT" ""
P=$(mkproj)
T=$(mktranscript "$P" 210000)
run handoff-nudge.sh "$P" "$(pt $SID "$T")"
check "fresh handoff -> silent" "$OUT" ""
P=$(mkproj)
T=$(mktranscript "$P" 210000)
touch_ago 7200 "$P/.superpowers/sdd/prog/HANDOFF.md"
run handoff-nudge.sh "$P" "$(pt $SID "$T" ',"agent_id":"a1"')"
check "subagent -> silent" "$OUT" ""
P=$(mkproj)
T=$(mktranscript "$P" 210000)
run handoff-nudge.sh "$P" "$(pt $NOBODY "$T")"
has "unowned session with big context is told to write one" "$OUT" "session ${NOBODY:0:8}"

# restact#504 (review round 2): the tail budget and the whole-print path under worst-case surroundings.
worst_proj() { # -> P: 300-char index rows, 300-char commit subjects
  P=$(mkproj)
  git -C "$P" init -q
  for i in 1 2 3 4 5 6; do git -C "$P" -c user.email=t@t -c user.name=t commit -q --allow-empty -m "commit $i $(long 300)"; done
  {
    printf '# HANDOFF pointer index\n'
    for i in $(seq 1 30); do printf 'row %d %s\n' "$i" "$(long 300)"; done
  } >"$P/.claude/HANDOFF.md"
  touch_ago 10800 "$P/.claude/HANDOFF.md"
}
worst_proj # (a) just under the whole-print cap, 300-char lines
{
  printf '# HANDOFF prog\nSession %s.\n' "${SID:0:8}"
  for i in $(seq 1 18); do printf '%s\n' "$(long 299)"; done
  printf 'Next: WHOLE-PATH-NEXT\n'
} >"$P/.superpowers/sdd/prog/HANDOFF.md"
run session-start.sh "$P" "$SS"
check "just under WHOLE_MAX: output at most 10,000 chars (got ${#OUT})" "$([ ${#OUT} -le 10000 ] && echo yes || echo no)" yes
has "just under WHOLE_MAX: printed whole" "$OUT" "WHOLE-PATH-NEXT"
worst_proj # (c) just over the whole-print cap: must be trimmed, not printed whole
{
  printf '# HANDOFF prog\nSession %s.\n' "${SID:0:8}"
  for i in $(seq 1 34); do printf '%s\n' "$(long 299)"; done
  printf '## Next\nOVER-CAP-NEXT\n'
} >"$P/.superpowers/sdd/prog/HANDOFF.md"
run session-start.sh "$P" "$SS"
check "over WHOLE_MAX: output at most 10,000 chars (got ${#OUT})" "$([ ${#OUT} -le 10000 ] && echo yes || echo no)" yes
has "over WHOLE_MAX: the Next body is kept" "$OUT" "OVER-CAP-NEXT"
worst_proj # (b) Next starts past the head and is longer than the tail budget
{
  printf '# HANDOFF prog\nSession %s.\n' "${SID:0:8}"
  for i in $(seq 1 40); do printf '%s\n' "$(long 299)"; done
  printf '## Next\nTAIL-PATH-NEXT\n'
  for i in $(seq 1 60); do printf '%s\n' "$(long 299)"; done
} >"$P/.superpowers/sdd/prog/HANDOFF.md"
run session-start.sh "$P" "$SS"
check "long Next past the head: output at most 10,000 chars (got ${#OUT})" "$([ ${#OUT} -le 10000 ] && echo yes || echo no)" yes
has "long Next past the head: the Next heading's body starts" "$OUT" "TAIL-PATH-NEXT"

# R1: a cut line is marked; a 700-char Next line is not cut, a 1000-char one is marked.
P=$(mkproj)
{
  printf '# HANDOFF prog\nSession %s.\n**Next:** %s END700\n' "${SID:0:8}" "$(long 700)"
  for i in $(seq 1 200); do printf 'history %d: lorem ipsum dolor sit amet consectetur adipiscing\n' "$i"; done
} >"$P/.superpowers/sdd/prog/HANDOFF.md"
run session-start.sh "$P" "$SS"
has "700-char Next line is printed to its end" "$OUT" "END700"
check "700-char Next: output at most 10,000 chars" "$([ ${#OUT} -le 10000 ] && echo yes || echo no)" yes
P=$(mkproj)
{
  printf '# HANDOFF prog\nSession %s.\n**Next:** %s END1000\n' "${SID:0:8}" "$(long 1000)"
  for i in $(seq 1 200); do printf 'history %d: lorem ipsum dolor sit amet consectetur adipiscing\n' "$i"; done
} >"$P/.superpowers/sdd/prog/HANDOFF.md"
run session-start.sh "$P" "$SS"
has "1000-char Next line is marked as cut" "$OUT" "[…line cut]"
hasnt "1000-char Next line: its end is gone, not silently kept" "$OUT" "END1000"
check "1000-char Next: output at most 10,000 chars" "$([ ${#OUT} -le 10000 ] && echo yes || echo no)" yes

# A handoff with an invalid UTF-8 byte is still printed, without the byte.
P=$(mkproj)
printf '# HANDOFF prog\nSession %s.\nbad \377 byte\nNext: AFTER-BAD-BYTE\n' "${SID:0:8}" >"$P/.superpowers/sdd/prog/HANDOFF.md"
run session-start.sh "$P" "$SS"
has "invalid byte: the handoff is printed" "$OUT" "AFTER-BAD-BYTE"
printf '%s' "$OUT" | iconv -f UTF-8 -t UTF-8 >/dev/null 2>&1 && ok "invalid byte: output is valid UTF-8" || bad "invalid byte: output is not valid UTF-8"

# The same in the shared index and in a commit subject.
P=$(mkproj)
printf '# HANDOFF pointer index\nbad \377 byte INDEX-AFTER-BAD\n' >"$P/.claude/HANDOFF.md"
git -C "$P" init -q
# git commit would repair the byte, so the commit object is written raw.
commit=$(printf 'tree %s\nauthor t <t@t> 1 +0000\ncommitter t <t@t> 1 +0000\n\nbad \377 byte SUBJECT-AFTER-BAD\n' "$(git -C "$P" write-tree)" |
  git -C "$P" hash-object -t commit -w --stdin)
git -C "$P" update-ref HEAD "$commit"
run session-start.sh "$P" "$SS"
has "invalid byte: the index line is printed" "$OUT" "INDEX-AFTER-BAD"
has "invalid byte: the commit subject is printed" "$OUT" "SUBJECT-AFTER-BAD"
printf '%s' "$OUT" | iconv -f UTF-8 -t UTF-8 >/dev/null 2>&1 && ok "invalid byte: index and commits are valid UTF-8" || bad "invalid byte: index or commits are not valid UTF-8"

# A Next section of multibyte text is printed to its end, or says that it is not.
P=$(mkproj)
{
  printf '# HANDOFF prog\nSession %s.\n' "${SID:0:8}"
  for i in $(seq 1 40); do printf 'history %d: lorem ipsum dolor sit amet consectetur adipiscing\n' "$i"; done
  printf '## Next\n'
  for i in $(seq 1 40); do printf 'step %d ' "$i"; printf '—%.0s' $(seq 1 90); echo; done
  printf 'MULTIBYTE-END\n'
} >"$P/.superpowers/sdd/prog/HANDOFF.md"
run session-start.sh "$P" "$SS"
case "$OUT" in
  *MULTIBYTE-END* | *"the rest is in"*) ok "multibyte Next: complete, or marked as trimmed" ;;
  *) bad "multibyte Next: its end is missing with no notice" ;;
esac

# A failing sed still leaves a bounded handoff.
P=$(mkproj)
{
  printf '# HANDOFF prog\nSession %s.\n**Next:** %s END1000\n' "${SID:0:8}" "$(long 1000)"
  for i in $(seq 1 200); do printf 'history %d: lorem ipsum dolor sit amet consectetur adipiscing\n' "$i"; done
} >"$P/.superpowers/sdd/prog/HANDOFF.md"
mkdir -p "$TMPROOT/no-sed"
printf '#!/bin/bash\nexit 1\n' >"$TMPROOT/no-sed/sed"
chmod +x "$TMPROOT/no-sed/sed"
PATH="$TMPROOT/no-sed:$PATH" run session-start.sh "$P" "$SS"
has "failing sed: the handoff is printed" "$OUT" "history 1:"
hasnt "failing sed: long lines are cut" "$OUT" "END1000"
check "failing sed: output at most 10,000 chars" "$([ ${#OUT} -le 10000 ] && echo yes || echo no)" yes

# Everything again with tools that refuse what macOS refuses. On a Mac the run above already used the real ones.
if [ -z "${HOOKS_SELFTEST_BSD:-}" ] && [ "$(uname)" != Darwin ]; then
  echo "# macOS-like tools"
  mkdir -p "$TMPROOT/bsd"
  "$HOOKS/selftest-bsd-tools.sh" "$TMPROOT/bsd" || exit 2
  if HOOKS_SELFTEST_BSD=1 PATH="$TMPROOT/bsd:$PATH" bash "$HOOKS/selftest.sh" >"$TMPROOT/bsd.out" 2>&1; then
    ok "the selftest passes with macOS-like tools"
  else
    bad "the selftest fails with macOS-like tools:"
    grep -v '^ok ' "$TMPROOT/bsd.out"
  fi
fi

echo "# $PASS passed, $FAIL failed"
[ "$FAIL" -eq 0 ]
