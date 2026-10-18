#!/usr/bin/env bash
# The `otel` feature's tests (ADR-0100 C.7a), narrowed in restact#366: the lib and bin unit
# tests compiled with the feature, plus every integration binary that exists only under it
# (`#![cfg(feature = "otel")]` at file level) and adr0100_telemetry_boot, which gates part of
# itself. The default-feature integration binaries run once, in host-tests.
# Needs the JS runner built; umask 022 as in host-tests.sh.
set -euo pipefail
cd "$(dirname "$0")/../.."
umask 022
export RESTACT_REQUIRE_JS=1

tests=()
while IFS= read -r f; do tests+=(--test "$(basename "$f" .rs)"); done \
  < <(grep -l '^#!\[cfg(feature = "otel")\]' host/tests/*.rs | sort)
tests+=(--test adr0100_telemetry_boot)
[ "${#tests[@]}" -gt 4 ] || { echo "otel-tests: found no otel-gated test files" >&2; exit 2; }

exec cargo test -p restactd --features otel --no-fail-fast --lib --bins "${tests[@]}"
