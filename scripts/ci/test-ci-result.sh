#!/usr/bin/env bash
# Self-test of scripts/ci/ci-result.sh, the final `suites` job's verdict over the needs context.
#
# Interface under test:
#   ci-result.sh [NEEDS_JSON]     the JSON is the first argument, or stdin when there is none; it has the shape of
#                                 `toJSON(needs)`: {"<job>":{"result":"...","outputs":{...}},...}
#   exit 0  pass: classify said heavy == 'false' (the parts were skipped on purpose), or every part passed
#   exit 1  fail: one reason line on stdout per part that did not succeed (heavy != 'false', or any part red)
#   exit 2  usage or malformed input (empty, not JSON, not an object, no classify entry), never 0
# A part is every needs entry other than classify, judged generically so a part added later is covered.
# A classify that did not succeed has no outputs, and counts as heavy.
set -u
cd "$(dirname "$0")/../.." || exit 2
S=scripts/ci/ci-result.sh
fail=0
D="$(mktemp -d "${TMPDIR:-/tmp}/test-ci-result.XXXXXX")"; trap 'rm -rf "$D"' EXIT

if [ ! -f "$S" ]; then echo "FAIL $S does not exist"; exit 1; fi

cl() { # RESULT HEAVY ('-' = no outputs)
  if [ "$2" = - ]; then printf '"classify":{"result":"%s","outputs":{}}' "$1"
  else printf '"classify":{"result":"%s","outputs":{"heavy":"%s","mcp":"true","plugins_e2e":"false"}}' "$1" "$2"; fi
}
part() { printf '"%s":{"result":"%s","outputs":{}}' "$1" "$2"; }
doc() { local IFS=,; printf '{%s}' "$*"; }

# case LABEL WANT_RC JSON: through the argument, then through stdin
case_() {
  local label=$1 want=$2 json=$3 rc out
  out="$("$S" "$json" 2>&1)"; rc=$?
  if [ "$rc" = "$want" ]; then echo "ok   $label (arg, rc $rc)"; else echo "FAIL $label (arg): rc $rc, want $want"; printf '%s\n' "$out" | head -5 | sed 's/^/     /'; fail=1; fi
  out="$(printf '%s' "$json" | "$S" 2>&1)"; rc=$?
  if [ "$rc" = "$want" ]; then echo "ok   $label (stdin, rc $rc)"; else echo "FAIL $label (stdin): rc $rc, want $want"; printf '%s\n' "$out" | head -5 | sed 's/^/     /'; fail=1; fi
}
parts() { # GATE HOST LANES -> the three part entries
  part gate "$1"; printf ,; part suites-host "$2"; printf ,; part suites-lanes "$3"
}

case_ "heavy=false, parts skipped" 0 "$(doc "$(cl success false)" "$(part gate skipped)" "$(part suites-host skipped)" "$(part suites-lanes skipped)")"
case_ "heavy=true, all parts succeeded" 0 "{$(cl success true),$(parts success success success)}"
case_ "heavy=true, suites-host skipped" 1 "{$(cl success true),$(parts success skipped success)}"
case_ "heavy=true, suites-lanes failed" 1 "{$(cl success true),$(parts success success failure)}"
case_ "heavy=true, suites-host cancelled" 1 "{$(cl success true),$(parts success cancelled success)}"
case_ "heavy=true, gate failed, suites parts skipped" 1 "{$(cl success true),$(parts failure skipped skipped)}"
case_ "classify failed, parts succeeded" 0 "{$(cl failure -),$(parts success success success)}"
case_ "classify failed, a part skipped" 1 "{$(cl failure -),$(parts success skipped success)}"
case_ "classify cancelled, parts skipped" 1 "{$(cl cancelled -),$(parts skipped skipped skipped)}"
case_ "heavy=false but a part failed" 1 "{$(cl success false),$(parts skipped failure skipped)}"
case_ "heavy=false but a part cancelled" 1 "{$(cl success false),$(parts skipped skipped cancelled)}"
case_ "an unknown part that failed" 1 "{$(cl success true),$(parts success success success),$(part future-part failure)}"
case_ "an unknown part that failed under heavy=false" 1 "{$(cl success false),$(parts skipped skipped skipped),$(part future-part failure)}"
case_ "an unknown part that was skipped under heavy=true" 1 "{$(cl success true),$(parts success success success),$(part future-part skipped)}"
case_ "an unknown part that succeeded" 0 "{$(cl success true),$(parts success success success),$(part future-part success)}"

