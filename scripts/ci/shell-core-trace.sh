#!/usr/bin/env bash
# shell-core-trace.sh DIR: print a backtrace of every bash core in DIR, then delete the core. lanes.sh runs it after a failed
# entry, because a shell that crashes leaves nothing else to find the cause with.
# The CI log is public: the trace has frames only, with no command line, argument values, locals, environment or memory.
# A core may be from an entry that passed, or from another lane: bash's own "Segmentation fault" line names the same pid.
# The ci.yml step before lanes.sh sets the core pattern this reads: core.%E.%p, where %E is the executable's path with ! for /.
set -uo pipefail
dir="${1:?usage: shell-core-trace.sh DIR}"
have_gdb() { command -v gdb >/dev/null 2>&1; }
exec 9<"$dir" && flock 9   # the lanes share DIR: one that fails meanwhile must not take a core whose gdb is still being installed
tried=""
for core in "$dir"/core.*!bash.*; do
  [ -f "$core" ] || continue
  if [ -z "$tried" ] && ! have_gdb && [ "${GITHUB_ACTIONS:-}" = true ]; then
    tried=1
    # Only a job that has already failed gets here, so a mirror outage cannot turn a green one red (check-no-apt.sh).
    echo "shell-core-trace: installing gdb"
    sudo -n timeout 300 sh -c 'apt-get update -qq && apt-get install -y -qq --no-install-recommends gdb' >/dev/null 2>&1
  fi
  have_gdb || { echo "shell-core-trace: bash crashed, but gdb is not available: no backtrace"; rm -f -- "$core"; continue; }
  exe="${core##*/core.}"; exe="${exe%.*}"; exe="${exe//!//}"
  echo "shell-core-trace: backtrace of $exe, pid ${core##*.}"
  timeout 120 gdb -nx -batch -iex 'set auto-load off' -iex 'set debuginfod enabled off' -iex 'set print frame-arguments none' \
    -iex 'set print entry-values no' -ex 'thread apply all bt 200' "$exe" "$core" </dev/null 2>&1 \
    | grep -E '^(#[0-9]+ |Thread [0-9]|Program terminated)' || echo "shell-core-trace: gdb gave no backtrace"
  rm -f -- "$core"
done
exit 0
