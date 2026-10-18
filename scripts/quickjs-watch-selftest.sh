#!/usr/bin/env bash
# Contract test for scripts/quickjs-watch.sh (restact#207). Drives it with fixture advisory files
# and QUICKJS_WATCH_VENDORED so it needs neither the cargo registry nor the network.
#   all patched <= vendored  -> exit 0
#   one patched > vendored   -> non-zero, names that advisory
#   malformed input          -> non-zero (fail closed)
set -u
here="$(cd "$(dirname "$0")" && pwd)"
watch="$here/quickjs-watch.sh"
tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT
fail=0
ok()  { echo "ok   - $1"; }
bad() { echo "FAIL - $1"; fail=1; }

[ -x "$watch" ] || { echo "FAIL - $watch is missing or not executable"; exit 1; }

run() { # advisories-file -> sets rc, out
  out="$(QUICKJS_WATCH_VENDORED=0.16.2 QUICKJS_WATCH_ADVISORIES="$1" QUICKJS_WATCH_LATEST="${2:-0.16.2}" "$watch" 2>&1)"; rc=$?
}

cat > "$tmp/clean.json" <<'J'
[{"ghsa_id":"GHSA-aaaa-bbbb-cccc","summary":"old","vulnerabilities":[{"patched_versions":"0.16.0"}]},
 {"ghsa_id":"GHSA-dddd-eeee-ffff","summary":"older","vulnerabilities":[{"patched_versions":"0.15.1"}]},
 {"ghsa_id":"GHSA-gggg-hhhh-iiii","summary":"exact","vulnerabilities":[{"patched_versions":"0.16.2"}]}]
J
cat > "$tmp/newer.json" <<'J'
[{"ghsa_id":"GHSA-aaaa-bbbb-cccc","summary":"old","vulnerabilities":[{"patched_versions":"0.16.0"}]},
 {"ghsa_id":"GHSA-zzzz-yyyy-xxxx","summary":"fresh","vulnerabilities":[{"patched_versions":"0.17.0"}]}]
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

exit $fail
