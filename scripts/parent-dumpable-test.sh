#!/usr/bin/env bash
# Port knob + port-scoped cleanup: RESTACT_TEST_PORT, default 8080.
. "$(dirname "${BASH_SOURCE[0]}")/lib/test-host.sh"; test_host_preflight
. "$(dirname "${BASH_SOURCE[0]}")/lib/run-dir.sh"
# The isolating parent is non-dumpable (ADR-0178), so an escaped same-uid worker cannot read the HS256 key from
# /proc/<parent>/environ, and the suites' cleanup still stops that host although lsof/ss cannot see it, but only
# by a pid tied to the port: never by guessing among a shell's children.
#
#   (1) under RESTACT_ISOLATION=process the parent's environ is unreadable by the same uid, and it serves;
#   (2) test_host_kill_port leaves an unregistered hidden host alone, and stops it once its pid is adopted;
#   (3) test_host_kill_locked stops it through the data-dir lock only when /proc/locks shows the recorded pid
#       holding the flock on that file (device and inode), and leaves a stale lock's pid alone;
#   (4) in-process the parent stays dumpable (environ readable), and RESTACT_PARENT_DUMPABLE=1 restores that;
#   (5) a non-boolean RESTACT_PARENT_DUMPABLE refuses boot naming the variable.
# Linux only: /proc and PR_SET_DUMPABLE.
set -u

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT" || exit 2
[ "$(uname -s)" = Linux ] || { echo "SKIP: Linux only"; exit 0; }

B=localhost:$RESTACT_TEST_PORT
SECRET="dumpable-test-secret-$$-padding-to-32-bytes"
PASS=0; FAIL=0; HOST=; run_dir_init parent-dumpable; LOG="$RUN_DIR/host.log"

say() { printf '\033[1;34m==>\033[0m %s\n' "$*"; }
ok()  { PASS=$((PASS+1)); printf '  \033[32mPASS\033[0m %s\n' "$*"; }
bad() { FAIL=$((FAIL+1)); printf '  \033[31mFAIL\033[0m %s\n' "$*"; }

cleanup() { local rc=$?; [ -n "$HOST" ] && { kill "$HOST" 2>/dev/null; wait "$HOST" 2>/dev/null; }; [ -n "${STALE:-}" ] && kill "$STALE" 2>/dev/null; test_host_kill_port; run_dir_finish "$rc"; }
trap cleanup EXIT

start_host() { # start_host KEY=VAL...   (sets HOST to the pid it started)
  env RESTACT_JWT_SECRET="$SECRET" RESTACT_DATA_DIR="$RUN_DIR/data" RESTACT_COMPILE_CACHE_DIR="$RUN_DIR/cc" "$@" ./target/debug/restactd >"$LOG" 2>&1 &
  HOST=$!
  for _ in $(seq 1 3000); do
    curl -sf "$B/healthz" >/dev/null 2>&1 && return 0
    kill -0 "$HOST" 2>/dev/null || break
    sleep 0.1
  done
  bad "host failed to start (see $LOG)"; return 1
}

# wait_gone PID : reap a child, or give up after 10 s (a pid that ignores TERM must not hang the suite).
wait_gone() {
  local _
  for _ in $(seq 1 100); do test_host_running "$1" || break; sleep 0.1; done
  test_host_running "$1" && { kill -KILL "$1" 2>/dev/null; bad "pid $1 did not exit within 10 s"; }
  wait "$1" 2>/dev/null
  return 0
}

# environ_state PID -> "readable" (holds the secret), "denied", "gone" (no such process), or "other".
environ_state() {
  local out
  [ -d "/proc/$1" ] || { echo gone; return; }
  if out="$(tr '\0' '\n' 2>/dev/null <"/proc/$1/environ")"; then
    case "$out" in *"$SECRET"*) echo readable ;; *) echo other ;; esac
  else
    echo denied
  fi
}

say "[process] the isolating parent is non-dumpable"
start_host RESTACT_ISOLATION=process || exit 1
PID=$HOST
[ "$(environ_state "$PID")" = denied ] && ok "same-uid read of the parent's /proc/<pid>/environ is refused" || bad "parent's environ is readable by the same uid: $(environ_state "$PID")"
curl -sf "$B/healthz" >/dev/null && ok "a non-dumpable parent still serves" || bad "healthz failed"

say "[process] the port cleanup never guesses at a hidden host"
test_host_kill_port 2>/dev/null
if kill -0 "$PID" 2>/dev/null && curl -sf "$B/healthz" >/dev/null; then ok "an unregistered hidden host is left running"; else bad "cleanup stopped a host no script registered for the port"; fi
test_host_adopt "$PID"
test_host_kill_port
if test_host_running "$PID"; then bad "cleanup left the adopted pid $PID running"; else ok "cleanup stopped the adopted host"; fi
wait_gone "$PID"; HOST=
test_host_port_in_use "$RESTACT_TEST_PORT" && bad "port $RESTACT_TEST_PORT still held after cleanup" || ok "port $RESTACT_TEST_PORT is free after cleanup"

