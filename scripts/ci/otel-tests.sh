#!/usr/bin/env bash
# The `otel` job's test selection (restact#873): run only what `--features otel` adds or changes.
# Every other test is already run without the feature by host-tests.sh, and clippy --features otel
# --all-targets compiles every target under it, so a full `cargo test --features otel` re-ran ~2700
# tests for ~20 new ones.
#
#   lib tests   the set that exists with the feature and not without it, computed at run time from
#               two `--lib -- --list` runs (never a committed list, so it cannot go stale: a new
#               otel-only test is picked up by construction). An empty diff FAILS, since that means
#               the feature no longer gates any test (or the listing broke).
#   integration every host/tests binary whose source mentions `otel` (the same signal the CI path
#               gate uses), or that pulls in a tests/support/<mod>.rs helper which does.
#               A selected name that is not a cargo test target FAILS.
#
# Usage: otel-tests.sh [--list-integration]   (the flag prints the selected binaries, builds nothing)
# TESTS_DIR overrides host/tests (used by the self-test, scripts/ci/test-otel-tests.sh).
set -euo pipefail
cd "$(dirname "$0")/../.."
tests="${TESTS_DIR:-host/tests}"

# Binary names (file stem or dir name) of the integration tests that mention otel, one per line.
select_integration() {
  local f m out=""
  while IFS= read -r f; do
    case "$f" in
      "$tests"/support/*)
        m="$(basename "$f" .rs)"
        out+=$'\n'"$(rg -l -w -e "$m" "$tests" | sed -E "s#^$tests/([^/]+)(\.rs|/.*)\$#\1#" | { rg -v '^support$' || true; })" ;;
      *) out+=$'\n'"$(printf '%s\n' "$f" | sed -E "s#^$tests/([^/]+)(\.rs|/.*)\$#\1#")" ;;
    esac
  done < <(rg -l otel "$tests" || true)
  printf '%s\n' "$out" | sed '/^$/d' | sort -u
}

if [ "${1:-}" = --list-integration ]; then select_integration; exit 0; fi

export RESTACT_REQUIRE_JS=1
bins=$(select_integration)
[ -n "$bins" ] || { echo "otel-tests: no $tests file mentions otel; the selection is broken" >&2; exit 2; }
targets=$(cargo metadata --no-deps --format-version 1 | python3 -c '
import json, sys
for p in json.load(sys.stdin)["packages"]:
    if p["name"] == "restactd":
        for t in p["targets"]:
            if "test" in t["kind"]:
                print(t["name"])
')
flags=()
for b in $bins; do
  case $'\n'"$targets"$'\n' in
    *$'\n'"$b"$'\n'*) flags+=(--test "$b") ;;
    *) echo "otel-tests: $b mentions otel but is not a cargo test target" >&2; exit 2 ;;
  esac
done

list() { cargo test -p restactd "$@" --lib -- --list 2>/dev/null | sed -n 's/: test$//p' | sort; }
off=$(list)
on=$(list --features otel)
only=$(comm -13 <(printf '%s\n' "$off") <(printf '%s\n' "$on"))
[ -n "$only" ] || { echo "otel-tests: no lib test is otel-only; the feature gates nothing or the listing broke" >&2; exit 2; }
echo "otel-only lib tests: $(echo "$only" | wc -l | tr -d ' ')"
echo "otel integration binaries: $(echo "$bins" | wc -l | tr -d ' ')"

rc=0
run() { echo "==> $*"; "$@" || rc=$?; }
# shellcheck disable=SC2086  # $only is one test path per line, none with spaces
run cargo test -p restactd --features otel --no-fail-fast --lib -- --exact $only
run cargo test -p restactd --features otel --no-fail-fast "${flags[@]}"
exit "$rc"
