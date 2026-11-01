#!/usr/bin/env bash
# Contract test for scripts/quickjs-watch.sh (restact#207). Drives it with fixture advisory files
# and QUICKJS_WATCH_VENDORED so it needs neither the cargo registry nor the network.
#   all patched <= vendored  -> exit 0
#   one patched > vendored   -> non-zero, names that advisory
#   malformed input          -> non-zero (fail closed)
set -u
here="$(cd "$(dirname "$0")" && pwd)"
watch="$here/quickjs-watch.sh"
tmp="$(mktemp -d "${TMPDIR:-/tmp}/quickjs-watch-selftest.XXXXXX")"
trap 'rm -rf "$tmp"' EXIT
fail=0
ok()  { echo "ok   - $1"; }
bad() { echo "FAIL - $1"; fail=1; }

[ -x "$watch" ] || { echo "FAIL - $watch is missing or not executable"; exit 1; }

run() { # advisories-file -> sets rc, out
  out="$(QUICKJS_WATCH_VENDORED=0.16.2 QUICKJS_WATCH_RQUICKJS=0.14.0 QUICKJS_WATCH_ADVISORIES="$1" QUICKJS_WATCH_LATEST="${2:-0.16.2}" "$watch" 2>&1)"; rc=$?
}

cat > "$tmp/clean.json" <<'J'
[{"ghsa_id":"GHSA-aaaa-bbbb-cccc","summary":"old","vulnerabilities":[{"package":{"name":"quickjs-ng"},"patched_versions":"0.16.0"}]},
 {"ghsa_id":"GHSA-dddd-eeee-ffff","summary":"older","vulnerabilities":[{"package":{"name":"quickjs-ng"},"patched_versions":"0.15.1"}]},
 {"ghsa_id":"GHSA-gggg-hhhh-iiii","summary":"exact","vulnerabilities":[{"package":{"name":"quickjs-ng"},"patched_versions":"0.16.2"}]}]
J
cat > "$tmp/newer.json" <<'J'
[{"ghsa_id":"GHSA-aaaa-bbbb-cccc","summary":"old","vulnerabilities":[{"package":{"name":"quickjs-ng"},"patched_versions":"0.16.0"}]},
 {"ghsa_id":"GHSA-zzzz-yyyy-xxxx","summary":"fresh","vulnerabilities":[{"package":{"name":"quickjs-ng"},"patched_versions":"0.17.0"}]}]
J
printf '{"not": "a list"' > "$tmp/malformed.json"
printf '{"ghsa_id":"x"}' > "$tmp/notlist.json"
: > "$tmp/empty.json"

run "$tmp/clean.json"
[ $rc -eq 0 ] && ok "all patched <= vendored exits 0" || bad "clean list exited $rc: $out"

run "$tmp/newer.json"
if [ $rc -ne 0 ] && echo "$out" | grep -q 'GHSA-zzzz-yyyy-xxxx'; then ok "newer patch fails and names the advisory"
else bad "newer patch: rc=$rc out=$out"; fi
echo "$out" | grep -q 'GHSA-aaaa-bbbb-cccc' && bad "named an advisory that is already patched"

run "$tmp/clean.json" 0.17.1
if [ $rc -eq 0 ] && echo "$out" | grep -q '0.17.1'; then ok "newer upstream release is printed without failing"
else bad "newer upstream release: rc=$rc out=$out"; fi

for f in malformed notlist empty; do
  run "$tmp/$f.json"
  [ $rc -ne 0 ] && ok "$f input fails closed" || bad "$f input exited 0: $out"
done

run "$tmp/does-not-exist.json"
[ $rc -ne 0 ] && ok "missing advisories file fails closed" || bad "missing file exited 0"

