#!/usr/bin/env bash
# Opt-in (not in `make ci`): runs quickjs-ng's own test suite on upstream's commit plus our patch series, under
# AddressSanitizer (and UBSan when it builds), the evidence ADR-0182 asks for before a patch is accepted.
#
#   scripts/quickjs-upstream-test.sh
#
# Env: UPDATE_TEST262=1   also run test262 (fetches the submodule; network, slow)
#      QUICKJS_UPSTREAM_REPO   where to clone quickjs-ng from (default GitHub; a local path works offline)
#      KEEP=1             keep the work directory
set -eu
cd "$(dirname "$0")/.."
SRC=examples/js-runner/quickjs
commit="$(sed -n 's/^QUICKJS_NG_COMMIT=//p' "$SRC/SOURCE" | head -n1)"
[ -n "$commit" ] || { echo "quickjs-upstream-test: no QUICKJS_NG_COMMIT in $SRC/SOURCE" >&2; exit 2; }
repo="${QUICKJS_UPSTREAM_REPO:-https://github.com/quickjs-ng/quickjs.git}"
patches="$(pwd)/$SRC/patches"

W="$(mktemp -d "${TMPDIR:-/tmp}/quickjs-upstream.XXXXXX")"
[ "${KEEP:-0}" = 1 ] && echo "work dir kept: $W" || trap 'rm -rf "$W"' EXIT
u="$W/quickjs"
git init -q "$u"
git -C "$u" fetch -q --depth 1 "$repo" "$commit"
git -C "$u" checkout -q FETCH_HEAD
echo "== quickjs-ng at $commit"

# The patches are made at upstream's root, so they apply verbatim here (the crate applies them under quickjs/).
n=0
for p in "$patches"/*.patch; do
  [ -f "$p" ] || continue
  git -C "$u" apply "$p" || { echo "quickjs-upstream-test: $(basename "$p") does not apply to upstream at $commit" >&2; exit 1; }
  echo "== applied $(basename "$p")"; n=$((n + 1))
done
echo "== $n patch(es) applied"
# The tests the backported upstream PRs add for the hunks we took (they are not in the crate, so they live beside
# the series).
if [ -d "$SRC/tests/bug1672" ]; then
  cp "$SRC"/tests/bug1672/*.js "$u/tests/bug1672/"
  echo "== carried $(ls "$SRC"/tests/bug1672 | wc -l | tr -d ' ') upstream PR test(s) into tests/bug1672"
fi

# Upstream tests restated for the series or for this sanitizer run (each patch's header says why).
for p in "$SRC"/tests/upstream-overrides/*.patch; do
  [ -f "$p" ] || continue
  git -C "$u" apply "$(pwd)/$p" || { echo "quickjs-upstream-test: $(basename "$p") does not apply after the series" >&2; exit 1; }
  echo "== applied upstream override $(basename "$p")"
done

build() { # $1 = build dir, rest = cmake flags
  local b="$1"; shift
  cmake -S "$u" -B "$b" -G Ninja -DCMAKE_BUILD_TYPE=RelWithDebInfo -DQJS_BUILD_WERROR=ON "$@" >"$W/cmake.log" 2>&1 \
    && cmake --build "$b" >>"$W/cmake.log" 2>&1
}
san="ASan+UBSan"
if ! build "$W/b" -DQJS_ENABLE_ASAN=ON -DQJS_ENABLE_UBSAN=ON; then
  echo "== ASan+UBSan build failed (tail of log below); retrying with ASan only"; tail -n 8 "$W/cmake.log"
  rm -rf "$W/b"; san="ASan"
  build "$W/b" -DQJS_ENABLE_ASAN=ON || { tail -n 30 "$W/cmake.log" >&2; echo "quickjs-upstream-test: the build failed" >&2; exit 1; }
fi
echo "== built with $san"

cd "$u"
export ASAN_OPTIONS="${ASAN_OPTIONS:-abort_on_error=0:detect_stack_use_after_return=1}" UBSAN_OPTIONS="${UBSAN_OPTIONS:-print_stacktrace=1}"
rc=0
echo "== run-test262 -c tests.conf (upstream make test; includes tests/bug1672)"
"$W/b/run-test262" -c tests.conf >"$W/tests.log" 2>&1 || rc=1
cat "$W/tests.log"
# The runner exits 0 on a failed test (its status only tells a stale list of known errors), so its summary is read.
grep -qE '^Result: 0/[1-9][0-9]* error' "$W/tests.log" || { echo "quickjs-upstream-test: upstream's tests did not all pass" >&2; rc=1; }
echo "== api-test"
"$W/b/api-test" || rc=1
if [ "${UPDATE_TEST262:-0}" = 1 ]; then
  echo "== test262 (UPDATE_TEST262=1)"
  git submodule update -q --init test262 # the gitlink's commit; a failure fails the run (set -e), never test262's HEAD
  "$W/b/run-test262" -m -c test262.conf -a -t 4 || rc=1
fi
[ "$rc" = 0 ] && echo "== quickjs-upstream-test: ok ($san, $n patch(es))" || echo "quickjs-upstream-test: FAILED" >&2
exit "$rc"
