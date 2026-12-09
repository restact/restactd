#!/usr/bin/env bash
# Port knob + port-scoped cleanup (restact#300): RESTACT_TEST_PORT, default 8080.
. "$(dirname "${BASH_SOURCE[0]}")/lib/test-host.sh"; test_host_preflight
. "$(dirname "${BASH_SOURCE[0]}")/lib/run-dir.sh"
# The object path cap: a path is at most 1024 bytes, the bound of an event topic.
#
# A longer path is 400 invalid-input whose detail names the cap, on the data plane (GET, PUT,
# PATCH, DELETE), on a `:verb` route bound to an object and on the verb tier's set-at /
# set-bytes-at; a path of exactly 1024 bytes is created, changed, evented and deleted, for a plain
# object and for an anchor (an object with its own $policy). Once in-process and once under
# RESTACT_ISOLATION=process. The PostgreSQL boundary is a phase of scripts/postgres-test.sh.
set -u

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"
TC="$(rustup which cargo 2>/dev/null)"; TC="${TC%/*}"  # the pinned toolchain (rust-toolchain.toml), any host triple
[ -d "$TC" ] && export PATH="$TC:$HOME/.cargo/bin:$PATH"

B=localhost:$RESTACT_TEST_PORT
WALL=wall_ms=30000   # incidental: lift the 2 s default verb wall so CPU contention cannot 504 a deploy (restact#342)
JA='Content-Type: application/json'
PASS=0; FAIL=0; HOST=; DATA=; run_dir_init path-cap; LOG="$RUN_DIR/host.log"
PROBE=examples/obj-probe/target/wasm32-wasip1/release/obj_probe.wasm

say() { printf '\033[1;34m==>\033[0m %s\n' "$*"; }
ok()  { PASS=$((PASS+1)); printf '  \033[32mPASS\033[0m %s\n' "$*"; }
bad() { FAIL=$((FAIL+1)); printf '  \033[31mFAIL\033[0m %s\n' "$*"; }
code() { local d="$1" w="$2"; shift 2; local c; c="$(curl -gs -o /dev/null -w '%{http_code}' "$@")"; [ "$c" = "$w" ] && ok "$d (HTTP $c)" || bad "$d - wanted $w, got $c"; }
# refused DESC CURL-ARGS...: 400, restact_code invalid-input, the detail names 1024, and the path is not echoed.
refused() {
  local d="$1"; shift; local out c g
  out="$(curl -gs -w '\n%{http_code}' "$@")"; c="${out##*$'\n'}"; g="${out%$'\n'*}"
  if [ "$c" = 400 ] && case "$g" in *invalid-input*) true;; *) false;; esac && case "$g" in *1024*) true;; *) false;; esac && [ "${#g}" -lt 600 ]; then
    ok "$d (400 invalid-input naming 1024)"
  else bad "$d - wanted 400 invalid-input naming 1024 and no echoed path, got $c: ${g:0:200}"; fi
}
want() { case "$3" in *"$2"*) ok "$1";; *) bad "$1 - wanted *$2*, got '$3'";; esac; }
# poll_file FILE PATTERN: wait up to 15 s for a capture file to contain PATTERN.
poll_file() {
  local end=$(($(mono_now) + 15))
  until grep -aq "$2" "$1" 2>/dev/null; do [ "$(mono_now)" -ge "$end" ] && return 1; sleep 0.1; done
}

