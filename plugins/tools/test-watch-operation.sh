#!/usr/bin/env bash
# test-watch-operation.sh — the bearer reaches a reference only when it lies under the base URL
# (origin and path prefix), never another application on the same origin. A local fake server
# records the Authorization of each request; no network needed. Run directly or via
# `make plugins-check` (wired from lint-skills.sh).
#
# Exit: 0 all assertions passed; 1 a failure was reported (details on stderr).
set -euo pipefail

REPO_ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
SCRIPT="$REPO_ROOT/plugins/restact-client/skills/restact-schedules-events/scripts/watch-operation.sh"

TMP="$(mktemp -d "${TMPDIR:-/tmp}/test-watch-operation.XXXXXX")"
SRV=""
trap '[ -z "$SRV" ] || kill "$SRV" 2>/dev/null || true; rm -rf "$TMP"' EXIT
LOG="$TMP/requests.log"
PORTFILE="$TMP/port"
: >"$LOG"

cat >"$TMP/server.py" <<'PY'
import http.server, sys

log, portfile = sys.argv[1], sys.argv[2]

class H(http.server.BaseHTTPRequestHandler):
    def do_GET(self):
        auth = self.headers.get("Authorization") or "-"
        with open(log, "a") as f:
            f.write(f"{self.path} {auth}\n")
        body = b'{"done":true,"result":{}}'
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)
    def log_message(self, *a):
        pass

s = http.server.HTTPServer(("127.0.0.1", 0), H)
open(portfile, "w").write(str(s.server_address[1]))
s.serve_forever()
PY
python3 -I "$TMP/server.py" "$LOG" "$PORTFILE" &
SRV=$!
for _ in $(seq 1 50); do [ -s "$PORTFILE" ] && break; sleep 0.1; done
[ -s "$PORTFILE" ] || { echo "fake server did not start" >&2; exit 1; }
PORT="$(cat "$PORTFILE")"
ORIGIN="http://127.0.0.1:$PORT"

FAILURES=0
fail() { FAILURES=$((FAILURES + 1)); printf 'FAIL  %s\n' "$1" >&2; }
pass() { printf 'ok    %s\n' "$1"; }

# run_case <name> <base-path> <operand> <expected-request-path> <bearer|none>
run_case() {
  local name="$1" bpath="$2" op="$3" want_path="$4" want="$5" before line
  before="$(wc -l <"$LOG")"
  "$SCRIPT" "$ORIGIN$bpath" "$op" --token tok --timeout 5 --interval 1 >/dev/null 2>&1 || true
  line="$(tail -n +"$((before + 1))" "$LOG" | head -n 1)"
  if [ -z "$line" ]; then fail "$name: nothing was requested"; return; fi
  # curl versions differ in the case of the percent-escape hex digits they send, so compare case-folded.
  if [ "$(printf '%s' "${line%% *}" | tr '[:upper:]' '[:lower:]')" != "$(printf '%s' "$want_path" | tr '[:upper:]' '[:lower:]')" ]; then
    fail "$name: requested $line, wanted path $want_path"; return
  fi
  case "$want:${line#* }" in
    bearer:"Bearer tok") pass "$name" ;;
    none:-) pass "$name" ;;
    *) fail "$name: $line (wanted $want)" ;;
  esac
}

run_case "a path under the prefix carries the bearer" /restact /restact/operations/7 /restact/operations/7 bearer
run_case "a bare id carries the bearer" /restact 7 /restact/operations/7 bearer
run_case "an absolute URL under the prefix carries the bearer" /restact "$ORIGIN/restact/operations/7" /restact/operations/7 bearer
run_case "a same-origin path outside the prefix gets no bearer" /restact /other-app/collect /other-app/collect none
run_case "an absolute URL outside the prefix gets no bearer" /restact "$ORIGIN/other-app/collect" /other-app/collect none
run_case "a sibling that starts with the prefix gets no bearer" /restact /restactx/operations/7 /restactx/operations/7 none
run_case "a dot-segment climb out of the prefix gets no bearer" /restact "$ORIGIN/restact/../other-app/collect" /other-app/collect none
run_case "an encoded dot-segment climb gets no bearer" /restact "$ORIGIN/restact/%2e%2e/other-app/collect" /other-app/collect none
# An encoded separator is decoded by common proxies, which route it to another application.
run_case "an encoded slash climb gets no bearer" /restact "$ORIGIN/restact/..%2Fother-app/collect" "/restact/..%2Fother-app/collect" none
run_case "a lowercase encoded slash climb gets no bearer" /restact "$ORIGIN/restact/..%2fother-app/collect" "/restact/..%2Fother-app/collect" none
run_case "an encoded dot and slash climb gets no bearer" /restact "$ORIGIN/restact/%2e%2e%2fother-app/collect" "/restact/%2E%2E%2Fother-app/collect" none
run_case "an encoded slash after the prefix gets no bearer" /restact "$ORIGIN/restact%2F..%2Fother-app/collect" "/restact%2F..%2Fother-app/collect" none
run_case "an encoded backslash climb gets no bearer" /restact "$ORIGIN/restact/..%5Cother-app/collect" "/restact/..%5Cother-app/collect" none
run_case "a literal backslash climb gets no bearer" /restact '/restact/x\..\..\other-app/collect' '/restact/x\..\..\other-app/collect' none
run_case "mixed-case encoded dots get no bearer" /restact "$ORIGIN/restact/%2E%2E/other-app/collect" /other-app/collect none
run_case "a half-encoded dot climb gets no bearer" /restact "$ORIGIN/restact/.%2E/other-app/collect" /other-app/collect none
run_case "with no prefix a same-origin path carries the bearer" "" /anything/at/all /anything/at/all bearer

[ "$FAILURES" -eq 0 ] || { echo "test-watch-operation: $FAILURES failure(s)" >&2; exit 1; }
echo "test-watch-operation: all checks passed"
