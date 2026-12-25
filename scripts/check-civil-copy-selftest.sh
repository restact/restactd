#!/usr/bin/env bash
# Self-test of scripts/check-civil-copy.sh: identical files pass; an edit on either side or a missing file fails.
set -u
here="$(cd "$(dirname "$0")" && pwd)"
tmp="$(mktemp -d "${TMPDIR:-/tmp}/check-civil-copy-selftest.XXXXXX")"; trap 'rm -rf "$tmp"' EXIT
fail=0; n=0
tree() { n=$((n+1)); D="$tmp/t$n"; mkdir -p "$D/scripts" "$D/host/src" "$D/cli/src"
  cp "$here/check-civil-copy.sh" "$D/scripts/"
  for c in host cli; do echo 'fn f() {}' > "$D/$c/src/civil.rs"; done; }
want() { # label rc
  OUT="$(bash "$D/scripts/check-civil-copy.sh" 2>&1)"; RC=$?
  if [ "$RC" -eq "$2" ]; then echo "ok   - $1"; else echo "FAIL - $1: rc=$RC, wanted $2: $OUT"; fail=1; fi; }
tree; want "identical files" 0
tree; echo '// edit' >> "$D/host/src/civil.rs"; want "edited host file" 1
tree; echo '// edit' >> "$D/cli/src/civil.rs"; want "edited cli file" 1
tree; rm "$D/cli/src/civil.rs"; want "missing cli file" 1
exit "$fail"
