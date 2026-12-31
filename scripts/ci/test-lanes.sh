#!/usr/bin/env bash
# shellcheck disable=SC2016  # the fixtures are literal shell text
# Self-test for the suite-lane manifest scripts/ci/lanes.txt and its runner scripts/ci/lanes.sh
# (restact#872, #881). Run by `make check-lanes` and CI's `static` job. Needs no host and no build.
#
# MANIFEST FORMAT (scripts/ci/lanes.txt): one suite run per line, `lane|label|command`.
#   - `#` starts a comment line; blank lines are ignored.
#   - lane is one of warmup, A, B, C. The command is everything after the second `|`.
#   - an optional gate is a `?gate` suffix on the LABEL (`mcp?mcp`, `plugins-e2e?plugins_e2e`); the
#     runner skips ?mcp when RESTACT_GATE_MCP is false and ?plugins_e2e when RESTACT_GATE_PLUGINS_E2E is false.
#   - the LAST warmup entry must be exactly `cargo build -p restactd` ("settle": the unified -p restactd -p restact
#     build yields a different restactd binary), and plugins-e2e, if present, must be the LAST entry of lane C and run
#     with RESTACT_PLUGINS_E2E_NO_BUILD=1 (its own `-p restactd -p restact` build would swap that binary).
#   - a suite is "placed" when its `scripts/<name>` path appears in some entry's command.
# lanes.sh must carry one greppable line: LANE_PORTS="warmup=9171 A=9181 B=9191 C=9201"
#   (each lane's base port P; a lane uses P..P+3).
#
# The checker is check_lanes MANIFEST LANES_SH, so the negative cases run it on mutated temp copies
# of a synthetic known-good manifest (built from the same glob), independent of the real manifest.
set -u
cd "$(dirname "$0")/../.." || exit 2
. scripts/lib/mono.sh
fail=0

# Black-box scripts/*-test.sh that are NOT lane suites. Each needs a reason.
EXCLUDE="postgres-test.sh check-verb-types-test.sh js-runner-repro-test.sh quickjs-upstream-test.sh"
#   postgres-test.sh          own CI job (postgres), needs a database service
#   check-verb-types-test.sh  a static-gate self-test (Makefile check-verb-types), starts no host
#   js-runner-repro-test.sh   builds the JS runner twice from source and starts no host (make js-runner-repro)
#   quickjs-upstream-test.sh  a native ASan+UBSan build of the vendored QuickJS, starts no host (make quickjs-upstream-test)

