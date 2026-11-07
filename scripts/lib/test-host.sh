# shellcheck shell=bash
# Shared port knob + port-scoped host cleanup for the black-box suites (restact#300).
# Source it (never execute it), from a script that lives in scripts/:
#     . "$(dirname "${BASH_SOURCE[0]}")/lib/test-host.sh"
# (cli/scripts/mcp/lib.sh sources it for the MCP suites.)
#
# Also exports RESTACT_DOCS_DIR (default: scripts/fixtures/docs) for the hosts the suite starts.
#
# RESTACT_TEST_PORT   the loopback port the suite's primary host binds (default 8080, so CI is
#                     unchanged). Set it to a free port where something else (e.g. a k3d load
#                     balancer) owns 8080. Exported as RESTACT_BIND=127.0.0.1:$RESTACT_TEST_PORT,
#                     so every host the suite starts binds there unless it sets its own RESTACT_BIND.
#
# Never kill hosts by binary-path pattern: that takes down every restactd on
# the machine, other sessions' included. Kill only a restactd LISTENING on the suite's port.

RESTACT_TEST_PORT="${RESTACT_TEST_PORT:-8080}"
export RESTACT_TEST_PORT
export RESTACT_BIND="127.0.0.1:$RESTACT_TEST_PORT"

# Every suite host seeds the committed fixture docs, never the live docs/ tree, so a prose edit
# under docs/ cannot change a verdict (restact#372). An explicit RESTACT_DOCS_DIR wins.
RESTACT_DOCS_DIR="${RESTACT_DOCS_DIR:-$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)/scripts/fixtures/docs}"
export RESTACT_DOCS_DIR

# Example content (demo verbs, JS/Python example verbs, docs objects, docs:renderHTML) is off by default
# (restact#677); the suites assert on it, so their hosts opt in. A suite that tests the default
# unsets it explicitly AFTER sourcing this file. An explicit RESTACT_EXAMPLES wins.
RESTACT_EXAMPLES="${RESTACT_EXAMPLES:-1}"
export RESTACT_EXAMPLES

# file_size PATH -> size in bytes; file_mode PATH -> permission bits in octal (e.g. 600).
# GNU stat first: on Linux `stat -f` means file-system status and would print the wrong thing, while
# macOS's BSD stat rejects -c with no output and falls through to -f.
file_size() { stat -c %s "$1" 2>/dev/null || stat -f %z "$1"; }
file_mode() { stat -c %a "$1" 2>/dev/null || stat -f %Lp "$1"; }

# test_host_listeners PORT -> PIDs listening on PORT (may be empty even if the port is held, when
# the holder belongs to another user, e.g. a docker-proxy).
test_host_listeners() { lsof -tiTCP:"$1" -sTCP:LISTEN 2>/dev/null || true; }

# test_host_port_in_use PORT -> status 0 if anything at all listens on PORT.
test_host_port_in_use() {
  if command -v ss >/dev/null 2>&1; then
    [ -n "$(ss -H -ltn "sport = :$1" 2>/dev/null)" ]
  else
    [ -n "$(test_host_listeners "$1")" ]
  fi
}

# test_host_kill_port [PORT [COMM_GLOB [SIGNAL]]] : SIGTERM (or SIGNAL, e.g. KILL) only processes listening on PORT (default
# $RESTACT_TEST_PORT) whose command name matches COMM_GLOB (default restactd*; an embedding
# binary passes its own name); anything else is reported and left alone.
test_host_kill_port() {
  local port="${1:-$RESTACT_TEST_PORT}" glob="${2:-restactd*}" sig="${3:-TERM}" pid comm killed='' signalled='' i
  for pid in $(test_host_listeners "$port"); do
    comm="$(ps -o comm= -p "$pid" 2>/dev/null)" || continue   # exited since lsof
    comm="${comm##*/}"; comm="${comm// /}"                     # macOS prints the full path
    # shellcheck disable=SC2254  # COMM_GLOB is an intentional glob
    case "$comm" in
      $glob) kill -"$sig" "$pid" 2>/dev/null && { killed=1; signalled="$signalled $pid"; } ;;
      *) echo "note: pid $pid ($comm) holds :$port and is not a restactd; leaving it alone" >&2 ;;
    esac
  done
  if [ -n "$killed" ]; then
    # Wait for the processes themselves, not only the port: a host holds its data-directory
    # lock until it exits (bounded, 10 s).
    for i in $(seq 1 100); do
      killed=''
      for pid in $signalled; do kill -0 "$pid" 2>/dev/null && killed=1; done
      [ -z "$killed" ] && break
      sleep 0.1
    done
  fi
  return 0
}

# test_host_preflight [PORT [COMM_GLOB [KNOB]]] : exit 2 with a clear message if PORT is held by something
# that is not a restactd (a restactd is left to the caller: kill it with test_host_kill_port, or
# let the suite's own "already answers" guard refuse). KNOB (default RESTACT_TEST_PORT) is the
# variable the message tells the user to change.
test_host_preflight() {
  local port="${1:-$RESTACT_TEST_PORT}" glob="${2:-restactd*}" knob="${3:-RESTACT_TEST_PORT}" pid comm holder='' any=''
  for pid in $(test_host_listeners "$port"); do
    comm="$(ps -o comm= -p "$pid" 2>/dev/null)" || continue   # exited since lsof
    any=1
    comm="${comm##*/}"; comm="${comm// /}"                     # macOS prints the full path
    # shellcheck disable=SC2254  # COMM_GLOB is an intentional glob
    case "$comm" in $glob) ;; *) holder="$holder pid $pid ($comm)" ;; esac
  done
  if [ -z "$any" ] && test_host_port_in_use "$port"; then
    holder=" an unidentifiable process (another user's or a container's, e.g. a k3d load balancer)"
  fi
  if [ -n "$holder" ]; then
    echo "error: port $port is held by something that is not a restactd:$holder" >&2
    echo "       pick a free port: $knob=<free port> $0" >&2
    exit 2
  fi
}
