#!/usr/bin/env bash
# Functional (black-box) line coverage — the SEPARATE companion to `make coverage` (unit).
#
# Why a second number: the PostgreSQL backend (`host/src/pg/*.rs`, ADR-0050) and the
# cross-node wiring in `main.rs` (open_backends / readyz / the LISTEN-loop spawners /
# build_worker_executor) are NOT unit-testable in-process — they need a real database or a
# separate worker process. They are therefore absent from the unit number (`make coverage`
# runs default-features, so `pg/*.rs` isn't even compiled). This harness instruments the
# host binary and drives it through the black-box suites, so that code earns its confidence
# as a FUNCTIONAL coverage percentage instead. Policy: a module with thin unit coverage is
# expected to carry a correspondingly HIGHER functional number here.
#
# Suites run (the set chosen for signal-vs-runtime):
#   - postgres-test.sh : two nodes + a worker subprocess over real Postgres → covers pg/*.rs
#                        and the cross-node/worker paths.
#   - spike-smoke.sh   : the in-memory functional surface (discovery/upload/invoke/data
#                        plane/composition/events/JS+Python tiers).
#
# Needs: cargo-llvm-cov (+ llvm-tools), and — unless RESTACT_DATABASE_URL is set —
# docker (postgres-test.sh starts a throwaway postgres:16). Mirrors that script's deps.
set -u
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT" || exit 1
export RESTACT_DOCS_DIR="${RESTACT_DOCS_DIR:-$ROOT/scripts/fixtures/docs}"   # fixture docs, never live docs/ (restact#372)

command -v cargo-llvm-cov >/dev/null 2>&1 || {
  echo "cargo-llvm-cov not installed; run: cargo install cargo-llvm-cov" >&2
  exit 2
}

# Continuous-mode coverage (the documented cargo-llvm-cov pattern for binaries run OUTSIDE
# `cargo test`): show-env exports the instrumentation RUSTFLAGS + LLVM_PROFILE_FILE in the
# normal target dir, so a plain `cargo build` produces an instrumented target/debug binary
# and any process it spawns (the isolation worker) emits its own profraw too. Capture
# show-env to a FILE and source that — `source <(...)` raced a broken pipe and only
# partially applied the env, leaving the build un-instrumented.
ENVFILE="$(mktemp "${TMPDIR:-/tmp}/coverage-functional.XXXXXX")"
cargo llvm-cov show-env --export-prefix > "$ENVFILE" || { echo "cargo llvm-cov show-env failed" >&2; exit 2; }
# shellcheck source=/dev/null
source "$ENVFILE"
rm -f "$ENVFILE"
cargo llvm-cov clean --workspace

# Build ONE instrumented host with the postgres feature so pg/*.rs is compiled + measurable;
# the suites reuse it (RESTACT_SKIP_BUILD) so a no-feature rebuild can't drop pg/ from the
# coverage map.
echo "==> building instrumented host (--features postgres)"
cargo build -p restactd --features postgres || { echo "instrumented build failed" >&2; exit 2; }
# Fail loudly if instrumentation didn't take (e.g. stale up-to-date artifacts not cleaned),
# rather than silently reporting a 0% functional number.
if ! nm target/debug/restactd 2>/dev/null | grep -q "__llvm_prof\|__profc"; then
  echo "ERROR: target/debug/restactd is not instrumented (no coverage would be captured)." >&2
  echo "       Try: cargo clean -p restactd, then re-run." >&2
  exit 2
fi
export RESTACT_SKIP_BUILD=1
# Tear hosts down GRACEFULLY (SIGTERM + wait) so the instrumented binary flushes its
# coverage counters — a SIGKILL'd host writes a 0-byte profraw, which would make the
# long-lived parent's code (pg/shared.rs, pg/events.rs, the schedule/subscription loops)
# read 0% even though the suites exercise it.
export RESTACT_TEST_GRACEFUL=1

# Run the suites. A suite reporting test FAILURES must not abort the coverage report (the
# profraw is already written); surface it as a warning and continue.
echo "==> functional suite: postgres-test.sh"
./scripts/postgres-test.sh || echo "WARN: postgres-test.sh reported failures (coverage still captured)" >&2
echo "==> functional suite: spike-smoke.sh"
./scripts/spike-smoke.sh   || echo "WARN: spike-smoke.sh reported failures (coverage still captured)" >&2

echo
echo "==> FUNCTIONAL coverage (black-box; separate from \`make coverage\` = unit)"
cargo llvm-cov report --summary-only
echo
echo "NOTE: this is the FUNCTIONAL number. pg/*.rs + the main.rs cross-node wiring earn"
echo "      their coverage HERE; the unit number (\`make coverage\`) excludes them by"
echo "      building default-features (the postgres backend is not compiled)."
