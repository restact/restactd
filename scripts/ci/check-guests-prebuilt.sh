#!/usr/bin/env bash
# Fails when a suite run by scripts/ci/lanes.txt builds a guest outside the RESTACT_GUESTS_PREBUILT
# guard (restact#1234): a lane's rebuild exposes a core module to a lane reading the same .wasm.
# A build line is allowed only if it, or the line before it, names guests_prebuilt; scripts/lib/test-host.sh
# (the build_guest helper itself) is exempt. Usage: check-guests-prebuilt.sh [REPO_ROOT] (default: this repo).
ROOT="${1:-$(cd "$(dirname "$0")/../.." && pwd)}"
cd "$ROOT" || exit 2
files="$(
  { sed -nE 's/^[^#|]*\|[^|]*\|//p' scripts/ci/lanes.txt | grep -oE '(\./)?scripts/[A-Za-z0-9_./-]+\.sh'
    ls cli/scripts/mcp/*.sh 2>/dev/null; } | sed 's|^\./||' | sort -u
)"
pat='cargo component build|cargo build[^#]*--target wasm32|(\./|bash )scripts/build-(examples|js-runner|py-runner)\.sh'
bad=0
for f in $files; do
  [ -f "$f" ] || continue
  [ "$f" = scripts/lib/test-host.sh ] && continue
  hits="$(PAT="$pat" awk '
    BEGIN { pat=ENVIRON["PAT"] }
    /^[[:space:]]*#/ { prev=$0; next }
    /^[[:space:]]*(echo|say) / { prev=$0; next }
    $0 ~ pat && $0 !~ /guests_prebuilt/ && prev !~ /guests_prebuilt/ { printf "%s:%d: %s\n", FILENAME, FNR, $0 }
    { prev=$0 }' "$f")"
  if [ -n "$hits" ]; then printf '%s\n' "$hits"; bad=1; fi
done
[ "$bad" = 0 ] || { echo "FAIL: a lane suite builds a guest outside build_guest/guests_prebuilt (restact#1234)" >&2; exit 1; }
echo "ok   no lane suite builds a guest outside the guests_prebuilt guard"
