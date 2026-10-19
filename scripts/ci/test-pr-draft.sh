#!/usr/bin/env bash
# Self-test for scripts/ci/pr-draft.sh (restact#445): the live draft lookup that feeds classify-event.sh.
# The API call is stubbed through PR_DRAFT_CMD (see the brief's Interface section); no network.
set -u
cd "$(dirname "$0")/../.." || exit 2
fail=0
S=scripts/ci/pr-draft.sh
[ -x "$S" ] || { echo "FAIL $S missing or not executable"; fail=1; }
D="$(mktemp -d)"; trap 'rm -rf "$D"' EXIT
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
exit "$fail"
