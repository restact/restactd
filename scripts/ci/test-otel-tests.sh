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
# a module that mentions otel and is not in the table fails: base's text search would have run it
echo '#![cfg(feature = "otel")]' > "$T/protocol_misc/planted.rs"
TESTS_DIR="$T" scripts/ci/otel-tests.sh --list-integration >/dev/null 2>&1 && bad "an otel-gated module outside the table passed" || ok "an otel-gated module outside the table fails"
rm "$T/protocol_misc/planted.rs"
# and one gated on openbao, which only this job runs
echo '#[cfg(feature = "openbao")]' > "$T/protocol_misc/planted.rs"
TESTS_DIR="$T" scripts/ci/otel-tests.sh --list-integration >/dev/null 2>&1 && bad "an openbao-gated module outside the table passed" || ok "an openbao-gated module outside the table fails"
rm "$T/protocol_misc/planted.rs"
# so does a module that names a helper module (a dir with no main.rs) that mentions otel
mkdir "$T/support"; echo 'fn boot() { let _ = "OTEL_EXPORTER_OTLP_ENDPOINT"; }' > "$T/support/planted_host.rs"
echo 'mod planted_host;' > "$T/protocol_misc/planted_user.rs"
TESTS_DIR="$T" scripts/ci/otel-tests.sh --list-integration >/dev/null 2>&1 && bad "a user of an otel helper outside the table passed" || ok "a user of an otel helper outside the table fails"
rm "$T/protocol_misc/planted_user.rs"
# the binary's main.rs only declares the helper, so that alone is not a user
echo 'mod planted_host;' > "$T/protocol_misc/main.rs"
TESTS_DIR="$T" scripts/ci/otel-tests.sh --list-integration >/dev/null 2>&1 && ok "a main.rs that only declares an otel helper passes" || bad "a main.rs that only declares an otel helper failed"
: > "$T/protocol_misc/main.rs"
# an item main.rs defines over an otel helper is one itself: a module naming it is a user, though it never says otel
echo 'fn boot() { let _ = "OTEL_EXPORTER_OTLP_ENDPOINT"; }' > "$T/support/planted_host.rs"
printf 'mod planted_host;\nfn boot_wrapper() { planted_host::boot() }\n' > "$T/protocol_misc/main.rs"
echo 'fn t() { crate::boot_wrapper(); }' > "$T/protocol_misc/planted_wrapper_user.rs"
TESTS_DIR="$T" scripts/ci/otel-tests.sh --list-integration >/dev/null 2>&1 && bad "a module using a main.rs wrapper over an otel helper passed" || ok "a module using a main.rs wrapper over an otel helper fails"
# the wrapper is found through another wrapper too
printf 'mod planted_host;\nfn boot_wrapper() { planted_host::boot() }\nfn outer() { boot_wrapper() }\n' > "$T/protocol_misc/main.rs"
echo 'fn t() { crate::outer(); }' > "$T/protocol_misc/planted_wrapper_user.rs"
TESTS_DIR="$T" scripts/ci/otel-tests.sh --list-integration >/dev/null 2>&1 && bad "a module using a wrapper of a wrapper passed" || ok "a module using a wrapper of a wrapper fails"
# an unrelated main.rs item is not a helper
printf 'mod planted_host;\nfn boot_wrapper() { planted_host::boot() }\nfn plain() {}\n' > "$T/protocol_misc/main.rs"
echo 'fn t() { crate::plain(); }' > "$T/protocol_misc/planted_wrapper_user.rs"
TESTS_DIR="$T" scripts/ci/otel-tests.sh --list-integration >/dev/null 2>&1 && ok "a module using an unrelated main.rs item passes" || bad "a module using an unrelated main.rs item failed"
rm "$T/protocol_misc/planted_wrapper_user.rs" "$T/support/planted_host.rs"
: > "$T/protocol_misc/main.rs"
# a module that uses a tabled module of its binary reads what that module reads
echo 'use super::adr0111_reown_log_lines::boot;' > "$T/protocol_misc/planted_peer.rs"
TESTS_DIR="$T" scripts/ci/otel-tests.sh --list-integration >/dev/null 2>&1 && bad "a module using a tabled module passed" || ok "a module using a tabled module fails"
rm "$T/protocol_misc/planted_peer.rs"
# a table module may mention otel, and a whole binary's modules always do
echo 'otel' > "$(find "$T/boot_config" -name '*.rs' ! -name main.rs | head -1)"
echo 'otel' > "$T/adr0100_otel/new_module.rs"
TESTS_DIR="$T" scripts/ci/otel-tests.sh --list-integration >/dev/null 2>&1 && ok "otel in table modules and whole binaries passes" || bad "otel in table modules and whole binaries failed"
rm -r "$T/support" "$T/adr0100_otel/new_module.rs"
mod="$(find "$T" -name '*.rs' ! -name main.rs | head -1)"
rm "$mod"
TESTS_DIR="$T" scripts/ci/otel-tests.sh --list-integration >/dev/null 2>&1 && bad "a table module with no file passed" || ok "a table module with no file fails"
: > "$mod"
rm "$T/adr0100_otel/main.rs"
TESTS_DIR="$T" scripts/ci/otel-tests.sh --list-integration >/dev/null 2>&1 && bad "a whole binary with no main.rs passed" || ok "a whole binary with no main.rs fails"
TESTS_DIR=/nonexistent scripts/ci/otel-tests.sh --list-integration >/dev/null 2>&1 && bad "a missing tests dir exited 0" || ok "a missing tests dir fails"

if [ "$fail" -eq 0 ]; then echo "test-otel-tests: all ok"; else echo "test-otel-tests: FAILED"; fi
exit "$fail"