suites() { # the expected placed set: every scripts/*-test.sh minus EXCLUDE, plus spike-smoke.sh
  local f b
  for f in scripts/*-test.sh scripts/spike-smoke.sh; do
    b="$(basename "$f")"
    case " $EXCLUDE " in *" $b "*) continue ;; esac
    echo "$b"
  done
}

# check_lanes MANIFEST LANES_SH: print each problem, return 1 if any.
check_lanes() {
  local m="$1" lsh="$2" bad=0
  err() { echo "  - $*"; bad=1; }
  [ -f "$m" ] || { echo "  - manifest $m missing"; return 1; }
  [ -f "$lsh" ] || { echo "  - runner $lsh missing"; return 1; }
  local rows line lane rest label cmd gate n s dup
  rows="$(grep -vE '^[[:space:]]*(#|$)' "$m")"
  local alllabels="" allcmds=""
  while IFS= read -r line; do
    [ -z "$line" ] && continue
    lane="${line%%|*}"; rest="${line#*|}"; label="${rest%%|*}"; cmd="${rest#*|}"
    if [ "$rest" = "$line" ] || [ "$cmd" = "$rest" ]; then err "malformed line (want lane|label|command): $line"; continue; fi
    case "$lane" in warmup|A|B|C) ;; *) err "bad lane '$lane': $line" ;; esac
    gate=""
    case "$label" in *'?'*) gate="${label#*\?}"; label="${label%%\?*}" ;; esac
    case "$gate" in ""|mcp|plugins_e2e) ;; *) err "unknown gate '$gate': $line" ;; esac
    { [ -n "$label" ] && [ -n "$cmd" ]; } || err "empty label or command: $line"
    alllabels="$alllabels$label"$'\n'; allcmds="$allcmds$cmd"$'\n'
  done <<<"$rows"
  dup="$(printf '%s' "$alllabels" | sort | uniq -d)"; [ -z "$dup" ] || err "duplicate label(s): $dup"
  dup="$(printf '%s' "$allcmds" | sort | uniq -d)"; [ -z "$dup" ] || err "duplicate command(s): $dup"

  lane_of() { grep -E "^[^|]*\|[^|]*\|.*($1)" <<<"$rows" | cut -d'|' -f1; }
  # 1. every suite placed; exactly once except conformance (legs), cli-test (variants + run) and compile-ceiling (backends).
  for s in $(suites); do
    n="$(grep -cE "scripts/$s([^A-Za-z0-9_.-]|\$)" <<<"$allcmds")"
    case "$s" in
      conformance-test.sh|cli-test.sh) [ "$n" -ge 1 ] || err "$s is not in the manifest" ;;
      compile-ceiling-test.sh)  # one entry runs both backends; split entries must cover both, so no row goes unrun
        if [ "$n" -gt 1 ]; then
          for b in inproc process; do
            grep -qE "RESTACT_COMPILE_CEILING_BACKENDS=$b (\\./)?scripts/$s" <<<"$allcmds" \
              || err "$s is split across entries but none runs RESTACT_COMPILE_CEILING_BACKENDS=$b"
          done
        else
          [ "$n" -eq 1 ] || err "$s is not in the manifest"
          grep -E "scripts/$s" <<<"$allcmds" | grep -q 'RESTACT_COMPILE_CEILING_BACKENDS=' \
            && err "$s has one entry and it names one backend; the other backend's rows would go unrun"
        fi ;;
      *) [ "$n" -eq 1 ] || err "$s appears $n times in the manifest (want exactly 1, or add it to EXCLUDE with a reason)" ;;
    esac
  done
  # 2. the reverse: every script a command names exists, so a consolidated-away suite cannot linger as an exit-127 entry.
  local ref
  while IFS= read -r ref; do
    [ -n "$ref" ] || continue
    [ -f "$ref" ] || err "the manifest runs $ref, which does not exist"
  done < <(grep -oE '(^|[^A-Za-z0-9_./-])\.?/?scripts/[A-Za-z0-9_./-]+\.sh' <<<"$allcmds" | sed -E 's/^[^s.]*//; s#^\./##' | sort -u)
  grep -qE 'mcp-black-box|cli/scripts/mcp/' <<<"$allcmds" || err "no mcp black-box entry"
  for s in cas-test.sh checkpoint-test.sh; do grep -q "scripts/$s" <<<"$allcmds" || err "$s (restact#881) not in the manifest"; done
  # 3. lane constraints
  [ "$(lane_of 'scripts/spike-smoke.sh')" = "warmup" ] || err "spike-smoke.sh must be in lane warmup"
  for s in $(lane_of 'mcp-black-box|cli/scripts/mcp/|scripts/plugins-e2e.sh'); do
    [ "$s" = "C" ] || err "an mcp / plugins-e2e entry is in lane $s (fixed 18xxx ports and shared target/debug/restact: lane C only)"
  done
  local cliruns; cliruns="$(grep -E 'scripts/cli-test.sh' <<<"$rows")"
  grep -qE '^warmup\|[^|]*\|.*RESTACT_CLI_TEST_ONLY=build-variants' <<<"$cliruns" || err "no warmup cli-test entry with RESTACT_CLI_TEST_ONLY=build-variants"
  while IFS= read -r line; do
    [ -z "$line" ] && continue
    case "$line" in *RESTACT_CLI_TEST_ONLY=build-variants*) continue ;; esac
    case "$line" in C\|*) ;; *) err "cli-test run outside lane C: $line" ;; esac
    case "$line" in *RESTACT_CLI_TEST_NO_BUILD=1*) ;; *) err "cli-test run without RESTACT_CLI_TEST_NO_BUILD=1: $line" ;; esac
  done <<<"$cliruns"
  local lastw lastc
  lastw="$(grep -E '^warmup\|' <<<"$rows" | tail -1)"
  [ "${lastw#*|*|}" = "cargo build -p restactd" ] || err "the last warmup entry must be 'cargo build -p restactd' (settle), got: $lastw"
  if grep -qE '^C\|[^|]*\|.*scripts/plugins-e2e.sh' <<<"$rows"; then
    lastc="$(grep -E '^C\|' <<<"$rows" | tail -1)"
    case "$lastc" in *scripts/plugins-e2e.sh*) ;; *) err "plugins-e2e must be the last entry of lane C, got last: $lastc" ;; esac
  fi
  local perun
  while IFS= read -r perun; do
    case "$perun" in *RESTACT_PLUGINS_E2E_NO_BUILD=1*) ;; *) err "plugins-e2e run without RESTACT_PLUGINS_E2E_NO_BUILD=1: $perun" ;; esac
  done < <(grep -E 'scripts/plugins-e2e.sh' <<<"$rows")
  # 4. conformance legs
  local legs="" lanes_in="" lg l conf li lo
  conf="$(grep -E 'scripts/conformance-test.sh' <<<"$rows")"
  while IFS= read -r line; do
    [ -z "$line" ] && continue
    case "$line" in *RESTACT_CONFORMANCE_LEGS=*) ;; *) err "conformance entry without RESTACT_CONFORMANCE_LEGS=: $line"; continue ;; esac
    lg="${line#*RESTACT_CONFORMANCE_LEGS=}"; lg="${lg%%[[:space:]]*}"; l="${line%%|*}"
    for s in $(tr ',' ' ' <<<"$lg"); do legs="$legs $s"; lanes_in="$lanes_in $s=$l"; done
  done <<<"$conf"
  for s in inproc iso objbind strict; do case " $legs " in *" $s "*) ;; *) err "conformance leg '$s' is not covered" ;; esac; done
  li="$(tr ' ' '\n' <<<"$lanes_in" | sed -n 's/^inproc=//p' | sort -u)"
  lo="$(tr ' ' '\n' <<<"$lanes_in" | sed -n 's/^iso=//p' | sort -u)"
  { [ -n "$li" ] && [ -n "$lo" ] && [ "$li" != "$lo" ]; } || err "conformance inproc (lane '$li') and iso (lane '$lo') must be in DIFFERENT lanes"
  # 5. port blocks
  local pl; pl="$(sed -n 's/^LANE_PORTS="\(.*\)"$/\1/p' "$lsh" | head -1)"
  if [ -z "$pl" ]; then err "lanes.sh has no LANE_PORTS=\"warmup=N A=N B=N C=N\" line"; else
    local ports="" kv k p q
    for kv in $pl; do
      k="${kv%%=*}"; p="${kv#*=}"
      case "$p" in ''|*[!0-9]*) err "bad port in LANE_PORTS: $kv"; continue ;; esac
      ports="$ports $p"
      for q in 8080 9180; do
        if [ "$q" -ge "$p" ] && [ "$q" -le $((p+3)) ]; then err "lane $k block $p..$((p+3)) hits reserved port $q"; fi
      done
      if [ "$((p+3))" -ge 18080 ] && [ "$p" -le 18196 ]; then err "lane $k block hits the fixed 18080-18196 mcp ports"; fi
    done
    for l in warmup A B C; do case " $pl " in *" $l="*) ;; *) err "LANE_PORTS lacks lane $l" ;; esac; done
    for p in $ports; do for q in $ports; do
      if [ "$p" -lt "$q" ] && [ $((q-p)) -lt 10 ]; then err "port blocks $p and $q are less than 10 apart"; fi
    done; done
  fi
  return $bad
}

