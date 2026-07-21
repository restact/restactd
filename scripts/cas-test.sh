#!/usr/bin/env bash
# Atomic conditional writes + verb-tier compare-and-swap (ADR-0061).
#
# The data plane already computed object ETags and honored `If-Match`, but the
# check→write window was unlocked (best-effort last-writer-wins). ADR-0061 moves
# that check INSIDE the object's write lock (feature `atomic-conditional`) and adds
# a verb-tier per-property CAS `object.set-at-if` / `obj.setAtIf` (feature
# `object-cas`). This black-box suite starts its own host and asserts:
#   (1) discovery advertises `atomic-conditional` + `object-cas`;
#   (2) data-plane `If-Match`: a matching ETag PUT → 204, a stale one → 412, and
#       the refused write leaves state untouched; `If-Match: *` on absent → 412;
#   (3) two writers racing ONE object with the SAME (now-stale-for-the-loser) ETag
#       resolve to exactly one 204 and one 412 — never two successes (the
#       lost-update-safe guarantee);
#   (4) the JS `obj.setAtIf` binding: create-if-absent, a matching-value swap, a
#       stale-expected swap surfacing `precondition-failed` (412), and a bounded
#       retry-loop appender that never loses an element;
#   (5) the same matrix under process isolation (the data plane runs in the parent,
#       so the parent's per-key lock serializes the compare+write).
set -u

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"
TC="$(ls -d "$HOME"/.rustup/toolchains/stable-*/bin 2>/dev/null | head -1)"
[ -d "$TC" ] && export PATH="$TC:$HOME/.cargo/bin:$PATH"

B=localhost:8080
PASS=0; FAIL=0; HOST=; DATA=; LOG="${TMPDIR:-/tmp}/restact-cas.log"
JS_RUNNER=examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm

say() { printf '\033[1;34m==>\033[0m %s\n' "$*"; }
ok()  { PASS=$((PASS+1)); printf '  \033[32mPASS\033[0m %s\n' "$*"; }
bad() { FAIL=$((FAIL+1)); printf '  \033[31mFAIL\033[0m %s\n' "$*"; }
code() { local d="$1" w="$2"; shift 2; local c; c="$(curl -gs -o /dev/null -w '%{http_code}' "$@")"; [ "$c" = "$w" ] && ok "$d (HTTP $c)" || bad "$d — wanted $w, got $c"; }
body() { local d="$1" w="$2"; shift 2; local g; g="$(curl -gs "$@")"; case "$g" in *"$w"*) ok "$d";; *) bad "$d — wanted *$w*, got '$g'";; esac; }

stop_host() { [ -n "$HOST" ] && { kill "$HOST" 2>/dev/null; wait "$HOST" 2>/dev/null; }; HOST=; }
cleanup()   { stop_host; [ -n "$DATA" ] && rm -rf "$DATA"; }
trap cleanup EXIT

start_host() {
  stop_host
  [ -n "$DATA" ] && rm -rf "$DATA"
  DATA="$(mktemp -d "${TMPDIR:-/tmp}/restact-cas.XXXXXX")"
  env RESTACT_DATA_DIR="$DATA" RESTACT_JS_RUNNER_WASM="$JS_RUNNER" "$@" ./target/debug/restact-host >"$LOG" 2>&1 &
  HOST=$!
  for _ in $(seq 1 3000); do curl -sf "$B/healthz" >/dev/null 2>&1 && break; sleep 0.1; done
  curl -sf "$B/healthz" >/dev/null 2>&1 || { bad "host failed to start (see $LOG)"; return 1; }
}

# ETag of an object's current representation (weak, quoted).
etag_of() { curl -gs -o /dev/null -D - "$B/v1/$1" | awk 'tolower($1)=="etag:"{print $2}' | tr -d '\r'; }

# A single-shot CAS verb: input {exp: string|null, val: string} → setAtIf on
# cas/slot; throws `precondition-failed` (→ 412) on a stale `exp`.
CAS_SWAP='function invoke(i){ var p=JSON.parse(i); obj.setAtIf("cas/slot","v",String(p.val), p.exp===null?undefined:String(p.exp)); return "ok"; }'
# A bounded retry-loop appender: append input to the JSON array at cas/list.items,
# re-reading + CAS-ing on each 412 — the lost-update-free collection pattern.
CAS_APPEND='function invoke(i){ for(var k=0;k<50;k++){ var prev=obj.getAt("cas/list","items"); var list=JSON.parse(prev||"[]"); list.push(String(i)); try{ obj.setAtIf("cas/list","items",JSON.stringify(list),prev); return "len:"+list.length; }catch(e){ if(e.code!=="precondition-failed") throw e; } } throw new Error("retry exhausted"); }'

