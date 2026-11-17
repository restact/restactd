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
# Under RESTACT_ISOLATION=process the serving parent is non-dumpable (ADR-0178), so lsof, ss -p and
# fuser cannot map its port to its pid. A suite that starts such a host kills the pid it started
# (HOST=$!), and may record it with test_host_adopt so test_host_kill_port finds it too. A hidden host
# is never guessed at: the pid must be one a script registered for that port, or one a data-directory
# lock proves holds the flock (test_host_kill_locked).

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

# macOS has no Landlock, and `required` (the default under RESTACT_ISOLATION=process) refuses to start without it,
# so a suite run there confines nothing. An explicit RESTACT_WORKER_CONFINEMENT wins.
if [ "$(uname -s)" = Darwin ]; then
    RESTACT_WORKER_CONFINEMENT="${RESTACT_WORKER_CONFINEMENT:-off}"
    export RESTACT_WORKER_CONFINEMENT
fi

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

# test_host_running PID : status 0 if PID is alive and not a zombie (kill -0 succeeds on a zombie).
test_host_running() {
  local st
  st="$(ps -o stat= -p "$1" 2>/dev/null)" || return 1
  st="${st// /}"
  case "$st" in ''|Z*) return 1 ;; esac
  return 0
}

# test_host_adopt PID [PORT] : record a host this shell started on PORT (default $RESTACT_TEST_PORT), so
# test_host_kill_port can stop it although lsof cannot see a non-dumpable isolating parent.
TEST_HOST_ADOPTED=''
test_host_adopt() { TEST_HOST_ADOPTED="$TEST_HOST_ADOPTED ${2:-$RESTACT_TEST_PORT}:$1"; }

# test_host_comm_matches PID GLOB : status 0 if PID is running and its command name matches GLOB. comm
# stays readable for a non-dumpable process.
test_host_comm_matches() {
  local comm
  test_host_running "$1" || return 1
  comm="$(ps -o comm= -p "$1" 2>/dev/null)" || return 1
  comm="${comm##*/}"; comm="${comm// /}"
  # shellcheck disable=SC2254  # GLOB is an intentional glob
  case "$comm" in $2) return 0 ;; esac
  return 1
}

# test_host_hidden_pids PORT COMM_GLOB -> the running pids registered with test_host_adopt for PORT whose
# command name matches COMM_GLOB. Nothing else is guessed: a hidden host is tied to a port only by a pid
# a script registered for it.
test_host_hidden_pids() {
  local port="$1" glob="$2" e
  for e in $TEST_HOST_ADOPTED; do
    [ "${e%%:*}" = "$port" ] && test_host_comm_matches "${e#*:}" "$glob" && echo "${e#*:}"
  done
  return 0
}

# test_host_kill_port [PORT [COMM_GLOB [SIGNAL]]] : SIGTERM (or SIGNAL, e.g. KILL) only processes listening on PORT (default
# $RESTACT_TEST_PORT) whose command name matches COMM_GLOB (default restactd*; an embedding
# binary passes its own name); anything else is reported and left alone. A host lsof cannot see
# (non-dumpable under RESTACT_ISOLATION=process) is stopped only if its pid was registered for PORT
# with test_host_adopt; otherwise it is reported and left running.
test_host_kill_port() {
  local port="${1:-$RESTACT_TEST_PORT}" glob="${2:-restactd*}" sig="${3:-TERM}" pid comm killed='' signalled='' pids
  pids="$(test_host_listeners "$port")"
  if [ -z "$pids" ]; then
    pids="$(test_host_hidden_pids "$port" "$glob")"
    if [ -z "$pids" ] && test_host_port_in_use "$port"; then
      echo "note: :$port is bound by a process lsof cannot see (a restactd under RESTACT_ISOLATION=process is non-dumpable) and no pid was registered for it; leaving it alone." >&2
      echo "      Stop it by the pid its starter recorded, or with RESTACT_DATA_DIR=<its data dir> make kill." >&2
    fi
  fi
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
    for _ in $(seq 1 100); do
      killed=''
      for pid in $signalled; do test_host_running "$pid" && killed=1; done
      [ -z "$killed" ] && break
      sleep 0.1
    done
  fi
  return 0
}

# test_host_lock_held PID LOCKFILE : status 0 if /proc/locks shows PID holding a write flock on LOCKFILE.
# The lock file's recorded pid alone is not proof: a crashed host leaves it behind, and the pid may since
# belong to anything. /proc/locks names a lock by device and inode (device in hex, as the mount's
# MAJ:MIN, which is not st_dev on btrfs), so both must match: inode numbers repeat across filesystems.
test_host_lock_held() {
  local pid="$1" lock="$2" ino mm maj min
  [ -r /proc/locks ] || return 1
  ino="$(stat -c %i "$lock" 2>/dev/null)" || return 1
  mm="$(findmnt -no MAJ:MIN -T "$lock" 2>/dev/null | tr -d ' ')"
  case "$mm" in [0-9]*:[0-9]*) ;; *) return 1 ;; esac
  maj="${mm%%:*}"; min="${mm##*:}"
  awk -v p="$pid" -v want="$(printf '%02x:%02x:%s' "$maj" "$min" "$ino")" '$2 == "FLOCK" && $4 == "WRITE" && $5 == p && $6 == want { f = 1 } END { exit !f }' /proc/locks
}

# test_host_kill_locked [PORT [SIGNAL]] : for a restactd lsof cannot see, whose data directory is
# $RESTACT_DATA_DIR. The directory's lock file names the holder's pid (ADR-0125); it is signalled only
# when PORT is still bound, /proc/locks shows that pid currently holding the flock, the lock says it serves
# or is starting, and its command name is restactd. Anything else is not tied to this server and is left
# alone, with how to stop it.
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
  if ! test_host_lock_held "$pid" "$lock"; then
    echo "note: $lock names pid $pid, but /proc/locks does not show that pid holding the lock (the file is stale); leaving :$port alone." >&2
    return 0
  fi
  kill -"$sig" "$pid" 2>/dev/null || return 0
  for _ in $(seq 1 100); do test_host_running "$pid" || break; sleep 0.1; done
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