expect() { # expect pass|fail DESC MANIFEST LANES_SH
  local want="$1" desc="$2" out rc
  out="$(check_lanes "$3" "$4")"; rc=$?
  if [ "$want" = pass ] && [ "$rc" -eq 0 ]; then echo "ok   $desc"
  elif [ "$want" = fail ] && [ "$rc" -ne 0 ]; then echo "ok   $desc (rejected)"
  else echo "FAIL $desc (want $want, rc=$rc)"; printf '%s\n' "$out"; fail=1; fi
}

# --- the real files ---
expect pass "scripts/ci/lanes.txt + lanes.sh" scripts/ci/lanes.txt scripts/ci/lanes.sh
[ -x scripts/ci/lanes.sh ] || { echo "FAIL scripts/ci/lanes.sh missing or not executable"; fail=1; }

# --- synthetic known-good manifest, then one mutation per negative case ---
T="$(mktemp -d "${TMPDIR:-/tmp}/test-lanes.XXXXXX")" || exit 2
HOLDER=""
trap '[ -z "$HOLDER" ] || kill "$HOLDER" 2>/dev/null; rm -rf "$T"' EXIT
good="$T/good.txt"
{
  echo "warmup|spike-smoke|./scripts/spike-smoke.sh"
  echo "warmup|cli-variants|RESTACT_CLI_TEST_ONLY=build-variants ./scripts/cli-test.sh"
  echo "warmup|settle|cargo build -p restactd"
  echo "A|conformance-iso|RESTACT_CONFORMANCE_LEGS=iso,objbind ./scripts/conformance-test.sh"
  echo "B|conformance-inproc|RESTACT_CONFORMANCE_LEGS=inproc,strict ./scripts/conformance-test.sh"
  echo "C|cli-test|RESTACT_CLI_TEST_NO_BUILD=1 ./scripts/cli-test.sh"
  echo "C|mcp?mcp|make mcp-black-box"
  for s in $(suites); do
    case "$s" in spike-smoke.sh|conformance-test.sh|cli-test.sh) continue ;; esac
    echo "B|$s|./scripts/$s"
  done
} >"$good"
echo 'LANE_PORTS="warmup=9171 A=9181 B=9191 C=9201"' >"$T/lanes.sh"
{ cat "$good"; echo "C|plugins-e2e?plugins_e2e|RESTACT_PLUGINS_E2E_NO_BUILD=1 ./scripts/plugins-e2e.sh"; } >"$T/pe-last.txt"
expect pass "plugins-e2e last in lane C" "$T/pe-last.txt" "$T/lanes.sh"
{ cat "$good"; echo "C|plugins-e2e?plugins_e2e|RESTACT_PLUGINS_E2E_NO_BUILD=1 ./scripts/plugins-e2e.sh"; echo "C|late|echo late"; } >"$T/neg-pe.txt"
expect fail "negative: plugins-e2e not last in lane C" "$T/neg-pe.txt" "$T/lanes.sh"
{ cat "$good"; echo "C|plugins-e2e?plugins_e2e|./scripts/plugins-e2e.sh"; } >"$T/neg-pe-build.txt"
expect fail "negative: plugins-e2e without NO_BUILD" "$T/neg-pe-build.txt" "$T/lanes.sh"
grep -v 'warmup|settle' "$good" >"$T/neg-settle.txt"
expect fail "negative: no settle as the last warmup entry" "$T/neg-settle.txt" "$T/lanes.sh"
expect pass "synthetic good manifest" "$good" "$T/lanes.sh"

grep -v 'cas-test' "$good" >"$T/neg-missing.txt"
expect fail "negative: a suite missing (cas-test)" "$T/neg-missing.txt" "$T/lanes.sh"
{ cat "$good"; echo "A|gone|./scripts/no-such-suite-test.sh"; } >"$T/neg-gone.txt"
expect fail "negative: an entry runs a script that does not exist" "$T/neg-gone.txt" "$T/lanes.sh"
{ cat "$good"; echo "A|dup|./scripts/auth-test.sh"; } >"$T/neg-dup.txt"
expect fail "negative: a duplicate (auth-test twice)" "$T/neg-dup.txt" "$T/lanes.sh"
# compile-ceiling may split by backend, but the split must cover both backends.
{ grep -v 'compile-ceiling-test' "$good"; echo "A|cc-p|RESTACT_COMPILE_CEILING_BACKENDS=process ./scripts/compile-ceiling-test.sh"
  echo "B|cc-i|RESTACT_COMPILE_CEILING_BACKENDS=inproc ./scripts/compile-ceiling-test.sh"; } >"$T/cc-split.txt"
expect pass "compile-ceiling split into its two backends" "$T/cc-split.txt" "$T/lanes.sh"
{ grep -v 'compile-ceiling-test' "$good"; echo "A|cc-p|RESTACT_COMPILE_CEILING_BACKENDS=process ./scripts/compile-ceiling-test.sh"
  echo "B|cc-p2|RESTACT_COMPILE_CEILING_BACKENDS=process RESTACT_X=1 ./scripts/compile-ceiling-test.sh"; } >"$T/neg-cc.txt"
expect fail "negative: compile-ceiling split with no inproc entry" "$T/neg-cc.txt" "$T/lanes.sh"
for b in inproc process; do
  { grep -v 'compile-ceiling-test' "$good"; echo "B|cc-$b|RESTACT_COMPILE_CEILING_BACKENDS=$b ./scripts/compile-ceiling-test.sh"; } >"$T/neg-cc-$b.txt"
  expect fail "negative: compile-ceiling's only entry runs $b alone" "$T/neg-cc-$b.txt" "$T/lanes.sh"
