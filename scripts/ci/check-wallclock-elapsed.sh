#!/usr/bin/env bash
# Fail when a black-box suite (or a python fixture it runs) bounds elapsed time with the wall clock
# ($SECONDS, date +%s, time.time()); a clock step on a runner then fails a timing assertion (restact#2050).
# Benchmarks (scripts/bench-*, scripts/perf) report durations and assert nothing, so they are not scanned.
# A real wall-clock timestamp is marked `# wallclock-ok: <reason>` on its line or the line above.
# Usage: scripts/ci/check-wallclock-elapsed.sh [FILE...]   (default: every suite script and fixture)
set -u
cd "$(dirname "$0")/../.." || exit 2
here=scripts/ci
if [ $# -gt 0 ]; then files=("$@"); else
  mapfile -t files < <(git ls-files -- 'scripts/*.sh' 'scripts/*.py' 'cli/scripts/mcp/*.sh' ':!scripts/ci/testdata' ':!scripts/bench-*' ':!scripts/lib/bench_*' ':!scripts/perf')
fi
[ ${#files[@]} -gt 0 ] || { echo "check-wallclock-elapsed: no files to scan" >&2; exit 2; }
exec python3 -I "$here/check_wallclock_elapsed.py" "${files[@]}"
