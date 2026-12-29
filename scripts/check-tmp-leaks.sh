#!/usr/bin/env bash
# Leak test for the tests that make temp dirs (restact#946): each runs with a fresh, empty TMPDIR of
# its own, and anything it leaves there fails. A test that leaks fills a contributor's /tmp a few
# entries per run, until the per-user quota stops every gate (EDQUOT).
# Usage: scripts/check-tmp-leaks.sh [NAME...]   (default: every case below)
set -u
cd "$(dirname "$0")/.." || exit 2
root="$(mktemp -d "${TMPDIR:-/tmp}/check-tmp-leaks.XXXXXX")" || exit 2
trap 'rm -rf "$root"' EXIT
fail=0
case_cmd() {
  case "$1" in
    sync-content) echo 'node --test docs-site/scripts/sync-content.test.mjs' ;;
    gen-c4) echo 'node --test docs-site/scripts/gen-c4.test.mjs' ;;
    check-site-build) echo 'node --test docs-site/scripts/check-site-build.test.mjs' ;;
    workflow-structure) echo 'python3 -I scripts/release/workflow-structure-test.py' ;;
    *) return 1 ;;
  esac
}
names=("$@")
# workflow-structure checks its own TMPDIR inside release-static, so default omits it to avoid running twice.
[ ${#names[@]} -gt 0 ] || names=(sync-content gen-c4 check-site-build)
for n in "${names[@]}"; do
  cmd="$(case_cmd "$n")" || { echo "FAIL unknown case $n"; fail=1; continue; }
  d="$root/$n"; mkdir "$d"
  if ! TMPDIR="$d" bash -c "$cmd" >"$root/$n.log" 2>&1; then
    echo "FAIL $n: the test itself failed"; sed 's/^/     /' "$root/$n.log" | tail -20; fail=1; continue
  fi
  left="$(find "$d" -mindepth 1 -maxdepth 1 -printf '%f\n' | sort | head -5)"
  if [ -n "$left" ]; then
    echo "FAIL $n leaves $(find "$d" -mindepth 1 -maxdepth 1 | wc -l) entries in TMPDIR, e.g.:"; printf '     %s\n' $left; fail=1
  else
    echo "ok   $n leaves TMPDIR empty"
  fi
done
exit $fail
