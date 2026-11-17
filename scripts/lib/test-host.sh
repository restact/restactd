# shellcheck shell=bash
# Shared port knob + port-scoped host cleanup for the black-box suites (restact#300).
# Source it (never execute it), from a script that lives in scripts/:
#     . "$(dirname "${BASH_SOURCE[0]}")/lib/test-host.sh"
# (cli/scripts/mcp/lib.sh sources it for the MCP suites.)
#
# RESTACT_GUESTS_PREBUILT=1 (set by scripts/ci/lanes.sh): build_guest only checks that the prebuilt artifact exists (require_guest never builds).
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
#
# Under RESTACT_ISOLATION=process the serving parent is non-dumpable (RESTACT_PARENT_DUMPABLE), so
# lsof, ss -p and fuser cannot map its port to its pid. A suite that starts such a host kills the pid
# it started (HOST=$!), and may record it with test_host_adopt so test_host_kill_port finds it too.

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

# test_host_adopt PID [PORT] : record a host this shell started on PORT (default $RESTACT_TEST_PORT), so
# test_host_kill_port can stop it although lsof cannot see a non-dumpable isolating parent.
TEST_HOST_ADOPTED=''
test_host_adopt() { TEST_HOST_ADOPTED="$TEST_HOST_ADOPTED ${2:-$RESTACT_TEST_PORT}:$1"; }

# test_host_comm_matches PID GLOB : status 0 if PID is alive and its command name matches GLOB. comm
# stays readable for a non-dumpable process.
test_host_comm_matches() {
  local comm
  comm="$(ps -o comm= -p "$1" 2>/dev/null)" || return 1
  comm="${comm##*/}"; comm="${comm// /}"
  # shellcheck disable=SC2254  # GLOB is an intentional glob
  case "$comm" in $2) return 0 ;; esac
  return 1
}

# test_host_hidden_pids PORT COMM_GLOB -> pids of this shell's own hosts that lsof cannot see (a
# non-dumpable isolating parent): the pids adopted for PORT, else the one matching child of this shell
# whose /proc/<pid>/fd is unreadable. Several such children and nothing adopted is ambiguous: none is
# named, because the port cannot be tied to one of them. Linux only; elsewhere nothing is hidden.
test_host_hidden_pids() {
  local port="$1" glob="$2" e pid found='' cand='' n=0
  [ -d /proc/self ] || return 0
  for e in $TEST_HOST_ADOPTED; do
    [ "${e%%:*}" = "$port" ] && test_host_comm_matches "${e#*:}" "$glob" && found="$found ${e#*:}"
  done
  if [ -n "$found" ]; then echo "$found"; return 0; fi
  test_host_port_in_use "$port" || return 0
  for pid in $(ps -axo pid=,ppid= | awk -v p="$$" '$2 == p {print $1}'); do
    test_host_comm_matches "$pid" "$glob" || continue
    ls "/proc/$pid/fd" >/dev/null 2>&1 && continue   # readable: lsof sees it, so it is not hiding
    cand="$pid"; n=$((n + 1))
  done
  if [ "$n" -eq 1 ]; then echo "$cand"
  elif [ "$n" -gt 1 ]; then echo "note: $n hidden hosts under this shell and none adopted for :$port; leaving them alone (test_host_adopt)" >&2; fi
  return 0
}

