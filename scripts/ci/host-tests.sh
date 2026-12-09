#!/usr/bin/env bash
# The whole restactd test suite, run ONCE with every artifact built (restact#366).
#
# Callers: CI's `suites-host` job and `make host-tests`. Build the artifacts first
# (`make build-runners build-examples`); this script then requires them, so a missing
# runner/example is a failure, never a skip.
#
#   * --no-fail-fast: every part runs, so one red test does not hide the rest; the exit code is the last failing part's.
#   * lib + bins + doctests stay on `cargo test` (nextest cannot run doctests; the lib is one binary).
#   * Every integration binary runs in ONE `cargo nextest run --profile ci` (#874): one process per test and
#     the binaries overlapping, instead of ~100 binaries one after another. .config/nextest.toml carries the
#     thread pins from scripts/ci/thread-pins.sh as test groups (serial = --test-threads=1, four = 4,
#     fixed-port = tests that bind fixed ports). This script fails (exit 2) when that file's group filters
#     differ from the arrays in thread-pins.sh, so the two cannot drift, or when a pinned binary is gone.
#     JUnit lands in target/nextest/ci/junit.xml.
set -euo pipefail
cd "$(dirname "$0")/../.."

export RESTACT_REQUIRE_JS=1 RESTACT_REQUIRE_PY=1 RESTACT_REQUIRE_DEMO=1 RESTACT_REQUIRE_SDK=1
# The test hosts are debug builds, whose unoptimized compile child can take more than the default 30 CPU-seconds
# to compile the Python runner on a loaded node, which turns the tier off (#1461). Tests that need a limit set their own.
export RESTACT_COMPILE_CPU_SECONDS=300

# shellcheck source=scripts/ci/thread-pins.sh
. scripts/ci/thread-pins.sh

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

# A pinned name that no longer exists would silently drop its pin.
for n in "${SERIAL[@]}" "${FOUR[@]}" "${FIXED_PORT[@]}"; do
  case $'\n'"$all"$'\n' in *$'\n'"$n"$'\n'*) ;; *) echo "host-tests: pinned test target $n is gone; update scripts/ci/thread-pins.sh and .config/nextest.toml" >&2; exit 2 ;; esac
done

# nextest's group filters (.config/nextest.toml) must name exactly the thread-pins.sh binaries.
python3 - "${SERIAL[*]}" "${FOUR[*]}" "${FIXED_PORT[*]}" <<'PY' || exit 2
import re, sys
try:
    import tomllib
except ImportError:
    print("host-tests: python3 tomllib (3.11+) is required", file=sys.stderr); sys.exit(2)
want = {"serial": sys.argv[1].split(), "four": sys.argv[2].split(), "fixed-port": sys.argv[3].split()}
got = {g: [] for g in want}
one = r"binary\(=[^)]+\)"
overrides = [o for prof in tomllib.load(open(".config/nextest.toml", "rb"))["profile"].values() for o in prof.get("overrides", [])]
for o in overrides:
    if "test-group" not in o:
        continue  # e.g. a slow-timeout override: not a group
    if not re.fullmatch(one + r"( \| " + one + ")*", o["filter"]):
        print(f"host-tests: .config/nextest.toml filter {o['filter']!r} must be only binary(=name) joined by ' | '", file=sys.stderr); sys.exit(1)
    got.setdefault(o["test-group"], []).extend(re.findall(r"binary\(=([^)]+)\)", o["filter"]))
bad = [g for g in got if sorted(got[g]) != sorted(want.get(g, []))]
for g in bad:
    print(f"host-tests: .config/nextest.toml group {g} is {sorted(got[g])}, scripts/ci/thread-pins.sh says {sorted(want.get(g, []))}; update both", file=sys.stderr)
sys.exit(1 if bad else 0)
PY

nx_ver=$(sed -n 's/^"aqua:nextest-rs\/nextest\/cargo-nextest" = "\([0-9.]*\)".*/\1/p' mise.toml)
cargo nextest --version >/dev/null 2>&1 || {
  echo "host-tests: cargo-nextest is missing; install the pinned $nx_ver: mise install aqua:nextest-rs/nextest/cargo-nextest (or cargo install cargo-nextest --locked --version $nx_ver)" >&2
  exit 2
}

flags=()
for n in $all; do flags+=(--test "$n"); done

rc=0
run() { echo "==> $*"; "$@" || rc=$?; }
run cargo test -p restactd --no-fail-fast --lib --bins
run cargo test -p restactd --no-fail-fast --doc
run cargo nextest run -p restactd --no-fail-fast --profile ci "${flags[@]}"
exit "$rc"