done
sed 's/^C|mcp?mcp/A|mcp?mcp/' "$good" >"$T/neg-mcp.txt"
expect fail "negative: mcp in lane A" "$T/neg-mcp.txt" "$T/lanes.sh"
sed 's/^C|cli-test/A|cli-test/' "$good" >"$T/neg-cli.txt"
expect fail "negative: cli-test in lane A" "$T/neg-cli.txt" "$T/lanes.sh"
sed 's/RESTACT_CLI_TEST_NO_BUILD=1 //' "$good" >"$T/neg-nobuild.txt"
expect fail "negative: cli-test without NO_BUILD" "$T/neg-nobuild.txt" "$T/lanes.sh"
sed 's/^B|conformance-inproc/A|conformance-inproc/' "$good" >"$T/neg-legs.txt"
expect fail "negative: inproc and iso conformance in one lane" "$T/neg-legs.txt" "$T/lanes.sh"
sed 's/^warmup|spike-smoke/A|spike-smoke/' "$good" >"$T/neg-spike.txt"
expect fail "negative: spike-smoke outside warmup" "$T/neg-spike.txt" "$T/lanes.sh"
echo 'LANE_PORTS="warmup=9171 A=9181 B=9185 C=9201"' >"$T/ports-overlap.sh"
expect fail "negative: port blocks overlap" "$good" "$T/ports-overlap.sh"
echo 'LANE_PORTS="warmup=9171 A=9181 B=9191 C=8080"' >"$T/ports-8080.sh"
expect fail "negative: a block on 8080" "$good" "$T/ports-8080.sh"
echo 'LANE_PORTS="warmup=9171 A=9181 B=9191 C=18150"' >"$T/ports-mcp.sh"
expect fail "negative: a block on the fixed mcp ports" "$good" "$T/ports-mcp.sh"

# --- the runner fails closed (RESTACT_LANES_MANIFEST + RUNNER_TEMP point it at temp state; no host starts) ---
# pick_lane_ports: set RUNNER_PORTS to four lane blocks on which nothing listens. A listener on a lane's port adds a
# note to each entry's log, which breaks the exact line counts below. The bases stay under 32768, where Linux starts
# handing out ports by itself, and above the fixed 18080-18196 mcp ports. The search starts at a block taken from this
# script's pid, so two runs at once rarely pick the same one.
RUNNER_PORTS=""
pick_lane_ports() {
  local b i
  for ((i=0; i<100; i++)); do
    b=$((21001 + ($$ + i) % 100 * 100))
    if ( . scripts/lib/test-host.sh
         for l in 0 10 20 30; do for p in 0 1 2 3; do ! test_host_port_in_use $((b+l+p)) || exit 1; done; done ); then
      RUNNER_PORTS="warmup=$b A=$((b+10)) B=$((b+20)) C=$((b+30))"; return 0
    fi
  done
  echo "FAIL runner: no free block of lane ports between 21001 and 31000"; exit 1
}
runner() { # runner DESC want(pass|fail) MANIFEST-CONTENT [grep-pattern-in-output] [ENV=VAL ...]
  local desc="$1" want="$2" content="$3" pat="${4:-}" out rc
  shift 4
  printf '%s\n' "$content" >"$T/rm.txt"
  pick_lane_ports
  # to a file, not $(...): a leaked background child would hold a command substitution's pipe open
  env -u GITHUB_ACTIONS RUNNER_TEMP="$T/rt" RESTACT_LANES_PORTS="$RUNNER_PORTS" RESTACT_LANES_MANIFEST="$T/rm.txt" "$@" bash scripts/ci/lanes.sh >"$T/out.txt" 2>&1; rc=$?
  out="$(cat "$T/out.txt")"
  if [ "$want" = pass ] && [ "$rc" -ne 0 ]; then echo "FAIL runner: $desc (want exit 0, got $rc)"; printf '%s\n' "$out" | tail -8; fail=1
  elif [ "$want" = fail ] && [ "$rc" -eq 0 ]; then echo "FAIL runner: $desc (want non-zero, got 0)"; fail=1
  elif [ -n "$pat" ] && ! grep -qE "$pat" <<<"$out"; then echo "FAIL runner: $desc (output lacks /$pat/)"; printf '%s\n' "$out" | tail -8; fail=1
  else echo "ok   runner: $desc"; fi
}
runner "all entries pass -> exit 0" pass $'warmup|w|true\nA|a|true' "PASS" RESTACT_LANES=3
if grep -q 'memory:' "$T/out.txt" || [ -e "$T/rt/lanes/A/a.mem" ]; then echo "FAIL runner: a passing entry printed memory counters"; fail=1
else echo "ok   runner: a passing entry prints no memory counters"; fi
runner "a failing entry's line carries the memory counters" fail $'A|bad|exit 1' '\[A\] bad FAIL\(rc=1\) [0-9.]+m \(memory: memory\.max=[^ ]+ memory\.peak=[^ ]+ oom=[^ ]+ oom_kill=[^ ]+ psi\.cpu:' RESTACT_LANES=3
if grep -q '^lanes.sh: bad failed (memory: memory.max=' "$T/rt/lanes/A/bad.log" 2>/dev/null; then echo "ok   runner: the memory counters are in the failing entry's log"
else echo "FAIL runner: no memory line in the failing entry's log"; fail=1; fi
# The counters' values, from a fixture cgroup: a misread oom_kill is the one thing they exist to show.
mkdir -p "$T/cg"; echo max >"$T/cg/memory.max"; echo 123456 >"$T/cg/memory.peak"
printf 'low 0\nhigh 5\nmax 7\noom 2\noom_kill 1\noom_group_kill 0\n' >"$T/cg/memory.events"
got="$(MEMORY_COUNTERS_CGROUP="$T/cg" bash scripts/ci/memory-counters.sh)"
case "$got" in "memory.max=max memory.peak=123456 oom=2 oom_kill=1 psi.cpu:"*) echo "ok   memory counters read the cgroup's files" ;;
  *) echo "FAIL memory counters from a fixture cgroup: $got"; fail=1 ;; esac
