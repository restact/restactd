#!/usr/bin/env bash
# lanes.sh: run the black-box suites listed in scripts/ci/lanes.txt, serially or in concurrent lanes
# (restact#872). CI's `suites-lanes` job and `make suites` both call it.
#
#   RESTACT_LANES=1   (default, and the kill switch) every entry serially, in manifest order (warmup, A, B, C), on the
#                     warmup port; each entry's output streams live
#   RESTACT_LANES=3   warmup serially (a failure aborts), then lanes A, B, C concurrently (logs go to files, replayed at the end)
#   RESTACT_LANES_DRY_RUN=1   print the plan (lane, port, TMPDIR, command) and exit
#   RESTACT_LANES_ONLY=a,b    run only the entries with these labels
#   RESTACT_LANES_TIMEOUT=N   per-entry timeout in seconds (default 1200: a cold debug build in warmup; only where `timeout` exists)
#   RESTACT_GATE_MCP / RESTACT_GATE_PLUGINS_E2E (default: run)   `false` skips the gated entries
#   RESTACT_LANES_MANIFEST    another manifest file (tests)
#   RESTACT_GUESTS_PREBUILT=1 (exported to every entry, restact#1234) suites build no example or runner guest and fail with exit 2 if an
#                     artifact is missing: a lane's rebuild would expose a core module to a lane reading the .wasm. Build them first
#                     (scripts/build-examples.sh, build-js-runner.sh, build-py-runner.sh; `make suites` does).
#
# Each entry runs as `bash -c COMMAND` with RESTACT_TEST_PORT = its lane's base port (a lane owns P..P+3)
# and TMPDIR = <base>/<lane>/tmp, where <base> is $RUNNER_TEMP/lanes, else a fresh mktemp -d under $TMPDIR (printed).
# Local runs use ports 9171-9174, 9181-9184, 9191-9194 and 9201-9204, which per-entry cleanup also SIGTERMs
# restactd on: do not hand-run a suite on those (run-host's 9180 is in no block). RESTACT_LANES_PORTS overrides. After every
# entry the lane's ports are cleaned port-scoped (scripts/lib/test-host.sh, never pkill -f).
# A lane never stops at its first failure; the exit status is non-zero if any entry failed or did not run.
# Each entry runs in its own session (setsid, else timeout's own process group), so a restactd it leaked can be
# reaped by process group: an isolating host is non-dumpable, which hides it from the port-scoped cleanup (ADR-0178).
# shellcheck disable=SC2034  # LANE_PORTS is also read by scripts/ci/test-lanes.sh
LANE_PORTS="warmup=9171 A=9181 B=9191 C=9201"
LANE_PORTS="${RESTACT_LANES_PORTS:-$LANE_PORTS}"   # override (the runner self-tests use unused high ports)

cd "$(dirname "$0")/../.." || exit 2
ROOT="$PWD"
export RESTACT_GUESTS_PREBUILT=1
MANIFEST="${RESTACT_LANES_MANIFEST:-scripts/ci/lanes.txt}"
NLANES="${RESTACT_LANES:-1}"
case "$NLANES" in 1|3) ;; *) echo "lanes: RESTACT_LANES must be 1 or 3, got '$NLANES'" >&2; exit 2 ;; esac
BASE="${RUNNER_TEMP:+$RUNNER_TEMP/lanes}"   # else a fresh mktemp dir, after the dry-run exit
TMO="${RESTACT_LANES_TIMEOUT:-1200}"
TO=""
if command -v timeout >/dev/null 2>&1; then TO="timeout --kill-after=30 $TMO"
elif command -v gtimeout >/dev/null 2>&1; then TO="gtimeout --kill-after=30 $TMO"
fi

port_of() { local kv; for kv in $LANE_PORTS; do [ "${kv%%=*}" = "$1" ] && { echo "${kv#*=}"; return; }; done; }
# An unresolved lane port would make the port-scoped cleanup fall back to 8080 and kill a dev host.
for _l in warmup A B C; do
  case "$(port_of "$_l")" in ''|*[!0-9]*) echo "lanes.sh: LANE_PORTS has no numeric port for lane $_l: $LANE_PORTS" >&2; exit 2 ;; esac
done
# serial mode runs everything on the warmup block
eff_port() { if [ "$NLANES" = 1 ]; then port_of warmup; else port_of "$1"; fi; }

