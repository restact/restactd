#!/usr/bin/env bash
# Selftest of scripts/lib/run-dir.sh, run through the cleanup shape every suite uses: success removes the run
# directory; a failure, a TERM and a timeout keep it and print its path. RUN_DIR_LIB points at another copy.
set -u
cd "$(dirname "$0")/../.." || exit 2
lib="${RUN_DIR_LIB:-$PWD/scripts/lib/run-dir.sh}"
work="$(mktemp -d "${TMPDIR:-/tmp}/restact-run-dir-selftest.XXXXXX")" || exit 2
trap 'rm -rf "$work"' EXIT
fail=0
# probe MODE: a suite stand-in. Prints its run dir on fd 3's file, then acts per MODE.
probe="$work/probe.sh"
cat > "$probe" <<PROBE
set -u
. "$lib"
run_dir_init selftest
echo "\$RUN_DIR" > "$work/path"
cleanup() { local rc=\$?; run_dir_finish "\$rc"; }
trap cleanup EXIT
case "\$1" in
  ok) exit 0 ;;
  fail) exit 1 ;;
  sleep) sleep 30 & wait \$! ;;
esac
PROBE
check() { # name expected(kept|gone) stderr-must-name-path(0|1)
  local d; d="$(cat "$work/path" 2>/dev/null)"
  if [ -z "$d" ]; then echo "FAIL: $1: probe never made a run dir"; fail=1; return; fi
  if [ "$2" = kept ]; then
    [ -d "$d" ] || { echo "FAIL: $1: run dir was removed"; fail=1; return; }
    grep -q "run files kept in $d" "$work/err" || { echo "FAIL: $1: path not printed"; fail=1; }
    rm -rf "$d"
  else
    [ ! -e "$d" ] || { echo "FAIL: $1: run dir was kept"; fail=1; rm -rf "$d"; }
  fi
}
rm -f "$work/path"; bash "$probe" ok 2>"$work/err"; check "success" gone
rm -f "$work/path"; bash "$probe" fail 2>"$work/err"; check "failure" kept
rm -f "$work/path"; bash "$probe" sleep 2>"$work/err" & pid=$!
for _ in $(seq 1 50); do [ -s "$work/path" ] && break; sleep 0.1; done
sleep 0.3; kill -TERM "$pid" 2>/dev/null; wait "$pid" 2>/dev/null; check "TERM" kept
rm -f "$work/path"; timeout 2 bash "$probe" sleep 2>"$work/err"; check "timeout" kept
[ "$fail" -eq 0 ] && echo "run-dir selftest: ok"
exit "$fail"
