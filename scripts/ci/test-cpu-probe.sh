#!/usr/bin/env bash
# Self-test of scripts/ci/cpu-probe.sh on a hosted VM (restactd#2022): no cgroup cpu.max or cpu.stat, so the evidence
# that tells a slow VM from a real bug is CPU model, steal and iowait from /proc/stat, load, memory, disk and the
# image and tool versions. CPU_PROBE_PROC (default /proc) and CPU_PROBE_CGROUP (default /sys/fs/cgroup) point the
# probe at fake roots; CPU_PROBE_STATE (default under RUNNER_TEMP or TMPDIR) holds the counters of the previous call
# so the second call prints the delta over the bracket. Offline; needs no host.
set -u
cd "$(dirname "$0")/../.." || exit 2
T="$(mktemp -d "${TMPDIR:-/tmp}/test-cpu-probe.XXXXXX")" || exit 2
trap 'rm -rf "$T"' EXIT
fail=0
probe="scripts/ci/cpu-probe.sh"
[ -f "$probe" ] || { echo "FAIL $probe is missing"; exit 1; }

mkdir -p "$T/proc" "$T/nocg" "$T/cg"
# user nice system idle iowait irq softirq steal: total 1000
echo 'cpu  500 0 100 300 50 0 50 0' >"$T/proc/stat"
printf 'processor\t: 0\nmodel name\t: Fake CPU 9000 @ 3.00GHz\n\nprocessor\t: 1\nmodel name\t: Fake CPU 9000 @ 3.00GHz\n' >"$T/proc/cpuinfo"
echo '1.25 0.75 0.50 2/300 12345' >"$T/proc/loadavg"

run() { # run LABEL CGROUP [ENV=VAL ...]; stdout+stderr in $T/out, summary in $T/sum
  local label="$1" cg="$2"; shift 2
  : >"$T/sum"
  env CPU_PROBE_PROC="$T/proc" CPU_PROBE_CGROUP="$cg" MEMORY_COUNTERS_CGROUP="$cg" CPU_PROBE_STATE="$T/state" \
    ImageOS=ubuntu24 ImageVersion=20260101.1 RUNNER_TEMP="$T" GITHUB_STEP_SUMMARY="$T/sum" "$@" \
    bash "$probe" "$label" >"$T/out" 2>&1
  rc=$?
}
has() { # has DESC PATTERN [FILE]
  if grep -qE -- "$2" "${3:-$T/out}"; then echo "ok   $1"; else echo "FAIL $1 (no /$2/)"; sed 's/^/     | /' "${3:-$T/out}" | head -40; fail=1; fi
}
lacks() { if grep -qE -- "$2" "$T/out"; then echo "FAIL $1 (found /$2/)"; fail=1; else echo "ok   $1"; fi; }

# --- a VM: no cgroup files ---
run start "$T/nocg"
[ "$rc" -eq 0 ] && echo "ok   the probe exits 0" || { echo "FAIL probe exit $rc"; fail=1; }
has "CPU model from /proc/cpuinfo" 'cpu\.model: Fake CPU 9000 @ 3\.00GHz'
has "nproc" '^nproc: [0-9]+'
has "load average from /proc/loadavg" 'loadavg: 1\.25 0\.75 0\.50'
has "steal and iowait counters since boot" 'steal_jiffies=0 .*iowait_jiffies=50|iowait_jiffies=50 .*steal_jiffies=0'
has "steal and iowait percentages since boot" 'steal_pct=0\.0 .*iowait_pct=5\.0|iowait_pct=5\.0 .*steal_pct=0\.0'
has "the image" 'image: ImageOS=ubuntu24 ImageVersion=20260101\.1'
has "bash version" '^bash: .*bash.*version'
has "coreutils version" '^coreutils: .*coreutils'
has "free -m" '^Mem:'
has "df -h" '^Filesystem'
has "no cgroup is stated, not a number" "nr_throttled=n/a"
lacks "no throttling count is invented" 'nr_throttled=[0-9]'
has "the step summary carries the steal figure" 'steal' "$T/sum"

# --- the second call prints the delta over the bracket (the host burned steal and iowait in between) ---
echo 'cpu  900 0 200 600 100 0 100 100' >"$T/proc/stat"
run end "$T/nocg"
has "steal delta over the bracket" 'steal_delta_pct=10\.0'
has "iowait delta over the bracket" 'iowait_delta_pct=5\.0'

# --- a missing /proc root never fails the job ---
run broken "$T/nocg" CPU_PROBE_PROC="$T/does-not-exist"
[ "$rc" -eq 0 ] && echo "ok   a missing /proc root still exits 0" || { echo "FAIL missing proc root: exit $rc"; fail=1; }
has "a missing /proc root is reported as unavailable" 'n/a|unavailable'

# --- a pod with a cgroup quota keeps the throttling fields ---
echo '50000 100000' >"$T/cg/cpu.max"
printf 'usage_usec 1\nnr_periods 40\nnr_throttled 3\nthrottled_usec 4567\n' >"$T/cg/cpu.stat"
rm -f "$T/state"
run start "$T/cg"
has "cpu.max from the cgroup" "cpu\\.max='?50000 100000"
has "nr_periods" 'nr_periods=40'
has "nr_throttled" 'nr_throttled=3'
has "throttled_usec" 'throttled_usec=4567'
has "the cgroup path still prints the steal figure" 'steal_pct='

if [ "$fail" -eq 0 ]; then echo "test-cpu-probe: all ok"; else echo "test-cpu-probe: FAILED"; fi
exit "$fail"
