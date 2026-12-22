# Sourced by host-tests.sh and otel-tests.sh: the integration binaries pinned to a thread count.
# host-tests.sh runs them as cargo-nextest test groups and checks .config/nextest.toml against these arrays;
# otel-tests.sh still passes them to cargo test as --test-threads.
#   SERIAL (--test-threads=1)  each test spawns a real host and reads process-level stderr or
#                              re-execs the test binary; serial keeps the shared runner quiet.
#   FOUR   (--test-threads=4)  the ADR-0100 B.6 binaries; each test spawns its own host on an
#                              ephemeral port.
SERIAL=(adr0100_serial serial_delegation_native)
FOUR=(adr0100_b6)
