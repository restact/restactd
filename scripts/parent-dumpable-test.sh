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
#       holding the flock on that file (device and inode), and leaves a stale lock's pid alone; the lock key
#       and the port probe work without ss, findmnt and XDG_RUNTIME_DIR, as on the CI runner image;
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

# lock_diag PID LOCKFILE : why test_host_kill_locked did not stop PID, printed where a CI log keeps it: the
# /proc/locks rows naming the pid or the lock's inode, the key test_host_lock_held looked for, and what the
# port probe saw (the cleanup returns at once when the port reads as free).
lock_diag() {
  local key ino
  echo "  diag: the failing call: ${TEST_HOST_LOCK_SEEN:-no rows read}"
  key="$(test_host_lock_key "$2")" || key="(none: findmnt and the flock probe both failed)"
  ino="$(stat -c %i "$2" 2>/dev/null)"
  echo "  diag: key looked for: $key (lock file $2)"
  echo "  diag: /proc/locks rows for pid $1 or inode ${ino:-?}:"
  awk -v p="$1" -v i="${ino:-none}" '$5 == p || $6 == p || $6 ~ (":" i "$") || $7 ~ (":" i "$") { print "    " $0 }' <(test_host_lock_rows | sort -u)
  if test_host_port_in_use "$RESTACT_TEST_PORT"; then
    echo "  diag: test_host_port_in_use :$RESTACT_TEST_PORT = bound (via $(test_host_port_probe_name))"
  else
    echo "  diag: test_host_port_in_use :$RESTACT_TEST_PORT = free (via $(test_host_port_probe_name)); the lock cleanup returns at once"
  fi
  echo "  diag: tools: ss=$(command -v ss || echo none) lsof=$(command -v lsof || echo none) findmnt=$(command -v findmnt || echo none) flock=$(command -v flock || echo none)"
}

# wait_flock_row PID : poll /proc/locks (up to 5 s) until a FLOCK row names PID, i.e. the holder has taken its lock.
wait_flock_row() {
  local _
  for _ in $(seq 1 50); do
    awk -v p="$1" '$2 == "FLOCK" && $5 == p { f = 1 } END { exit !f }' /proc/locks && return 0
    sleep 0.1
  done
  return 1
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
# A copy of bash blocked on a FIFO, not of sleep: a multi-call coreutils refuses to run under another name.
mkdir -p "$RUN_DIR/stale/locks"; STALE_BIN="$RUN_DIR/stale/restactd"; cp "$(command -v bash)" "$STALE_BIN"; mkfifo "$RUN_DIR/stale/hold"
# shellcheck disable=SC2016 # $0 is the child's
"$STALE_BIN" -c 'read -t 120 <>"$0"' "$RUN_DIR/stale/hold" & STALE=$!
printf '{"holder":"server","pid":%s,"since":0,"build":"x"}\n' "$STALE" >"$RUN_DIR/stale/locks/data-dir.lock"
NOTE="$(RESTACT_DATA_DIR="$RUN_DIR/stale" test_host_kill_locked 2>&1)"
case "$NOTE" in *"does not show that pid holding the lock"*) ok "the stale lock is declined with a note saying why" ;; *) bad "the stale lock was declined without a reason: '$NOTE'" ;; esac
if test_host_running "$STALE"; then ok "a stale lock's pid (a live restactd, no flock) is left alone"; else bad "the stale lock's pid was killed"; fi
kill "$STALE" 2>/dev/null; wait "$STALE" 2>/dev/null
curl -sf "$B/healthz" >/dev/null && ok "the real host is untouched by the stale lock" || bad "the real host died"
RESTACT_DATA_DIR="$RUN_DIR/data" test_host_kill_locked
if test_host_running "$LOCKPID"; then bad "the flock-verified lock pid $LOCKPID is still running"; lock_diag "$LOCKPID" "$RUN_DIR/data/locks/data-dir.lock"; else ok "the lock cleanup stopped the host holding the flock"; fi
wait_gone "$LOCKPID"; HOST=
NOTE="$(RESTACT_DATA_DIR="$RUN_DIR/data" test_host_kill_locked 2>&1)"
case "$NOTE" in *"is not bound"*) ok "an unbound port with a lock on file is reported, not skipped silently" ;; *) bad "no note for an unbound port: '$NOTE'" ;; esac
[ -z "$(RESTACT_DATA_DIR='' test_host_kill_locked 2>&1)" ] && ok "an ordinary caller with no data directory hears nothing" || bad "a caller with no data directory got a note"