# js-builtin-sweep is a part with its own path gate: skipped passes when classify said js_sweep is false, never otherwise.
clq() { printf '"classify":{"result":"success","outputs":{"heavy":"%s","js_sweep":"%s"}}' "$1" "$2"; }
sw() { part js-builtin-sweep "$1"; }
case_ "sweep succeeded under heavy=true" 0 "{$(clq true true),$(parts success success success),$(sw success)}"
case_ "sweep failed" 1 "{$(clq true true),$(parts success success success),$(sw failure)}"
case_ "sweep cancelled" 1 "{$(clq true true),$(parts success success success),$(sw cancelled)}"
case_ "sweep skipped by its path gate" 0 "{$(clq true false),$(parts success success success),$(sw skipped)}"
case_ "sweep skipped though its gate is open" 1 "{$(clq true true),$(parts success success success),$(sw skipped)}"
case_ "sweep skipped with no js_sweep output" 1 "{$(cl success true),$(parts success success success),$(sw skipped)}"
case_ "sweep failed though its gate is closed" 1 "{$(clq true false),$(parts success success success),$(sw failure)}"
case_ "another part skipped does not borrow the sweep's gate" 1 "{$(clq true false),$(parts success skipped success),$(sw success)}"
clqf() { printf '"classify":{"result":"%s","outputs":{"heavy":"true","js_sweep":"false"}}' "$1"; }
case_ "classify failed with js_sweep false, sweep skipped" 1 "{$(clqf failure),$(parts success success success),$(sw skipped)}"
case_ "classify cancelled with js_sweep false, sweep skipped" 1 "{$(clqf cancelled),$(parts success success success),$(sw skipped)}"
case_ "sweep skipped under heavy=false" 0 "{$(cl success false),$(parts skipped skipped skipped),$(sw skipped)}"

# A classify that succeeded without a heavy output counts as heavy, so skipped parts fail.
case_ "classify succeeded with no heavy output, parts skipped" 1 "{$(cl success -),$(parts skipped skipped skipped)}"

# Never 0 on input it cannot judge: jq takes its exit status from the last document, so a bad first one must not hide.
case_ "two documents, the first not an object" 2 "5 {$(cl success false),$(parts skipped skipped skipped)}"
case_ "two documents, the first invalid JSON" 2 "{ {$(cl success true),$(parts success success success)}"
# No part besides classify means the wiring broke: a vacuous pass is never right.
case_ "classify only, heavy=true" 2 "{$(cl success true)}"
case_ "classify only, failed" 2 "{$(cl failure -)}"
for bad in '' '   ' 'not json' '{' '[]' '"x"' 'null' '{}' '{"gate":{"result":"success","outputs":{}}}'; do
  case_ "unusable input '$bad'" 2 "$bad"
done
out="$("$S" </dev/null 2>&1)"; rc=$?
[ "$rc" = 2 ] && echo "ok   no argument and empty stdin (rc 2)" || { echo "FAIL no input: rc $rc, want 2"; fail=1; }

# A failing run names the parts that did not pass, one line each, and a passing run names none.
out="$("$S" "{$(cl success true),$(parts success skipped failure)}" 2>&1)"
for p in suites-host suites-lanes; do
  printf '%s\n' "$out" | grep -q "$p" && echo "ok   reason names $p" || { echo "FAIL reason lacks $p: $out"; fail=1; }
done
printf '%s\n' "$out" | grep -q 'gate' && { echo "FAIL reason names the passing gate: $out"; fail=1; } || echo "ok   reason omits the passing gate"

exit "$fail"