say "[process] the lock cleanup needs the flock, not just a pid in the file"
start_host RESTACT_ISOLATION=process || exit 1
LOCKPID=$HOST
# A stale lock names a live restactd that does not hold the flock: it must be left alone.
mkdir -p "$RUN_DIR/stale/locks"; STALE_BIN="$RUN_DIR/stale/restactd"; cp "$(command -v sleep)" "$STALE_BIN"
"$STALE_BIN" 120 & STALE=$!
printf '{"holder":"server","pid":%s,"since":0,"build":"x"}\n' "$STALE" >"$RUN_DIR/stale/locks/data-dir.lock"
RESTACT_DATA_DIR="$RUN_DIR/stale" test_host_kill_locked 2>/dev/null
if test_host_running "$STALE"; then ok "a stale lock's pid (a live restactd, no flock) is left alone"; else bad "the stale lock's pid was killed"; fi
kill "$STALE" 2>/dev/null; wait "$STALE" 2>/dev/null
curl -sf "$B/healthz" >/dev/null && ok "the real host is untouched by the stale lock" || bad "the real host died"
RESTACT_DATA_DIR="$RUN_DIR/data" test_host_kill_locked
if test_host_running "$LOCKPID"; then bad "the flock-verified lock pid $LOCKPID is still running"; else ok "the lock cleanup stopped the host holding the flock"; fi
wait_gone "$LOCKPID"; HOST=

say "[lock] a flock on another device with the same inode number does not count as held"
# Two tmpfs mounts number inodes independently, so a file can be made on each with the same number.
if [ -d /dev/shm ] && [ -d "${XDG_RUNTIME_DIR:-/nonexistent}" ] && command -v python3 >/dev/null; then
  COLL="$RUN_DIR/collide"; mkdir -p "$COLL"
  python3 - "$COLL" "/dev/shm/restact-pd-$$" "$XDG_RUNTIME_DIR/restact-pd-$$" <<'PY'
import os, sys
out, da, db = sys.argv[1:4]
os.makedirs(da, exist_ok=True); os.makedirs(db, exist_ok=True)
a = b = None
for i in range(60000):
    if a is None or (b is not None and os.stat(b).st_ino > os.stat(a).st_ino):
        a = os.path.join(da, "a%d" % i); open(a, "w").close()
    else:
        b = os.path.join(db, "b%d" % i); open(b, "w").close()
    if a and b and os.stat(a).st_ino == os.stat(b).st_ino and os.stat(a).st_dev != os.stat(b).st_dev:
        open(os.path.join(out, "paths"), "w").write(a + "\n" + b + "\n"); break
PY
  if [ -s "$COLL/paths" ]; then
    NOLOCK=$(sed -n 1p "$COLL/paths"); HELD=$(sed -n 2p "$COLL/paths")
    flock -x "$HELD" sleep 60 & HOLDER=$!
    sleep 0.5
    test_host_lock_held "$HOLDER" "$HELD" && ok "positive control: the holder is seen on its own file" || bad "the holder was not seen on the file it locks"
    test_host_lock_held "$HOLDER" "$NOLOCK" && bad "a lock on another device (same inode number) was accepted as held" || ok "same inode number on another device is not held"
    kill "$HOLDER" 2>/dev/null; wait "$HOLDER" 2>/dev/null
  else
    say "  skipped: no inode collision between the two tmpfs mounts"
  fi
  rm -rf "/dev/shm/restact-pd-$$" "$XDG_RUNTIME_DIR/restact-pd-$$"
else
  say "  skipped: needs /dev/shm, \$XDG_RUNTIME_DIR and python3"
fi

say "[in-process] the parent stays dumpable"
start_host || exit 1
[ "$(environ_state "$HOST")" = readable ] && ok "in-process parent's environ is readable" || bad "in-process parent should stay dumpable: $(environ_state "$HOST")"
kill "$HOST" 2>/dev/null; wait "$HOST" 2>/dev/null; HOST=; test_host_kill_port

say "[process] RESTACT_PARENT_DUMPABLE=1 opts out and warns"
start_host RESTACT_ISOLATION=process RESTACT_PARENT_DUMPABLE=1 || exit 1
[ "$(environ_state "$HOST")" = readable ] && ok "opt-out leaves the parent dumpable" || bad "opt-out ignored: $(environ_state "$HOST")"
grep -qE 'warning:.*RESTACT_PARENT_DUMPABLE' "$LOG" && ok "boot log warns about the opt-out" || bad "no boot warning naming RESTACT_PARENT_DUMPABLE"
kill "$HOST" 2>/dev/null; wait "$HOST" 2>/dev/null; HOST=; test_host_kill_port

say "[process] a non-boolean RESTACT_PARENT_DUMPABLE refuses boot"
env RESTACT_JWT_SECRET="$SECRET" RESTACT_DATA_DIR="$RUN_DIR/data2" RESTACT_COMPILE_CACHE_DIR="$RUN_DIR/cc" RESTACT_ISOLATION=process RESTACT_PARENT_DUMPABLE=banana timeout 30 ./target/debug/restactd >"$LOG" 2>&1
rc=$?
[ "$rc" -ne 0 ] && [ "$rc" -ne 124 ] && grep -q RESTACT_PARENT_DUMPABLE "$LOG" && ok "junk value refused, naming the variable (exit $rc)" || bad "junk value: exit $rc, log: $(head -c 300 "$LOG")"

echo; echo "passed: $PASS, failed: $FAIL"
[ "$FAIL" -eq 0 ]
