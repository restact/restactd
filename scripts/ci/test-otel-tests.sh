#!/usr/bin/env bash
# Self-test for scripts/ci/otel-tests.sh's integration-binary selection (restact#873). Run by
# `make otel-tests-test` and CI's `static` job. Builds nothing: the lib-test diff needs a compile and
# is guarded at run time (an empty diff fails the otel job).
set -u
cd "$(dirname "$0")/../.." || exit 2
fail=0
ok() { echo "  ok: $1"; }
bad() { echo "  FAIL: $1"; fail=1; }

T="$(mktemp -d "${TMPDIR:-/tmp}/test-otel-tests.XXXXXX")" || exit 2
trap 'rm -rf "$T"' EXIT
mkdir -p "$T/support" "$T/dirbin"
echo 'fn a() { let _ = "feature = \"otel\""; }' > "$T/direct.rs"
echo 'fn b() {}' > "$T/plain.rs"
echo 'fn c() { otel(); }' > "$T/support/helper.rs"
echo 'mod helper; fn d() {}' > "$T/viahelper.rs"
echo 'fn e() { OtelThing; otel_x(); }' > "$T/dirbin/main.rs"

got="$(TESTS_DIR="$T" scripts/ci/otel-tests.sh --list-integration | tr '\n' ' ')"
[ "$got" = "dirbin direct viahelper " ] && ok "selects direct, dir-module and support-helper users, not plain" || bad "synthetic tree selected '$got'"

# the real tree: non-empty, and every file that mentions otel is covered by a selected binary
real="$(scripts/ci/otel-tests.sh --list-integration)"
[ -n "$real" ] && ok "real tree selects binaries" || bad "real tree selected nothing"
for f in $(rg -l otel host/tests | rg -v '/support/'); do
  n="$(basename "$f" .rs)"; [ "$n" = main ] && n="$(basename "$(dirname "$f")")"
  case $'\n'"$real"$'\n' in *$'\n'"$n"$'\n'*) ;; *) bad "$f mentions otel but $n is not selected" ;; esac
done

if [ "$fail" -eq 0 ]; then echo "test-otel-tests: all ok"; else echo "test-otel-tests: FAILED"; fi
exit "$fail"
