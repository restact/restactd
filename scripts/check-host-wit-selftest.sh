#!/usr/bin/env bash
# Self-test of scripts/check-host-wit.sh (T4): host/wit/ must be a byte-identical copy of wit/ IN BOTH
# DIRECTIONS (an extra, a missing or an edited file fails, unlike check-sdk-wit). The guard derives its
# root from its own location, so each row copies it into a throwaway tree. Also pins that the real tree
# vendors host/wit/ and that bindgen! reads it ("wit", not "../wit", which a packaged crate cannot see).
set -u
here="$(cd "$(dirname "$0")" && pwd)"; real="$(cd "$here/.." && pwd)"
tmp="$(mktemp -d "${TMPDIR:-/tmp}/check-host-wit-selftest.XXXXXX")"; trap 'rm -rf "$tmp"' EXIT
fail=0; ok() { echo "ok   - $1"; }; bad() { echo "FAIL - $1"; fail=1; }
n=0
tree() { n=$((n+1)); D="$tmp/t$n"; mkdir -p "$D/scripts" "$D/wit" "$D/host/wit"
  cp "$here/check-host-wit.sh" "$D/scripts/" 2>/dev/null
  for f in a b; do printf 'package x:%s;\n' "$f" > "$D/wit/$f.wit"; cp "$D/wit/$f.wit" "$D/host/wit/$f.wit"; done; }
run() { OUT="$(bash "$D/scripts/check-host-wit.sh" 2>&1)"; RC=$?; }
want_fail() { # label needle
  if [ "$RC" -ne 0 ] && [ "$RC" -ne 127 ] && printf '%s' "$OUT" | grep -q "$2"; then ok "$1: refused, names $2"
  else bad "$1: wanted non-zero naming $2; rc=$RC out: $OUT"; fi; }

[ -f "$here/check-host-wit.sh" ] || bad "scripts/check-host-wit.sh does not exist (T4)"
tree; run; [ "$RC" -eq 0 ] && ok "identical host/wit: accepted" || bad "identical host/wit must pass: $OUT"
tree; printf 'edit\n' >> "$D/host/wit/a.wit"; run; want_fail "edited copy" "a.wit"
tree; rm "$D/host/wit/b.wit"; run; want_fail "missing copy" "b.wit"
tree; printf 'x\n' > "$D/host/wit/extra.wit"; run; want_fail "extra file in host/wit" "extra.wit"
tree; rm -r "$D/host/wit"; run; if [ "$RC" -ne 0 ] && [ "$RC" -ne 127 ]; then ok "no host/wit directory: refused"; else bad "missing host/wit must fail"; fi

# the real tree
if [ -d "$real/host/wit" ] && diff -r "$real/wit" "$real/host/wit" >/dev/null 2>&1; then ok "this repository: host/wit == wit"
else bad "this repository: host/wit is missing or differs from wit/"; fi
grep -qE 'path:[[:space:]]*"wit"' "$real/host/src/wasm_exec.rs" \
  && ok "bindgen! reads the crate-local \"wit\"" || bad "host/src/wasm_exec.rs bindgen! still reads \"../wit\" (outside the packaged crate)"
exit "$fail"
