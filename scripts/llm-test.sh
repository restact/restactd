#!/usr/bin/env bash
# shellcheck disable=SC1091,SC2015  # sourced libs are not followed; `cond && ok || bad` is the suites' idiom (ok never fails)
# Port knob + port-scoped cleanup: RESTACT_TEST_PORT, default 8080.
. "$(dirname "${BASH_SOURCE[0]}")/lib/test-host.sh"; test_host_preflight
. "$(dirname "${BASH_SOURCE[0]}")/lib/run-dir.sh"
# The `llm` capability end to end against a stub `anthropic-messages/v1` provider on loopback (ADR-0095): what a
# completion reports when the provider's reply holds blocks that are not text. No real provider and no real key.
#
# The host has HS256 auth, a file secrets mount, the connector prefix and a loopback egress allowlist entry. The stub
# picks its reply by the last user message. Per tier, a JavaScript verb and a Python verb deployed with `llm=allow`:
#   text       one text block                            -> dropped-content false, stop-reason end
#   tool       text, tool_use, text                      -> dropped-content true, the text blocks joined, stop-reason other
#   cut        text, tool_use, text, stopped at the cap  -> dropped-content true, stop-reason max-tokens
#   denied     the same verb without `llm=allow` gets 403 and the provider is not called
# In-process only: `llm.complete` is refused under RESTACT_ISOLATION=process.
# Needs both runners (RESTACT_REQUIRE_JS=1 / RESTACT_REQUIRE_PY=1 fail without them).
set -u

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT" || exit 2
TC="$(rustup which cargo 2>/dev/null)"; TC="${TC%/*}"  # the pinned toolchain (rust-toolchain.toml), any host triple
[ -d "$TC" ] && export PATH="$TC:$HOME/.cargo/bin:$PATH"
command -v python3 >/dev/null 2>&1 || { echo "this test needs python3 for the provider stub"; exit 2; }

B=localhost:$RESTACT_TEST_PORT
# Refuse before the cleanup trap is set, so a host this suite did not start is neither used nor stopped.
curl -sf "$B/healthz" >/dev/null 2>&1 && { echo "error: a host already answers on :$RESTACT_TEST_PORT; pick a free RESTACT_TEST_PORT" >&2; exit 2; }
JA='Content-Type: application/json'
JS_RUNNER=examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm
PY_RUNNER=examples/py-runner/target/wasm32-wasip2/release/py_runner.wasm
SECRET="llm-suite-secret-$$-padding-to-32-bytes"
PROVIDER_CRED="llm-suite-fixture-credential"
CONN=ws/1/connectors/llm; KEYREF=ws/1/secrets/llmkey
# shellcheck disable=SC2016  # `$policy` is a literal member name
OWN='"$policy":{"read":["owner"],"write":["owner"],"delete":["owner"]}'
PASS=0; FAIL=0; SKIPPED=0; HOST=; STUB=; run_dir_init llm; LOG="$RUN_DIR/host.log"; SEEN="$RUN_DIR/stub.log"

say() { printf '\033[1;34m==>\033[0m %s\n' "$*"; }
ok()  { PASS=$((PASS+1)); printf '  \033[32mPASS\033[0m %s\n' "$*"; }
bad() { FAIL=$((FAIL+1)); printf '  \033[31mFAIL\033[0m %s\n' "$*"; }
skip() { SKIPPED=$((SKIPPED+1)); printf '  \033[33mSKIP\033[0m %s\n' "$*"; }
chk() { [ "$2" = "$3" ] && ok "$1" || bad "$1: wanted '$3', got '$2'"; }
# chk_code NAME GOT WANT: as chk, showing the answer's body on a mismatch.
chk_code() { [ "$2" = "$3" ] && ok "$1" || bad "$1: wanted $3, got $2: $(head -c 300 "$RUN_DIR/out")"; }

stop_host() { [ -n "$HOST" ] && { kill "$HOST" 2>/dev/null; wait "$HOST" 2>/dev/null; }; HOST=; test_host_kill_port; }
cleanup() { local rc=$?; stop_host; [ -n "$STUB" ] && { kill "$STUB" 2>/dev/null; wait "$STUB" 2>/dev/null; }; run_dir_finish "$rc"; }
trap cleanup EXIT