say "[lock] the lock key matches the kernel's row on the run directory's own filesystem"
# Whatever filesystem the run directory is on (btrfs, tmpfs, overlay, ext4 ...): a held flock is seen, the key
# findmnt gives equals the one read back from the kernel, and the port probe works without ss.
REAL="$RUN_DIR/real.lock"; : >"$REAL"
flock -F -x "$REAL" sleep 60 & HOLDER=$!
wait_flock_row "$HOLDER" || bad "the holder never took its flock"
test_host_lock_held "$HOLDER" "$REAL" && ok "a live flock on $(findmnt -no FSTYPE -T "$REAL" 2>/dev/null || echo this filesystem) is seen as held" || { bad "a live flock was not seen as held"; lock_diag "$HOLDER" "$REAL"; }
test_host_lock_held $$ "$REAL" && bad "a pid that does not hold the flock was accepted" || ok "another pid is not held"
kill "$HOLDER" 2>/dev/null; wait "$HOLDER" 2>/dev/null
if command -v findmnt >/dev/null 2>&1 && command -v flock >/dev/null 2>&1; then
  K1="$(test_host_lock_key "$REAL")"; K2="$(test_host_lock_key_probe "$REAL")"
  [ -n "$K1" ] && [ "$K1" = "$K2" ] && ok "findmnt's key equals the kernel's own ($K1)" || bad "findmnt's key '$K1' differs from the kernel's '$K2'"
else
  say "  skipped: needs findmnt and flock"
fi
# Hide findmnt: the key must still come out, from the probe, and never decline silently.
K3="$(bash -c '. "$1"; findmnt() { return 127; }; command() { [ "$1" = -v ] && [ "$2" = findmnt ] && return 1; builtin command "$@"; }; test_host_lock_key "$2"' _ "$ROOT/scripts/lib/test-host.sh" "$REAL")"
[ -n "$K3" ] && [ "$K3" = "$(test_host_lock_key "$REAL")" ] && ok "without findmnt the key comes from the flock probe" || bad "no key without findmnt ('$K3')"
# Without ss and lsof the listening port is still seen, through /proc/net/tcp (the CI runner has neither).
if [ -r /proc/net/tcp ] && command -v python3 >/dev/null; then
  python3 - "$RUN_DIR/port" <<'PY' &
import socket, sys, time
s = socket.socket(); s.bind(("127.0.0.1", 0)); s.listen(1)
open(sys.argv[1], "w").write(str(s.getsockname()[1]))
time.sleep(60)
PY
  LPY=$!
  for _ in $(seq 1 50); do [ -s "$RUN_DIR/port" ] && break; sleep 0.1; done
  LPORT="$(cat "$RUN_DIR/port" 2>/dev/null)"
  if [ -n "$LPORT" ]; then
    PROC_ONLY="$(bash -c '. "$1"; command() { [ "$1" = -v ] && case "$2" in ss|lsof) return 1 ;; esac; builtin command "$@"; }; test_host_port_in_use "$2" && echo listening || echo free' _ "$ROOT/scripts/lib/test-host.sh" "$LPORT")"
    [ "$PROC_ONLY" = listening ] && ok "a listener is seen with ss and lsof absent (/proc/net/tcp)" || bad "a listener was missed with ss and lsof absent"
    FREE="$(bash -c '. "$1"; command() { [ "$1" = -v ] && case "$2" in ss|lsof) return 1 ;; esac; builtin command "$@"; }; test_host_port_in_use "$2" && echo listening || echo free' _ "$ROOT/scripts/lib/test-host.sh" "$((LPORT == 65535 ? 65534 : LPORT + 1))")"
    [ "$FREE" = free ] && ok "a neighbouring port with no listener reads as free" || bad "a port with no listener read as bound"
  else
    bad "the probe listener did not start"
  fi
  kill "$LPY" 2>/dev/null; wait "$LPY" 2>/dev/null
else
  say "  skipped: needs /proc/net/tcp and python3 (the synthetic socket rows below cover the parser)"
fi
# The parser on synthetic /proc/net/tcp rows: only a LISTEN row with the port as its LOCAL port counts.
NET4="$RUN_DIR/net-tcp"; NET6="$RUN_DIR/net-tcp6"; NETX="$RUN_DIR/net-tcp-other"
printf '  sl  local_address rem_address   st\n   0: 0100007F:2454 00000000:0000 0A 00000000:00000000\n' >"$NET4"
printf '  sl  local_address rem_address   st\n   0: 00000000000000000000000001000000:2455 00000000000000000000000000000000:0000 0A 00000000:00000000\n' >"$NET6"
printf '  sl  local_address rem_address   st\n   0: 0100007F:C350 0100007F:2456 0A 00000000:00000000\n   1: 0100007F:2456 0100007F:C351 01 00000000:00000000\n' >"$NETX"
test_host_proc_net_listening 9300 "$NET4" && ok "a LISTEN row for the port is seen" || bad "a LISTEN row was missed"
test_host_proc_net_listening 9301 "$NET4" && bad "a listener on 9300 read as 9301" || ok "another port is free"
test_host_proc_net_listening 9301 "$NET4" "$NET6" && ok "a tcp6 LISTEN row is seen" || bad "a tcp6 LISTEN row was missed"
test_host_proc_net_listening 9302 "$NETX" && bad "a row with the port only as its remote port, or a non-LISTEN row, counted" || ok "a remote-port match and a non-LISTEN row do not count"

