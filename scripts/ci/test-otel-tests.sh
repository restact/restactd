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
mkdir -p "$T/support" "$T/common" "$T/dirbin"
echo 'fn a() { let _ = "feature = \"otel\""; }' > "$T/direct.rs"
echo 'fn b() {}' > "$T/plain.rs"
echo 'fn u() { let _ = "OTEL_EXPORTER_OTLP_ENDPOINT"; }' > "$T/upper.rs"
echo 'fn c() { otel(); }' > "$T/support/helper.rs"
echo 'mod helper; fn d() {}' > "$T/viahelper.rs"
echo 'fn x() { otel(); }' > "$T/common/shared.rs"
echo 'mod shared; fn y() {}' > "$T/viashared.rs"
echo 'fn e() { OtelThing; }' > "$T/dirbin/main.rs"
echo 'fn f() { otel(); }' > "$T/dirbin/extra.rs"
echo 'fn g() {}' > "$T/adr0100_named.rs"
echo 'fn h() { otel(); }' > "$T/support/orphan.rs"
mkdir -p "$T/adr0100_dir" "$T/multi"
echo 'fn i() {}' > "$T/adr0100_dir/main.rs"
echo 'mod sub; fn j() {}' > "$T/multi.rs"
echo 'fn k() { otel(); }' > "$T/multi/sub.rs"

got="$(TESTS_DIR="$T" scripts/ci/otel-tests.sh --list-integration | tr '\n' ' ')"
want="adr0100_dir adr0100_named dirbin direct multi upper viahelper viashared "
[ "$got" = "$want" ] && ok "selects direct, OTEL-only, adr0100_*, dir-module and helper users; not plain or an unused helper" || bad "synthetic tree selected '$got', want '$want'"

# a grep error must fail the selection, not drop files silently
TESTS_DIR=/nonexistent scripts/ci/otel-tests.sh --list-integration >/dev/null 2>&1 && bad "a missing tests dir exited 0" || ok "a missing tests dir fails"
if [ "$(id -u)" -ne 0 ]; then
  chmod 000 "$T/direct.rs"
  TESTS_DIR="$T" scripts/ci/otel-tests.sh --list-integration >/dev/null 2>&1 && bad "an unreadable file exited 0" || ok "an unreadable file fails"
  chmod 644 "$T/direct.rs"
fi

# the real tree: every adr0100_* binary is selected (their stderr pins must run under the feature)
real="$(scripts/ci/otel-tests.sh --list-integration)"
[ -n "$real" ] && ok "real tree selects binaries" || bad "real tree selected nothing"
for f in host/tests/adr0100_*.rs host/tests/adr0100_*/main.rs; do
  [ -e "$f" ] || continue
  n="$(basename "$f" .rs)"; [ "$n" = main ] && n="$(basename "$(dirname "$f")")"
  case $'\n'"$real"$'\n' in *$'\n'"$n"$'\n'*) ;; *) bad "$n is not selected" ;; esac
done

if [ "$fail" -eq 0 ]; then echo "test-otel-tests: all ok"; else echo "test-otel-tests: FAILED"; fi
exit "$fail"
