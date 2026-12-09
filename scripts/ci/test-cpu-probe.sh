#!/usr/bin/env bash
# Self-test of scripts/ci/cpu-probe.sh on a hosted VM (restactd#2022): the cgroup root has cpu.stat but no cpu.max,
# so the evidence that tells a slow VM from a real bug is CPU model, steal and iowait from /proc/stat, load, memory,
# disk and the image and tool versions. CPU_PROBE_PROC (default /proc) and CPU_PROBE_CGROUP (default /sys/fs/cgroup) point the
# probe at fake roots; CPU_PROBE_STATE (default under RUNNER_TEMP, else none) holds the counters of the previous call
# so the second call prints the delta over the bracket. Offline; needs no host.
set -u
cd "$(dirname "$0")/../.." || exit 2
T="$(mktemp -d "${TMPDIR:-/tmp}/test-cpu-probe.XXXXXX")" || exit 2
trap 'rm -rf "$T"' EXIT
fail=0
probe="scripts/ci/cpu-probe.sh"
[ -f "$probe" ] || { echo "FAIL $probe is missing"; exit 1; }

mkdir -p "$T/proc" "$T/nocg" "$T/cg" "$T/unlimited"
# A VM's cgroup root: cpu.stat with zero throttling, no cpu.max. A pod with no limit has cpu.max "max".
printf 'usage_usec 168246236482\nuser_usec 138661846486\nsystem_usec 29584389996\nnr_periods 0\nnr_throttled 0\nthrottled_usec 0\n' | tee "$T/nocg/cpu.stat" "$T/unlimited/cpu.stat" >/dev/null
echo 'max 100000' >"$T/unlimited/cpu.max"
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

# --- a VM: a cgroup root with cpu.stat and no cpu.max ---
run start "$T/nocg"
[ "$rc" -eq 0 ] && echo "ok   the probe exits 0" || { echo "FAIL probe exit $rc"; fail=1; }
has "CPU model from /proc/cpuinfo" 'cpu\.model: Fake CPU 9000 @ 3\.00GHz'
has "nproc" '^nproc: [0-9]+'
has "load average from /proc/loadavg" 'loadavg: 1\.25 0\.75 0\.50'
has "steal and iowait counters since boot" 'steal_jiffies=0 .*iowait_jiffies=50|iowait_jiffies=50 .*steal_jiffies=0'
has "steal and iowait percentages since boot" 'steal_pct=0\.0 .*iowait_pct=5\.0|iowait_pct=5\.0 .*steal_pct=0\.0'
has "the image" 'image: ImageOS=ubuntu24 ImageVersion=20260101\.1'
has "bash version" '^bash: .*bash.*version'
case "$(ls --version 2>&1 | head -n 1)" in
  *coreutils*) has "coreutils version" '^coreutils: .*coreutils' ;;
  *) echo "skip coreutils version (ls here is not GNU)" ;;
esac
if command -v free >/dev/null 2>&1; then has "free -m" '^Mem:'; else echo "skip free -m (no free here)"; fi
has "df -h" '^Filesystem'
has "no quota is stated, not a number" "nr_throttled=n/a"
lacks "no throttling count is invented from the root's cpu.stat" 'nr_periods=[0-9]|nr_throttled=[0-9]|throttled_usec=[0-9]'
lacks "the root's cpu.stat is not dumped as throttling" '^nr_throttled'
has "no cpu.max is stated" "cpu\\.max='none'"
has "the step summary carries the steal figure" 'steal' "$T/sum"

# --- the second call prints the delta over the bracket (the host burned steal and iowait in between) ---
echo 'cpu  900 0 200 600 100 0 100 100' >"$T/proc/stat"
run end "$T/nocg"
has "steal delta over the bracket" 'steal_delta_pct=10\.0'
has "iowait delta over the bracket" 'iowait_delta_pct=5\.0'

# --- a missing /proc root never fails the job ---
run broken "$T/nocg" CPU_PROBE_PROC="$T/does-not-exist"
[ "$rc" -eq 0 ] && echo "ok   a missing /proc root still exits 0" || { echo "FAIL missing proc root: exit $rc"; fail=1; }
has "a missing cpuinfo is n/a" 'cpu\.model: n/a'
has "a missing loadavg is n/a" 'loadavg: n/a'
has "a missing /proc/stat gives no steal counter" 'steal_jiffies=n/a'
has "a missing /proc/stat gives no steal percentage" 'steal_pct=n/a'
lacks "no steal delta is invented" 'steal_delta_pct=[0-9]'

# --- a pod with cpu.max "max" has no quota either ---
rm -f "$T/state"
run start "$T/unlimited"
has "an unlimited pod prints no throttling count" 'nr_throttled=n/a'
lacks "an unlimited pod invents no throttling count" 'nr_throttled=[0-9]'

# --- the start call drops the previous bracket ---
echo 'cpu  500 0 100 300 50 0 50 0' >"$T/proc/stat"; run start "$T/nocg"
echo 'cpu  900 0 200 600 100 0 100 100' >"$T/proc/stat"; run end "$T/nocg"
echo 'cpu  500 0 100 300 50 0 50 0' >"$T/proc/stat"; run start "$T/nocg"
lacks "a start call has no bracket delta" 'steal_delta_pct'
# no state path at all (no RUNNER_TEMP, no CPU_PROBE_STATE): the probe writes no file and prints no delta
rm -f "$T/state"; mkdir -p "$T/notmp"
run_bare() { env -u CPU_PROBE_STATE -u RUNNER_TEMP CPU_PROBE_PROC="$T/proc" CPU_PROBE_CGROUP="$T/nocg" TMPDIR="$T/notmp" bash "$probe" "$1" >"$T/out" 2>&1; }
run_bare start; run_bare end
lacks "without RUNNER_TEMP or CPU_PROBE_STATE there is no bracket" 'steal_delta_pct'
[ -z "$(ls -A "$T/notmp")" ] && echo "ok   no state file is left in TMPDIR" || { echo "FAIL a state file was left in TMPDIR"; fail=1; }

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
