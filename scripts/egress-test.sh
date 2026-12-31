#!/usr/bin/env bash
# Mediated outbound calls (ADR-0094): the black-box suite.
#
# The host mints NO HTTP route for egress by design — D2's Context reason 2 —
# so the surface is embedder-facing and this suite drives it through the demo
# embedder route `POST /demo/egress` that `configure_host` registers under
# RESTACT_DEMO_NATIVE (host/src/lib.rs), which is also the worked example of what
# such a route looks like.
#
# Runs the host with an HS256 secret, a durable data dir, a file secrets backend
# (ADR-0087), and the egress feature configured against a loopback origin stub,
# on BOTH executor backends (in-process and RESTACT_ISOLATION=process, ADR-0019):
#   (1) discovery advertises `mediated-egress` only when RESTACT_EGRESS_ALLOW is
#       configured — and the secrets backend alone advertises no egress (the D8 asymmetry);
#       and POST /demo/egress is itself ABSENT without RESTACT_DEMO_NATIVE (M6);
#   (2) the D8 interlock: RESTACT_EGRESS_ALLOW without a secrets backend, and
#       without RESTACT_EGRESS_CONNECTOR_PREFIX, each REFUSE to boot (bounded by
#       `timeout`, since a broken interlock BOOTS and blocks forever, I3);
#   (3) the creating-write rule (ADR-0094 D1 rule 1): a create under the declared
#       connector prefix without an owner-only `$policy` is refused 422, with
#       one is admitted, and an update is untouched;
#   (4) a full credentialed round trip: a governed connector + a bound
#       secret bound back to it, spliced host-side into the origin's
#       Authorization header — the origin stub proves it RECEIVED the value while
#       the caller's response and the host's own log never contain it (D7); AND
#       an ECHOING origin's laundering attempt is caught live by the D7.1 scrub
#       (I2) — the positive-control pair, `$MARKER` absent + `[redacted:secret]`
#       present, so the assertion dies with the mechanism;
#   (4b) a verb's own writes meet the same rules inside a worker: a create under the connector prefix is
#       refused, and so are a change and a delete of a connector the caller owns, on both backends (the parent hands a
#       worker the resolved prefix, never the setting) and at the atomic level, and nothing a verb writes or reads
#       reaches a secret;
#   (4c) a secret's own `write` grant lets a caller store a value and a list without `read`, under a marked anchor
#       too; no grant, and an anchor's inherited grant alone, answer as at a name nobody uses;
#   (5) refusals by name: a caller-planted `${secret:` placeholder, a redirect
#       the origin itself answers with (reachable, under `pathPrefixes`, M1), a
#       path outside `pathPrefixes`, an unreadable connector;
#   (6) a member the host needs with a value the caller may not read, stored, default or inherited, refuses the
#       call; the answer does not name the member, the host's log does.
# Run from the repo root:  ./scripts/egress-test.sh
set -u

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"
TC="$(rustup which cargo 2>/dev/null)"; TC="${TC%/*}"  # the pinned toolchain (rust-toolchain.toml), any host triple
[ -d "$TC" ] && export PATH="$TC:$HOME/.cargo/bin:$PATH"
command -v openssl >/dev/null 2>&1 || { echo "this test needs openssl to mint JWTs"; exit 2; }
command -v python3 >/dev/null 2>&1 || { echo "this test needs python3 for the origin stub"; exit 2; }

SECRET="egress-secret-$$-padding-to-32-bytes"
# `RESTACT_TEST_PORT` when set, else a free port rather than the host's default 8080: this suite already needs a
# second listener (the origin stub), and a machine running anything on 8080
# (a k3d load balancer, another suite) would otherwise fail at boot with
# "Address already in use" rather than on an assertion. `RESTACT_BIND` is the
# host's own knob for exactly this.
PORT=${RESTACT_TEST_PORT:-$(python3 -c 'import socket; s=socket.socket(); s.bind(("127.0.0.1",0)); print(s.getsockname()[1]); s.close()')}
B=localhost:$PORT
JA='Content-Type: application/json'
PASS=0; FAIL=0
ok()   { PASS=$((PASS+1)); echo "ok    $1"; }
bad()  { FAIL=$((FAIL+1)); echo "FAIL  $1"; }
chk()  { if [ "$2" = "$3" ]; then ok "$1"; else bad "$1 (want '$3', got '$2')"; fi; }
has()  { case "$2" in *"$3"*) ok "$1";; *) bad "$1 (no '$3' in: $(echo "$2" | head -c 200))";; esac; }
hasnt(){ case "$2" in *"$3"*) bad "$1 (found '$3')";; *) ok "$1";; esac; }
# B-2: a LINE-ANCHORED regex match, for the exact
# `egress-audit:` grammar ADR-0100 D3 pins — not the substring `has` above
# uses, which stays green through a wrapped-in-Debug-quotes line, an extra
# space, or a reordered field. Matched against the WHOLE multi-line log text;
# grep's `^`/`$` anchor each line independently.
reHas(){ if printf '%s\n' "$2" | grep -Eq "$3"; then ok "$1"; else bad "$1 (no line in the host log matched /$3/)"; fi; }

# ---- JWT minting (the house idiom) -----------------------------------------
b64() { openssl base64 -A | tr '+/' '-_' | tr -d '='; }
jwt() {
  h=$(printf '{"alg":"HS256","typ":"JWT"}' | b64)
  p=$(printf '{"sub":"%s","exp":%s}' "$1" "$(( $(date +%s) + 86400 ))" | b64)
  s=$(printf '%s.%s' "$h" "$p" | openssl dgst -sha256 -hmac "$SECRET" -binary | b64)
  printf '%s.%s.%s' "$h" "$p" "$s"
}
ALICE=$(jwt alice); BOB=$(jwt bob); CAROL=$(jwt carol); DAVE=$(jwt dave); MALLORY=$(jwt mallory)

