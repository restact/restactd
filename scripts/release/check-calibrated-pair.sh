#!/usr/bin/env bash
# The wasm-runner pair a release builds must be the pair the calibration measured.
#   check-calibrated-pair.sh --sums FILE --results FILE [--warn]
# --sums is the release build's runners/wasm-runner/SHA256SUMS; --results is
# examples/wasm-runner/calibration/results.json (its pair_sha256). A match prints one line and exits 0.
# A differing file exits 1 with ::error:: naming it and both hashes (--warn: ::warning:: and exit 0,
# for a nightly that runs before the pair is re-calibrated). Malformed input exits 2, --warn included.
set -euo pipefail
usage() { echo "usage: check-calibrated-pair.sh --sums FILE --results FILE [--warn]" >&2; exit 2; }
sums=""; results=""; warn=0
while [ $# -gt 0 ]; do
  case "$1" in
    --sums) [ $# -ge 2 ] || usage; sums="$2"; shift 2 ;;
    --results) [ $# -ge 2 ] || usage; results="$2"; shift 2 ;;
    --warn) warn=1; shift ;;
    *) usage ;;
  esac
done
[ -n "$sums" ] && [ -n "$results" ] || usage
die() { echo "check-calibrated-pair: $*" >&2; exit 2; }
[ -f "$sums" ] || die "$sums: no such file"
[ -f "$results" ] || die "$results: no such file"

# The one place a file name, a hash and its shape are decided: prints "name built calibrated" per wasm.
rows="$(python3 -I - "$sums" "$results" <<'PY'
import json, re, sys
HEX = re.compile(r"[0-9a-f]{64}\Z")
def fail(msg):
    print(msg, file=sys.stderr); sys.exit(2)
sums, results = sys.argv[1:3]
built = {}
try:
    lines = open(sums, encoding="utf-8").read().splitlines()
except (OSError, UnicodeDecodeError) as e:
    fail("check-calibrated-pair: %s: not readable as UTF-8 text (%s)" % (sums, e))
for line in lines:
    m = re.match(r"(\S+) [ *](\S+)\s*\Z", line)
    if m and m.group(2) in ("wasm_compiler.wasm", "wasm_runner.wasm"):
        if m.group(2) in built:
            fail("check-calibrated-pair: %s: more than one %s line" % (sums, m.group(2)))
        built[m.group(2)] = m.group(1)
try:
    pair = json.load(open(results, encoding="utf-8"))["pair_sha256"]
except (ValueError, KeyError, TypeError) as e:
    fail("check-calibrated-pair: %s: no readable pair_sha256 (%s)" % (results, e))
for name, key in (("wasm_compiler.wasm", "compiler"), ("wasm_runner.wasm", "runner")):
    if name not in built:
        fail("check-calibrated-pair: %s: no %s line" % (sums, name))
    want = pair.get(key) if isinstance(pair, dict) else None
    if not isinstance(want, str) or not HEX.match(want):
        fail("check-calibrated-pair: %s: pair_sha256.%s is not 64 lowercase hex" % (results, key))
    if not HEX.match(built[name]):
        fail("check-calibrated-pair: %s: the %s hash is not 64 lowercase hex" % (sums, name))
    print(name, built[name], want)
PY
)" || exit 2

rc=0
while read -r name built want; do
  if [ "$built" != "$want" ]; then
    level=error; [ "$warn" -eq 0 ] || level=warning
    echo "::$level::$name differs from the calibrated pair: built $built, results.json pair_sha256 $want. Re-run the calibration: docs/project/releasing.md#the-wasm-runner-calibration"
    rc=1
  fi
done <<<"$rows"
if [ "$rc" -eq 0 ]; then
  echo "the built wasm_compiler.wasm and wasm_runner.wasm are the calibrated pair"
  exit 0
fi
[ "$warn" -eq 0 ] || exit 0
exit 1
