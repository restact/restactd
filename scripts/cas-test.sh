#!/usr/bin/env bash
# Port knob + port-scoped cleanup (restact#300): RESTACT_TEST_PORT, default 8080.
. "$(dirname "${BASH_SOURCE[0]}")/lib/test-host.sh"; test_host_preflight
. "$(dirname "${BASH_SOURCE[0]}")/lib/run-dir.sh"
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
#       so the parent's per-key lock serializes the compare+write);
#   (6) verb-tier CAS under CONCURRENCY — the cell (1)–(5) leave uncovered, because
#       `obj.setAtIf` runs wherever the VERB runs: in the parent in-process, but in
#       the WORKER subprocess under isolation, where the coordinator's per-process
#       lock stripes provide no mutual exclusion at all. Asserts no 5xx (the
#       `write_atomic` shared-temp-name race surfaces as `trap` / ENOENT), no lost
#       appends, and at most one winner among two concurrent writers of one
#       property — the draft's own wording for `atomic-conditional`;
#   (7) that a concurrent write storm cannot OPEN an object's `$policy` gate. A
#       `$policy` is stored in the same per-object state file as any other
#       attribute, and every degradation path (torn file → `get_attrs` error →
#       `unwrap_or_default()` → `ObjectPolicy::default`) points at the PUBLIC
#       default, so corruption or a lost policy write fails OPEN.
set -u

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"
TC="$(rustup which cargo 2>/dev/null)"; TC="${TC%/*}"  # the pinned toolchain (rust-toolchain.toml), any host triple
[ -d "$TC" ] && export PATH="$TC:$HOME/.cargo/bin:$PATH"

B=localhost:$RESTACT_TEST_PORT
WALL=wall_ms=30000   # incidental: lift the 2 s default verb wall so CPU contention cannot 504 a deploy-and-call (restact#342)
PASS=0; FAIL=0; HOST=; DATA=; run_dir_init cas; LOG="$RUN_DIR/host.log"
JS_RUNNER=examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm

say() { printf '\033[1;34m==>\033[0m %s\n' "$*"; }
ok()  { PASS=$((PASS+1)); printf '  \033[32mPASS\033[0m %s\n' "$*"; }
bad() { FAIL=$((FAIL+1)); printf '  \033[31mFAIL\033[0m %s\n' "$*"; }
code() { local d="$1" w="$2"; shift 2; local c; c="$(curl -gs -o /dev/null -w '%{http_code}' "$@")"; [ "$c" = "$w" ] && ok "$d (HTTP $c)" || bad "$d — wanted $w, got $c"; }
body() { local d="$1" w="$2"; shift 2; local g; g="$(curl -gs "$@")"; case "$g" in *"$w"*) ok "$d";; *) bad "$d — wanted *$w*, got '$g'";; esac; }

stop_host() { [ -n "$HOST" ] && { kill "$HOST" 2>/dev/null; wait "$HOST" 2>/dev/null; }; HOST=; }
cleanup()   { local rc=$?; stop_host; [ -n "$DATA" ] && rm -rf "$DATA"; run_dir_finish "$rc"; }
trap cleanup EXIT