# path_of PREFIX LEN: an ASCII path of exactly LEN bytes under PREFIX, 64-byte segments after a first
# segment that takes the remainder (no segment nears a file-name limit, none is empty).
path_of() {
  local pre="$1" len="$2" rest full pad p i seg
  rest=$((len - ${#pre})); full=$((rest / 64)); pad=$((rest % 64))
  p="$pre$(printf 'x%.0s' $(seq 1 "$pad") 2>/dev/null)"; [ "$pad" = 0 ] && p="$pre"
  seg="/$(printf 'y%.0s' $(seq 1 63))"
  for ((i = 0; i < full; i++)); do p="$p$seg"; done
  printf '%s' "$p"
}

stop_host() { [ -n "$HOST" ] && { kill "$HOST" 2>/dev/null; wait "$HOST" 2>/dev/null; }; HOST=; }
cleanup()   { local rc=$?; stop_host; test_host_kill_port; [ -n "$DATA" ] && rm -rf "$DATA"; run_dir_finish "$rc"; }
trap cleanup EXIT

start_host() {
  stop_host
  [ -n "$DATA" ] && rm -rf "$DATA"
  DATA="$(mktemp -d "${TMPDIR:-/tmp}/restact-path-cap.XXXXXX")"
  env RESTACT_DATA_DIR="$DATA" "$@" ./target/debug/restactd >"$LOG" 2>&1 &
  HOST=$!
  for _ in $(seq 1 3000); do curl -sf "$B/healthz" >/dev/null 2>&1 && break; sleep 0.1; done
  curl -sf "$B/healthz" >/dev/null 2>&1 || { bad "host failed to start (see $LOG)"; return 1; }
}

EVF="$RUN_DIR/restact-path-cap.events.$$"
run_probe() { curl -gs -X POST -H 'Content-Type: text/plain' --data-binary "$2" "$B/v1/$1:wrun"; }

matrix() {
  local p="$1" t pol long at huge g
  t="pc$p$$"; pol='"$policy":{"read":["public"],"write":["owner"],"delete":["owner"]}'
  long="$(path_of "$t-over" 1025)"; at="$(path_of "$t-at" 1024)"; huge="$(path_of "$t-huge" 4096)"

  say "[$p] over the cap: every data-plane method is 400"
  refused "[$p] PUT 1025 bytes" -X PUT -H "$JA" -d '{"k":"v"}' "$B/v1/$long"
  refused "[$p] GET 1025 bytes" "$B/v1/$long"
  refused "[$p] PATCH 1025 bytes" -X PATCH -H "$JA" -d '{"k":"v"}' "$B/v1/$long"
  refused "[$p] DELETE 1025 bytes" -X DELETE "$B/v1/$long"
  refused "[$p] PUT 4096 bytes" -X PUT -H "$JA" -d '{"k":"v"}' "$B/v1/$huge"
  refused "[$p] binary PUT 1025 bytes" -X PUT -H 'Content-Type: image/png' --data-binary 'bytes' "$B/v1/$long"

  say "[$p] multi-byte characters count in bytes"
  refused "[$p] PUT of 600 two-byte characters" -X PUT -H "$JA" -d '{"k":"v"}' \
    "$B/v1/$t-mb/$(printf '%%C3%%A9%.0s' $(seq 1 200))/$(printf '%%C3%%A9%.0s' $(seq 1 200))/$(printf '%%C3%%A9%.0s' $(seq 1 200))/$(printf '%%C3%%A9%.0s' $(seq 1 100))"

  say "[$p] exactly 1024 bytes: create, change, event, delete (plain object and anchor)"
  for kind in plain anchor; do
    local path b1='{"k":"1"}'
    path="$(path_of "$t-$kind" 1024)"
    if [ "$kind" = anchor ]; then b1="{\"k\":\"1\",$pol}"; fi
    code "[$p] $kind: PUT creates" 201 -X PUT -H "$JA" -d "$b1" "$B/v1/$path"
    # The topic is readable only while the object exists: subscribe from the first event, then change and delete.
    : >"$EVF"
    ( curl -gs -N -m 30 -H 'Accept: text/event-stream' -H 'Last-Event-ID: 0' "$B/v1/$path" >"$EVF" ) & rd=$!
    sleep 0.5
    code "[$p] $kind: PUT changes" 204 -X PUT -H "$JA" -d '{"k":"2"}' "$B/v1/$path"
    want "[$p] $kind: GET reads it back" '"k":"2"' "$(curl -gs "$B/v1/$path")"
    # A stream that has not read its pre-delete events loses them once the delete reaches its node (ADR-0156 D6).
    poll_file "$EVF" '^event: onChange' \
      || bad "[$p] $kind: the stream showed no onChange within 15s of the change, so the delete would race it"
    code "[$p] $kind: DELETE removes it" 204 -X DELETE "$B/v1/$path"
    code "[$p] $kind: it is gone" 404 "$B/v1/$path"
    poll_file "$EVF" '^event: onDelete'   # the stream stays open after a delete, so stop it once the onDelete is in
    kill "$rd" 2>/dev/null; wait "$rd" 2>/dev/null
    for e in onCreate onChange onDelete; do
      grep -aq "^event: $e" "$EVF" && ok "[$p] $kind: the $e event reached the same-named topic" || bad "[$p] $kind: no $e event on the 1024-byte topic: $(head -c 200 "$EVF" | tr '\n' ' ')"
    done
  done

  say "[$p] a verb route bound to an object, and the verb tier"
  code "[$p] deploy the probe as $t/{id}:wrun" 201 -X POST -H 'Content-Type: application/wasm' --data-binary @"$PROBE" "$B/v1/modules?verb=$t/%7Bid%7D:wrun&kind=action&exec=public&object=allow&$WALL"
  vover="$t/$(printf 'z%.0s' $(seq 1 $((1025 - ${#t} - 1))))"; vat="$t/$(printf 'z%.0s' $(seq 1 $((1024 - ${#t} - 1))))"
  code "[$p] control: the deployed verb runs on a 1024-byte object" 200 -X POST -d 'set k v' "$B/v1/$vat:wrun"
  refused "[$p] POST a verb route on a 1025-byte object" -X POST -d 'set k v' "$B/v1/$vover:wrun"
  code "[$p] seed $t/home" 201 -X PUT -H "$JA" -d '{"a":"1"}' "$B/v1/$t/home"
  g="$(run_probe "$t/home" "multi
setat $long k v
setbytesat $long text/plain x
getat $long k
setat $at k v
getat $at k
setbytesat $at text/plain x")"
  want "[$p] set-at over the cap is invalid-input"        'ERR:invalid-input:' "$(printf '%s\n' "$g" | sed -n 1p)"
  want "[$p] set-bytes-at over the cap is invalid-input"  'ERR:invalid-input:' "$(printf '%s\n' "$g" | sed -n 2p)"
  want "[$p] ...naming the cap"                           '1024' "$(printf '%s\n' "$g" | sed -n 1p)"
  want "[$p] get-at over the cap sees nothing"            '<none>' "$(printf '%s\n' "$g" | sed -n 3p)"
  want "[$p] control: set-at at the cap works"            'ok' "$(printf '%s\n' "$g" | sed -n 4p)"
  want "[$p] control: get-at at the cap reads it"         'v' "$(printf '%s\n' "$g" | sed -n 5p)"
  want "[$p] control: set-bytes-at at the cap works"      'ok' "$(printf '%s\n' "$g" | sed -n 6p)"
}

if guests_prebuilt; then require_guest "$PROBE" || exit 2
else build_guest component obj-probe || { echo "obj-probe build failed"; exit 2; }
fi

say "In-process"
start_host || exit 1
matrix inproc

say "Under process isolation"
start_host RESTACT_ISOLATION=process || exit 1
matrix isolation

say "Results: $PASS passed, $FAIL failed"
[ "$FAIL" = 0 ] || exit 1
