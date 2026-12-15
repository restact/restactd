#!/usr/bin/env bash
# Selftest of scripts/lib/run-dir.sh, run through the cleanup shape every suite uses: success removes the run
# directory; a failure, TERM, a timeout, INT and HUP keep it and print its path, also when a second signal lands
# during the cleanup. RUN_DIR_LIB points at another copy.
set -u
cd "$(dirname "$0")/../.." || exit 2
lib="${RUN_DIR_LIB:-$PWD/scripts/lib/run-dir.sh}"
work="$(mktemp -d "${TMPDIR:-/tmp}/restact-run-dir-selftest.XXXXXX")" || exit 2
trap 'rm -rf "$work"' EXIT
fail=0
# probe MODE: a suite stand-in. Once its cleanup trap is set it writes its parent's pid and its run dir (the
# ready signal), then acts per MODE (sleep: blocks in wait; slow: the same, with a cleanup that marks its start and
# takes a second, the way a suite's host stop does).
probe="$work/probe.sh"
cat > "$probe" <<PROBE
set -u
. "$lib"
run_dir_init selftest
mode=\$1
cleanup() { local rc=\$?; [ "\$mode" = slow ] && { : > "$work/cleaning"; sleep 1; }; run_dir_finish "\$rc"; }
trap cleanup EXIT
echo "\$\$" > "$work/pid"
echo "\$PPID" > "$work/ppid"
echo "\$RUN_DIR" > "$work/path"
case "\$mode" in
  ok) exit 0 ;;
  fail) exit 1 ;;
  sleep|slow) sleep 30 >/dev/null 2>&1 & wait \$! ;;
esac
PROBE
check() { # name expected(kept|gone) want-exit; a kept dir must also be named on stderr
  local d; d="$(cat "$work/path" 2>/dev/null)"
  [ "$rc" -eq "$3" ] || { echo "FAIL: $1: exit $rc, want $3"; fail=1; }
  if [ -z "$d" ]; then echo "FAIL: $1: probe never made a run dir"; fail=1; return; fi
  if [ "$2" = kept ]; then
    [ -d "$d" ] || { echo "FAIL: $1: run dir was removed"; fail=1; return; }
    grep -q "run files kept in $d" "$work/err" || { echo "FAIL: $1: path not printed"; fail=1; }
    rm -rf "$d"
  else
    [ ! -e "$d" ] || { echo "FAIL: $1: run dir was kept"; fail=1; rm -rf "$d"; }
  fi
}
rm -f "$work/path"; bash "$probe" ok 2>"$work/err"; rc=$?; check "success" gone 0
rm -f "$work/path"; bash "$probe" fail 2>"$work/err"; rc=$?; check "failure" kept 1
ready() { for _ in $(seq 1 600); do [ -s "$work/path" ] && return; sleep 0.1; done; }
rm -f "$work/path"; bash "$probe" sleep 2>"$work/err" & pid=$!
ready; kill -TERM "$pid" 2>/dev/null; wait "$pid" 2>/dev/null; rc=$?; check "TERM" kept 143
# ALRM is how timeout's own timer fires: it marks the run timed out and signals the child, then the group. Sending
# it once the probe is ready keeps the real timeout path without racing a short duration; 60 s is only a backstop.
helpers=()
expire() { ( ready; kill -ALRM "$(cat "$work/ppid")" 2>/dev/null ) & helpers+=($!); }
rm -f "$work/path" "$work/ppid"; expire; timeout 60 bash "$probe" sleep 2>"$work/err"; rc=$?; check "timeout" kept 124
for sig in INT:130 HUP:129; do
  rm -f "$work/path" "$work/ppid"; expire
  timeout --preserve-status -s "${sig%:*}" 60 bash "$probe" sleep 2>"$work/err"; rc=$?
  check "${sig%:*}" kept "${sig#*:}"
done
# A second signal while the cleanup runs (a second Ctrl-C, or timeout's group signal arriving late under load) must
# not cut the cleanup short: it is sent only once the cleanup has started, so the case does not depend on load.
for sig in INT:130 TERM:143 HUP:129; do
  rm -f "$work/path" "$work/ppid" "$work/pid" "$work/cleaning" "$work/sent"; expire
  ( for _ in $(seq 1 600); do [ -e "$work/cleaning" ] && break; sleep 0.1; done
    kill -"${sig%:*}" "$(cat "$work/pid")" 2>/dev/null && : > "$work/sent" ) &
  helpers+=($!)
  timeout --preserve-status -s "${sig%:*}" 60 bash "$probe" slow 2>"$work/err"; rc=$?
  check "second ${sig%:*} during cleanup" kept "${sig#*:}"
  wait "${helpers[@]}" 2>/dev/null # this cell's helpers finish before the next cell rewrites the files they read
  [ -e "$work/sent" ] || { echo "FAIL: second ${sig%:*} during cleanup: the second signal was never delivered"; fail=1; }
done
wait "${helpers[@]}" 2>/dev/null
[ "$fail" -eq 0 ] && echo "run-dir selftest: ok"
exit "$fail"
