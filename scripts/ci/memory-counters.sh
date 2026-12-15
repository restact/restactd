#!/usr/bin/env bash
# memory-counters.sh: one line with the cgroup's memory.max, memory.peak, oom and oom_kill counts and the node's
# pressure (/proc/pressure, avg10/avg60). Source it and call memory_counters, or run it; a missing or unreadable
# file prints n/a, so it never fails its caller. MEMORY_COUNTERS_CGROUP points it at another cgroup dir and
# CPU_PROBE_PROC at another /proc (tests).

memory_counters() {
  local cg="${MEMORY_COUNTERS_CGROUP:-${CPU_PROBE_CGROUP:-/sys/fs/cgroup}}" proc="${CPU_PROBE_PROC:-/proc}" max peak oom kill r out
  max="n/a"; [ -r "$cg/memory.max" ] && max="$(cat "$cg/memory.max" 2>/dev/null)"
  peak="n/a"; [ -r "$cg/memory.peak" ] && peak="$(cat "$cg/memory.peak" 2>/dev/null)"
  oom="n/a"; kill="n/a"
  if [ -r "$cg/memory.events" ]; then
    oom="$(awk '$1 == "oom" {print $2}' "$cg/memory.events" 2>/dev/null)"
    kill="$(awk '$1 == "oom_kill" {print $2}' "$cg/memory.events" 2>/dev/null)"
  fi
  out="memory.max=${max:-n/a} memory.peak=${peak:-n/a} oom=${oom:-n/a} oom_kill=${kill:-n/a}"
  for r in cpu memory io; do
    if [ -r "$proc/pressure/$r" ]; then
      # "some avg10=0.43 avg60=1.23 ..." / "full ..." -> some=0.43/1.23 full=0.00/0.21
      out="$out psi.$r:$(awk '{split($2, a, "="); split($3, b, "="); printf " %s=%s/%s", $1, a[2], b[2]}' "$proc/pressure/$r" 2>/dev/null)"
    else
      out="$out psi.$r: n/a"
    fi
  done
  echo "$out"
}

if [ "${BASH_SOURCE[0]}" = "$0" ]; then memory_counters; fi
