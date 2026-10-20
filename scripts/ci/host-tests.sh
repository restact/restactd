#!/usr/bin/env bash
# The whole restactd test suite, run ONCE with every artifact built (restact#366).
#
# Callers: CI's `host-tests` job and `make host-tests`. Build the artifacts first
# (`make build-runners build-examples`); this script then requires them, so a missing
# runner/example is a failure, never a skip.
#
#   * umask 022: the runner image's ambient umask is 002 and integration binaries build secrets dirs
#     with a bare tempdir() (0775), which secrets.rs refuses (restact#500).
#   * --no-fail-fast: every binary runs, so one red test does not hide the rest.
#   * Thread pins are preserved. A binary pinned below is excluded from the main run and
#     run once, in its own invocation, with its pin:
#       --test-threads=1  each test spawns a real host and reads process-level stderr or
#                         re-execs the test binary; serial keeps the shared runner quiet.
#       --test-threads=4  the ADR-0100 B.6 binaries; each test spawns its own host on an
#                         ephemeral port.
#     Cargo cannot exclude a test target, so the main run names every other target from `cargo metadata`.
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

# Every restactd integration-test target, from cargo itself (so tests/<dir>/main.rs counts).
all=$(cargo metadata --no-deps --format-version 1 | python3 -c '
import json, sys
for p in json.load(sys.stdin)["packages"]:
    if p["name"] == "restactd":
        for t in p["targets"]:
            if "test" in t["kind"]:
                print(t["name"])
')
[ -n "$all" ] || { echo "host-tests: cargo metadata found no restactd test targets" >&2; exit 2; }

pinned=" ${SERIAL[*]} ${FOUR[*]} "
main=()
while IFS= read -r n; do
  case "$pinned" in *" $n "*) ;; *) main+=("$n") ;; esac
done <<< "$all"
# A pinned name that no longer exists would silently drop a binary from the suite.
for n in "${SERIAL[@]}" "${FOUR[@]}"; do
  case $'\n'"$all"$'\n' in *$'\n'"$n"$'\n'*) ;; *) echo "host-tests: pinned test target $n is gone; update scripts/ci/host-tests.sh" >&2; exit 2 ;; esac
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
