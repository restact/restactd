#!/usr/bin/env bash
# Self-test for scripts/ci/last-green-main.sh (restact#675): the API call is stubbed through LAST_GREEN_CMD.
set -u
cd "$(dirname "$0")/../.." || exit 2
fail=0; S=scripts/ci/last-green-main.sh
D="$(mktemp -d "${TMPDIR:-/tmp}/test-last-green-main.XXXXXX")"; trap 'rm -rf "$D"' EXIT
sha=0123456789abcdef0123456789abcdef01234567
run() { # NAME BODY WANT
  printf '#!/usr/bin/env bash\n%s\n' "$2" >"$D/$1"; chmod +x "$D/$1"
  local got rc; got="$(LAST_GREEN_CMD="$D/$1" "$S" 2>/dev/null)"; rc=$?
  if [ "$got" = "$3" ] && [ "$rc" -eq 0 ]; then echo "ok   $1 -> '$3'"; else echo "FAIL $1: want '$3' rc 0, got '$got' rc $rc"; fail=1; fi
}
run good "echo $sha" "$sha"
run err "echo $sha; exit 1" ""
run empty ":" ""
run garbage 'echo "<html>502</html>"' ""
run short "echo abc123" ""
run upper "echo ${sha^^}" ""
run multi "printf '$sha\n$sha\n'" ""
# The real query (no LAST_GREEN_CMD): a stub `gh` on PATH records argv. Every filter is load-bearing,
# status=success above all: it is what keeps a red or in-progress run from becoming a base.
mkdir -p "$D/bin"
printf '#!/usr/bin/env bash\necho "$*" >"%s/gh.args"\necho %s\n' "$D" "$sha" >"$D/bin/gh"; chmod +x "$D/bin/gh"
got="$(env -u LAST_GREEN_CMD PATH="$D/bin:$PATH" GITHUB_REPOSITORY=o/r "$S" 2>/dev/null)"
if [ "$got" = "$sha" ]; then echo "ok   gh path prints the sha"; else echo "FAIL gh path: got '$got'"; fail=1; fi
args="$(cat "$D/gh.args" 2>/dev/null)"
for q in 'repos/o/r/actions/workflows/ci.yml/runs' 'branch=main' 'event=push' 'status=success' 'per_page=1'; do
  case "$args" in *"$q"*) echo "ok   query has $q" ;; *) echo "FAIL query lacks $q: '$args'"; fail=1 ;; esac
done
# A scheduled run is never a base: a nightly's tree is not what a docs-only main push was vouched against, and it may
# be a different commit than the last push. The stub answers by the event the query asks for, so asking for
# anything but push yields a decoy sha.
sched=fedcba9876543210fedcba9876543210fedcba98
printf '#!/usr/bin/env bash\ncase "$*" in *event=push*) echo %s ;; *) echo %s ;; esac\n' "$sha" "$sched" >"$D/bin/gh"
got="$(env -u LAST_GREEN_CMD PATH="$D/bin:$PATH" GITHUB_REPOSITORY=o/r "$S" 2>/dev/null)"
if [ "$got" = "$sha" ]; then echo "ok   a scheduled run is not a base"; else echo "FAIL scheduled run leaked into the base: got '$got'"; fail=1; fi
case "$args" in *event=schedule*|*event=workflow_dispatch*) echo "FAIL query admits another event: '$args'"; fail=1 ;; *) echo "ok   query admits push only" ;; esac
exit "$fail"
