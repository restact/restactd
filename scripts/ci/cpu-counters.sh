#!/usr/bin/env bash
# cpu-counters.sh: CPU time counters from /proc/stat, for the probe and the lanes summary. Source it.
# A hosted VM has no cgroup CPU quota (its cgroup root has cpu.stat but no cpu.max), so steal (the hypervisor ran
# something else) and iowait are the evidence that tells a slow VM from a real bug. CPU_PROBE_PROC points at another /proc (tests).

# cg_has_quota DIR: true when DIR/cpu.max names a CPU limit. The cgroup v2 root has cpu.stat but no cpu.max, so a
# hosted VM (steps run in the root) has no quota and a pod with `max` has none either.
cg_has_quota() {
  local first
  [ -r "$1/cpu.max" ] || return 1
  read -r first _ <"$1/cpu.max" 2>/dev/null || return 1
  case "$first" in ''|max) return 1 ;; esac
  return 0
}

# cpu_jiffies: "total steal iowait" from the first cpu line, or n/a. Total is user..steal: the guest columns are
# already inside user and nice.
cpu_jiffies() {
  local f="${CPU_PROBE_PROC:-/proc}/stat"
  [ -r "$f" ] || { echo "n/a"; return 0; }
  awk '$1 == "cpu" { t = 0; for (i = 2; i <= 9 && i <= NF; i++) t += $i; print t, $9 + 0, $6 + 0; f = 1; exit } END { if (!f) print "n/a" }' "$f" 2>/dev/null || echo "n/a"
}

# cpu_delta_pct steal|iowait BEFORE AFTER: that counter's share of the total between two cpu_jiffies readings, one
# decimal, or n/a when either is missing or no time passed. BEFORE "0 0 0" gives the share since boot.
cpu_delta_pct() {
  awk -v w="$1" -v a="$2" -v b="$3" 'BEGIN {
    if (a == "n/a" || b == "n/a") { print "n/a"; exit }
    split(a, x, " "); split(b, y, " "); k = (w == "steal") ? 2 : 3; d = y[1] - x[1]
    if (d <= 0) { print "n/a"; exit }
    printf "%.1f\n", (y[k] - x[k]) * 100 / d
  }'
}
