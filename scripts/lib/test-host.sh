# shellcheck shell=bash
# Shared port knob + port-scoped host cleanup for the black-box suites (restact#300).
# Source it (never execute it), from a script that lives in scripts/:
#     . "$(dirname "${BASH_SOURCE[0]}")/lib/test-host.sh"
# (cli/scripts/mcp/lib.sh sources it for the MCP suites.)
#
# RESTACT_GUESTS_PREBUILT=1 (set by scripts/ci/lanes.sh): build_guest only checks that the prebuilt artifact exists (require_guest never builds).
#
# Sources lib/mono.sh (mono_ms, mono_s) for elapsed-time bounds.
#
# Also exports RESTACT_SEED_DIRS (default: empty, so suites that do not use the example/doc bundles skip
# startup seeding). Call test_host_seed_default after sourcing this file in suites that rely on seeded examples/docs.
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

# shellcheck source=scripts/lib/mono.sh
. "$(dirname "${BASH_SOURCE[0]}")/mono.sh"

# Default to empty RESTACT_SEED_DIRS so unrelated suites skip seeding the example verbs and fixture docs on every
# host boot (ADR-0193). Suites that rely on the seeded examples/docs call test_host_seed_default right after sourcing
# this file (never the live docs/ tree, so a prose edit under docs/ cannot change a verdict; restact#372).
# A caller that pre-sets RESTACT_SEED_DIRS before sourcing (even to the empty string) keeps it: the default never overwrites it.
_TH_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
_TH_SEED_EXPLICIT="${RESTACT_SEED_DIRS+x}"
RESTACT_SEED_DIRS="${RESTACT_SEED_DIRS-}"
export RESTACT_SEED_DIRS
test_host_seed_default() {
  [ -z "$_TH_SEED_EXPLICIT" ] || return 0
  RESTACT_SEED_DIRS="$_TH_ROOT/examples:$_TH_ROOT/scripts/fixtures/docs"
  export RESTACT_SEED_DIRS
}

# macOS has no Landlock, and `required` (the default under RESTACT_ISOLATION=process) refuses to start without it,
# so a suite run there confines nothing. An explicit RESTACT_WORKER_CONFINEMENT wins (the rule: lib/confinement-default.sh).
. "$(dirname "${BASH_SOURCE[0]}")/confinement-default.sh"
confinement_apply

# file_size PATH -> size in bytes; file_mode PATH -> permission bits in octal (e.g. 600).
# GNU stat first: on Linux `stat -f` means file-system status and would print the wrong thing, while
# macOS's BSD stat rejects -c with no output and falls through to -f.
file_size() { stat -c %s "$1" 2>/dev/null || stat -f %z "$1"; }
file_mode() { stat -c %a "$1" 2>/dev/null || stat -f %Lp "$1"; }

# test_host_listeners PORT -> PIDs listening on PORT (may be empty even if the port is held, when
# the holder belongs to another user, e.g. a docker-proxy).
test_host_listeners() { lsof -tiTCP:"$1" -sTCP:LISTEN 2>/dev/null || true; }

# test_host_port_in_use PORT -> status 0 if anything at all listens on PORT. ss first; without it on Linux the
# kernel's own socket table (/proc/net/tcp{,6}, state 0A = LISTEN), which lists every process's sockets in
# this network namespace, so it sees a non-dumpable restactd that lsof cannot. lsof last, for macOS.
test_host_port_in_use() {
  if command -v ss >/dev/null 2>&1; then
    [ -n "$(ss -H -ltn "sport = :$1" 2>/dev/null)" ]
  elif [ -r /proc/net/tcp ] || [ -r /proc/net/tcp6 ]; then
    test_host_proc_net_listening "$1"
  else
    [ -n "$(test_host_listeners "$1")" ]
  fi
}

# test_host_proc_net_listening PORT [FILE...] : status 0 if a socket table in the /proc/net/tcp format (default
# /proc/net/tcp and tcp6) has a LISTEN row (state 0A) whose LOCAL port is PORT; a row that only has PORT as its
# remote port, or is in another state, does not count.
test_host_proc_net_listening() {
  local port="$1"; shift
  [ "$#" -gt 0 ] || set -- /proc/net/tcp /proc/net/tcp6
  cat "$@" 2>/dev/null | awk -v h=":$(printf '%04X' "$port")" '$4 == "0A" && substr($2, length($2) - 4) == h { f = 1 } END { exit !f }'
}