TIERS=
if [ -f "$JS_RUNNER" ]; then TIERS="js"
elif [ "${RESTACT_REQUIRE_JS:-0}" = 1 ]; then bad "JS runner not built but RESTACT_REQUIRE_JS=1 (scripts/build-js-runner.sh)"
else skip "JavaScript: runner not built (scripts/build-js-runner.sh)"; fi
if [ -f "$PY_RUNNER" ]; then TIERS="$TIERS py"
elif [ "${RESTACT_REQUIRE_PY:-0}" = 1 ]; then bad "Python runner not built but RESTACT_REQUIRE_PY=1 (scripts/build-py-runner.sh)"
else skip "Python: runner not built (scripts/build-py-runner.sh)"; fi

say "Build host"
cargo build -p restactd --quiet || { echo "build failed"; exit 2; }

say "Start the provider stub"
cat > "$RUN_DIR/stub.py" <<'PYEOF'
import http.server, json, socket, sys
SEEN, CRED = sys.argv[1], sys.argv[2]
TEXT = lambda s: {"type": "text", "text": s}
TOOL = {"type": "tool_use", "id": "tu_1", "name": "lookup", "input": {"q": "x"}}
REPLIES = {
    "text": ([TEXT("only text")], "end_turn"),
    "tool": ([TEXT("before "), TOOL, TEXT("after")], "tool_use"),
    "cut": ([TEXT("before "), TOOL, TEXT("after")], "max_tokens"),
}
class H(http.server.BaseHTTPRequestHandler):
    def do_POST(self):
        req = json.loads(self.rfile.read(int(self.headers.get("content-length") or 0)))
        case = req["messages"][-1]["content"]  # the host sends the content as a string
        cred = "cred-ok" if self.headers.get("x-api-key") == CRED else "cred-bad"
        with open(SEEN, "a") as f:
            f.write("%s %s %s\n" % (self.path, case, cred))
        content, stop = REPLIES[case]
        body = json.dumps({"id": "msg_1", "type": "message", "role": "assistant", "content": content, "model": req["model"],
                           "stop_reason": stop, "usage": {"input_tokens": 5, "output_tokens": 3}}).encode()
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)
    def log_message(self, *a): pass
# Bind the address family `localhost` resolves to first, which is the one the host dials.
info = socket.getaddrinfo("localhost", 0, type=socket.SOCK_STREAM)[0]
class Server(http.server.HTTPServer):
    address_family = info[0]
httpd = Server((info[4][0], 0), H)
print(httpd.server_address[1], flush=True)
httpd.serve_forever()
PYEOF
: > "$SEEN"
python3 "$RUN_DIR/stub.py" "$SEEN" "$PROVIDER_CRED" >"$RUN_DIR/stub.port" 2>"$RUN_DIR/stub.err" &
STUB=$!
for _ in $(seq 1 100); do [ -s "$RUN_DIR/stub.port" ] && break; sleep 0.1; done
STUB_PORT="$(head -1 "$RUN_DIR/stub.port")"
[ -n "$STUB_PORT" ] || { echo "the provider stub failed to start"; exit 2; }

say "Start the host (in-process)"
mkdir -m 700 "$RUN_DIR/sec"; printf '{}' >"$RUN_DIR/sec/secrets.json"; chmod 600 "$RUN_DIR/sec/secrets.json"
env RESTACT_DATA_DIR="$RUN_DIR/data" RESTACT_JWT_SECRET="$SECRET" RESTACT_JS_RUNNER_WASM="$JS_RUNNER" RESTACT_PY_RUNNER_WASM="$PY_RUNNER" \
  RESTACT_SECRETS_URL="file:$RUN_DIR/sec/secrets.json" RESTACT_SECRETS_MOUNT='ws/{ws}/secrets/{name}' \
  RESTACT_EGRESS_CONNECTOR_PREFIX='ws/{ws}/connectors' RESTACT_EGRESS_ALLOW="localhost:$STUB_PORT" RESTACT_EGRESS_ALLOW_LOOPBACK=1 \
  ./target/debug/restactd >"$LOG" 2>&1 &
HOST=$!
test_host_adopt "$HOST" "$RESTACT_TEST_PORT" 2>/dev/null || true
up=0
for _ in $(seq 1 600); do
  curl -sf "$B/healthz" >/dev/null 2>&1 && { up=1; break; }
  kill -0 "$HOST" 2>/dev/null || break
  sleep 0.1
done
[ "$up" = 1 ] || { echo "host failed to start:"; tail -5 "$LOG"; exit 1; }
AH=(-H "Authorization: Bearer $(RESTACT_JWT_SECRET="$SECRET" ./target/debug/restactd token mint --sub alice)")