start_host() {
  stop_host
  [ -n "$DATA" ] && rm -rf "$DATA"
  DATA="$(mktemp -d "${TMPDIR:-/tmp}/restact-cas.XXXXXX")"
  env RESTACT_DATA_DIR="$DATA" RESTACT_JS_RUNNER_WASM="$JS_RUNNER" "$@" ./target/debug/restactd >"$LOG" 2>&1 &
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
CAS_APPEND='function invoke(i){ for(var k=0;k<50;k++){ var prev=obj.getAt("cas/list","items"); var list=JSON.parse(prev||"[]"); list.push(String(i)); try{ obj.setAtIf("cas/list","items",JSON.stringify(list),prev); return "len:"+list.length; }catch(e){ if(String(e&&e.message).indexOf("\u0001precondition-failed\u0001")<0) throw e; } } throw new Error("retry exhausted"); }'
# The same bounded retry-loop appender against dedicated objects, for the
# CONCURRENT legs below: `cas/conc` (lost-update + 5xx assertions) and `pol/conc`
# (which carries a restrictive `$policy` the storm must not disturb).
CAS_CONC='function invoke(i){ for(var k=0;k<50;k++){ var prev=obj.getAt("cas/conc","items"); var list=JSON.parse(prev||"[]"); list.push(String(i)); try{ obj.setAtIf("cas/conc","items",JSON.stringify(list),prev); return "len:"+list.length; }catch(e){ if(String(e&&e.message).indexOf("\u0001precondition-failed\u0001")<0) throw e; } } throw new Error("retry exhausted"); }'
POL_CONC='function invoke(i){ for(var k=0;k<50;k++){ var prev=obj.getAt("pol/conc","items"); var list=JSON.parse(prev||"[]"); list.push(String(i)); try{ obj.setAtIf("pol/conc","items",JSON.stringify(list),prev); return "len:"+list.length; }catch(e){ if(String(e&&e.message).indexOf("\u0001precondition-failed\u0001")<0) throw e; } } throw new Error("retry exhausted"); }'

# Fire $2 concurrent POSTs of distinct bodies (`<tag>1`..`<tag>N`) at route $1 and
# echo the resulting HTTP status codes, space-separated.
concurrent_posts() {
  local route="$1" n="$2" tag="$3" i pids="" pid out
  out="$RUN_DIR/cas-conc.$$"
  rm -f "$out".*
  for i in $(seq 1 "$n"); do
    curl -gs -o /dev/null -w '%{http_code}' -X POST --data "$tag$i" "$B/v1/$route" >"$out.$i" &
    pids="$pids $!"
  done
  for pid in $pids; do wait "$pid"; done
  for i in $(seq 1 "$n"); do printf '%s ' "$(cat "$out.$i")"; done
  rm -f "$out".*
}

matrix() {
  local p="$1"

  say "[$p] data-plane atomic If-Match"
  code "[$p] initial PUT box/1"            201 -X PUT -H 'Content-Type: application/json' --data '{"v":"1"}' "$B/v1/box/1"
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

  # ── ADR-0148 (restact#252): the object ETag covers the object's own $policy ──
  say "[$p] ADR-0148: a \$policy write changes the ETag; a stale tag is refused and writes nothing"
  local PA='{"read":["public"],"write":["owner"],"delete":["owner"]}' PB='{"read":["public"],"write":["owner","sub:bob"],"delete":["owner"]}'
  local t0 t1 t2 b0 b1 hd g
  code "[$p] seed pe/1" 201 -X PUT -H 'Content-Type: application/json' --data '{"a":"1"}' "$B/v1/pe/1"
  t0="$(etag_of pe/1)"; b0="$(curl -gs "$B/v1/pe/1")"
  code "[$p] \$policy-only PUT" 204 -X PUT -H 'Content-Type: application/json' --data '{"$policy":'"$PA"'}' "$B/v1/pe/1"
  t1="$(etag_of pe/1)"; b1="$(curl -gs "$B/v1/pe/1")"
  [ "$b0" = "$b1" ] && ok "[$p] the body is byte-identical after a \$policy write" || bad "[$p] body changed ($b0 vs $b1)"
  [ -n "$t0" ] && [ -n "$t1" ] && [ "$t0" != "$t1" ] && ok "[$p] ADR-0148: a \$policy write changed the ETag" || bad "[$p] ADR-0148: ETag unchanged by a \$policy write ($t0 -> $t1)"
  code "[$p] ADR-0148: member PUT with the pre-policy tag -> 412" 412 -X PUT -H 'Content-Type: application/json' -H "If-Match: $t0" --data '{"a":"2"}' "$B/v1/pe/1"
  body "[$p] the refused member write left a" '"a":"1"' "$B/v1/pe/1"
  code "[$p] ADR-0148: \$policy PUT with the pre-policy tag -> 412" 412 -X PUT -H 'Content-Type: application/json' -H "If-Match: $t0" --data '{"$policy":'"$PB"'}' "$B/v1/pe/1"
  g="$(curl -gs "$B/v1/pe/1?meta=policy&raw=1")"
  case "$g" in *sub:bob*) bad "[$p] ADR-0148: the refused \$policy write was applied ($g)";; *'"write"'*) ok "[$p] the refused \$policy write left the policy";; *) bad "[$p] could not read the raw policy ($g)";; esac
  code "[$p] ADR-0148: DELETE with the pre-policy tag -> 412" 412 -X DELETE -H "If-Match: $t0" "$B/v1/pe/1"
  code "[$p] the refused DELETE left the object" 200 "$B/v1/pe/1"
  code "[$p] member PUT with the current tag -> 204" 204 -X PUT -H 'Content-Type: application/json' -H "If-Match: $t1" --data '{"a":"2"}' "$B/v1/pe/1"
  # D7: GET the object (keep its tag), GET ?meta=policy&raw=1, then PUT $policy with If-Match.
  t2="$(etag_of pe/1)"
  hd="$(curl -gs -o /dev/null -D - "$B/v1/pe/1?meta=policy&raw=1" | tr -d '\r')"
  case "$hd" in *HTTP*' 200'*) ok "[$p] ?meta=policy&raw=1 answers 200";; *) bad "[$p] ?meta=policy&raw=1 did not answer 200 ($hd)";; esac
  case "$(printf '%s' "$hd" | tr 'A-Z' 'a-z')" in *$'\netag:'*) bad "[$p] ADR-0148: ?meta=policy carries an ETag";; *) ok "[$p] ?meta=policy carries no ETag";; esac
  code "[$p] ADR-0148: the safe sequence's \$policy PUT with If-Match -> 204" 204 -X PUT -H 'Content-Type: application/json' -H "If-Match: $t2" --data '{"$policy":'"$PB"'}' "$B/v1/pe/1"
  code "[$p] ADR-0148: the same tag is stale after that \$policy write -> 412" 412 -X PUT -H 'Content-Type: application/json' -H "If-Match: $t2" --data '{"$policy":'"$PA"'}' "$B/v1/pe/1"

  say "[$p] two writers racing one ETag resolve to exactly one 204 + one 412"
  code "[$p] seed race/1" 201 -X PUT -H 'Content-Type: application/json' --data '{"v":"0"}' "$B/v1/race/1"
  local ret; ret="$(etag_of race/1)"
  local c1 c2 f1 f2
  f1="$RUN_DIR/cas-race1.$$"; f2="$RUN_DIR/cas-race2.$$"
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

  say "[$p] If-None-Match: * on object PUT is create-only (restact#182); racing first-creates resolve to one 201 + the rest 412"
  code "[$p] create-only PUT on absent → 201"   201 -X PUT -H 'Content-Type: application/json' -H 'If-None-Match: *' --data '{"v":"1"}' "$B/v1/co/1"
  code "[$p] create-only PUT on existing → 412" 412 -X PUT -H 'Content-Type: application/json' -H 'If-None-Match: *' --data '{"v":"2"}' "$B/v1/co/1"
  body "[$p] refused create-only left state"    '"v":"1"' "$B/v1/co/1"
  code "[$p] create-only blob PUT on absent → 201"   201 -X PUT -H 'Content-Type: application/octet-stream' -H 'If-None-Match: *' --data-binary 'first' "$B/v1/co/blob"
  code "[$p] create-only blob PUT on existing → 412" 412 -X PUT -H 'Content-Type: application/octet-stream' -H 'If-None-Match: *' --data-binary 'second' "$B/v1/co/blob"
  local cn=8 cdir ci cwin=0 cref=0 cc cpids=()
  cdir="$(mktemp -d "${TMPDIR:-/tmp}/cas-co.XXXXXX")"
  for ci in $(seq 1 "$cn"); do
    curl -gs -o /dev/null -w '%{http_code}' -X PUT -H 'Content-Type: application/json' -H 'If-None-Match: *' --data "{\"w\":\"w$ci\"}" "$B/v1/co/race" >"$cdir/$ci" &
    cpids+=("$!")
  done
  wait "${cpids[@]}"
  for ci in $(seq 1 "$cn"); do cc="$(cat "$cdir/$ci")"; case "$cc" in 201) cwin=$((cwin+1));; 412) cref=$((cref+1));; esac; done
  rm -rf "$cdir"
  [ "$cwin" = 1 ] && [ "$cref" = $((cn-1)) ] \
    && ok "[$p] $cn racing create-only PUTs: one 201, $((cn-1)) × 412" \
    || bad "[$p] racing create-only PUTs not 1×201 + $((cn-1))×412 — got $cwin×201, $cref×412"

  say "[$p] DELETE and GET join the one precondition rule (restact#182)"
  code "[$p] seed dl/1"                                   201 -X PUT -H 'Content-Type: application/json' --data '{"v":"keep"}' "$B/v1/dl/1"
  code "[$p] DELETE If-None-Match:* on existing → 412"    412 -X DELETE -H 'If-None-Match: *' "$B/v1/dl/1"
  body "[$p] the refused DELETE left the object"          '"v":"keep"' "$B/v1/dl/1"
  code "[$p] seed dl/blob"                                201 -X PUT -H 'Content-Type: application/octet-stream' --data-binary 'bytes' "$B/v1/dl/blob"
  local bet; bet="$(etag_of dl/blob)"
  [ -n "$bet" ] && ok "[$p] binary value carries an ETag ($bet)" || bad "[$p] no ETag on binary value"
  code "[$p] DELETE with the binary GET ETag → 204"       204 -X DELETE -H "If-Match: $bet" "$B/v1/dl/blob"
  code "[$p] GET If-Match on an absent object → 404"      404 -H 'If-Match: "x"' "$B/v1/dl/absent"
  code "[$p] GET If-None-Match:* on existing → 304"       304 -H 'If-None-Match: *' "$B/v1/dl/1"

  say "[$p] verb-tier CAS via obj.setAtIf"
  code "[$p] deploy cas:swap"   201 -X POST -H 'Content-Type: text/javascript' --data-binary "$CAS_SWAP"   "$B/v1/modules?verb=cas:swap&kind=action&lang=text/javascript&$WALL"
  code "[$p] deploy cas:append" 201 -X POST -H 'Content-Type: text/javascript' --data-binary "$CAS_APPEND" "$B/v1/modules?verb=cas:append&kind=action&lang=text/javascript&$WALL"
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

  # ── (6) verb-tier CAS under CONCURRENCY ────────────────────────────────────
  #
  # WHY THIS LEG EXISTS, AND WHY THE SUITE PASSED WITHOUT IT. Everything above
  # that races two writers races them on the DATA PLANE (HTTP PUT + If-Match),
  # which runs in the PARENT process on both legs — see the `say` line at the
  # bottom of this file, which is exactly right and is exactly the gap: the
  # parent's per-key stripe genuinely serializes those writers. `obj.setAtIf` is
  # not like that. It runs wherever the VERB runs, so under
  # RESTACT_ISOLATION=process it runs in the WORKER subprocess, on the far side of
  # a boundary where `InProcessCoordinator`'s stripes are process-local and
  # therefore void. One cell of the matrix was uncovered — verb-tier CAS,
  # concurrent, under isolation — and it is where the guarantee is false.
  say "[$p] verb-tier CAS under CONCURRENCY (obj.setAtIf runs where the VERB runs)"
  code "[$p] deploy cas:conc" 201 -X POST -H 'Content-Type: text/javascript' --data-binary "$CAS_CONC" "$B/v1/modules?verb=cas:conc&kind=action&lang=text/javascript&$WALL"
  local n=8 codes bad5xx=0 c
  codes="$(concurrent_posts cas:conc "$n" c)"
  for c in $codes; do case "$c" in 5*) bad5xx=$((bad5xx+1));; esac; done
  [ "$bad5xx" = 0 ] \
    && ok "[$p] $n concurrent obj.setAtIf invocations, no 5xx (codes: $codes)" \
    || bad "[$p] $bad5xx of $n concurrent invocations returned 5xx (codes: $codes) — a shared write_atomic temp name races into trap/ENOENT"
  local got missing="" i
  got="$(curl -gs "$B/v1/cas/conc")"
  # The list is stored as a JSON-encoded string, so the representation carries the
  # elements as `\"c1\"` — match the bare token, which is unique to this leg.
  for i in $(seq 1 "$n"); do case "$got" in *"c$i"*) ;; *) missing="$missing c$i";; esac; done
  [ -z "$missing" ] \
    && ok "[$p] all $n concurrent appends survived (no lost updates)" \
    || bad "[$p] lost appends:$missing — concurrent CAS writers overwrote each other"

  # The draft is normative here: a server advertising `atomic-conditional`
  # "guarantees that a single-resource If-Match check-and-write is performed as one
  # atomic compare-and-swap, so at most one of two concurrent conditional writers
  # to the same resource succeeds", and "a server MUST NOT claim a level it does
  # not provide". `object-cas` is the verb-tier form of the same guarantee, so two
  # concurrent `setAtIf` writers of ONE property must resolve to one winner.
  local s1 s2 sp1 sp2 sc1 sc2 spair
  s1="$RUN_DIR/cas-sw1.$$"; s2="$RUN_DIR/cas-sw2.$$"
  curl -gs -o /dev/null -w '%{http_code}' -X POST --data '{"exp":"B","val":"P"}' "$B/v1/cas:swap" >"$s1" & sp1=$!
  curl -gs -o /dev/null -w '%{http_code}' -X POST --data '{"exp":"B","val":"Q"}' "$B/v1/cas:swap" >"$s2" & sp2=$!
  wait "$sp1"; wait "$sp2"
  sc1="$(cat "$s1")"; sc2="$(cat "$s2")"; rm -f "$s1" "$s2"
  spair="$(printf '%s\n%s\n' "$sc1" "$sc2" | sort | tr '\n' ' ')"
  case "$spair" in
    "200 412 ") ok "[$p] at most one of two concurrent setAtIf writers succeeded ($sc1 $sc2)";;
    *) bad "[$p] concurrent setAtIf writers not {200,412} — got $sc1 $sc2; the advertised atomic-conditional/object-cas would then be a claim the server does not provide";;
  esac

  # ── (7) a write storm must not open a $policy gate ──────────────────────────
  #
  # `$policy` rides the same per-object state file as any other attribute, and its
  # degradation direction is OPEN: a torn file makes `get_attrs` fail, the executor
  # read sites swallow that with `unwrap_or_default()`, and
  # `object_policy_from_attrs` then answers `ObjectPolicy::default()` — public
  # read, OWNER delete. So a torn or lost `$policy` write silently restores the
  # permissions it was written to remove. Here the delete gate is closed to
  # `sub:nobody`; after the storm it must still be closed. A 204 would mean the
  # gate re-opened to the anonymous owner; a 404 would mean the object's state was
  # torn away. Both are failures.
  say "[$p] a concurrent write storm must not open a \$policy gate"
  code "[$p] PUT pol/conc with delete=sub:nobody" 201 -X PUT -H 'Content-Type: application/json' --data '{"a":"1","$policy":{"delete":["sub:nobody"]}}' "$B/v1/pol/conc"
  code "[$p] DELETE pol/conc denied" 403 -X DELETE "$B/v1/pol/conc"
  code "[$p] deploy pol:conc" 201 -X POST -H 'Content-Type: text/javascript' --data-binary "$POL_CONC" "$B/v1/modules?verb=pol:conc&kind=action&lang=text/javascript&$WALL"
  local pcodes pbad=0
  pcodes="$(concurrent_posts pol:conc "$n" g)"
  for c in $pcodes; do case "$c" in 5*) pbad=$((pbad+1));; esac; done
  [ "$pbad" = 0 ] \
    && ok "[$p] $n concurrent writes to the governed object, no 5xx (codes: $pcodes)" \
    || bad "[$p] $pbad of $n concurrent writes to the governed object returned 5xx (codes: $pcodes)"
  code "[$p] DELETE still denied after the storm" 403 -X DELETE "$B/v1/pol/conc"
}

