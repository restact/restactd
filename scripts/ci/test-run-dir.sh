#!/usr/bin/env bash
# Selftest of scripts/lib/run-dir.sh, run through the cleanup shape every suite uses: success removes the run
# directory; a failure, TERM, a timeout, INT and HUP keep it and print its path. RUN_DIR_LIB points at another copy.
set -u
cd "$(dirname "$0")/../.." || exit 2
lib="${RUN_DIR_LIB:-$PWD/scripts/lib/run-dir.sh}"
work="$(mktemp -d "${TMPDIR:-/tmp}/restact-run-dir-selftest.XXXXXX")" || exit 2
trap 'rm -rf "$work"' EXIT
fail=0
# probe MODE: a suite stand-in. Once its cleanup trap is set it writes its parent's pid and its run dir (the
# ready signal), then acts per MODE (sleep: blocks in wait).
probe="$work/probe.sh"
cat > "$probe" <<PROBE
set -u
. "$lib"
run_dir_init selftest
cleanup() { local rc=\$?; run_dir_finish "\$rc"; }
trap cleanup EXIT
echo "\$PPID" > "$work/ppid"
echo "\$RUN_DIR" > "$work/path"
case "\$1" in
  ok) exit 0 ;;
  fail) exit 1 ;;
  sleep) sleep 30 >/dev/null 2>&1 & wait \$! ;;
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
expire() { ( ready; kill -ALRM "$(cat "$work/ppid")" 2>/dev/null ) & }
rm -f "$work/path" "$work/ppid"; expire; timeout 60 bash "$probe" sleep 2>"$work/err"; rc=$?; check "timeout" kept 124
for sig in INT:130 HUP:129; do
  rm -f "$work/path" "$work/ppid"; expire
  timeout --preserve-status -s "${sig%:*}" 60 bash "$probe" sleep 2>"$work/err"; rc=$?
  check "${sig%:*}" kept "${sig#*:}"
done
wait
[ "$fail" -eq 0 ] && echo "run-dir selftest: ok"
exit "$fail"
