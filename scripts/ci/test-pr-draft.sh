#!/usr/bin/env bash
# Self-test for scripts/ci/pr-draft.sh (restact#445): the live draft lookup that feeds classify-event.sh.
# The API call is stubbed through PR_DRAFT_CMD (see the brief's Interface section); no network.
set -u
cd "$(dirname "$0")/../.." || exit 2
fail=0
S=scripts/ci/pr-draft.sh
[ -x "$S" ] || { echo "FAIL $S missing or not executable"; fail=1; }
D="$(mktemp -d "${TMPDIR:-/tmp}/test-pr-draft.XXXXXX")"; trap 'rm -rf "$D"' EXIT
# stub NAME BODY: a PR_DRAFT_CMD that logs its args to $D/NAME.args, then runs BODY.
stub() { printf '#!/usr/bin/env bash\necho "$*" >"%s/%s.args"\n%s\n' "$D" "$1" "$2" >"$D/$1"; chmod +x "$D/$1"; }
# run NAME WANT [pr-number-arg...]: stdout must be exactly WANT, exit 0.
run() {
  local name="$1" want="$2"; shift 2
  local got rc
  got="$(PR_DRAFT_CMD="$D/$name" GITHUB_REPOSITORY=o/r "$S" "$@" 2>/dev/null)"; rc=$?
  if [ "$got" = "$want" ] && [ "$rc" -eq 0 ]; then echo "ok   $name -> $want"; else echo "FAIL $name: want '$want' rc 0, got '$got' rc $rc"; fail=1; fi
}
stub t 'echo true';            run t true 7
stub f 'echo false';           run f false 7
stub err 'echo true; exit 1';  run err false 7      # API error wins over any output
stub empty ':';                run empty false 7
stub garbage 'echo "<html>502 Bad Gateway</html>"'; run garbage false 7
stub odd 'echo TRUE';          run odd false 7      # only exactly true/false count
stub multi 'printf "true\nfalse\n"'; run multi false 7
stub ws 'echo " true "';       run ws false 7
# The stub receives the PR number (an unrelated stub proves the intercept actually fired).
if [ "$(cat "$D/t.args" 2>/dev/null)" = "7" ]; then echo "ok   stub called with the PR number"; else echo "FAIL stub args: '$(cat "$D/t.args" 2>/dev/null)'"; fail=1; fi
# Missing or non-numeric PR number: false, and the API is never called.
rm -f "$D/t.args"
run t false
run t false ""
run t false "7; echo pwned"
run t false abc
if [ ! -e "$D/t.args" ]; then echo "ok   no API call without a valid PR number"; else echo "FAIL API called for a bad PR number"; fail=1; fi
# A failed lookup warns on stderr (the job log must show why heavy CI ran); a clean false does not.
stub werr 'echo boom >&2; exit 1'
w="$(PR_DRAFT_CMD="$D/werr" "$S" 7 2>&1 >/dev/null)"
case "$w" in *"::warning::live draft lookup for PR #7 failed (rc=1); treating as not draft"*) echo "ok   warning on API error";; *) echo "FAIL no warning on API error: '$w'"; fail=1;; esac
stub wgarb 'echo oops'
w="$(PR_DRAFT_CMD="$D/wgarb" "$S" 7 2>&1 >/dev/null)"
case "$w" in *"::warning::"*) echo "ok   warning on garbage output";; *) echo "FAIL no warning on garbage: '$w'"; fail=1;; esac
w="$(PR_DRAFT_CMD="$D/f" "$S" 7 2>&1 >/dev/null)"
if [ -z "$w" ]; then echo "ok   no warning on a clean false"; else echo "FAIL warning on clean false: '$w'"; fail=1; fi
# Wiring guard: ci.yml's classify step must call pr-draft.sh, and ci.yml must not read the payload's
# draft flag anywhere (it is stale after a push races `gh pr ready`, #445) (CI_YML overrides the file, for proving the guard fails).
Y="${CI_YML:-.github/workflows/ci.yml}"
# shellcheck disable=SC2016  # the greps match literal $( text
if grep -q 'DRAFT="$(scripts/ci/pr-draft.sh ' "$Y"; then echo "ok   ci.yml calls pr-draft.sh"; else echo "FAIL ci.yml does not call pr-draft.sh"; fail=1; fi
# shellcheck disable=SC2016  # the greps match literal ${{ }} text
if grep -q 'github\.event\.pull_request\.draft' "$Y"; then echo "FAIL ci.yml feeds the payload draft flag to classify"; fail=1; else echo "ok   ci.yml ignores the payload draft flag"; fi
exit "$fail"