MARKER="PLANTED-SUITE-MARKER-0123456789a"

. "$(dirname "${BASH_SOURCE[0]}")/lib/run-dir.sh"
# The isolation legs boot under RESTACT_ISOLATION=process; macOS has no Landlock, so the shared rule passes `off` there.
. "$(dirname "${BASH_SOURCE[0]}")/lib/confinement-default.sh"
confinement_apply
run_dir_init egress
HOST_PID=""
stop_host() { [ -n "$HOST_PID" ] && kill "$HOST_PID" 2>/dev/null; wait "$HOST_PID" 2>/dev/null; HOST_PID=""; }
cleanup() { local rc=$?; stop_host; kill "${ORIGIN_PID:-}" 2>/dev/null; wait "${ORIGIN_PID:-}" 2>/dev/null; run_dir_finish "$rc"; }
trap cleanup EXIT

# ---- the loopback origin stub ----------------------------------------------
ORIGIN_LOG="$RUN_DIR/origin.log"; ORIGIN_PORT=""
cat > "$RUN_DIR/origin.py" <<'PYEOF'
import http.server, socketserver, sys, threading
LOG = sys.argv[1]
class H(http.server.BaseHTTPRequestHandler):
    def _log_request(self):
        with open(LOG, "a") as f:
            f.write(self.requestline + "\n")
            for k, v in self.headers.items():
                f.write(f"{k}: {v}\n")
            n = int(self.headers.get("content-length") or 0)
            if n:
                f.write(self.rfile.read(n).decode("utf-8", "replace") + "\n")
    def do_GET(self):
        self._log_request()
        # M1 (fix round 2): under /v1, so it is REACHABLE — the connector's
        # own pathPrefixes is ["/v1"], and a bare /redirect (outside it) was
        # refused before the origin ever heard from it, making this branch
        # dead code the suite's own header claimed was exercised.
        if self.path.startswith("/v1/redirect"):
            self.send_response(302); self.send_header("Location", "https://evil.example.net/x")
            self.send_header("Content-Length", "0"); self.end_headers(); return
        # I2 (fix round 2): echoes the spliced credential back as the WHOLE
        # response body — the D7 laundering attempt the suite's own header
        # (item 4) claimed to check but never actually reached, because the
        # ORIGINAL stub answered a fixed body that never contained anything
        # the caller sent.
        if self.path.startswith("/v1/echo"):
            auth = self.headers.get("Authorization", "").encode()
            self.send_response(200); self.send_header("Content-Type", "text/plain")
            self.send_header("Content-Length", str(len(auth))); self.end_headers()
            self.wfile.write(auth); return
        body = b'{"origin":"ok"}'
        self.send_response(200); self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.send_header("Set-Cookie", "sess=leak"); self.end_headers()
        self.wfile.write(body)
    do_POST = do_GET
    def log_message(self, *a): pass
# Bind on the address family `localhost` resolves to FIRST — which is what the
# host's own resolver will pin (`::1` before `127.0.0.1` on many boxes). Binding
# 127.0.0.1 unconditionally makes the connector unreachable there.
import socket
info = socket.getaddrinfo("localhost", 0, type=socket.SOCK_STREAM)[0]
class Server(socketserver.TCPServer):
    address_family = info[0]
    allow_reuse_address = True
with Server((info[4][0], 0), H) as httpd:
    print(httpd.server_address[1], flush=True)
    httpd.serve_forever()
PYEOF
python3 "$RUN_DIR/origin.py" "$ORIGIN_LOG" > "$ORIGIN_LOG.port" 2>/dev/null &
ORIGIN_PID=$!
for _ in $(seq 1 40); do
  ORIGIN_PORT=$(head -1 "$ORIGIN_LOG.port" 2>/dev/null | tr -d '\n')
  [ -n "$ORIGIN_PORT" ] && break
  sleep 0.2
done
[ -n "$ORIGIN_PORT" ] || { echo "origin stub failed to start"; exit 2; }
echo "origin stub on 127.0.0.1:$ORIGIN_PORT"

cargo build -p restactd --quiet || { echo "build failed"; exit 2; }
HOST_BIN="$ROOT/target/debug/restactd"

DATA=""; SECRETS=""; HOST_PID=""; HOST_LOG=""
start_host() { # $1 = extra env assignments (as a string), $2 = isolation
  HDIR=$(mktemp -d "$RUN_DIR/host.XXXXXX"); DATA="$HDIR/data"; SECRETS="$HDIR/sec/secrets.json"
  mkdir -p "$DATA" "$(dirname "$SECRETS")"; chmod 700 "$(dirname "$SECRETS")"
  printf '{}' > "$SECRETS"; chmod 600 "$SECRETS"
  HOST_LOG="$HDIR/host.log"
  env RESTACT_BIND="127.0.0.1:$PORT" RESTACT_JWT_SECRET="$SECRET" RESTACT_DATA_DIR="$DATA" \
      RESTACT_DEMO_NATIVE=1 RESTACT_POLICY_INHERITANCE=1 RESTACT_JS_RUNNER_WASM="$JS_RUNNER" \
      RESTACT_SECRETS_URL="file:$SECRETS" \
      $1 ${2:+RESTACT_ISOLATION=process} \
      "$HOST_BIN" >"$HOST_LOG" 2>&1 &
  HOST_PID=$!
  for _ in $(seq 1 60); do
    curl -sf "http://$B/.well-known/restact" >/dev/null 2>&1 && return 0
    sleep 0.25
  done
  return 1
}

JS_RUNNER="$ROOT/examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm"
EGRESS_ENV="RESTACT_EGRESS_ALLOW=localhost:$ORIGIN_PORT RESTACT_EGRESS_ALLOW_LOOPBACK=1 RESTACT_EGRESS_CONNECTOR_PREFIX=ws/{ws}/connectors"