# test_host_kill_port [PORT [COMM_GLOB [SIGNAL]]] : SIGTERM (or SIGNAL, e.g. KILL) only processes listening on PORT (default
# $RESTACT_TEST_PORT) whose command name matches COMM_GLOB (default restactd*; an embedding
# binary passes its own name); anything else is reported and left alone. A host lsof cannot see
# (non-dumpable under RESTACT_ISOLATION=process) is found by test_host_hidden_pids.
test_host_kill_port() {
  local port="${1:-$RESTACT_TEST_PORT}" glob="${2:-restactd*}" sig="${3:-TERM}" pid comm killed='' signalled='' i pids
  pids="$(test_host_listeners "$port")"
  [ -n "$pids" ] || pids="$(test_host_hidden_pids "$port" "$glob")"
  for pid in $pids; do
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

# test_host_kill_locked [PORT [SIGNAL]] : for a restactd lsof cannot see, whose data directory is
# $RESTACT_DATA_DIR. The directory's lock file names the holder's pid (ADR-0125); it is signalled only
# when PORT is still bound, the lock says it serves or is starting, and its command name is restactd.
# Anything else is not tied to this server and is left alone, with how to stop it.
test_host_kill_locked() {
  local port="${1:-$RESTACT_TEST_PORT}" sig="${2:-TERM}" lock text pid
  test_host_port_in_use "$port" || return 0
  [ -z "$(test_host_listeners "$port")" ] || return 0   # something visible holds it: test_host_kill_port's job
  lock="${RESTACT_DATA_DIR:-}/locks/data-dir.lock"
  if [ -z "${RESTACT_DATA_DIR:-}" ] || [ ! -r "$lock" ]; then
    echo "note: :$port is bound by a process lsof cannot see (a restactd under RESTACT_ISOLATION=process is non-dumpable)." >&2
    echo "      Set RESTACT_DATA_DIR to its data directory and rerun, or stop it by the pid you started: kill <pid>." >&2
    return 0
  fi
  text="$(head -c 1024 "$lock" 2>/dev/null)"
  pid="$(printf '%s' "$text" | sed -n 's/.*"pid":\([0-9][0-9]*\).*/\1/p')"
  case "$text" in *'"holder":"server"'*|*'"holder":"starting"'*) ;; *) pid='' ;; esac
  if [ -z "$pid" ] || ! test_host_comm_matches "$pid" 'restactd*'; then
    echo "note: :$port is bound, but $lock does not name a live restactd serving it; leaving it alone." >&2
    return 0
  fi
  kill -"$sig" "$pid" 2>/dev/null || return 0
  for _ in $(seq 1 100); do kill -0 "$pid" 2>/dev/null || break; sleep 0.1; done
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
    holder=" an unidentifiable process (another user's or a container's, e.g. a k3d load balancer, or a restactd under RESTACT_ISOLATION=process, which lsof cannot see: RESTACT_DATA_DIR=<its data dir> make kill stops it)"
  fi
  if [ -n "$holder" ]; then
    echo "error: port $port is held by something that is not a restactd:$holder" >&2
    echo "       pick a free port: $knob=<free port> $0" >&2
    exit 2
  fi
}

# guests_prebuilt: status 0 under scripts/ci/lanes.sh (RESTACT_GUESTS_PREBUILT=1). Concurrent lanes read the
# example .wasm files, and a rebuild briefly leaves a core module at the path, so a lane never builds them.
guests_prebuilt() { [ "${RESTACT_GUESTS_PREBUILT:-}" = 1 ]; }

# require_guest PATH : status 0 if the prebuilt artifact exists; else a message on stderr and status 1.
require_guest() {
  [ -f "$1" ] && return 0
  echo "RESTACT_GUESTS_PREBUILT=1 but $1 is missing; run scripts/build-examples.sh (and build-js-runner.sh / build-py-runner.sh)" >&2
  return 1
}

# build_guest component|sdk EXAMPLE [cargo args...] : build examples/EXAMPLE from the repo root, output to
# ${GUEST_BUILD_LOG:-/dev/null}. `component` is `cargo component build --release`, `sdk` is a plain wasm32-wasip2
# `cargo build --release`. Under guests_prebuilt it builds nothing and only checks the artifact (never falls back).
build_guest() {
  local kind="$1" ex="$2" tgt=wasm32-wasip1 a prev=''; shift 2
  [ "$kind" = sdk ] && tgt=wasm32-wasip2
  for a in "$@"; do [ "$prev" = --target ] && tgt="$a"; prev="$a"; done
  if guests_prebuilt; then require_guest "examples/$ex/target/$tgt/release/$(echo "$ex" | tr - _).wasm"; return; fi
  if [ "$kind" = sdk ]; then
    ( cd "examples/$ex" && cargo build --release --target wasm32-wasip2 "$@" >"${GUEST_BUILD_LOG:-/dev/null}" 2>&1 )
  else
    ( cd "examples/$ex" && cargo component build --release "$@" >"${GUEST_BUILD_LOG:-/dev/null}" 2>&1 )
  fi
}