code() { curl -gs -o "$RUN_DIR/out" -w '%{http_code}' "${AH[@]}" "$@"; }
say "Seed the connector, its budget and its credential"
chk_code "budget state" "$(code -X PUT -H "$JA" "$B/act/ws/1/budget/state" \
  -d '{'"$OWN"',"totals":"{\"periodStart\":\"0\",\"nextLedgerSeq\":\"1\"}"}')" 201
chk_code "connector" "$(code -X PUT -H "$JA" "$B/act/$CONN" \
  -d '{'"$OWN"',"kind":"llm","provider":"anthropic-messages/v1","destination":"{\"host\":\"localhost\",\"port\":\"'"$STUB_PORT"'\",\"tls\":\"required\"}","secretRefs":"[\"'"$KEYREF"'\"]","models":"{\"default\":\"stub-model\",\"allowed\":[\"stub-model\"]}","budget":"ws/1/budget"}')" 201
chk_code "credential reference" "$(code -X PUT -H "$JA" "$B/act/$KEYREF" -d '{'"$OWN"',"connectors":"[\"'"$CONN"'\"]"}')" 201
chk_code "credential sealed" "$(code -X POST -H "$JA" "$B/act/$KEYREF:seal" -d '{"value":"'"$PROVIDER_CRED"'"}')" 200

field() { python3 -c 'import json,sys; v=json.load(open(sys.argv[1])).get(sys.argv[2]); print(json.dumps(v))' "$RUN_DIR/out" "$1" 2>/dev/null || echo "unreadable: $(head -c 300 "$RUN_DIR/out")"; }

# reply TIER CASE TEXT DROPPED STOP: one completion through the tier's verb.
reply() {
  chk_code "[$1] $2: the verb answers" "$(code -X POST --data-binary "$2" "$B/act/llmt/$1:ask")" 200
  chk "[$1] $2: text" "$(field text)" "\"$3\""
  chk "[$1] $2: dropped content" "$(field dropped)" "$4"
  chk "[$1] $2: stop reason" "$(field stop)" "\"$5\""
}

for t in $TIERS; do
  say "Tier: $t"
  if [ "$t" = js ]; then
    lang=text/javascript
    cat >"$RUN_DIR/src" <<EOF
function invoke(i) {
  const r = llm.complete({ connector: "$CONN", messages: [{ role: "user", content: i }] });
  return JSON.stringify({ text: r.text, dropped: r.droppedContent, stop: r.stopReason });
}
EOF
  else
    lang=text/x-python
    cat >"$RUN_DIR/src" <<EOF
def invoke(i):
    r = llm.complete({"connector": "$CONN", "messages": [{"role": "user", "content": i}]})
    return {"text": r.text, "dropped": r.dropped_content, "stop": r.stop_reason}
EOF
  fi
  # Under strict object binding a verb is deployed on an object that exists.
  chk_code "[$t] the verb's object" "$(code -X PUT -H "$JA" "$B/act/llmt/$t" -d '{}')" 201
  dep="$B/act/modules?kind=action&lang=$lang&object=deny&compose=deny&event=deny&wall_ms=30000"
  chk_code "[$t] deploy with llm=allow" "$(code -X POST -H "Content-Type: $lang" --data-binary @"$RUN_DIR/src" "$dep&verb=llmt/$t:ask&llm=allow")" 201
  chk_code "[$t] deploy without the grant" "$(code -X POST -H "Content-Type: $lang" --data-binary @"$RUN_DIR/src" "$dep&verb=llmt/$t:nogrant")" 201
  : > "$SEEN"
  reply "$t" text "only text" false end
  reply "$t" tool "before after" true other
  reply "$t" cut "before after" true max-tokens
  want="$(printf '/v1/messages %s cred-ok\n' text tool cut)"
  chk "[$t] the provider saw the three calls, each with the sealed credential" "$(cat "$SEEN")" "$want"
  chk_code "[$t] without llm=allow the call is refused" "$(code -X POST --data-binary text "$B/act/llmt/$t:nogrant")" 403
  chk "[$t] and the provider is not called" "$(cat "$SEEN")" "$want"
done

printf '\n\033[1;34m==>\033[0m Results: \033[32m%d passed\033[0m, \033[31m%d failed\033[0m, %d skipped\n' "$PASS" "$FAIL" "$SKIPPED"
[ "$FAIL" -eq 0 ]