# ---- (2) the D8 interlock: both halves are FATAL ----------------------------
# I3 (fix round 2): EXECUTED — under a mutation that disables the interlock,
# the host BOOTS instead of refusing, and `out=$(env … "$HOST_BIN" 2>&1)`
# blocks forever on the still-open pipe (nothing here ever kills a host that
# doesn't exit on its own). In CI that burns the whole job's timeout instead
# of reporting the regression this cell exists to catch. `timeout 10` bounds
# it; `chk` already fails on anything but rc 1 (including 124, timeout's own
# exit code for "the command was killed"), so no separate check is needed —
# the comment says so because it is easy to assume a `timeout` wrapper alone
# is a fix without also confirming the existing assertion still catches it.
IPORT=$(python3 -c 'import socket; s=socket.socket(); s.bind(("127.0.0.1",0)); print(s.getsockname()[1]); s.close()')
[ -n "${RESTACT_TEST_PORT:-}" ] && IPORT=$((RESTACT_TEST_PORT + 1))
out=$(timeout 10 env RESTACT_BIND="127.0.0.1:$IPORT" RESTACT_EGRESS_ALLOW="example.com:443" \
      RESTACT_EGRESS_CONNECTOR_PREFIX='ws/{ws}/connectors' "$HOST_BIN" 2>&1); rc=$?
chk "interlock: allowlist without a secrets backend refuses to boot" "$rc" "1"
has "interlock: and names the setting" "$out" "RESTACT_SECRETS_URL"
SEC2="$(mktemp -d "$RUN_DIR/sec2.XXXXXX")/s.json"; mkdir -p "$(dirname "$SEC2")"; chmod 700 "$(dirname "$SEC2")"
printf '{}' > "$SEC2"; chmod 600 "$SEC2"
out=$(timeout 10 env RESTACT_BIND="127.0.0.1:$IPORT" RESTACT_EGRESS_ALLOW="example.com:443" \
      RESTACT_SECRETS_URL="file:$SEC2" "$HOST_BIN" 2>&1); rc=$?
chk "interlock: allowlist without a connector prefix refuses to boot" "$rc" "1"
has "interlock: and names the prefix" "$out" "RESTACT_EGRESS_CONNECTOR_PREFIX"
out=$(timeout 10 env RESTACT_BIND="127.0.0.1:$IPORT" RESTACT_EGRESS_ALLOW="127.0.0.1:9" \
      RESTACT_SECRETS_URL="file:$SEC2" \
      RESTACT_EGRESS_CONNECTOR_PREFIX='ws/{ws}/connectors' "$HOST_BIN" 2>&1); rc=$?
chk "interlock: a loopback entry without the acknowledgement refuses to boot" "$rc" "1"
has "interlock: and names the acknowledgement" "$out" "RESTACT_EGRESS_ALLOW_LOOPBACK"

put() { curl -s -w ' HTTP:%{http_code}' -X PUT "http://$B/act/$1" -H "$JA" -H "Authorization: Bearer $2" -d "$3"; }
# secret NAME BEARER [JSON]: a PUT with the body, else a GET.
secret() {
  if [ $# -ge 3 ]; then curl -s -w ' HTTP:%{http_code}' -X PUT "http://$B/secrets/$1" -H "$JA" -H "Authorization: Bearer $2" -d "$3"
  else curl -s -w ' HTTP:%{http_code}' "http://$B/secrets/$1" -H "Authorization: Bearer $2"; fi
}
deploy() { # ROUTE JS-STATEMENTS
  local r; r=$(curl -gs -w ' HTTP:%{http_code}' -X POST "http://$B/act/modules?verb=$1&kind=action&exec=public&lang=text/javascript&wall_ms=30000" \
    -H 'Content-Type: text/javascript' -H "Authorization: Bearer $ALICE" --data-binary "function invoke(i){ $2; return 'ok'; }")
  case "$r" in *HTTP:201) ;; *) bad "$LABEL: deploy of $1: $r" ;; esac
}

# Alice runs verbs that change and delete her connector ws/1/connectors/api: each is refused by code and the record stays.
verbs_leave_the_connector() {
  local v resp before after api="http://$B/act/ws/1/connectors/api"
  deploy ws/1/vp:rewrite 'obj.setAt("ws/1/connectors/api","pathPrefixes","[\"/other\"]")'
  deploy ws/1/vp:drop 'obj.deleteAt("ws/1/connectors/api")'
  before=$(curl -si "$api" -H "Authorization: Bearer $ALICE" | tr -d '\r' | grep -i '^etag:')
  has "$LABEL: control: the connector has an ETag" "$before" '"'
  for v in rewrite drop; do
    resp=$(curl -gs -w ' HTTP:%{http_code}' -X POST "http://$B/act/ws/1/vp:$v" -H "Authorization: Bearer $ALICE")
    has "$LABEL: a verb's $v of its caller's connector is refused" "$resp" '"restact_code":"connector-birth-ungoverned"'
    has "$LABEL: ... with status 422 ($v)" "$resp" "HTTP:422"
    after=$(curl -si "$api" -H "Authorization: Bearer $ALICE" | tr -d '\r' | grep -i '^etag:')
    chk "$LABEL: ... and the connector is unchanged ($v)" "$after" "$before"
  done
}