# ---- parse the manifest into parallel arrays (bash 3.2 safe) ----
LANE=(); LABEL=(); CMD=(); STATUS=()
gate_open() { # gate -> 0 if the entry may run
  case "$1" in
    mcp) [ "${RESTACT_GATE_MCP:-true}" != false ] ;;
    plugins_e2e) [ "${RESTACT_GATE_PLUGINS_E2E:-true}" != false ] ;;
    *) return 0 ;;
  esac
}
while IFS= read -r line; do
  case "$line" in ''|'#'*|[[:space:]]*'#'*) continue ;; esac
  l="${line%%|*}"; rest="${line#*|}"; lab="${rest%%|*}"; c="${rest#*|}"; g=""
  case "$lab" in *'?'*) g="${lab#*\?}"; lab="${lab%%\?*}" ;; esac
  if [ -n "${RESTACT_LANES_ONLY:-}" ]; then case ",$RESTACT_LANES_ONLY," in *",$lab,"*) ;; *) continue ;; esac; fi
  LANE+=("$l"); LABEL+=("$lab"); CMD+=("$c")
  if gate_open "$g"; then STATUS+=(""); else STATUS+=("SKIP"); fi
done <"$MANIFEST"
N=${#LABEL[@]}
[ "$N" -gt 0 ] || { echo "lanes: no entries selected from $MANIFEST" >&2; exit 2; }

if [ "${RESTACT_LANES_DRY_RUN:-}" = 1 ]; then
  echo "lanes plan: RESTACT_LANES=$NLANES, base ${BASE:-${TMPDIR:-/tmp}/lanes.XXXXXX}, timeout $([ -n "$TO" ] && echo "${TMO}s" || echo 'none (no timeout binary)')"
  for ((i=0; i<N; i++)); do
    s="run "; [ -n "${STATUS[$i]}" ] && s="skip"
    printf '%s [%s] %-18s port=%s TMPDIR=%s\n      %s\n' "$s" "${LANE[$i]}" "${LABEL[$i]}" "$(eff_port "${LANE[$i]}")" "${BASE:-${TMPDIR:-/tmp}/lanes.XXXXXX}/${LANE[$i]}/tmp" "${CMD[$i]}"
  done
  exit 0
fi

if [ -n "$BASE" ]; then rm -rf "$BASE"; mkdir -p "$BASE"; else BASE="$(mktemp -d "${TMPDIR:-/tmp}/lanes.XXXXXX")" || exit 2; fi
echo "lanes: logs under $BASE"
STREAM=0; [ "$NLANES" = 1 ] && STREAM=1
mins() { echo "$(($1 / 60)).$((($1 % 60) * 10 / 60))m"; }
CG="${CPU_PROBE_CGROUP:-/sys/fs/cgroup}"
throttle() { # "nr_throttled throttled_usec" from the cgroup, or "0 0"
  if [ -r "$CG/cpu.stat" ]; then awk '/^nr_throttled/{a=$2} /^throttled_usec/{b=$2} END{print a+0, b+0}' "$CG/cpu.stat"; else echo "0 0"; fi
}
# shellcheck source=scripts/ci/memory-counters.sh
. ./scripts/ci/memory-counters.sh
. ./scripts/lib/mono.sh
# shellcheck source=scripts/ci/cpu-counters.sh
. ./scripts/ci/cpu-counters.sh
# Without a cgroup CPU quota (a hosted VM) the per-suite CPU figure is steal time from /proc/stat instead.
HAVE_CG=0; cg_has_quota "$CG" && HAVE_CG=1
# The replay of a suite's log is cut to its first REPLAY_HEAD and last REPLAY_TAIL lines, so a runaway log cannot
# hold a runner for hours after the suite's timeout. The file stays whole.
REPLAY_HEAD=200; REPLAY_TAIL=2000
replay_log() { # label file
  local n; n="$(awk 'END { print NR }' "$2" 2>/dev/null)"; n="${n:-0}"
  if [ "$n" -le $((REPLAY_HEAD + REPLAY_TAIL)) ]; then cat "$2" 2>/dev/null; return 0; fi
  head -n "$REPLAY_HEAD" "$2"
  echo "lanes.sh: $((n - REPLAY_HEAD - REPLAY_TAIL)) line(s) elided from the replay of $1; the full log is in the lane directory, and in the suite-lanes artifact when the step fails"
  tail -n "$REPLAY_TAIL" "$2"
}

# --wait is util-linux's; a setsid without it (or none) leaves the entry in the runner's group and only the port is reaped.
SETSID=""; if command -v setsid >/dev/null 2>&1 && setsid --wait true >/dev/null 2>&1; then SETSID="setsid --wait"; fi

exec_entry() { # index port dir; the entry's exit status, after reaping what it leaked
  # $SETSID and $TO are deliberately unquoted: each is a command prefix or empty.
  # The entry is not a process-group leader in a script, so setsid execs in place: the pid is the group id.
  # shellcheck disable=SC2086
  ( cd "$ROOT" && RESTACT_TEST_PORT="$2" TMPDIR="$3/tmp" exec $SETSID $TO bash -c "${CMD[$1]}" ) </dev/null &
  local spid=$! rc
  wait "$spid"; rc=$?
  [ -z "$SETSID$TO" ] || reap_entry_group "$spid"   # without either, no new group was made: never reap the runner's own
  return "$rc"
}

# reap_entry_group PGID : SIGKILL any restactd* left in the entry's process group. Matching on pgid and
# command name works for a non-dumpable process, which no port lookup can see.
reap_entry_group() {
  local g="$1" own pid left
  [ -n "$g" ] || return 0
  own="$(ps -o pgid= -p "$$" 2>/dev/null | tr -d ' ')"
  [ "$g" != "$own" ] || return 0
  left="$(ps -eo pid=,pgid=,stat=,comm= 2>/dev/null | awk -v g="$g" '$2 == g && $3 !~ /^Z/ && $4 ~ /^restactd/ {print $1}')"
  [ -n "$left" ] || return 0
  for pid in $left; do echo "lanes: reaping leaked restactd pid $pid (process group $g)"; kill -KILL "$pid" 2>/dev/null; done
}

run_entry() { # index; writes $BASE/<lane>/<label>.{log,rc,secs,thr}, and .mem when it failed
  local i="$1" lane="${LANE[$1]}" lab="${LABEL[$1]}" d="$BASE/${LANE[$1]}" p rc t0 t1 a b a0 b0 j0 j1 q tp mem=""
  p="$(eff_port "$lane")"; mkdir -p "$d/tmp"
  read -r a0 b0 <<<"$(throttle)"; j0="$(cpu_jiffies)"; t0=$(mono_s)
  if [ "$STREAM" = 1 ]; then
    if [ "${GITHUB_ACTIONS:-}" = true ]; then echo "::group::[$lane] $lab"; else echo "=== [$lane] $lab"; fi
    # The entry writes the log file; a background tail follows it to the console. Not a pipe to tee: the shell
    # would wait for every holder of the pipe (a suite's leaked background child) after the entry returned,
    # stalling the timeout and the port cleanup. Here only the entry's own exit is waited on.
    : >"$d/$lab.log"; tail -n +1 -f "$d/$lab.log" & tp=$!
    exec_entry "$i" "$p" "$d" >>"$d/$lab.log" 2>&1; rc=$?
    sleep 0.6; kill "$tp" 2>/dev/null; wait "$tp" 2>/dev/null   # let tail print the last lines, then stop it
    [ "${GITHUB_ACTIONS:-}" = true ] && echo "::endgroup::"
  else
    exec_entry "$i" "$p" "$d" >"$d/$lab.log" 2>&1; rc=$?
  fi
  t1=$(($(mono_s) - t0))
  # 124 = timeout's own, 137 = killed after --kill-after
  if [ -n "$TO" ] && { [ "$rc" = 124 ] || [ "$rc" = 137 ]; }; then
    if [ "$t1" -ge "$TMO" ]; then echo "FAIL lanes.sh: $lab timed out after ${TMO}s (rc=$rc)" | tee -a "$d/$lab.log"
    else echo "FAIL lanes.sh: $lab was killed after ${t1}s (rc=$rc; OOM or an outside signal, not the ${TMO}s timeout)" | tee -a "$d/$lab.log"; fi
  fi
  read -r a b <<<"$(throttle)"; j1="$(cpu_jiffies)"
  # Taken as the entry ends, before its ports are cleaned: a host the kernel killed shows here as oom_kill.
  if [ "$rc" != 0 ]; then
    mem="(memory: $(memory_counters))"; echo "$mem" >"$d/$lab.mem"; echo "lanes.sh: $lab failed $mem" >>"$d/$lab.log"
    mem=" $mem"
  fi
  echo "$rc" >"$d/$lab.rc"; echo "$t1" >"$d/$lab.secs"; echo "$((a - a0)) $(((b - b0) / 1000))" >"$d/$lab.thr"; cpu_delta_pct steal "$j0" "$j1" >"$d/$lab.steal"
  for q in "$p" $((p+1)) $((p+2)) $((p+3)); do
    ( RESTACT_TEST_PORT="$q"; . ./scripts/lib/test-host.sh; test_host_kill_port "$q" ) >>"$d/$lab.log" 2>&1 || true
  done
  printf '[%s] %s %s %s%s\n' "$lane" "$lab" "$([ "$rc" = 0 ] && echo PASS || echo "FAIL(rc=$rc)")" "$(mins "$t1")" "$mem"
}

run_lane() { local i; for ((i=0; i<N; i++)); do if [ "${LANE[$i]}" = "$1" ] && [ -z "${STATUS[$i]}" ]; then run_entry "$i"; fi; done; return 0; }
run_all()  { local i; for ((i=0; i<N; i++)); do if [ -z "${STATUS[$i]}" ]; then run_entry "$i"; fi; done; }

rc_of() { cat "$BASE/${LANE[$1]}/${LABEL[$1]}.rc" 2>/dev/null; }
warmup_failed() { local i; for ((i=0; i<N; i++)); do if [ "${LANE[$i]}" = warmup ] && [ -z "${STATUS[$i]}" ] && [ "$(rc_of "$i")" != 0 ]; then return 0; fi; done; return 1; }

ABORT=""
if [ "$NLANES" = 1 ]; then
  run_all
else
  run_lane warmup
  if warmup_failed; then echo "lanes: warmup failed, not starting lanes A/B/C"; ABORT=1
  else
    pids=()
    for l in A B C; do run_lane "$l" & pids+=($!); done
    for pid in "${pids[@]}"; do wait "$pid" || echo "lanes: a lane runner died"; done
  fi
fi

# ---- report: replay logs in manifest order, errors, summary ----
GH=0; [ "${GITHUB_ACTIONS:-}" = true ] && GH=1
nfail=0; sumrows=""; st=""
for ((i=0; i<N; i++)); do
  lane="${LANE[$i]}"; lab="${LABEL[$i]}"; d="$BASE/$lane"; r="$(rc_of "$i")"; s="$(cat "$d/$lab.secs" 2>/dev/null || echo 0)"
  read -r nt tu <<<"$(cat "$d/$lab.thr" 2>/dev/null || echo "0 0")"
  if [ -n "${STATUS[$i]}" ]; then res=SKIP
  elif [ -z "$r" ]; then res="NOT RUN"; nfail=$((nfail+1))
  elif [ "$r" = 0 ]; then res=PASS
  else res="FAIL(rc=$r)"; nfail=$((nfail+1)); fi
  hdr="[$lane] $lab $res $(mins "$s")"
  thr="n/a"
  if [ "$HAVE_CG" = 1 ]; then thr="$nt periods / ${tu} ms"; hdr="$hdr (cpu throttled: $thr)"
  else
    st="$(cat "$d/$lab.steal" 2>/dev/null || echo n/a)"
    if [ "$st" != "n/a" ]; then thr="steal $st%"; hdr="$hdr (cpu $thr)"; fi
  fi
  [ -s "$d/$lab.mem" ] && hdr="$hdr $(cat "$d/$lab.mem")"
  sumrows="$sumrows| $lane | $lab | $res | $(mins "$s") | $thr |"$'\n'
  if [ "$res" = SKIP ]; then echo "$hdr (gated off)"; continue; fi
  if [ "$STREAM" = 0 ]; then
    if [ "$GH" = 1 ]; then echo "::group::$hdr"; else echo "=== $hdr"; fi
    replay_log "$lab" "$d/$lab.log"
    [ "$GH" = 1 ] && echo "::endgroup::"
  fi
  if [ "$res" != PASS ]; then
    fl="$(grep -E 'FAIL' "$d/$lab.log" 2>/dev/null | tail -30)"; [ -n "$fl" ] || fl="$(tail -30 "$d/$lab.log" 2>/dev/null)"
    if [ "$GH" = 1 ]; then printf '::error title=%s::%s\n' "$lab" "$(printf '%s\n' "$fl" | sed 's/%/%25/g; s/\r/%0D/g' | awk 'BEGIN{ORS="%0A"}{print}')"
    else echo "--- $lab $res; last FAIL lines:"; printf '%s\n' "$fl"; fi
    # A FAIL line naming 408 or 504 is the restact#342 CPU-starvation signature.
    if printf '%s\n' "$fl" | grep -E 'FAIL' | grep -qE '(^|[^0-9])(408|504)([^0-9]|$)'; then
      echo "::warning title=$lab::possible CPU-starvation 408/504 (restact#342): see the FAIL lines and the throttling or steal column"
    fi
  fi
done
if [ -n "${GITHUB_STEP_SUMMARY:-}" ]; then
  {
    echo "### Suite lanes (RESTACT_LANES=$NLANES)"; echo
    if [ "$HAVE_CG" = 1 ]; then col="cgroup throttling (pod-wide)"; else col="steal time (no cgroup quota)"; fi
    echo "| lane | suite | result | wall | $col |"; echo "|---|---|---|---|---|"; printf '%s' "$sumrows"
  } >>"$GITHUB_STEP_SUMMARY" 2>/dev/null || true
fi
echo "lanes: $nfail of $N entries failed or did not run"
[ "$nfail" -eq 0 ] && [ -z "$ABORT" ]