say "[lock] test_host_lock_held decides from the row's device, inode, pid, lock kind and mode"
# Synthetic rows in the kernel's format, so every refusal is checked on any runner, whatever mounts it has.
SYN="$RUN_DIR/synthetic.lock"; : >"$SYN"; ROWS="$RUN_DIR/proc-locks"
KEY="$(test_host_lock_key "$SYN")"
if [ -n "$KEY" ]; then
  SYNDEV="${KEY%:*}"; SYNINO="${KEY##*:}"
  row() { printf '1: %s  ADVISORY  %s %s %s 0 EOF\n' "$1" "$2" "$3" "$4"; }   # row KIND MODE PID KEY
  held_by() { test_host_lock_held "$1" "$2" "$ROWS"; }
  row FLOCK WRITE 4242 "$KEY" >"$ROWS"
  held_by 4242 "$SYN" && ok "the exact row is accepted" || bad "the exact row was refused"
  row FLOCK WRITE 4242 "ff:ff:$SYNINO" >"$ROWS"
  held_by 4242 "$SYN" && bad "the right pid and inode on the wrong device was accepted" || ok "the wrong device is refused"
  row FLOCK WRITE 4242 "$SYNDEV:$((SYNINO + 1))" >"$ROWS"
  held_by 4242 "$SYN" && bad "the right pid and device on the wrong inode was accepted" || ok "the wrong inode is refused"
  row FLOCK WRITE 4243 "$KEY" >"$ROWS"
  held_by 4242 "$SYN" && bad "the right device and inode held by another pid was accepted" || ok "the wrong pid is refused"
  row POSIX WRITE 4242 "$KEY" >"$ROWS"
  held_by 4242 "$SYN" && bad "a POSIX lock was accepted as the flock" || ok "a POSIX lock is refused"
  row FLOCK READ 4242 "$KEY" >"$ROWS"
  held_by 4242 "$SYN" && bad "a read flock was accepted" || ok "a read flock is refused"
  printf '1: -> FLOCK  ADVISORY  WRITE 4242 %s 0 EOF\n' "$KEY" >"$ROWS"
  held_by 4242 "$SYN" && bad "a blocked waiter was accepted as the holder" || ok "a waiter is refused"
  test_host_lock_held 4242 "$SYN" "$RUN_DIR/no-such-file" && bad "an unreadable locks file was accepted" || ok "an unreadable locks file is refused"
  row FLOCK WRITE 4242 "$KEY" >"$ROWS"
  held_by 4242 "$RUN_DIR/no-such-lock" && bad "a lock file that does not exist was accepted" || ok "a missing lock file is refused"
  held_by 4242 "$RUN_DIR/no-such-lock"; [ $? -eq 2 ] && ok "a lock with no key gives status 2, distinct from not held" || bad "a lock with no key did not give status 2"
else
  bad "no lock key for $SYN: $(command -v findmnt || echo no findmnt), $(command -v flock || echo no flock)"
fi

say "[lock] a held flock is seen while other processes take and release locks"
# A table whose first read lacks the row stands for a read that missed it; the churn below does it for real.
FIFO="$RUN_DIR/rows.fifo"; mkfifo "$FIFO"; LATE="$RUN_DIR/late.lock"; : >"$LATE"; LATEROW="1: FLOCK  ADVISORY  WRITE 4242 $(test_host_lock_key "$LATE") 0 EOF"
( echo '1: FLOCK  ADVISORY  WRITE 1 00:00:1 0 EOF' >"$FIFO"; while :; do sleep 0.05; echo "$LATEROW" >"$FIFO"; done ) & WRITER=$!
# shellcheck disable=SC2016 # expanded by the child
timeout 20 bash -c '. "$1"; test_host_lock_held 4242 "$2" "$3"' _ "$ROOT/scripts/lib/test-host.sh" "$LATE" "$FIFO" && ok "a row the first read missed is still found" || bad "a row the first read missed was reported as not held"
kill "$WRITER" 2>/dev/null; wait "$WRITER" 2>/dev/null
if command -v python3 >/dev/null; then
  CHURN="$RUN_DIR/churn"; mkdir -p "$CHURN"
  python3 - "$CHURN" "$$" <<'PY' &