rm -f "$T/cg/memory.peak" "$T/cg/memory.events"
got="$(MEMORY_COUNTERS_CGROUP="$T/cg" bash scripts/ci/memory-counters.sh)"
case "$got" in "memory.max=max memory.peak=n/a oom=n/a oom_kill=n/a psi.cpu:"*) echo "ok   memory counters print n/a for missing files" ;;
  *) echo "FAIL memory counters with missing files: $got"; fail=1 ;; esac
runner "a failing entry -> non-zero (serial)" fail $'warmup|w|true\nA|bad|exit 1\nB|b|true' "FAIL\(rc=1\)" RESTACT_LANES=1
runner "a failing entry does not stop its lane, still non-zero" fail $'A|bad|exit 1\nA|after|echo ran' "after PASS" RESTACT_LANES=3
runner "warmup failure under 3 lanes -> non-zero, lanes NOT RUN" fail $'warmup|w|exit 1\nA|a|true' "NOT RUN" RESTACT_LANES=3
runner "a gated entry with its gate false -> exit 0 and SKIP" pass $'A|ok|true\nC|m?mcp|exit 1' "SKIP" RESTACT_LANES=3 RESTACT_GATE_MCP=false
runner "an entry no lane runner serves is NOT RUN -> non-zero (warmup fine)" fail $'warmup|w|true\nA|a|true\nD|orphan|true' "orphan NOT RUN" RESTACT_LANES=3
runner "lane entries see RESTACT_GUESTS_PREBUILT=1" pass $'warmup|w|test "$RESTACT_GUESTS_PREBUILT" = 1\nA|a|test "$RESTACT_GUESTS_PREBUILT" = 1' "a PASS" RESTACT_LANES=3
runner "serial entries see RESTACT_GUESTS_PREBUILT=1" pass $'A|a|test "$RESTACT_GUESTS_PREBUILT" = 1' "a PASS" RESTACT_LANES=1 RESTACT_GUESTS_PREBUILT=
# A suite that leaks a background child holding stdout must not stall serial mode past its own exit.
t0=$(mono_s)
runner "a leaked stdout holder does not stall serial mode" pass $'A|leak|sleep 12 & echo done' "leak PASS" RESTACT_LANES=1
took=$(($(mono_s) - t0))
[ "$took" -lt 8 ] || { echo "FAIL runner: serial run took ${took}s with a leaked sleep 12 (want < 8)"; fail=1; }
# A restactd the entry leaks (an isolating host is non-dumpable, so no port lookup finds it) is reaped by process group;
# one outside the entry's group is left alone.
if command -v setsid >/dev/null 2>&1 && setsid --wait true >/dev/null 2>&1; then
  . scripts/lib/test-host.sh
  # A copy of bash blocked on a FIFO, not of sleep: a multi-call coreutils refuses to run under another name.
  mkdir -p "$T/bin"; cp "$(command -v bash)" "$T/bin/restactd"; mkfifo "$T/hold"
  rm -f "$T/leak.pid"
  "$T/bin/restactd" -c 'read -t 60 <>"$0"' "$T/hold" & outside=$!
  # The entry returns only once its child has exec'd: until then the child's name is the shell's, which the reap,
  # matching on the name, rightly passes over.
  runner "a leaked restactd in the entry's group is reaped" pass "A|leak|\"$T/bin/restactd\" -c 'read -t 60 <>\"\$0\"' \"$T/hold\" & c=\$!; echo \$c >\"$T/leak.pid\"; for i in \$(seq 200); do [ \"\$(ps -o comm= -p \$c)\" = restactd ] && break; sleep 0.05; done" "leak PASS" RESTACT_LANES=1
  # the reap line is in the entry's own log, not the console tail (which stops 0.6 s after the entry)
  if grep -q 'reaping leaked restactd' "$T/rt/lanes/A/leak.log" 2>/dev/null; then echo "ok   runner: the reap is logged in the entry's log"; else echo "FAIL runner: no reap line in the entry's log"; fail=1; fi
  leaked="$(cat "$T/leak.pid" 2>/dev/null)"
  if [ -n "$leaked" ] && ! test_host_running "$leaked"; then echo "ok   runner: the leaked restactd is gone"; else echo "FAIL runner: leaked restactd pid '$leaked' still alive"; kill "$leaked" 2>/dev/null; fail=1; fi
  if test_host_running "$outside"; then echo "ok   runner: a restactd outside the entry's group is untouched"; else echo "FAIL runner: reaped a restactd outside the entry's group"; fail=1; fi
  kill "$outside" 2>/dev/null; wait "$outside" 2>/dev/null
else echo "skip runner: process-group reap case (no setsid here)"; fi
if command -v timeout >/dev/null 2>&1 || command -v gtimeout >/dev/null 2>&1; then
  runner "a timed-out entry -> non-zero, says so" fail $'A|slow|sleep 30' "timed out after 1s" RESTACT_LANES=3 RESTACT_LANES_TIMEOUT=1
  if grep -q '^\[A\] slow FAIL(rc=124) .*(memory: memory.max=' "$T/out.txt"; then echo "ok   runner: a cut entry's line carries the memory counters"
  else echo "FAIL runner: a cut entry's line lacks the memory counters"; fail=1; fi
else echo "skip runner: timeout case (no timeout or gtimeout binary here)"; fi