# One-advisory fixtures: name|vulnerabilities JSON|expect (pass|fail)
check() { # label vulns expect
  printf '[{"ghsa_id":"GHSA-test-test-test","summary":"%s","vulnerabilities":%s}]' "$1" "$2" > "$tmp/case.json"
  run "$tmp/case.json"
  if [ "$3" = pass ]; then
    [ $rc -eq 0 ] && ok "$1" || bad "$1 (expected pass): rc=$rc out=$out"
  else
    if [ $rc -ne 0 ] && echo "$out" | grep -q 'GHSA-test-test-test'; then ok "$1"
    elif [ $rc -ne 0 ]; then ok "$1 (fails closed)"
    else bad "$1 (expected fail): rc=$rc out=$out"; fi
  fi
}
Q='"package":{"ecosystem":"","name":"quickjs-ng"}'
check "no patched version, range covers the vendored one" "[{$Q,\"vulnerable_version_range\":\"<= 0.17.0\",\"patched_versions\":\"\"}]" fail
check "no patched version, range below the vendored one" "[{$Q,\"vulnerable_version_range\":\"< 0.14.0\",\"patched_versions\":\"\"}]" pass
check "no patched version, no range" "[{$Q,\"patched_versions\":null}]" fail
check "patched 0.9.0 is older than 0.16.2 (numeric compare)" "[{$Q,\"patched_versions\":\"0.9.0\"}]" pass
check "patched 0.100.0 is newer than 0.16.2 (numeric compare)" "[{$Q,\"patched_versions\":\"0.100.0\"}]" fail
check "backport 0.15.2 plus 0.16.3 leaves 0.16.2 vulnerable" "[{$Q,\"patched_versions\":\"0.15.2, 0.16.3\"}]" fail
check "backport 0.15.2 plus 0.16.0 covers 0.16.2" "[{$Q,\"patched_versions\":\"0.15.2, 0.16.0\"}]" pass
check "empty vulnerabilities list" "[]" fail
check "null vulnerabilities" "null" fail
check "non-dict vulnerability row" "[\"oops\"]" fail
R='"package":{"ecosystem":"rust","name":"rquickjs-sys"}'
check "rquickjs-sys row below the pinned 0.14.0 is not an issue" "[{$R,\"vulnerable_version_range\":\"<= 0.12.1\",\"patched_versions\":\"\"}]" pass
check "rquickjs-sys row covering the pinned 0.14.0 fails" "[{$R,\"vulnerable_version_range\":\"< 0.15.0\",\"patched_versions\":\"\"}]" fail
check "rquickjs row patched later than the pinned crate fails" "[{\"package\":{\"name\":\"rquickjs\"},\"patched_versions\":\"0.15.0\"}]" fail
check "rquickjs row is not judged by the quickjs-ng version" "[{$R,\"patched_versions\":\"0.15.0\"},{$Q,\"patched_versions\":\"0.16.0\"}]" fail
# Package-name spellings: every quickjs-ng form is judged against 0.16.2, rquickjs forms against 0.14.0.
for n in quickjs-ng/quickjs QuickJS-NG quickjs_ng; do
  check "package $n patched 0.17.0 fails" "[{\"package\":{\"name\":\"$n\"},\"patched_versions\":\"0.17.0\"}]" fail
  check "package $n patched 0.16.0 passes" "[{\"package\":{\"name\":\"$n\"},\"patched_versions\":\"0.16.0\"}]" pass
done
check "package rquickjs_sys patched 0.15.0 fails" "[{\"package\":{\"name\":\"rquickjs_sys\"},\"patched_versions\":\"0.15.0\"}]" fail
check "package rquickjs_sys patched 0.13.0 passes" "[{\"package\":{\"name\":\"rquickjs_sys\"},\"patched_versions\":\"0.13.0\"}]" pass
# An unknown package (a different upstream) is a human decision: exit 2, naming package and advisory.
for n in bellard/quickjs quickjs mystery-engine; do
  printf '[{"ghsa_id":"GHSA-test-test-test","summary":"x","vulnerabilities":[{"package":{"name":"%s"},"patched_versions":"0.1.0"}]}]' "$n" > "$tmp/unk.json"
  run "$tmp/unk.json"
  if [ $rc -eq 2 ] && echo "$out" | grep -q "$n" && echo "$out" | grep -q 'GHSA-test-test-test'; then ok "unknown package $n exits 2 naming it"
  else bad "unknown package $n: rc=$rc out=$out"; fi
done
# restact#431: an unnamed package (how GitHub names the quickjs-ng repo itself) is judged against BOTH
# pins; here 0.15.0 fixes quickjs-ng 0.16.2 but not rquickjs 0.14.0.
check "unnamed package patched 0.15.0 is judged against the rquickjs pin too" "[{\"package\":{\"name\":\"\"},\"patched_versions\":\"0.15.0\"}]" fail
check "unnamed package patched 0.14.0 clears both pins" "[{\"package\":{\"name\":\"\"},\"patched_versions\":\"0.14.0\"}]" pass
# An unnamed row that hits only the rquickjs pin must say rquickjs, not quickjs-ng.
printf '[{"ghsa_id":"GHSA-test-test-test","summary":"x","vulnerabilities":[{"package":{"name":""},"patched_versions":"0.15.0"}]}]' > "$tmp/unnamed.json"
run "$tmp/unnamed.json"
if [ $rc -eq 1 ] && echo "$out" | grep -q 'rquickjs 0.14.0 is affected' && ! echo "$out" | grep -q 'quickjs-ng 0.16.2 is affected'; then ok "an unnamed row names the pin it hit"
else bad "unnamed row label: rc=$rc out=$out"; fi
# restact#431: every unknown package is listed in one run, not just the first.
printf '[{"ghsa_id":"GHSA-aaaa-test-one","summary":"x","vulnerabilities":[{"package":{"name":"mystery-one"},"patched_versions":"0.1.0"}]},{"ghsa_id":"GHSA-bbbb-test-two","summary":"y","vulnerabilities":[{"package":{"name":"mystery-two"},"patched_versions":"0.1.0"}]}]' > "$tmp/unk2.json"
run "$tmp/unk2.json"
if [ $rc -eq 2 ] && echo "$out" | grep -q 'mystery-one' && echo "$out" | grep -q 'mystery-two'; then ok "all unknown packages are collected before exit 2"
else bad "collected unknowns: rc=$rc out=$out"; fi
printf '["not a dict"]' > "$tmp/nondict.json"
run "$tmp/nondict.json"
[ $rc -ne 0 ] && ok "non-dict advisory row fails closed" || bad "non-dict advisory row exited 0"

exit $fail