import fcntl, os, sys
files = [open(os.path.join(sys.argv[1], "c%d" % i), "w") for i in range(200)]
open(os.path.join(sys.argv[1], "ready"), "w").close()
while os.path.exists("/proc/" + sys.argv[2]):
    for f in files: fcntl.flock(f, fcntl.LOCK_EX)
    for f in files: fcntl.flock(f, fcntl.LOCK_UN)
PY
  CHURNER=$!; MISSED=0; ONE=0; TRIES=0
  for _ in $(seq 1 50); do [ -e "$CHURN/ready" ] && break; sleep 0.1; done
  [ -e "$CHURN/ready" ] || bad "the lock churn never started"
  for n in 1 2 3 4 5 6; do
    HELD="$CHURN/held$n"; : >"$HELD"; KEY="$(test_host_lock_key "$HELD")"
    flock -F -x "$HELD" sleep 60 & HOLDER=$!
    for _ in $(seq 1 50); do test_host_lock_held "$HOLDER" "$HELD" && break; sleep 0.1; done
    for _ in $(seq 1 25); do
      TRIES=$((TRIES+1))
      awk -v p="$HOLDER" -v k="$KEY" '$5 == p && $6 == k { f = 1 } END { exit !f }' /proc/locks || ONE=$((ONE+1))
      test_host_lock_held "$HOLDER" "$HELD" || MISSED=$((MISSED+1))
    done
    kill "$HOLDER" 2>/dev/null; wait "$HOLDER" 2>/dev/null
  done
  kill "$CHURNER" 2>/dev/null; wait "$CHURNER" 2>/dev/null
  [ "$MISSED" -eq 0 ] && ok "a held flock was seen $TRIES times of $TRIES (a single read missed it $ONE times)" || bad "a held flock was missed $MISSED times of $TRIES (a single read missed it $ONE times)"
else
  say "  skipped: needs python3"
fi

say "[lock] a flock on another device with the same inode number does not count as held"
# Two tmpfs mounts number inodes independently, so a file can be made on each with the same number. Any two
# writable tmpfs mounts on different devices will do: /dev/shm, $XDG_RUNTIME_DIR, whatever findmnt lists.
TMPFS_DIRS="/dev/shm ${XDG_RUNTIME_DIR:-}"
command -v findmnt >/dev/null 2>&1 && TMPFS_DIRS="$TMPFS_DIRS $(findmnt -rn -t tmpfs -o TARGET 2>/dev/null | tr '\n' ' ')"
if command -v python3 >/dev/null; then
  COLL="$RUN_DIR/collide"; mkdir -p "$COLL"
  # shellcheck disable=SC2086  # TMPFS_DIRS is a word list on purpose
  python3 - "$COLL" "$$" $TMPFS_DIRS <<'PY'
import os, sys
out, tag = sys.argv[1:3]
dirs = []
for d in sys.argv[3:]:
    if not d or not os.path.isdir(d) or not os.access(d, os.W_OK | os.X_OK):
        continue
    if os.stat(d).st_dev not in [os.stat(x).st_dev for x in dirs]:
        dirs.append(d)
if len(dirs) < 2:
    sys.exit(0)
da, db = [os.path.join(d, "restact-pd-" + tag) for d in dirs[:2]]
os.makedirs(da, exist_ok=True); os.makedirs(db, exist_ok=True)
open(os.path.join(out, "dirs"), "w").write(da + "\n" + db + "\n")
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
    flock -F -x "$HELD" sleep 60 & HOLDER=$!
    wait_flock_row "$HOLDER" || bad "the holder never took its flock"
    test_host_lock_held "$HOLDER" "$HELD" && ok "positive control: the holder is seen on its own file" || bad "the holder was not seen on the file it locks"
    test_host_lock_held "$HOLDER" "$NOLOCK" && bad "a lock on another device (same inode number) was accepted as held" || ok "same inode number on another device is not held"
    kill "$HOLDER" 2>/dev/null; wait "$HOLDER" 2>/dev/null
  elif [ -s "$COLL/dirs" ]; then
    say "  skipped: no inode collision between the two tmpfs mounts"
  else
    say "  skipped: fewer than two writable tmpfs mounts on different devices (the synthetic rows above cover the refusal)"
  fi
  if [ -s "$COLL/dirs" ]; then while read -r d; do rm -rf -- "$d"; done <"$COLL/dirs"; fi
else
  say "  skipped: needs python3 (the synthetic rows above cover the refusal)"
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
