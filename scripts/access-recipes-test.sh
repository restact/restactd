#!/usr/bin/env bash
# The requests of docs/concepts/access-control.md, run as the page prints them: share with one person, change a rule
# with If-Match, share with a group somebody else looks after, block a sender. In-process and under process isolation.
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
  stop_host; test_host_kill_port
}

recipes in-process
recipes process process

say summary
printf '  %d passed, %d failed\n' "$PASS" "$FAIL"
exit $(( FAIL > 0 ))