# --- a crashed shell leaves a backtrace in the failing entry's log, and the entry keeps its own status ---
# A stub gdb and a hand-made core file: no shell is crashed here. The stub prints what it was asked for, as CI's image has no gdb.
if command -v timeout >/dev/null 2>&1 && command -v flock >/dev/null 2>&1; then
mkdir -p "$T/gdbbin" "$T/cores"
printf '#!/usr/bin/env bash\necho "#0  stub-backtrace of $*"\nprintf "Core was generated by bash -c one\\nprobe-second-line\\n"\n' >"$T/gdbbin/gdb"; chmod +x "$T/gdbbin/gdb"
crash='echo suite-ran; : >"$RESTACT_CORE_DIR/core.!usr!bin!bash.4242"; exit 139'
for n in 1 3; do
  runner "a crashed shell is traced and keeps status 139 (lanes=$n)" fail "A|crash|$crash" 'crash FAIL\(rc=139\)' \
    RESTACT_LANES=$n RESTACT_CORE_DIR="$T/cores" PATH="$T/gdbbin:$PATH"
  if grep -q 'stub-backtrace of .*core\.!usr!bin!bash\.4242' "$T/out.txt" && grep -q 'stub-backtrace' "$T/rt/lanes/A/crash.log"; then echo "ok   core trace: printed and in the entry's log (lanes=$n)"
  else echo "FAIL core trace: want the trace in the output and in the entry's log (lanes=$n)"; tail -15 "$T/out.txt"; fail=1; fi
  if grep -q 'stub-backtrace.*set print frame-arguments none.*-ex thread apply all bt 200 ' "$T/out.txt" && ! grep -qE 'bt full|info locals|Core was generated|probe-' "$T/out.txt"; then echo "ok   core trace: asks for plain frames and prints no command line (lanes=$n)"
  else echo "FAIL core trace: want plain frames of all threads, no argument values, no command line (lanes=$n)"; grep -E 'stub-|Core was|probe-' "$T/out.txt"; fail=1; fi
  if [ -z "$(ls -A "$T/cores")" ]; then echo "ok   core trace: the core is deleted (lanes=$n)"; else echo "FAIL core trace: a core is left behind"; rm -f "$T"/cores/core.*; fail=1; fi
done
no_trace() { if grep -q 'stub-backtrace' "$T/out.txt"; then echo "FAIL core trace: $1 was traced"; fail=1; else echo "ok   core trace: $1 is not traced"; fi; rm -f "$T"/cores/core.*; }
runner "a passing entry with a core present" pass 'A|green|: >"$RESTACT_CORE_DIR/core.!usr!bin!bash.7"' 'green PASS' RESTACT_LANES=1 RESTACT_CORE_DIR="$T/cores" PATH="$T/gdbbin:$PATH"
no_trace "a passing entry"
runner "a failing entry with another program's core" fail 'A|other|: >"$RESTACT_CORE_DIR/core.!x!restactd.7"; exit 1' 'other FAIL\(rc=1\)' RESTACT_LANES=1 RESTACT_CORE_DIR="$T/cores" PATH="$T/gdbbin:$PATH"
no_trace "another program's core"
printf '#!/usr/bin/env bash\nexit 1\n' >"$T/gdbbin/gdb"
runner "a gdb that fails leaves the status alone" fail "A|crash|$crash" 'crash FAIL\(rc=139\)' RESTACT_LANES=1 RESTACT_CORE_DIR="$T/cores" PATH="$T/gdbbin:$PATH"
ulimit -S -c 0
runner "a core directory allows a small core" pass 'A|lim|[ "$(ulimit -S -c)" = 65536 ]' 'lim PASS' RESTACT_LANES=1 RESTACT_CORE_DIR="$T/cores"
runner "no core directory, no core" pass 'A|lim|[ "$(ulimit -S -c)" = 0 ]' 'lim PASS' RESTACT_LANES=1 RESTACT_CORE_DIR=
rm -f "$T"/cores/core.*
# The real gdb on a real core, which gdb itself takes from a bash stopped at its exit.
if command -v gdb >/dev/null 2>&1; then
  RESTACT_TRACE_PROBE=probe-env-value gdb -nx -batch -iex 'set debuginfod enabled off' -ex 'catch syscall exit_group' -ex run \
    -ex "generate-core-file $T/cores/core.!usr!bin!bash.1" -ex kill --args "$(command -v bash)" -c $'v=probe-shell-value\nw=probe-second-line\nexit 0' >"$T/gdb.out" 2>&1 </dev/null
  bash scripts/ci/shell-core-trace.sh "$T/cores" >"$T/trace.out" 2>&1
  if grep -qE '^#[0-9]+ .*(exit_shell|main)' "$T/trace.out" && ! grep -qE 'probe-|=0x|Locals' "$T/trace.out"; then echo "ok   core trace: a real core gives a backtrace without command line, environment, arguments or locals"
  else echo "FAIL core trace: a real core"; tail -5 "$T/gdb.out"; cat "$T/trace.out"; fail=1; fi
else echo "skip core trace: the real gdb case (no gdb here)"; fi
else echo "skip core trace: no timeout or flock here"; fi

