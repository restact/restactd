#!/usr/bin/env bash
# cpu-probe.sh <label> — print the runner's CPU view and cgroup CFS throttling counters (restact#365).
#
# The 408 flakes (restact#342) may come from the ARC pod's CPU quota throttling restactd mid-verb.
# Run once at the start of a heavy job and once (if: always()) at the end: the delta in
# nr_throttled / throttled_usec says how much throttling that job suffered. Informational only —
# this script NEVER fails the job. With $GITHUB_STEP_SUMMARY set it appends a one-line summary.
label="${1:-probe}"
{
  echo "== cpu-probe [$label] $(date -u +%FT%TZ)"
  echo "nproc: $(nproc 2>/dev/null || echo unavailable)"
  if [ -r /sys/fs/cgroup/cpu.max ]; then echo "cpu.max: $(cat /sys/fs/cgroup/cpu.max)"; else echo "cpu.max: missing (cgroup v2 file not readable)"; fi
  if [ -r /sys/fs/cgroup/cpu.stat ]; then cat /sys/fs/cgroup/cpu.stat; else echo "cpu.stat: missing (cgroup v2 file not readable)"; fi
} 2>&1 || true

max="missing"; [ -r /sys/fs/cgroup/cpu.max ] && max="$(cat /sys/fs/cgroup/cpu.max 2>/dev/null)"
stat() { [ -r /sys/fs/cgroup/cpu.stat ] && awk -v k="$1" '$1==k{print $2}' /sys/fs/cgroup/cpu.stat 2>/dev/null; }
np="$(stat nr_periods)"; nt="$(stat nr_throttled)"; tu="$(stat throttled_usec)"
line="cpu-probe [$label]: nproc=$(nproc 2>/dev/null || echo ?) cpu.max='${max}' nr_periods=${np:-n/a} nr_throttled=${nt:-n/a} throttled_usec=${tu:-n/a}"
echo "$line"
if [ -n "${GITHUB_STEP_SUMMARY:-}" ]; then echo "- $line" >>"$GITHUB_STEP_SUMMARY" 2>/dev/null || true; fi
exit 0