# test_host_port_probe_name -> which tool test_host_port_in_use reads, for a note that says why it saw nothing.
test_host_port_probe_name() {
  if command -v ss >/dev/null 2>&1; then echo ss
  elif [ -r /proc/net/tcp ] || [ -r /proc/net/tcp6 ]; then echo /proc/net/tcp
  else echo lsof; fi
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

# test_host_wait_exit PID SECS [PROBE...] : 0 once a host this shell started exits by itself (status in
# TEST_HOST_EXIT); 1 if it is still running after SECS or PROBE (a command) succeeds, and it is then killed
# and reaped (TEST_HOST_SERVED=1 when PROBE succeeded), or if a signal ended it (TEST_HOST_EXIT above 128).
# A short fixed poll misreads a slow boot as a start.
# shellcheck disable=SC2034  # the TEST_HOST_* results are read by the calling suite
test_host_wait_exit() {
  local pid="$1" bound="$2" t0 now; t0=$(mono_s); shift 2
  TEST_HOST_EXIT='' TEST_HOST_SERVED=0
  while kill -0 "$pid" 2>/dev/null; do
    { [ $# -gt 0 ] && "$@" >/dev/null 2>&1; } && TEST_HOST_SERVED=1
    now=$(mono_s)
    if [ "$TEST_HOST_SERVED" = 1 ] || [ $((now - t0)) -ge "$bound" ]; then
      TEST_HOST_WAITED=$((now - t0))
      kill "$pid" 2>/dev/null; wait "$pid" 2>/dev/null
      return 1
    fi
    sleep 0.1
  done
  wait "$pid"; TEST_HOST_EXIT=$?
  TEST_HOST_WAITED=$(($(mono_s) - t0))
  [ "$TEST_HOST_EXIT" -le 128 ]
}

# test_host_not_refused LOG : why test_host_wait_exit returned 1, with the tail of the host's LOG.
test_host_not_refused() {
  if [ "$TEST_HOST_SERVED" = 1 ]; then printf 'serving, did not refuse'
  elif [ -n "$TEST_HOST_EXIT" ]; then printf 'ended by signal %s, not a refusal' "$((TEST_HOST_EXIT - 128))"
  else printf 'still running after %s s' "$TEST_HOST_WAITED"; fi
  printf '; log tail: %s' "$(tail -3 "$1" 2>/dev/null | tr '\n' '|' | cut -c1-300)"
}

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

# test_host_lock_rows [FILE] : the rows of /proc/locks (or FILE), read ten times over, so expect repeats. The kernel
# gives the table out in pieces, and a lock released between two of them can hide the row of one that is still held.
test_host_lock_rows() {
  local f="${1:-/proc/locks}"
  cat "$f" "$f" "$f" "$f" "$f" "$f" "$f" "$f" "$f" "$f"
}

# test_host_lock_key_probe LOCKFILE : the /proc/locks key (MAJ:MIN:INODE, hex device) of LOCKFILE, read back from the
# kernel: take our own flock on a fresh file beside it and copy the device the kernel prints on that row. For when
# findmnt is missing or says nothing usable. The row is told apart by our pid (flock(1) forks unless -F, so the
# holder is the shell or its parent), since inode numbers repeat across filesystems. Needs flock(1) and a writable
# directory (the probe sits beside the lock so both are on one superblock, whose device the kernel prints); status 1
# otherwise.
test_host_lock_key_probe() {
  local lock="$1" probe pino ino row prog
  command -v flock >/dev/null 2>&1 || return 1
  ino="$(stat -c %i "$lock" 2>/dev/null)" || return 1
  probe="$(mktemp "$(dirname "$lock")/.lock-key-probe.XXXXXX" 2>/dev/null)" || return 1
  pino="$(stat -c %i "$probe" 2>/dev/null)" || { rm -f "$probe"; return 1; }
  # shellcheck disable=SC2016  # an awk program, not a shell expansion
  prog='$2 == "FLOCK" && $4 == "WRITE" && ($5 == a || $5 == b) && split($6, k, ":") == 3 && k[3] == i { print $6; exit }'
  # shellcheck disable=SC2016  # $$ and $PPID are meant to expand in the inner shell, which is the lock holder
  row="$(flock -x -w 5 "$probe" sh -c "$(declare -f test_host_lock_rows)"'
    test_host_lock_rows | awk -v a="$$" -v b="$PPID" -v i="$1" "$2"' sh "$pino" "$prog" 2>/dev/null)"
  rm -f "$probe"
  [ -n "$row" ] || return 1
  printf '%s:%s\n' "${row%:*}" "$ino"
}

# test_host_lock_key LOCKFILE : print the key /proc/locks uses for LOCKFILE (MAJ:MIN:INODE, device in hex as the
# mount's MAJ:MIN, which is not st_dev on btrfs; inode numbers repeat across filesystems, so both must match),
# status 1 if it cannot be worked out. findmnt first; without it, the kernel's own spelling via the probe.
test_host_lock_key() {
  local lock="$1" ino mm
  ino="$(stat -c %i "$lock" 2>/dev/null)" || return 1
  if command -v findmnt >/dev/null 2>&1; then
    mm="$(findmnt -no MAJ:MIN -T "$lock" 2>/dev/null | head -n 1 | tr -d ' ')"
    case "$mm" in [0-9]*:[0-9]*) printf '%02x:%02x:%s\n' "${mm%%:*}" "${mm##*:}" "$ino"; return 0 ;; esac
  fi
  test_host_lock_key_probe "$lock"
}

# test_host_lock_held PID LOCKFILE [ROWS] : status 0 if /proc/locks (or the file ROWS, for synthetic rows in a suite)
# shows PID holding a write flock on LOCKFILE at some point during the reads; 1 if not (TEST_HOST_LOCK_SEEN then says what was seen), 2 if no key for LOCKFILE can be built.
# The lock file's recorded pid alone is not proof: a crashed host leaves it behind, and the pid may since
# belong to anything. A POSIX or read lock, a waiter ("->" rows) and a lock on another device with the same inode
# number do not count.
test_host_lock_held() {
  local pid="$1" lock="$2" locks="${3:-/proc/locks}" key rows
  TEST_HOST_LOCK_SEEN=''
  [ -r "$locks" ] || return 1
  key="$(test_host_lock_key "$lock")" || return 2
  rows="$(test_host_lock_rows "$locks")"
  awk -v p="$pid" -v want="$key" '$2 == "FLOCK" && $4 == "WRITE" && $5 == p && $6 == want { f = 1 } END { exit !f }' <<<"$rows" && return 0
  # shellcheck disable=SC2034  # read by the callers' messages
  TEST_HOST_LOCK_SEEN="looked for $key; $(awk -v p="$pid" -v i=":${key##*:}" '{ n++ } ($5 == p || $6 == p || index($0 " ", i " ")) && !s[$0]++ { r = r "; " $0 } END { print n + 0 " rows in ten reads" (r == "" ? ", none for the pid or inode" : r) }' <<<"$rows")"
  return 1
}

# test_host_kill_locked [PORT [SIGNAL]] : for a restactd lsof cannot see, whose data directory is
# $RESTACT_DATA_DIR. The directory's lock file names the holder's pid (ADR-0125); it is signalled only
# when PORT is still bound, /proc/locks shows that pid currently holding the flock, the lock says it serves
# or is starting, and its command name is restactd. Anything else is not tied to this server and is left
# alone, with a note saying why and how to stop it. Never declines silently: a caller that sees no note and
# a live host must be able to trust that the port was free.
test_host_kill_locked() {
  local port="${1:-$RESTACT_TEST_PORT}" sig="${2:-TERM}" lock text pid held
  lock="${RESTACT_DATA_DIR:-}/locks/data-dir.lock"
  if ! test_host_port_in_use "$port"; then
    # Quiet unless a data directory was named and has a lock: an ordinary caller has nothing to say.
    [ -n "${RESTACT_DATA_DIR:-}" ] && [ -e "$lock" ] && echo "note: :$port is not bound (checked with $(test_host_port_probe_name)); nothing to stop for $lock." >&2
    return 0
  fi
  if [ -n "$(test_host_listeners "$port")" ]; then   # something visible holds it: test_host_kill_port's job
    echo "note: :$port is held by a process lsof can see (pid $(test_host_listeners "$port" | tr '\n' ' ')); that is test_host_kill_port's job, leaving it alone." >&2
    return 0
  fi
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
  test_host_lock_held "$pid" "$lock"; held=$?
  if [ "$held" -eq 2 ]; then
    echo "note: :$port is bound and $lock names pid $pid, but its /proc/locks key could not be worked out (no usable findmnt, and the flock probe beside it failed); leaving it alone." >&2
    return 0
  elif [ "$held" -ne 0 ]; then
    echo "note: $lock names pid $pid, but /proc/locks does not show that pid holding the lock (the file is stale); leaving :$port alone. [$TEST_HOST_LOCK_SEEN]" >&2
    return 0
  fi
  if ! kill -"$sig" "$pid" 2>/dev/null; then
    echo "note: could not signal pid $pid (holder of $lock, serving :$port); it may have just exited or belong to another user." >&2
    return 0
  fi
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
