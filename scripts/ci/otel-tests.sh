#!/usr/bin/env bash
# The `otel` job's test selection (restact#873): run only what `--features otel` adds or changes.
# Every other test is already run without the feature by host-tests.sh, and clippy --features otel
# --all-targets compiles every target under it, so a full `cargo test --features otel` re-ran ~2700
# tests for ~20 new ones. Uses grep, not rg: the CI runner image has no ripgrep.
#
#   lib tests   the set that exists with the feature and not without it, computed at run time from
#               two `--lib -- --list` runs (never a committed list, so it cannot go stale), plus the
#               `telemetry::` and `spans_tests::` modules whole (dual-build tests that behave
#               differently under the feature). An empty diff FAILS: the feature then gates no test,
#               or the listing broke.
#   integration every host/tests binary whose source mentions otel (case-insensitive: OTEL_* env
#               names count) and every adr0100_* binary by name, as scripts/ci/classify-jobs.sh
#               does; plus the binaries that use a helper module (a file in a dir with no main.rs,
#               e.g. support/ or common/) that mentions otel. A selected name that is not a cargo
#               test target FAILS. Binaries pinned in thread-pins.sh keep their thread count.
#
# Usage: otel-tests.sh [--list-integration]   (the flag prints the selected binaries, builds nothing)
# TESTS_DIR overrides host/tests (used by the self-test, scripts/ci/test-otel-tests.sh).
set -euo pipefail
cd "$(dirname "$0")/../.."
tests="${TESTS_DIR:-host/tests}"
# shellcheck source=scripts/ci/thread-pins.sh
. scripts/ci/thread-pins.sh

to_bin() { sed -E "s#^$tests/([^/]+)(\.rs|/.*)\$#\1#"; }
# A file in a dir under $tests that has no main.rs is a shared helper module, not a test binary.
is_helper() {
  local rel="${1#"$tests"/}" d
  case "$rel" in */*) d="${rel%%/*}"; [ ! -f "$tests/$d/main.rs" ] ;; *) return 1 ;; esac
}
# grep that fails only on an error (exit 2+), not on no match (exit 1).
g() { grep "$@" || [ $? -eq 1 ]; }

# Binary names (file stem or dir name) of the integration tests to run, one per line.
select_integration() {
  local f u m files users out=""
  [ -d "$tests" ] || { echo "otel-tests: $tests is not a directory" >&2; return 2; }  # BSD grep exits 1 for a missing dir
  files=$(g -rliI --include='*.rs' otel "$tests") || return 2
  while IFS= read -r f; do
    [ -n "$f" ] || continue
    if is_helper "$f"; then
      m="$(basename "$f" .rs)"
      # the top-level binaries that name the helper module
      users=$(g -rlwIF --include='*.rs' -e "$m" "$tests") || return 2
      while IFS= read -r u; do
        [ -n "$u" ] || continue
        is_helper "$u" || out+=$'\n'"$(printf '%s\n' "$u" | to_bin)"
      done <<< "$users"
    else
      out+=$'\n'"$(printf '%s\n' "$f" | to_bin)"
    fi
  done <<< "$files"
  for f in "$tests"/adr0100_*.rs "$tests"/adr0100_*/main.rs; do
    [ -e "$f" ] && out+=$'\n'"$(printf '%s\n' "$f" | to_bin)"
  done
  printf '%s\n' "$out" | sed '/^$/d' | sort -u
}

if [ "${1:-}" = --list-integration ]; then select_integration || exit 2; exit 0; fi

export RESTACT_REQUIRE_JS=1
bins=$(select_integration) || { echo "otel-tests: selecting the integration binaries failed" >&2; exit 2; }
[ -n "$bins" ] || { echo "otel-tests: no $tests file mentions otel; the selection is broken" >&2; exit 2; }
targets=$(cargo metadata --no-deps --format-version 1 | python3 -c '
import json, sys
for p in json.load(sys.stdin)["packages"]:
    if p["name"] == "restactd":
        for t in p["targets"]:
            if "test" in t["kind"]:
                print(t["name"])
')
rest=(); ser=(); four=()
for b in $bins; do
  case $'\n'"$targets"$'\n' in
    *$'\n'"$b"$'\n'*) ;;
    *) echo "otel-tests: $b is selected but is not a cargo test target" >&2; exit 2 ;;
  esac
  case " ${SERIAL[*]} " in *" $b "*) ser+=(--test "$b"); continue ;; esac
  case " ${FOUR[*]} " in *" $b "*) four+=(--test "$b"); continue ;; esac
  rest+=(--test "$b")
done

list() { cargo test -p restactd "$@" --lib -- --list | sed -n 's/: test$//p' | sort; }
off=$(list)
on=$(list --features otel)
only=$(comm -13 <(printf '%s\n' "$off") <(printf '%s\n' "$on"))
[ -n "$only" ] || { echo "otel-tests: no lib test is otel-only; the feature gates nothing or the listing broke" >&2; exit 2; }
echo "otel-only lib tests: $(echo "$only" | wc -l | tr -d ' ')"
echo "otel integration binaries: $(echo "$bins" | wc -l | tr -d ' ')"

rc=0
run() { echo "==> $*"; "$@" || rc=$?; }
# shellcheck disable=SC2086  # $only is one test path per line, none with spaces
run cargo test -p restactd --features otel --no-fail-fast --lib -- telemetry:: spans_tests:: $only
[ "${#rest[@]}" -eq 0 ] || run cargo test -p restactd --features otel --no-fail-fast "${rest[@]}"
[ "${#ser[@]}" -eq 0 ] || run cargo test -p restactd --features otel --no-fail-fast "${ser[@]}" -- --test-threads=1
[ "${#four[@]}" -eq 0 ] || run cargo test -p restactd --features otel --no-fail-fast "${four[@]}" -- --test-threads=4
exit "$rc"