say "Build host"
cargo build -p restactd >/dev/null 2>&1 || { echo "host build failed"; exit 2; }
[ -f "$JS_RUNNER" ] || { echo "skip: JS runner not built (scripts/build-js-runner.sh)"; exit 0; }

say "Discovery advertises the ADR-0061 feature tokens"
start_host || exit 1
body "discovery advertises atomic-conditional" '"atomic-conditional"' "$B/.well-known/restact"
body "discovery advertises object-cas"         '"object-cas"'         "$B/.well-known/restact"
# The base level string is unchanged — the guarantee is a feature token, not a level bump.
body "consistency level still conditional"     '"consistency":"conditional"' "$B/.well-known/restact"
matrix "inproc"

# PROVENANCE — keep this note. The `say` line below has always been correct about
# the data plane, and that correctness is exactly why the cross-process write
# defect survived this suite: every pre-existing concurrency assertion on this leg
# exercises the parent-side data plane, where the in-process lock really does
# serialize writers. Nothing exercised a write performed by the WORKER, which is
# where the lock does not exist. Legs (6) and (7) inside `matrix` are that cell.
say "Under process isolation (the data plane runs in the parent — lock still serializes)"
start_host RESTACT_ISOLATION=process || exit 1
matrix "isolation"

say "Results: $PASS passed, $FAIL failed"
[ "$FAIL" = 0 ] || exit 1
