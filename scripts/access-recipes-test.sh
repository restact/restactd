#!/usr/bin/env bash
# The requests of docs/concepts/access-control.md, run as the page prints them: share with one person, change a rule
# with If-Match, share with a group somebody else looks after, block a sender, run a forum. In-process and under process isolation.
# Needs the JS runner and target/debug/restact.
. "$(dirname "${BASH_SOURCE[0]}")/lib/test-host.sh"; test_host_preflight
. "$(dirname "${BASH_SOURCE[0]}")/lib/run-dir.sh"
set -u
cd "$(dirname "${BASH_SOURCE[0]}")/.." || exit 1
ROOT=$PWD PAGE=$PWD/docs/concepts/access-control.md BIN=$PWD/target/debug/restactd
PASS=0; FAIL=0; HOST=; run_dir_init access-recipes; LOG="$RUN_DIR/host.log"
say() { printf '\033[1;34m==>\033[0m %s\n' "$*"; }
ok()  { PASS=$((PASS+1)); printf '  \033[32mPASS\033[0m %s\n' "$*"; }
bad() { FAIL=$((FAIL+1)); printf '  \033[31mFAIL\033[0m %s\n' "$*"; }
stop_host() { [ -n "$HOST" ] && { kill "$HOST" 2>/dev/null; wait "$HOST" 2>/dev/null; }; HOST=; }
cleanup() { local rc=$?; stop_host; test_host_kill_port; run_dir_finish "$rc"; }
trap cleanup EXIT
[ -x "$BIN" ] && [ -x target/debug/restact ] || { echo "build first: cargo build -p restactd -p restact" >&2; exit 1; }

export PATH="$ROOT/target/debug:$PATH" RESTACT_URL="http://127.0.0.1:$RESTACT_TEST_PORT"
RESTACT_JWT_SECRET=$(openssl rand -base64 48); export RESTACT_JWT_SECRET

# block HEADING N: the Nth sh block below the heading.
block() {
  awk -v h="$1" -v n="$2" '
    !in_code && /^#/ { t = $0; sub(/^#+ /, "", t); here = (t == h) }
    here && /^```sh$/ { in_code = 1; c++; next }
    in_code && /^```$/ { in_code = 0; next }
    in_code && c == n' "$PAGE"
}
# run HEADING N: runs that block from the run's own folder; its output is in OUT.
run() {
  local src; src=$(block "$1" "$2")
  [ -n "$src" ] || { bad "[$LABEL] the page has no block $2 under '$1'"; return 1; }
  OUT=$(cd "$RUN_DIR" && bash -euo pipefail -c "$src" 2>&1) && ok "[$LABEL] $1, block $2 runs" ||
    bad "[$LABEL] $1, block $2 failed: $OUT"
}
has()   { case "$OUT" in *"$2"*) ok "[$LABEL] $1" ;; *) bad "[$LABEL] $1: wanted $2 in: $OUT" ;; esac; }
# answers WHAT CODE TOKEN PATH
answers() {
  local got; got=$(curl -s -o /dev/null -w '%{http_code}' -H "Authorization: Bearer $3" "$RESTACT_URL/act/$4")
  [ "$got" = "$2" ] && ok "[$LABEL] $1 ($2)" || bad "[$LABEL] $1: wanted $2, got $got"
}
# send WHAT CODE TOKEN BODY (an empty TOKEN sends none)
send() {
  local got; got=$(curl -s -o /dev/null -w '%{http_code}' -X POST ${3:+-H "Authorization: Bearer $3"} --data-binary "$4" "$RESTACT_URL/act/inbox/ann:send")
  [ "$got" = "$2" ] && ok "[$LABEL] $1 ($2)" || bad "[$LABEL] $1: wanted $2, got $got"
}

# as WHAT CODE TOKEN METHOD PATH [BODY]
as() {
  local got; got=$(curl -s -o /dev/null -w '%{http_code}' -X "$4" -H "Authorization: Bearer $3" \
    ${6:+-H 'Content-Type: application/json' --data "$6"} "$RESTACT_URL/act/$5")
  [ "$got" = "$2" ] && ok "[$LABEL] $1 ($2)" || bad "[$LABEL] $1: wanted $2, got $got"
}