# --- the replay of a failed suite is capped (restactd#2022): first 200 and last 2000 lines, a marker, the log on disk whole ---
# Not grep -c on the console text: the lines are exact so "line-1" never matches "line-1000".
runner "a failed suite with a huge log still exits non-zero" fail 'A|bad|seq -f line-%g 1 10000; exit 1' 'FAIL\(rc=1\)' RESTACT_LANES=3
total="$(wc -l <"$T/rt/lanes/A/bad.log")"
elided=$((total - 2200))
has_line() { grep -qx -- "$1" "$T/out.txt"; }
cap_ok=1
for n in 1 200; do has_line "line-$n" || { echo "FAIL replay: line-$n (inside the first 200) is missing"; cap_ok=0; }; done
for n in 201 5000 7990; do has_line "line-$n" && { echo "FAIL replay: line-$n (the elided middle) was printed"; cap_ok=0; }; done
for n in 8500 10000; do has_line "line-$n" || { echo "FAIL replay: line-$n (inside the last 2000) is missing"; cap_ok=0; }; done
# the tail starts exactly 2000 lines from the end of the log (its last line is the memory line, so line-N is log line N)
first_tail=$((total - 1999))
has_line "line-$first_tail" || { echo "FAIL replay: line-$first_tail (the first line of the tail) is missing"; cap_ok=0; }
has_line "line-$((first_tail - 1))" && { echo "FAIL replay: line-$((first_tail - 1)) (one before the tail) was printed"; cap_ok=0; }
[ "$cap_ok" = 1 ] && echo "ok   replay: first 200 and last 2000 lines, not the middle" || fail=1
marker() { echo "lanes.sh: $1 line(s) elided from the replay of $2; the full log is in the lane directory, and in the suite-lanes artifact when the step fails"; }
if grep -qxF "$(marker "$elided" bad)" "$T/out.txt"; then echo "ok   replay: the marker names the elided count, the lane directory and the suite-lanes artifact"
else echo "FAIL replay: no marker '$(marker "$elided" bad)'"; grep -n 'elided' "$T/out.txt" | head -3; fail=1; fi
if [ "$(grep -cx 'line-[0-9]*' "$T/rt/lanes/A/bad.log")" = 10000 ] && grep -qx 'line-5000' "$T/rt/lanes/A/bad.log"; then echo "ok   replay: the log on disk is complete"
else echo "FAIL replay: the log on disk lost lines"; fail=1; fi
runner "a failed suite under the cap replays whole" fail 'A|small|seq -f line-%g 1 150; exit 1' 'FAIL\(rc=1\)' RESTACT_LANES=3
cap_ok=1
for n in 1 75 150; do has_line "line-$n" || { echo "FAIL small replay: line-$n is missing"; cap_ok=0; }; done
grep -q 'lines elided' "$T/out.txt" && { echo "FAIL small replay: a marker on a log under the cap"; cap_ok=0; }
[ "$cap_ok" = 1 ] && echo "ok   replay: a log under the cap has no marker" || fail=1
# exactly head + tail lines (a green entry: no memory line) replays whole; one more line elides exactly one
runner "a suite log of exactly 2200 lines replays whole" pass 'A|edge|seq -f line-%g 1 2200' 'edge PASS' RESTACT_LANES=3
cap_ok=1
[ "$(wc -l <"$T/rt/lanes/A/edge.log")" = 2200 ] || { echo "FAIL edge: the log is not 2200 lines"; cap_ok=0; }
for n in 1 200 201 1100 2200; do has_line "line-$n" || { echo "FAIL edge: line-$n is missing from a log at the cap"; cap_ok=0; }; done
grep -q 'elided' "$T/out.txt" && { echo "FAIL edge: a marker on a log of exactly 2200 lines"; cap_ok=0; }
[ "$cap_ok" = 1 ] && echo "ok   replay: a log of exactly 2200 lines has no marker" || fail=1
runner "a suite log of 2201 lines elides exactly one" pass 'A|over|seq -f line-%g 1 2201' 'over PASS' RESTACT_LANES=3
cap_ok=1
for n in 1 200 202 2201; do has_line "line-$n" || { echo "FAIL over: line-$n is missing"; cap_ok=0; }; done
has_line "line-201" && { echo "FAIL over: line-201 (the elided line) was printed"; cap_ok=0; }
grep -qxF "$(marker 1 over)" "$T/out.txt" || { echo "FAIL over: no marker '$(marker 1 over)'"; cap_ok=0; }
[ "$cap_ok" = 1 ] && echo "ok   replay: one line over the cap elides exactly one" || fail=1

# Another process on a lane's port: the runner cases move to a free block, so the exact count holds.
if command -v python3 >/dev/null 2>&1; then
  pick_lane_ports; before="$RUNNER_PORTS"; held="${before#*A=}"; held="${held%% *}"
  python3 -I -c 'import socket, sys, time
s = socket.socket(); s.bind(("127.0.0.1", int(sys.argv[1]))); s.listen(1)
print("listening", flush=True); time.sleep(120)' "$held" >"$T/holder.out" 2>&1 & HOLDER=$!
  for _ in $(seq 100); do grep -q listening "$T/holder.out" && break; sleep 0.1; done
  runner "a suite log of 2200 lines while another process holds :$held" pass 'A|held|seq -f line-%g 1 2200' 'held PASS' RESTACT_LANES=3
  if ! grep -q listening "$T/holder.out" || ! kill -0 "$HOLDER" 2>/dev/null; then echo "FAIL held port: nothing held :$held"; cat "$T/holder.out"; fail=1
  elif [ "$RUNNER_PORTS" = "$before" ]; then echo "FAIL held port: the lanes still use the block of :$held"; fail=1
  elif [ "$(wc -l <"$T/rt/lanes/A/held.log")" != 2200 ] || grep -q 'elided' "$T/out.txt"; then echo "FAIL held port: the log is not 2200 lines"; tail -3 "$T/rt/lanes/A/held.log"; fail=1
  else echo "ok   held port: the lanes use another block and the log is exactly 2200 lines"; fi
  kill "$HOLDER" 2>/dev/null; wait "$HOLDER" 2>/dev/null; HOLDER=""
else echo "skip held port: no python3 here"; fi

# --- the summary shows steal, never cgroup throttling: a hosted VM has no quota ---
# The entry rewrites the fake counters, so the delta over its run is known: steal 100 of 1000 jiffies.
mkdir -p "$T/vm/proc" "$T/vm/nocg" "$T/vm/cg"
printf 'usage_usec 168246236482\nuser_usec 138661846486\nsystem_usec 29584389996\nnr_periods 0\nnr_throttled 0\nthrottled_usec 0\n' >"$T/vm/nocg/cpu.stat"
echo 'cpu  500 0 100 300 50 0 50 0' >"$T/vm/proc/stat"
runner "the summary column shows steal" pass "A|vm|echo 'cpu  900 0 200 600 100 0 100 100' >\"$T/vm/proc/stat\"" 'vm PASS' \
  RESTACT_LANES=3 CPU_PROBE_PROC="$T/vm/proc" CPU_PROBE_CGROUP="$T/vm/nocg" GITHUB_STEP_SUMMARY="$T/vm/summary.md"
