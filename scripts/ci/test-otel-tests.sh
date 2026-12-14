#!/usr/bin/env bash
# Self-test for scripts/ci/otel-tests.sh's integration selection (restact#873). Run by
# `make otel-tests-test` and CI's `static` job. Builds nothing: the lib-test diff needs a compile and
# is guarded at run time (an empty diff fails the otel job).
set -u
cd "$(dirname "$0")/../.." || exit 2
fail=0
ok() { echo "  ok: $1"; }
bad() { echo "  FAIL: $1"; fail=1; }

# the real tree: every adr0100_* binary is selected whole (their stderr pins must run under the feature)
real="$(scripts/ci/otel-tests.sh --list-integration)"
[ -n "$real" ] && ok "the real tree selects binaries" || bad "the real tree selected nothing"
for f in host/tests/adr0100_*.rs host/tests/adr0100_*/main.rs; do
  [ -e "$f" ] || continue
  n="$(basename "$f" .rs)"; [ "$n" = main ] && n="$(basename "$(dirname "$f")")"
  case $'\n'"$real"$'\n' in *$'\n'"$n"$'\n'*) ;; *) bad "$n is not selected whole" ;; esac
done
# nothing outside the table is selected: every line names a binary directory and, when filtered, its module files
while IFS= read -r line; do
  read -r -a w <<< "$line"
  [ -f "host/tests/${w[0]}/main.rs" ] || bad "${w[0]} is selected but is not a dir-module test binary"
  for m in "${w[@]:1}"; do [ -f "host/tests/${w[0]}/$m.rs" ] || bad "${w[0]}::$m is selected but its file is gone"; done
done <<< "$real"

# a synthetic tree built from the real selection passes; each kind of staleness then fails it
T="$(mktemp -d "${TMPDIR:-/tmp}/test-otel-tests.XXXXXX")" || exit 2
trap 'rm -rf "$T"' EXIT
while IFS= read -r line; do
  read -r -a w <<< "$line"
  mkdir -p "$T/${w[0]}"; : > "$T/${w[0]}/main.rs"
  for m in "${w[@]:1}"; do : > "$T/${w[0]}/$m.rs"; done
done <<< "$real"
TESTS_DIR="$T" scripts/ci/otel-tests.sh --list-integration >/dev/null 2>&1 && ok "a tree holding exactly the selection passes" || bad "a tree holding exactly the selection failed"
mkdir "$T/adr0100_new"; : > "$T/adr0100_new/main.rs"
TESTS_DIR="$T" scripts/ci/otel-tests.sh --list-integration >/dev/null 2>&1 && bad "an adr0100_* binary missing from the table passed" || ok "an adr0100_* binary missing from the table fails"
rm -r "$T/adr0100_new"
: > "$T/adr0100_stray.rs"
TESTS_DIR="$T" scripts/ci/otel-tests.sh --list-integration >/dev/null 2>&1 && bad "a single-file adr0100_* binary missing from the table passed" || ok "a single-file adr0100_* binary missing from the table fails"
rm "$T/adr0100_stray.rs"
mod="$(find "$T" -name '*.rs' ! -name main.rs | head -1)"
rm "$mod"
TESTS_DIR="$T" scripts/ci/otel-tests.sh --list-integration >/dev/null 2>&1 && bad "a table module with no file passed" || ok "a table module with no file fails"
: > "$mod"
rm "$T/adr0100_otel/main.rs"
TESTS_DIR="$T" scripts/ci/otel-tests.sh --list-integration >/dev/null 2>&1 && bad "a whole binary with no main.rs passed" || ok "a whole binary with no main.rs fails"
TESTS_DIR=/nonexistent scripts/ci/otel-tests.sh --list-integration >/dev/null 2>&1 && bad "a missing tests dir exited 0" || ok "a missing tests dir fails"

if [ "$fail" -eq 0 ]; then echo "test-otel-tests: all ok"; else echo "test-otel-tests: FAILED"; fi
exit "$fail"