# The board of "Run a forum": its policy as the page prints it, then every cell of its table.
forum() {
  local policy P MIA MAX MO MOM OWN OWNM who tok want n
  policy=$(awk '
    !in_code && /^#/ { t = $0; sub(/^#+ /, "", t); here = (t == "Run a forum") }
    here && /^```json$/ { in_code = 1; next }
    in_code && /^```$/ { exit }
    in_code' "$PAGE")
  [ -n "$policy" ] || { bad "[$LABEL] the page has no policy under 'Run a forum'"; return; }
  MIA=$(restactd token mint --sub mia --role member) MAX=$(restactd token mint --sub max --role member)
  MO=$(restactd token mint --sub mo --role moderator) MOM=$(restactd token mint --sub mona --role moderator --role member)
  OWN=$(restactd token mint --sub olive) OWNM=$(restactd token mint --sub olive --role member)
  P='{"title":"hello"}'
  as "the owner stores the board's policy" 201 "$OWN" PUT board "$policy"

  # add a post
  as "a member adds a post" 201 "$MIA" PUT board/p1 "$P"
  as "a moderator who is no member adds none" 404 "$MO" PUT board/mo1 "$P"
  as "a moderator who is a member adds one" 201 "$MOM" PUT board/mona1 "$P"
  as "the owner, no member, adds none" 404 "$OWN" PUT board/own1 "$P"
  as "the owner as a member adds one" 201 "$OWNM" PUT board/own2 "$P"
  for n in mo1 own1; do as "nothing is stored at $n" 404 "$MIA" GET "board/$n"; done

  # change or remove the post
  as "a member changes another's post" 403 "$MAX" PUT board/p1 '{"title":"max"}'
  as "a member removes another's post" 403 "$MAX" DELETE board/p1
  as "the author changes the post" 204 "$MIA" PUT board/p1 '{"title":"edited"}'
  as "a moderator changes the post" 204 "$MO" PUT board/p1 '{"title":"moderated"}'
  as "the owner changes the post" 204 "$OWN" PUT board/p1 '{"title":"owner"}'
  for n in p2 p3 p4; do as "a member adds $n" 201 "$MIA" PUT "board/$n" "$P"; done
  as "the author removes the post" 204 "$MIA" DELETE board/p2
  as "a moderator removes the post" 204 "$MO" DELETE board/p3
  as "the owner removes the post" 204 "$OWN" DELETE board/p4

  # change the board
  for who in "a member:$MAX:403" "the author:$MIA:403" "a moderator:$MO:204" "the owner:$OWN:204"; do
    IFS=: read -r who tok want <<<"$who"
    as "$who changes the board" "$want" "$tok" PUT board '{"title":"Board"}'
  done

  # set a $policy on the board or a post
  local open='{"$policy":{"read":["public"]}}' before
  before=$(curl -s -H "Authorization: Bearer $OWNM" "$RESTACT_URL/act/board?meta=policy")
  for who in "a member:$MAX" "the author:$MIA" "a moderator:$MOM"; do
    IFS=: read -r who tok <<<"$who"
    as "$who sets a policy on the post" 403 "$tok" PUT board/p1 "$open"
    as "$who sets a policy on the board" 403 "$tok" PUT board "$open"
  done
  # A moderator who cannot read gets the answer of somebody who sees no object there.
  as "a moderator who is no member sets none on the post" 404 "$MO" PUT board/p1 "$open"
  n=$(curl -s -w ' %{http_code}' -X PUT -H "Authorization: Bearer $MO" -H 'Content-Type: application/json' --data "$open" "$RESTACT_URL/act/board")
  case "$n" in *'"restact_code":"ancestor-claim"'*' 409') ok "[$LABEL] a moderator who is no member sets none on the board" ;; *) bad "[$LABEL] a moderator who is no member, setting a policy on the board: $n" ;; esac
  [ -n "$before" ] && [ "$before" = "$(curl -s -H "Authorization: Bearer $OWNM" "$RESTACT_URL/act/board?meta=policy")" ] \
    && ok "[$LABEL] the refused writes left the board's policy" || bad "[$LABEL] the board's policy changed"
  as "the owner sets a policy on the post" 204 "$OWN" PUT board/p1 "$policy"
  as "the owner sets a policy on the board" 204 "$OWN" PUT board "$policy"
}

recipes() { # LABEL [ISOLATION]
  LABEL=$1; say "$LABEL"
  env RESTACT_BIND="127.0.0.1:$RESTACT_TEST_PORT" RESTACT_POLICY_INHERITANCE=1 ${2:+RESTACT_ISOLATION=process RESTACT_DATA_DIR="$RUN_DIR/data"} "$BIN" > "$LOG" 2>&1 &
  HOST=$!; test_host_adopt "$HOST" "$RESTACT_TEST_PORT"
  curl -fs --retry 120 --retry-connrefused --retry-delay 1 "$RESTACT_URL/healthz" >/dev/null || { bad "[$LABEL] no host"; return; }
  local p; for p in ANN BOB CARL DANA POST; do
    export "$p=$(restactd token mint --sub "$(printf %s "$p" | tr A-Z a-z)")"
  done

  run "Share with one person" 1
  answers "a new note is private" 404 "$BOB" notes/plan
  run "Share with one person" 2 && has "bob reads the note" "Launch in May"
  answers "carl is still out" 404 "$CARL" notes/plan
  run "Change a rule safely" 1
  answers "carl is in after the rule changed" 200 "$CARL" notes/plan
  answers "and bob still is" 200 "$BOB" notes/plan

  run "Share with a group that someone else looks after" 1 && has "a member reads below the folder" Agenda
  answers "dana is no member yet" 404 "$DANA" team/agenda
  run "Share with a group that someone else looks after" 2 && has "the keeper added dana" Agenda

  run "Block a sender" 1
  run "Block a sender" 2
  run "Block a sender" 3 && has "ann reads the message" "Buy now"
  answers "nobody else reads it" 404 "$BOB" inbox/ann/m1
  send "a taken id is not overwritten" 412 "$CARL" '{"id":"m1","text":"mine"}'
  send "an inbox message needs a name" 422 "" '{"id":"m0","text":"hello"}'
  run "Block a sender" 4
  send "bob is blocked" 422 "$BOB" '{"id":"m2","text":"again"}'
  answers "and nothing of his is stored" 404 "$ANN" inbox/ann/m2
  send "carl is not" 200 "$CARL" '{"id":"m3","text":"hello"}'
  local got; got=$(curl -s -o /dev/null -w '%{http_code}' -X PUT -H "Authorization: Bearer $BOB" -H 'Content-Type: application/json' \
    --data '{"message":"past the verb"}' "$RESTACT_URL/act/inbox/ann/m4")
  case $got in 403|404) ok "[$LABEL] a direct write into the inbox is refused ($got)" ;; *) bad "[$LABEL] a direct write into the inbox got $got" ;; esac

  forum
  stop_host; test_host_kill_port
}

recipes in-process
recipes process process

say summary
printf '  %d passed, %d failed\n' "$PASS" "$FAIL"
exit $(( FAIL > 0 ))