if grep -qE '^\| lane \| suite \| result \| wall \| .*steal' "$T/vm/summary.md" && grep -qE '^\| A \| vm \| PASS \| [0-9.]+m \| .*steal 10\.0%' "$T/vm/summary.md"; then echo "ok   summary: steal column with the entry's delta"
else echo "FAIL summary: no steal column or value (want 'steal 10.0%' in the vm row)"; cat "$T/vm/summary.md" 2>/dev/null | head -12; fail=1; fi
if grep -qiE 'throttl|periods' "$T/vm/summary.md" || grep -qE 'throttled' "$T/out.txt"; then echo "FAIL summary: a VM row reports cgroup throttling"; fail=1; else echo "ok   summary: no cgroup throttling claimed on a VM"; fi
# Even a cgroup that carries a quota and moves its counters is not read: the row shows steal.
echo 'cpu  500 0 100 300 50 0 50 0' >"$T/vm/proc/stat"
printf 'nr_periods 10\nnr_throttled 0\nthrottled_usec 0\n' >"$T/vm/cg/cpu.stat"; echo '50000 100000' >"$T/vm/cg/cpu.max"
runner "a cgroup quota is ignored: steal, not throttling" pass "A|thr|echo 'cpu  900 0 200 600 100 0 100 100' >\"$T/vm/proc/stat\"; printf 'nr_periods 20\\nnr_throttled 4\\nthrottled_usec 2000000\\n' >\"$T/vm/cg/cpu.stat\"" 'thr PASS .*cpu steal 10\.0%' \
  RESTACT_LANES=3 CPU_PROBE_PROC="$T/vm/proc" CPU_PROBE_CGROUP="$T/vm/cg" GITHUB_STEP_SUMMARY="$T/vm/summary2.md"
grep -qE '^\| A \| thr \| PASS \| [0-9.]+m \| steal 10\.0%' "$T/vm/summary2.md" && ! grep -qiE 'throttl|periods' "$T/vm/summary2.md" "$T/out.txt" && echo "ok   summary: a cgroup quota row shows steal only" || { echo "FAIL summary: a cgroup quota row"; cat "$T/vm/summary2.md" 2>/dev/null | head; fail=1; }

# --- no lane suite builds a guest outside the guests_prebuilt guard (restact#1234) ---
scripts/ci/check-guests-prebuilt.sh || { echo "FAIL guests-prebuilt static check"; fail=1; }
mkdir -p "$T/gp/scripts/ci" "$T/gp/scripts/lib"
# gp_case want DESC SUITE-BODY [LANES-COMMAND]: a scratch tree whose one lane suite has this body
gp_case() {
  local want="$1" desc="$2" body="$3" cmd="${4:-./scripts/x-test.sh}" rc
  rm -f "$T"/gp/scripts/*.sh "$T"/gp/scripts/lib/*.sh
  printf 'A|x|%s\n' "$cmd" >"$T/gp/scripts/ci/lanes.txt"
  printf '#!/usr/bin/env bash\n%s\n' "$body" >"$T/gp/scripts/x-test.sh"
  [ -n "${GP_LIB:-}" ] && printf '#!/usr/bin/env bash\n%s\n' "$GP_LIB" >"$T/gp/scripts/lib/build.sh"
  scripts/ci/check-guests-prebuilt.sh "$T/gp" >/dev/null 2>&1; rc=$?
  if [ "$want" = reject ] && [ "$rc" -ne 0 ]; then echo "ok   guests-prebuilt check rejects $desc"
  elif [ "$want" = accept ] && [ "$rc" -eq 0 ]; then echo "ok   guests-prebuilt check accepts $desc"
  else echo "FAIL guests-prebuilt check: $desc (want $want, rc=$rc)"; fail=1; fi
}
gp_case reject "a direct cargo component build" '( cd examples/demo && cargo component build --release )'
gp_case accept "build_guest" 'build_guest component demo'
gp_case accept "a build on a guests_prebuilt line" 'guests_prebuilt || ( cd examples/demo && cargo component build --release )'
GP_LIB='( cd examples/demo && cargo component build --release )' gp_case reject "a build in a sourced scripts/lib helper" '. "$(dirname "$0")/lib/build.sh"'
GP_LIB='( cd examples/demo && cargo component build --release )' gp_case reject "a build in a scripts/lib file nothing sources" 'true'
gp_case reject "a guests_prebuilt comment on the line above" $'# guests_prebuilt\n( cd examples/demo && cargo component build --release )'
gp_case reject "a trailing guests_prebuilt comment" '( cd examples/demo && cargo component build --release )  # guests_prebuilt'
gp_case reject "a build-js-runner.sh path under \$ROOT" '"$ROOT/scripts/build-js-runner.sh"'
gp_case reject "--target=wasm32-wasip2" '( cd examples/demo && cargo build --release --target=wasm32-wasip2 )'
gp_case reject "a backslash-continued build" $'( cd examples/demo && cargo component \\\n  build --release )'
gp_case reject "make build-examples" 'make build-examples'
gp_case reject "make build-all" 'make -j2 build-all'
gp_case reject "a build typed into a lanes.txt command" 'true' 'cargo component build --release'
gp_case accept "a skip message naming a build script" 'echo "skip: runner not built (scripts/build-js-runner.sh)"'

if [ "$fail" -eq 0 ]; then echo "test-lanes: all ok"; else echo "test-lanes: FAILED"; fi
exit "$fail"