matrix() {
  local p="$1"

  say "[$p] data-plane atomic If-Match"
  code "[$p] initial PUT box/1"            204 -X PUT -H 'Content-Type: application/json' --data '{"v":"1"}' "$B/v1/box/1"
  local et; et="$(etag_of box/1)"
  [ -n "$et" ] && ok "[$p] object carries an ETag ($et)" || bad "[$p] no ETag on object"
  code "[$p] matching If-Match commits"    204 -X PUT -H 'Content-Type: application/json' -H "If-Match: $et" --data '{"v":"2"}' "$B/v1/box/1"
  code "[$p] stale If-Match → 412"         412 -X PUT -H 'Content-Type: application/json' -H "If-Match: $et" --data '{"v":"3"}' "$B/v1/box/1"
  body "[$p] refused write left state"     '"v":"2"' "$B/v1/box/1"
  code "[$p] If-Match:* on existing → 204" 204 -X PUT -H 'Content-Type: application/json' -H 'If-Match: *' --data '{"v":"4"}' "$B/v1/box/1"
  code "[$p] If-Match:* on absent → 412"   412 -X PUT -H 'Content-Type: application/json' -H 'If-Match: *' --data '{"v":"x"}' "$B/v1/absent/1"
  code "[$p] conditional DELETE stale → 412" 412 -X DELETE -H 'If-Match: "deadbeef"' "$B/v1/box/1"
  local et2; et2="$(etag_of box/1)"
  code "[$p] conditional DELETE match → 204" 204 -X DELETE -H "If-Match: $et2" "$B/v1/box/1"

  say "[$p] two writers racing one ETag resolve to exactly one 204 + one 412"
  code "[$p] seed race/1" 204 -X PUT -H 'Content-Type: application/json' --data '{"v":"0"}' "$B/v1/race/1"
  local ret; ret="$(etag_of race/1)"
  local c1 c2 f1 f2
  f1="${TMPDIR:-/tmp}/cas-race1.$$"; f2="${TMPDIR:-/tmp}/cas-race2.$$"
  curl -gs -o /dev/null -w '%{http_code}' -X PUT -H 'Content-Type: application/json' -H "If-Match: $ret" --data '{"v":"A"}' "$B/v1/race/1" >"$f1" &
  local pid1=$!
  curl -gs -o /dev/null -w '%{http_code}' -X PUT -H 'Content-Type: application/json' -H "If-Match: $ret" --data '{"v":"B"}' "$B/v1/race/1" >"$f2" &
  local pid2=$!
  wait "$pid1"; wait "$pid2"
  c1="$(cat "$f1")"; c2="$(cat "$f2")"; rm -f "$f1" "$f2"
  local pair; pair="$(printf '%s\n%s\n' "$c1" "$c2" | sort | tr '\n' ' ')"
  case "$pair" in
    "204 412 ") ok "[$p] exactly one writer won (codes: $c1 $c2)";;
    *) bad "[$p] racing conditional writers not {204,412} — got $c1 $c2";;
  esac

  say "[$p] verb-tier CAS via obj.setAtIf"
  code "[$p] deploy cas:swap"   201 -X POST -H 'Content-Type: text/javascript' --data-binary "$CAS_SWAP"   "$B/v1/modules?verb=cas:swap&kind=action&lang=text/javascript"
  code "[$p] deploy cas:append" 201 -X POST -H 'Content-Type: text/javascript' --data-binary "$CAS_APPEND" "$B/v1/modules?verb=cas:append&kind=action&lang=text/javascript"
  # create-if-absent (exp=null), then a matching swap, then a stale swap → 412.
  body "[$p] CAS create-if-absent"        "ok"  -X POST --data '{"exp":null,"val":"A"}' "$B/v1/cas:swap"
  body "[$p] cas/slot is A"               '"v":"A"' "$B/v1/cas/slot"
  body "[$p] CAS matching-value swap"     "ok"  -X POST --data '{"exp":"A","val":"B"}' "$B/v1/cas:swap"
  code "[$p] CAS stale expected → 412"    412   -X POST --data '{"exp":"A","val":"C"}' "$B/v1/cas:swap"
  body "[$p] cas/slot still B"            '"v":"B"' "$B/v1/cas/slot"
  # A second create-if-absent now conflicts (property present) → 412.
  code "[$p] create-if-absent conflict → 412" 412 -X POST --data '{"exp":null,"val":"Z"}' "$B/v1/cas:swap"
  # The retry-loop appender: three sequential appends never lose an element.
  body "[$p] append #1" "len:1" -X POST --data 'x1' "$B/v1/cas:append"
  body "[$p] append #2" "len:2" -X POST --data 'x2' "$B/v1/cas:append"
  body "[$p] append #3" "len:3" -X POST --data 'x3' "$B/v1/cas:append"
  body "[$p] list holds all three" 'x3' "$B/v1/cas/list"
}

say "Build host"
cargo build -p restact-host >/dev/null 2>&1 || { echo "host build failed"; exit 2; }
[ -f "$JS_RUNNER" ] || { echo "skip: JS runner not built (scripts/build-js-runner.sh)"; exit 0; }

say "Discovery advertises the ADR-0061 feature tokens"
start_host || exit 1
body "discovery advertises atomic-conditional" '"atomic-conditional"' "$B/.well-known/restact"
body "discovery advertises object-cas"         '"object-cas"'         "$B/.well-known/restact"
# The base level string is unchanged — the guarantee is a feature token, not a level bump.
body "consistency level still conditional"     '"consistency":"conditional"' "$B/.well-known/restact"
matrix "inproc"

say "Under process isolation (the data plane runs in the parent — lock still serializes)"
start_host RESTACT_ISOLATION=process || exit 1
matrix "isolation"

say "Results: $PASS passed, $FAIL failed"
[ "$FAIL" = 0 ] || exit 1
