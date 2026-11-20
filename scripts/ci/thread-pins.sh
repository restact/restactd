# Sourced by host-tests.sh and otel-tests.sh: the integration binaries pinned to a thread count.
# host-tests.sh runs them as cargo-nextest test groups and checks .config/nextest.toml against these arrays;
# otel-tests.sh still passes them to cargo test as --test-threads.
#   SERIAL (--test-threads=1)  each test spawns a real host and reads process-level stderr or
#                              re-execs the test binary; serial keeps the shared runner quiet.
#   FOUR   (--test-threads=4)  the ADR-0100 B.6 binaries; each test spawns its own host on an
#                              ephemeral port.
SERIAL=(adr0109_delegation_nosign adr0100_guestlog_accesslog adr0109_delegation_frames_worker adr0109_actor_native native_identity_real_accessors)
FOUR=(adr0100_b6_c7b_final_sites adr0100_b6_c7a_secrets_bootstrap adr0100_b6_sec_log_hygiene
      adr0100_b6_c1_registrations_events adr0100_b6_c2_store_pg adr0100_b6_c5_wasm_guest
      adr0100_b6_c6_lib_boot adr0100_b6_c34_mgmt_invoke_egress_llm adr0100_span_stderr_unchanged
      adr0100_telemetry_boot)
# FIXED_PORT (nextest group `fixed-port`, max 1): binaries whose tests bind fixed ports and used an in-process
# mutex; nextest runs each test in its own process, so the group keeps them apart. host-tests.sh only.
FIXED_PORT=(boot_refusals_568_555)
