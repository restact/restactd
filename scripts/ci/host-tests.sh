#!/usr/bin/env bash
# The whole restactd test suite, run ONCE with every artifact built (restact#366).
#
# Callers: CI's `host-tests` job and `make host-tests`. Build the artifacts first
# (`make build-runners build-examples`); this script then requires them, so a missing
# runner/example is a failure, never a skip.
#
#   * umask 022: the runner image's ambient umask is 002 and secrets.rs refuses a 0775 tempdir.
#   * --no-fail-fast: every binary runs, so one red test does not hide the rest.
#   * Thread pins are preserved. A binary pinned below is excluded from the main run and
#     run once, in its own invocation, with its pin:
#       --test-threads=1  each test spawns a real host and reads process-level stderr or
#                         re-execs the test binary; serial keeps the shared runner quiet.
#       --test-threads=4  the ADR-0100 B.6 binaries; each test spawns its own host on an
#                         ephemeral port.
#     Cargo cannot exclude a test target, so the main run names every other host/tests/*.rs.
set -euo pipefail
cd "$(dirname "$0")/../.."

umask 022
export RESTACT_REQUIRE_JS=1 RESTACT_REQUIRE_PY=1 RESTACT_REQUIRE_DEMO=1 RESTACT_REQUIRE_SDK=1

SERIAL=(adr0109_delegation_nosign adr0100_guestlog_accesslog adr0109_delegation_frames_worker adr0109_actor_native)
FOUR=(adr0100_b6_c7b_final_sites adr0100_b6_c7a_secrets_bootstrap adr0100_b6_sec_log_hygiene
      adr0100_b6_c1_registrations_events adr0100_b6_c2_store_pg adr0100_b6_c5_wasm_guest
      adr0100_b6_c6_lib_boot adr0100_b6_c34_mgmt_invoke_egress_llm adr0100_span_stderr_unchanged
      adr0100_telemetry_boot)

flags() { local t; for t in "$@"; do printf -- '--test\n%s\n' "$t"; done; }

pinned=" ${SERIAL[*]} ${FOUR[*]} "
main=()
for f in host/tests/*.rs; do
  n=$(basename "$f" .rs)
  case "$pinned" in *" $n "*) ;; *) main+=("$n") ;; esac
done
# A pinned name that no longer exists would silently drop a binary from the suite.
for n in "${SERIAL[@]}" "${FOUR[@]}"; do
  [ -f "host/tests/$n.rs" ] || { echo "host-tests: pinned binary host/tests/$n.rs is gone; update scripts/ci/host-tests.sh" >&2; exit 2; }
done

rc=0
run() { echo "==> $*"; "$@" || rc=$?; }
mapfile -t main_flags < <(flags "${main[@]}")
mapfile -t serial_flags < <(flags "${SERIAL[@]}")
mapfile -t four_flags < <(flags "${FOUR[@]}")

run cargo test -p restactd --no-fail-fast --lib --bins "${main_flags[@]}"
run cargo test -p restactd --no-fail-fast --doc
run cargo test -p restactd --no-fail-fast "${serial_flags[@]}" -- --test-threads=1
run cargo test -p restactd --no-fail-fast "${four_flags[@]}" -- --test-threads=4
exit "$rc"