for ISO in "" "process"; do
  LABEL="in-process"; [ -n "$ISO" ] && LABEL="process-isolation"
  echo "--- $LABEL ---"

  # ---- (1) the D8 asymmetry: a secrets backend alone advertises no egress --
  start_host "" "$ISO" || { bad "$LABEL: host with a secrets backend only failed to start"; continue; }
  disc=$(curl -s "http://$B/.well-known/restact")
  hasnt "$LABEL: the secrets backend alone advertises no mediated-egress" "$disc" '"mediated-egress"'
  has   "$LABEL: ... while secrets-management is advertised" "$disc" '"secrets-management"'
  # With the egress feature off the demo route is one the server does not serve, so it answers the
  # core's 404 `not-found`; `mediated-egress-unavailable` is not a code any host mints.
  # The handler's own 404 equals the unrouted-path 404, so the positive control is a request the
  # handler answers differently: no `connector=` is its own 400 `route-error`, which proves the
  # route is mounted (RESTACT_DEMO_NATIVE=1) and reached.
  ctl_body=$(curl -s -X POST "http://$B/demo/egress")
  ctl_code=$(curl -s -o /dev/null -w '%{http_code}' -X POST "http://$B/demo/egress")
  chk   "$LABEL: positive control: /demo/egress without connector= is 400" "$ctl_code" "400"
  has   "$LABEL: ... named route-error" "$ctl_body" "route-error"
  off_body=$(curl -s -X POST "http://$B/demo/egress?connector=x&target=%2F")
  off_code=$(curl -s -o /dev/null -w '%{http_code}' -X POST "http://$B/demo/egress?connector=x&target=%2F")
  chk   "$LABEL: /demo/egress with egress off is 404" "$off_code" "404"
  has   "$LABEL: ... named not-found" "$off_body" "not-found"
  hasnt "$LABEL: ... never mediated-egress-unavailable" "$off_body" "mediated-egress-unavailable"
  stop_host

  # M6 (fix round 2): the egress feature configured but WITHOUT
  # RESTACT_DEMO_NATIVE — POST /demo/egress is new public-ish surface that
  # performs a CREDENTIALED outbound call, and round 1 had no test proving it
  # is absent without its gate (`start_host` hard-codes RESTACT_DEMO_NATIVE=1,
  # so no round-1 boot ever omitted it). `RESTACT_DEMO_NATIVE=` (empty, last
  # on the `env` line) overrides the earlier `=1` — `env`'s own last-wins
  # semantics on a repeated key.
  start_host "$EGRESS_ENV RESTACT_DEMO_NATIVE=" "$ISO" \
    || { bad "$LABEL: host without RESTACT_DEMO_NATIVE failed to start"; continue; }
  code=$(curl -s -o /dev/null -w '%{http_code}' -X POST "http://$B/demo/egress?connector=x&target=%2F")
  chk "$LABEL: POST /demo/egress is ABSENT without RESTACT_DEMO_NATIVE" "$code" "404"
  stop_host

  start_host "$EGRESS_ENV" "$ISO" || { bad "$LABEL: configured host failed to start"; continue; }
  disc=$(curl -s "http://$B/.well-known/restact")
  has "$LABEL: configured -> mediated-egress advertised" "$disc" '"mediated-egress"'

  # ---- (3) the creating-write rule ----------------------------------------
  code=$(curl -s -o /dev/null -w '%{http_code}' -X PUT "http://$B/act/ws/1/connectors/nogov" \
    -H "$JA" -H "Authorization: Bearer $ALICE" -d '{"k":"v"}')
  chk "$LABEL: a create under the prefix with no \$policy is refused" "$code" "422"
  body=$(curl -s -X PUT "http://$B/act/ws/1/connectors/nogov2" -H "$JA" \
    -H "Authorization: Bearer $ALICE" \
    -d '{"$policy":{"read":["owner"],"write":["owner","role:ops"],"delete":["owner"]}}')
  has "$LABEL: ... and names the rule" "$body" "connector-birth-ungoverned"
  code=$(curl -s -o /dev/null -w '%{http_code}' -X PUT "http://$B/act/ws/1/plain/thing" \
    -H "$JA" -H "Authorization: Bearer $ALICE" -d '{"k":"v"}')
  chk "$LABEL: the same create OUTSIDE the prefix is ordinary" "$code" "201"

  # ---- a creating write of a secret may not carry a policy broader than owner-only ----
  # 400 invalid-input and the secret is never created. The controls (an owner-only policy, then no policy) are
  # created, and a broader policy on an object is ordinary.
  i=0
  for pol in '{"read":["public"],"write":["owner"],"delete":["owner"]}' \
             '{"read":["owner","sub:bob"],"write":["owner"],"delete":["owner"]}' \
             '{"read":["owner"],"write":["owner","sub:bob"],"delete":["owner"]}'; do
    i=$((i+1))
    resp=$(secret "ws/1/bp-$i" "$ALICE" "{\"\$policy\":$pol}")
    has "$LABEL: a broader \$policy on a creating write ($i) is 400" "$resp" "HTTP:400"
    has "$LABEL: ... invalid-input ($i)" "$resp" "invalid-input"
    has "$LABEL: ... and creates nothing ($i)" "$(secret "ws/1/bp-$i" "$ALICE")" "HTTP:404"
  done
  BRD='{"$policy":{"read":["public"],"write":["owner"],"delete":["owner"]}}'
  OWN='{"$policy":{"read":["owner"],"write":["owner"],"delete":["owner"]}}'
  has "$LABEL: a value alone creates a secret" "$(secret ws/1/bp-value "$ALICE" '{"value":"sk-test-birth-probe"}')" "HTTP:201"
  has "$LABEL: ... born owner-only" "$(secret ws/1/bp-value "$BOB")" "HTTP:404"
  has "$LABEL: control: an owner-only policy on a creating write stands" "$(secret ws/1/bp-ctl-owner "$ALICE" "$OWN")" "HTTP:201"
  has "$LABEL: control: a create with neither value nor policy is admitted" "$(secret ws/1/bp-ctl-none "$ALICE" '{"connectors":[]}')" "HTTP:201"
  has "$LABEL: ... and is born owner-only" "$(secret ws/1/bp-ctl-none "$BOB")" "HTTP:404"
  # A caller who may not read a stored secret gets the answer a free name gives: the same 400 for a
  # broader policy, and 404 for an owner-only one, so the refusal does not tell which names exist.
  has "$LABEL: a non-reader's broader policy at a stored secret is 400" "$(secret ws/1/bp-ctl-none "$BOB" "$BRD")" "HTTP:400"
  has "$LABEL: ... the same as at a free name" "$(secret ws/1/bp-oracle-absent "$BOB" "$BRD")" "HTTP:400"
  has "$LABEL: a non-reader's owner-only policy at a stored secret is 404" "$(secret ws/1/bp-ctl-none "$BOB" "$OWN")" "HTTP:404"
  has "$LABEL: control: the same broader policy on an object is ordinary" "$(put ws/1/plain/bp-open "$ALICE" "$BRD")" "HTTP:201"

  # ---- the fixture: a governed connector + a bound secret ------------------
  has "$LABEL: the fixture secret is stored" "$(secret ws/1/key "$ALICE" "{\"value\":\"$MARKER\",\"connectors\":[\"ws/1/connectors/api\"]}" | tail -c 8)" "HTTP:201"
  conn=$(cat <<JSON
{"\$policy":{"read":["owner"],"write":["owner"],"delete":["owner"]},
 "destination":"{\"host\":\"localhost\",\"port\":\"$ORIGIN_PORT\",\"tls\":\"required\"}",
 "secretRefs":"[\"ws/1/key\"]",
 "splice":"{\"headers\":{\"authorization\":\"Bearer \${secret:ws/1/key}\"}}",
 "pathPrefixes":"[\"/v1\"]"}
JSON
)
  code=$(curl -s -o /dev/null -w '%{http_code}' -X PUT "http://$B/act/ws/1/connectors/api" \
    -H "$JA" -H "Authorization: Bearer $ALICE" -d "$conn")
  chk "$LABEL: a born-governed connector is created" "$code" "201"

  # ---- (4b) a verb's writes under the same rules, in a worker too -----------
  # The worker has neither RESTACT_EGRESS_* nor RESTACT_SECRETS_*: it is handed the resolved connector prefix, so a
  # verb's create under the prefix is still refused. A hand-over that is dropped makes that write succeed on the
  # isolation leg only. An object at a secret's name is another thing, and the record's own key is out of reach.
  if [ -f "$JS_RUNNER" ]; then
    put ws/1/vp "$ALICE" '{"k":"v"}' >/dev/null
    deploy ws/1/vp:birth 'obj.setAt("ws/1/connectors/evil","k","v")'
    deploy ws/1/vp:twin 'obj.setAt("ws/1/key","value","planted")'
    deploy ws/1/vp:record 'obj.setAt("@secrets/ws/1/key","version","planted")'
    deploy ws/1/vp:peek 'return "seen=" + JSON.stringify([obj.getAt("@secrets/ws/1/key","version") ?? null, obj.query({prefix:"@secrets/"}).objects])'
    vp() { curl -gs -w ' HTTP:%{http_code}' -X POST "http://$B/act/ws/1/vp:$1" -H "Authorization: Bearer $ALICE"; }
    before=$(secret ws/1/key "$ALICE")
    resp=$(vp birth)
    has "$LABEL: a verb's create under the connector prefix is refused" "$resp" "connector-birth-ungoverned"
    has "$LABEL: ... with status 422" "$resp" "HTTP:422"
    code=$(curl -s -o /dev/null -w '%{http_code}' "http://$B/act/ws/1/connectors/evil" -H "Authorization: Bearer $ALICE")
    chk "$LABEL: ... and the object stays absent" "$code" "404"
    verbs_leave_the_connector
    has "$LABEL: a verb's write to the object at the secret's name is ordinary" "$(vp twin)" "HTTP:200"
    has "$LABEL: a verb's write to the secret's record is refused" "$(vp record)" '"restact_code"'
    resp=$(vp peek)
    has "$LABEL: a verb's read and query of the record do not reach it" "$resp" '"restact_code"'
    hasnt "$LABEL: ... and show no version" "$resp" "seen="
    chk "$LABEL: ... and the secret is unchanged" "$(secret ws/1/key "$ALICE")" "$before"
  elif [ "${RESTACT_REQUIRE_JS:-0}" = 1 ]; then
    bad "$LABEL: $JS_RUNNER is missing but the JavaScript tier is required"
  else
    echo "  (skip) $LABEL: the JavaScript runner is not built"
  fi

  # ---- (4c) a secret's own `write` grant ----------------------------------
  # The anchor's policy hands bob `read` and `write` on what lies below it. That gives nothing on a secret: its own policy lets
  # carol read and write, and dave write.
  put ws/9 "$ALICE" '{"$policy":{"inherit":true,"read":["owner","sub:bob"],"write":["owner","sub:bob"],"delete":["owner"]}}' >/dev/null
  secret ws/9/s1 "$ALICE" '{"value":"sk-test-v1"}' >/dev/null
  has "$LABEL: the owner shares a secret with a later PUT" \
    "$(secret ws/9/s1 "$ALICE" '{"$policy":{"read":["owner","sub:carol"],"write":["owner","sub:carol","sub:dave"],"delete":["owner"]}}')" "HTTP:200"
  for who in carol:$CAROL dave:$DAVE; do
    n=${who%%:*}; t=${who#*:}
    resp=$(secret ws/9/s1 "$t" "{\"value\":\"sk-test-$n\"}")
    reHas "$LABEL: $n stores a value" "$resp" '"version":"[^"]+".* HTTP:200$'
    hasnt "$LABEL: ... and the answer does not repeat it" "$resp" "sk-test-$n"
    case "$n" in
      carol) has "$LABEL: ... a reader gets the members" "$resp" '"connectors":[]' ;;
      *)     reHas "$LABEL: ... a non-reader gets the version alone" "$resp" '^\{"version":"[^"]+"\} HTTP:200$' ;;
    esac
    has "$LABEL: ... sets a list" "$(secret ws/9/s1 "$t" "{\"connectors\":[\"ws/9/connectors/$n\"]}")" "HTTP:200"
    has "$LABEL: ... sends an empty PUT" "$(secret ws/9/s1 "$t" '{}')" "HTTP:200"
    has "$LABEL: ... and the list is stored" "$(secret ws/9/s1 "$ALICE")" "\"connectors\":[\"ws/9/connectors/$n\"]"
    case "$n" in carol) want=200; st=403; code=forbidden ;; *) want=404; st=404; code=not-found ;; esac
    has "$LABEL: ... and the grant does not widen read" "$(secret ws/9/s1 "$t")" "HTTP:$want"
    resp=$(secret ws/9/s1 "$t" "$OWN")
    has "$LABEL: ... and may not set \$policy" "$resp" "HTTP:$st"
    has "$LABEL: ... answering $code" "$resp" "\"restact_code\":\"$code\""
  done
  # No grant, and the anchor's grant alone: a stored secret answers as a free name does, and stays as it is.
  before=$(secret ws/9/s1 "$ALICE")
  for who in mallory:$MALLORY bob:$BOB; do
    n=${who%%:*}; t=${who#*:}
    for body in '{"value":"sk-test-x"}' '{"connectors":["ws/9/connectors/x"]}' '{}'; do
      stored=$(secret ws/9/s1 "$t" "$body"); free=$(secret ws/9/s2 "$t" "$body")
      has "$LABEL: $n: a PUT of $body is refused" "$stored" "\"restact_code\""
      chk "$LABEL: ... as at a free name" "$stored" "${free//s2/s1}"
    done
    chk "$LABEL: $n: a GET answers as at a free name" "$(secret ws/9/s1 "$t")" "$(secret ws/9/s2 "$t" | sed 's/s2/s1/g')"
  done
  chk "$LABEL: ... and the secret is unchanged" "$(secret ws/9/s1 "$ALICE")" "$before"

  # ---- (4) the credentialed round trip -------------------------------------
  : > "$ORIGIN_LOG"
  resp=$(curl -s -X POST "http://$B/demo/egress?connector=ws%2F1%2Fconnectors%2Fapi&target=%2Fv1%2Fthings" \
    -H "Authorization: Bearer $ALICE")
  has "$LABEL: the call is performed (200 from the origin)" "$resp" '"status":200'
  origin_saw=$(cat "$ORIGIN_LOG")
  has   "$LABEL: POSITIVE CONTROL — the origin received the spliced value" "$origin_saw" "$MARKER"
  hasnt "$LABEL: D7 — the caller's response never carries the value" "$resp" "$MARKER"
  hasnt "$LABEL: D6 — set-cookie is not in the response header allowlist" "$resp" "set-cookie"
  hostlog=$(cat "$HOST_LOG")
  hasnt "$LABEL: D7 — the host's own stdout+stderr never carry the value" "$hostlog" "$MARKER"
  has   "$LABEL: D9 — the call is audited" "$hostlog" "egress-audit:"
  has   "$LABEL: ... naming the secret" "$hostlog" "secrets=ws/1/key"
  # B-2: the BYTE-LEVEL grammar, line-anchored, column 0,
  # single spaces between fields, exact field order — masking only the
  # runtime-dependent numeric fields (the origin's ephemeral port,
  # bytes_in/bytes_out, wall_ms, ts). Every field this suite's own fixture
  # fixes (connector, principal, method, secrets, outcome, status) is an
  # EXACT literal. This is what a `"{}"` -> `"{:?}"` wrap, an added
  # structured field, or a byte inserted/removed anywhere in the fixed text
  # of `egress.rs`'s `audit_line` format string reddens, which the substring
  # check immediately above does not (ADR-0100 D3's pinned `egress-audit:`
  # grammar; ADR-0100 Testing property 3: process-level, not
  # return-value-level).
  reHas "$LABEL: D9 — the egress-audit: line matches the pinned grammar byte-for-byte" \
    "$hostlog" \
    '^egress-audit: connector=ws/1/connectors/api principal=alice method=GET target=localhost:[0-9]+/v1/things secrets=ws/1/key outcome=ok status=200 bytes_in=[0-9]+ bytes_out=[0-9]+ wall_ms=[0-9]+ ts=[0-9]+$'
  stored=$(grep -rl "$MARKER" "$DATA" 2>/dev/null | head -1)
  chk "$LABEL: D7 — no stored object contains the value" "${stored:-none}" "none"

  # I2 (fix round 2): the D7 laundering attempt, LIVE — the origin echoes the
  # spliced Authorization header back as its WHOLE response body. EXECUTED
  # against the pre-fix suite (the fixed-body stub, no echo path): the same
  # mutation that deletes the in-process scrub (`if true || scrubber.is_empty()`)
  # left this suite green, because nothing the origin answered ever carried
  # the value to begin with — the positive-control pair below is what makes
  # the assertion die with the mechanism it exists to catch.
  resp=$(curl -s -X POST "http://$B/demo/egress?connector=ws%2F1%2Fconnectors%2Fapi&target=%2Fv1%2Fecho" \
    -H "Authorization: Bearer $ALICE")
  hasnt "$LABEL: D7 — an echoing origin's laundering attempt fails: no value" "$resp" "$MARKER"
  has   "$LABEL: ... and the redaction is VISIBLE, not silent" "$resp" '[redacted:secret]'

  # ---- (5) refusals by name -------------------------------------------------
  resp=$(curl -s -X POST "http://$B/demo/egress?connector=ws%2F1%2Fconnectors%2Fapi&target=%2Fv1%2Fthings&method=POST" \
    -H "Authorization: Bearer $ALICE" --data-binary '{"k":"${secret:ws/1/key}"}')
  has "$LABEL: a caller-planted placeholder is refused" "$resp" "placeholder-in-caller-data"
  # M1 (fix round 2): the redirect assertion now actually REACHES the origin's
  # redirect branch — `/v1/redirect` is under the connector's own
  # `pathPrefixes`, unlike round 1's `/redirect`, which was refused by the
  # pathPrefixes gate below WITHOUT the origin ever answering, making the
  # stub's redirect branch dead code the suite's header claimed was covered.
  resp=$(curl -s -X POST "http://$B/demo/egress?connector=ws%2F1%2Fconnectors%2Fapi&target=%2Fv1%2Fredirect" \
    -H "Authorization: Bearer $ALICE")
  has "$LABEL: a redirect from the origin is refused, never followed" "$resp" "egress-redirect-refused"
  resp=$(curl -s -X POST "http://$B/demo/egress?connector=ws%2F1%2Fconnectors%2Fapi&target=%2Fredirect" \
    -H "Authorization: Bearer $ALICE")
  has "$LABEL: a path outside pathPrefixes is refused" "$resp" "egress-not-allowed"
  resp=$(curl -s -X POST "http://$B/demo/egress?connector=ws%2F1%2Fconnectors%2Fapi&target=%2Fv1%2Fthings" \
    -H "Authorization: Bearer $BOB")
  has "$LABEL: a principal who cannot read the connector is denied" "$resp" "egress-denied"
  resp=$(curl -s -X POST "http://$B/demo/egress?connector=ws%2F1%2Fconnectors%2Fapi&target=%2Fv1%2Fthings")
  has "$LABEL: an anonymous caller is denied" "$resp" "egress-denied"
  # The route's own 413 (a body over the connector's request bound, under the host's body ceiling)
  # keeps its JSON body: the host's text-413 rewrite must not reach an embedder route's answer.
  big="$RUN_DIR/big.txt"; head -c 1300000 /dev/zero | tr '\0' x > "$big"
  resp=$(curl -s -w ' HTTP:%{http_code} CT:%{content_type}' -X POST "http://$B/demo/egress?connector=ws%2F1%2Fconnectors%2Fapi&target=%2Fv1%2Fthings&method=POST" \
    -H "Authorization: Bearer $ALICE" --data-binary @"$big")
  rm -f "$big"
  has "$LABEL: a body over the connector bound keeps the route's own code" "$resp" '"restact_code":"egress-bounds-exceeded"'
  has "$LABEL: ... with status 413" "$resp" "HTTP:413"
  hasnt "$LABEL: ... not rewritten to payload-too-large" "$resp" "payload-too-large"

  # The mediated-call refusals that answer a registered code, read off the wire.
  # A method outside the six the surface admits is `invalid-input` (422).
  resp=$(curl -s -w ' HTTP:%{http_code}' -X POST "http://$B/demo/egress?connector=ws%2F1%2Fconnectors%2Fapi&target=%2Fv1%2Fthings&method=TRACE" \
    -H "Authorization: Bearer $ALICE")
  has   "$LABEL: a method outside the six is invalid-input" "$resp" '"restact_code":"invalid-input"'
  has   "$LABEL: ... with status 422" "$resp" "HTTP:422"
  hasnt "$LABEL: ... never egress-method-refused" "$resp" "egress-method-refused"
  # A typed connector reached through the untyped surface is a kind mismatch (422).
  typed=$(cat <<JSON
{"\$policy":{"read":["owner"],"write":["owner"],"delete":["owner"]},
 "kind":"llm",
 "destination":"{\"host\":\"localhost\",\"port\":\"$ORIGIN_PORT\",\"tls\":\"required\"}"}
JSON
)
  code=$(curl -s -o /dev/null -w '%{http_code}' -X PUT "http://$B/act/ws/1/connectors/typed" \
    -H "$JA" -H "Authorization: Bearer $ALICE" -d "$typed")
  chk   "$LABEL: the typed connector is created (control for the cell below)" "$code" "201"
  resp=$(curl -s -w ' HTTP:%{http_code}' -X POST "http://$B/demo/egress?connector=ws%2F1%2Fconnectors%2Ftyped&target=%2Fv1%2Fthings" \
    -H "Authorization: Bearer $ALICE")
  has   "$LABEL: a typed connector on the untyped surface is connector-kind-mismatch" "$resp" '"restact_code":"connector-kind-mismatch"'
  hasnt "$LABEL: ... never connector-typed-not-http" "$resp" "connector-typed-not-http"

  # ---- (6) a member with a value the caller may not read --------------------
  # Needs the JavaScript runner only for a verb to carry the declaration.
  if [ -f "$JS_RUNNER" ]; then
    lim=$(cat <<JSON
{"\$policy":{"read":["owner","sub:bob"],"write":["owner"],"delete":["owner"]},
 "destination":"{\"host\":\"localhost\",\"port\":\"$ORIGIN_PORT\",\"tls\":\"required\"}",
 "pathPrefixes":"[\"/v1\"]"}
JSON
)
    has "$LABEL: a connector bob may use is created" "$(put ws/11/connectors/lim "$ALICE" "$lim")" "HTTP:201"
    via() { curl -s -w ' HTTP:%{http_code}' -X POST "http://$B/demo/egress?connector=ws%2F11%2Fconnectors%2Flim&target=%2Fv1%2Fthings" -H "Authorization: Bearer $1"; }
    has "$LABEL: control: bob's call goes through" "$(via "$BOB")" '"status":200'
    # strict binding: the verb's parent must exist. Readable by all, so bob's refusals below come from the member alone.
    put ws/11/connectors "$ALICE" '{"k":"v","$policy":{"read":["public"],"write":["owner"],"delete":["owner"]}}' >/dev/null
    deploy "ws/11/connectors/{id}:mark" "1"
    code=$(curl -gs -o /dev/null -w '%{http_code}' -X PUT "http://$B/act/ws/11/connectors/{id}:mark/props" -H "$JA" -H "Authorization: Bearer $ALICE" \
      -d '{"dataProperties":[{"name":"pathPrefixes","acl":{"read":["owner"],"write":["owner"]}}]}')
    chk "$LABEL: a verb there declares pathPrefixes owner-only" "$code" "204"
    : > "$ORIGIN_LOG"
    resp=$(via "$BOB")
    has   "$LABEL: a stored member bob may not read refuses the call" "$resp" '"restact_code":"egress-connector-invalid"'
    has   "$LABEL: ... with status 422" "$resp" "HTTP:422"
    hasnt "$LABEL: ... without naming the member" "$resp" "pathPrefixes"
    chk   "$LABEL: ... before the origin hears of it" "$(cat "$ORIGIN_LOG")" ""
    reHas "$LABEL: ... and the host's log names it" "$(cat "$HOST_LOG")" 'connector=ws/11/connectors/lim .*members=pathPrefixes'
    has   "$LABEL: control: the owner, who reads it, still calls" "$(via "$ALICE")" '"status":200'
    # The same connector without the member: its value is the declared default, then an ancestor's.
    lim="${lim%,*}}"
    has "$LABEL: a connector that stores no pathPrefixes is created" "$(put ws/11/connectors/bare "$ALICE" "$lim")" "HTTP:201"
    bare() { curl -s -w ' HTTP:%{http_code}' -X POST "http://$B/demo/egress?connector=ws%2F11%2Fconnectors%2Fbare&target=%2Fv1%2Fthings" -H "Authorization: Bearer $1"; }
    has "$LABEL: control: with no value anywhere bob's call goes through" "$(bare "$BOB")" '"status":200'
    code=$(curl -gs -o /dev/null -w '%{http_code}' -X PUT "http://$B/act/ws/11/connectors/{id}:mark/props" -H "$JA" -H "Authorization: Bearer $ALICE" \
      -d '{"dataProperties":[{"name":"pathPrefixes","inherit":true,"default":"[\"/v1\"]","acl":{"read":["owner"],"write":["owner"]}}]}')
    chk "$LABEL: the verb declares an owner-only default" "$code" "204"
    for from in default inherited:ws/11/connectors; do
      if [ "$from" != default ]; then put ws/11/connectors "$ALICE" '{"pathPrefixes":"[\"/v1\"]"}' >/dev/null; fi
      : > "$ORIGIN_LOG"
      resp=$(bare "$BOB")
      has   "$LABEL: $from: a value bob may not read refuses the call" "$resp" '"restact_code":"egress-connector-invalid"'
      hasnt "$LABEL: ... without naming the member" "$resp" "pathPrefixes"
      chk   "$LABEL: ... before the origin hears of it" "$(cat "$ORIGIN_LOG")" ""
      has   "$LABEL: ... and the host's log names it and its place" "$(cat "$HOST_LOG")" "members=pathPrefixes($from)"
      has   "$LABEL: control: the owner still calls" "$(bare "$ALICE")" '"status":200'
    done

    # A secret's list counts only when the secret itself stores it: neither a default that a verb declares for the object at
    # the same path nor the member of an object above it stands in.
    put ws/12 "$ALICE" '{"k":"v"}' >/dev/null
    put ws/12/key "$ALICE" '{"k":"v"}' >/dev/null
    deploy "ws/12/{id}:mark" "1"
    code=$(curl -gs -o /dev/null -w '%{http_code}' -X PUT "http://$B/act/ws/12/{id}:mark/props" -H "$JA" -H "Authorization: Bearer $ALICE" \
      -d '{"dataProperties":[{"name":"connectors","inherit":true,"default":"[\"ws/12/connectors/api\"]","acl":{"read":["public"],"write":["owner"]}}]}')
    chk "$LABEL: a verb declares a default connectors list" "$code" "204"
    has "$LABEL: a secret with no list is stored" "$(secret ws/12/key "$ALICE" "{\"value\":\"$MARKER\"}" | tail -c 8)" "HTTP:201"
    has "$LABEL: its connector is created" "$(put ws/12/connectors/api "$ALICE" "${conn//ws\/1\//ws/12/}")" "HTTP:201"
    keyed() { curl -s -w ' HTTP:%{http_code}' -X POST "http://$B/demo/egress?connector=ws%2F12%2Fconnectors%2Fapi&target=%2Fv1%2Fthings" -H "Authorization: Bearer $ALICE"; }
    for from in default ancestor; do
      if [ "$from" = ancestor ]; then put ws/12 "$ALICE" '{"connectors":"[\"ws/12/connectors/api\"]"}' >/dev/null; fi
      : > "$ORIGIN_LOG"
      has   "$LABEL: a list from the $from does not count" "$(keyed)" '"restact_code":"secret-not-bound"'
      chk   "$LABEL: ... before the origin hears of it" "$(wc -c < "$ORIGIN_LOG" | tr -d ' ')" "0"
      has   "$LABEL: ... and a GET of the secret shows an empty one" "$(secret ws/12/key "$ALICE")" '"connectors":[]'
    done
    secret ws/12/key "$ALICE" '{"connectors":["ws/12/connectors/api"]}' >/dev/null
    has "$LABEL: control: the same list stored on the secret counts" "$(keyed)" '"status":200'
  elif [ "${RESTACT_REQUIRE_JS:-0}" = 1 ]; then
    bad "$LABEL: $JS_RUNNER is missing but the JavaScript tier is required"
  else
    echo "  (skip) $LABEL: the JavaScript runner is not built"
  fi
  stop_host

  # ---- (4b) again where a call's writes commit together --------------------
  if [ -f "$JS_RUNNER" ]; then
    start_host "$EGRESS_ENV RESTACT_CONSISTENCY=atomic-invocation" "$ISO" || { bad "$LABEL: atomic host failed to start"; continue; }
    LABEL="$LABEL, atomic"
    has "$LABEL: the connector is created" "$(put ws/1/connectors/api "$ALICE" "$conn")" "HTTP:201"
    put ws/1/vp "$ALICE" '{"k":"v"}' >/dev/null
    verbs_leave_the_connector
    stop_host
  fi
done

echo
echo "egress-test: $PASS passed, $FAIL failed"
[ "$FAIL" -eq 0 ] || exit 1
