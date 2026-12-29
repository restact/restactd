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
# A nightly's verdict is reported separately, so a green scheduled run never becomes the base a docs-only push skips
# against. The stub is a run list, newest first (the green nightly, then the green push), filtered by the query's
# event=, so a query without event=push would return the nightly's sha.
sched=fedcba9876543210fedcba9876543210fedcba98
cat >"$D/bin/gh" <<EOF
#!/usr/bin/env bash
ev=""; case "\$*" in *event=push*) ev=push ;; esac
if [ "\$ev" = push ]; then echo $sha; else echo $sched; fi
EOF
got="$(env -u LAST_GREEN_CMD PATH="$D/bin:$PATH" GITHUB_REPOSITORY=o/r "$S" 2>/dev/null)"
if [ "$got" = "$sha" ]; then echo "ok   a newer green scheduled run is not picked"; else echo "FAIL scheduled run leaked into the base: got '$got'"; fail=1; fi
exit "$fail"
