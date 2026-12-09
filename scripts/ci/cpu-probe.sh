#!/usr/bin/env bash
# cpu-probe.sh <label> — print what tells a slow runner from a real bug (restact#365, restactd#2022): the CPU model,
# nproc, steal and iowait from /proc/stat, load, memory, disk, the runner image and the shell and coreutils versions;
# on a pod with a CPU quota (a cgroup cpu.max other than `max`) also the CFS throttling counters; and the memory
# counters (memory-counters.sh), so a host the kernel killed shows as a rise in oom_kill.
#
# Run once at the start of a heavy job and once (if: always()) at the end. The `start` call stores its counters and
# the next call also prints steal and iowait over the bracket. The counters live in $CPU_PROBE_STATE, else in
# $RUNNER_TEMP (per job); with neither there is no bracket. Informational only: this script NEVER fails the job.
# With $GITHUB_STEP_SUMMARY set it appends the two summary lines.
# CPU_PROBE_PROC (default /proc) and CPU_PROBE_CGROUP (default /sys/fs/cgroup) point it at other roots (tests).
label="${1:-probe}"
PROC="${CPU_PROBE_PROC:-/proc}"
CG="${CPU_PROBE_CGROUP:-/sys/fs/cgroup}"
STATE="${CPU_PROBE_STATE:-${RUNNER_TEMP:+$RUNNER_TEMP/cpu-probe.state}}"
[ "$label" != start ] || { [ -z "$STATE" ] || rm -f "$STATE"; }
here="$(dirname "$0")"
# shellcheck source=scripts/ci/memory-counters.sh
. "$here/memory-counters.sh"
# shellcheck source=scripts/ci/cpu-counters.sh
. "$here/cpu-counters.sh"

model="n/a"
if [ -r "$PROC/cpuinfo" ]; then
  model="$(awk -F': *' '/^(model name|Model|Hardware)[ \t]*:/ { print $2; exit }' "$PROC/cpuinfo" 2>/dev/null)"
  model="${model:-n/a}"
fi
load="n/a"; [ -r "$PROC/loadavg" ] && load="$(awk '{ print $1, $2, $3 }' "$PROC/loadavg" 2>/dev/null)"
quota=0; cg_has_quota "$CG" && quota=1
max="none"; [ "$quota" = 1 ] && max="$(cat "$CG/cpu.max" 2>/dev/null)"
first_line() { "$@" 2>&1 | head -n 1; }
{
  echo "== cpu-probe [$label] $(date -u +%FT%TZ)"
  echo "cpu.model: $model"
  echo "nproc: $(nproc 2>/dev/null || echo unavailable)"
  echo "loadavg: ${load:-n/a}"
  echo "image: ImageOS=${ImageOS:-n/a} ImageVersion=${ImageVersion:-n/a}"
  echo "bash: $(first_line bash --version)"
  echo "coreutils: $(first_line ls --version)"
  if [ "$quota" = 1 ]; then echo "cpu.max: $max"; cat "$CG/cpu.stat" 2>/dev/null; else echo "cpu.max: none (no cgroup v2 CPU quota)"; fi
  if command -v free >/dev/null 2>&1; then free -m; fi
  if [ -n "${RUNNER_TEMP:-}" ]; then df -h / "$RUNNER_TEMP"; else df -h /; fi
} 2>&1 || true

stat() { [ "$quota" = 1 ] && [ -r "$CG/cpu.stat" ] && awk -v k="$1" '$1==k{print $2}' "$CG/cpu.stat" 2>/dev/null; }
np="$(stat nr_periods)"; nt="$(stat nr_throttled)"; tu="$(stat throttled_usec)"

now="$(cpu_jiffies)"
steal_j="n/a"; iow_j="n/a"; steal_p="n/a"; iow_p="n/a"; delta=""
if [ "$now" != "n/a" ]; then
  read -r _ steal_j iow_j <<<"$now"
  steal_p="$(cpu_delta_pct steal "0 0 0" "$now")"; iow_p="$(cpu_delta_pct iowait "0 0 0" "$now")"
  prev=""; [ -z "$STATE" ] || prev="$(cat "$STATE" 2>/dev/null)"
  if [ -n "$prev" ]; then delta=" steal_delta_pct=$(cpu_delta_pct steal "$prev" "$now") iowait_delta_pct=$(cpu_delta_pct iowait "$prev" "$now")"; fi
  [ -z "$STATE" ] || echo "$now" >"$STATE" 2>/dev/null || true
fi
line="cpu-probe [$label]: nproc=$(nproc 2>/dev/null || echo ?) cpu.max='${max}' nr_periods=${np:-n/a} nr_throttled=${nt:-n/a} throttled_usec=${tu:-n/a} steal_jiffies=$steal_j iowait_jiffies=$iow_j steal_pct=$steal_p iowait_pct=$iow_p$delta"
mline="mem-probe [$label]: $(memory_counters)"
echo "$line"; echo "$mline"
if [ -n "${GITHUB_STEP_SUMMARY:-}" ]; then printf -- '- %s\n- %s\n' "$line" "$mline" >>"$GITHUB_STEP_SUMMARY" 2>/dev/null || true; fi
exit 0
