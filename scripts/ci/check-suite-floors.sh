#!/usr/bin/env bash
# Assertion floors for the black-box suites: scripts/ci/suite-floors.txt records, per suite, how many assertion
# sites the script holds, and this check fails when a suite holds fewer, when a suite has no floor, or when a floor
# names a suite that is gone. Folding suites together keeps every cell only if the cells are still there; a lowered
# floor is a visible line in review, never a silent drop.
# A second column counts the backend legs (RESTACT_ISOLATION=process occurrences, see count_iso). A floor below the
# current count is only a note, so a stale floor is visible.
#
# A site is a call of an assertion helper in command position, in any syntactic form. The helpers are derived per
# suite: ok and bad, plus every function whose body calls a helper, transitively (body, nbody, chk, a cell matrix,
# ...). scripts/ci/suite-sites.py lexes the file with a nesting stack (quotes, command substitutions inside quotes,
# backticks, brace expansions, arithmetic, heredocs, comments), drops quoted text and function headers, and counts
# the rest. Calls inside a helper's body count too (a constant per helper). It needs no host and no build.
#
#   check-suite-floors.sh            check the repository (the suites are scripts/*-test.sh and scripts/spike-smoke.sh)
#   check-suite-floors.sh --update   raise floors to the current counts and add floors for new suites; never lowers or
#                                    drops a line (lower one by editing the file)
#   check-suite-floors.sh --prune    with --update: also drop the floor of a suite whose script is gone
#   check-suite-floors.sh --count F  print the site count of one script
#   check-suite-floors.sh --root DIR check the tree under DIR (the self-test's fixtures)
set -u
export LC_ALL=C
ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
mode=check; prune=0
while [ $# -gt 0 ]; do
  case "$1" in
    --update) mode=update ;;
    --prune) prune=1 ;;
    --count) mode=count; target="${2:?--count needs a file}"; shift ;;
    --root) ROOT="${2:?--root needs a directory}"; shift ;;
    *) echo "usage: $0 [--update [--prune] | --count FILE | --root DIR]" >&2; exit 2 ;;
  esac
  shift
done
FLOORS="$ROOT/scripts/ci/suite-floors.txt"

# Suites with no assertion helpers of their own: a build or sanitizer run whose exit code is the verdict.
UNCOUNTED="js-runner-repro-test.sh quickjs-upstream-test.sh"

# Extra roots per suite, for verdicts that are not ok/bad calls. Each counts legs or rows, not cells: sdk-http-world
# prints PASS/FAIL per cargo row, and conformance-test.sh's cells live in the Rust runner, so its sites are the
# legs and profile runs that drive it.
extra_roots() {
  case "$1" in
    sdk-http-world-test.sh) echo row ;;
    conformance-test.sh) echo "run_against core_minimal assert_core_profile strict_leg webhook_leg httpoff_leg identreal_leg" ;;
  esac
}

count_sites() { # count_sites FILE: the number of helper call sites, or nothing on a read error
  [ -r "$1" ] || return 1
  # shellcheck disable=SC2046  # the roots are plain words
  python3 -I -B "$(dirname "$0")/suite-sites.py" "$1" $(extra_roots "$(basename "$1")")
}

# The backend legs: occurrences of RESTACT_ISOLATION=process outside comments and heredocs. A second floor, so a
# matrix call that loses its isolation argument, or a loop that loses its isolating pass, is seen.
count_iso() {
  [ -r "$1" ] || return 1
  python3 -I -B "$(dirname "$0")/suite-sites.py" --iso "$1"
}

suites() { # the suites, one basename per line
  local f b
  for f in "$ROOT"/scripts/*-test.sh "$ROOT"/scripts/spike-smoke.sh; do
    [ -f "$f" ] || continue
    b="$(basename "$f")"
    case " $UNCOUNTED " in *" $b "*) continue ;; esac
    echo "$b"
  done
}

numeric() { case "$1" in ''|*[!0-9]*) return 1 ;; *) return 0 ;; esac; }

if [ "$mode" = count ]; then count_sites "$target"; exit $?; fi

floor_of() { awk -v s="$1" '$1 == s { print $2 }' "$FLOORS" 2>/dev/null; }
iso_floor_of() { awk -v s="$1" '$1 == s { print $3 }' "$FLOORS" 2>/dev/null; }

if [ "$mode" = update ]; then
  tmp="$(mktemp "${TMPDIR:-/tmp}/suite-floors.XXXXXX")" || exit 2
  rc=0
  declare -A seen=()
  {
    echo "# Per black-box suite: assertion sites, then RESTACT_ISOLATION=process occurrences (scripts/ci/check-suite-floors.sh); a suite may not hold fewer."
    echo "# Regenerate with scripts/ci/check-suite-floors.sh --update (raises, never lowers or drops); lower a line only on purpose."
    for s in $(suites); do
      n="$(count_sites "$ROOT/scripts/$s")"; old="$(floor_of "$s")"; seen[$s]=1
      i="$(count_iso "$ROOT/scripts/$s")"; oldi="$(iso_floor_of "$s")"
      numeric "$i" || { echo "error: scripts/$s: the isolation count is '$i', not a number" >&2; rc=1; i="$oldi"; }
      if numeric "$oldi" && numeric "$i" && [ "$oldi" -gt "$i" ]; then i="$oldi"; fi
      if ! numeric "$n" || [ "$n" -eq 0 ]; then echo "error: scripts/$s counted no assertion sites ('$n'); fix the guard or add it to UNCOUNTED" >&2; rc=1; n="$old"; fi
      if numeric "$old" && numeric "$n" && [ "$old" -gt "$n" ]; then n="$old"; fi
      [ -n "$n" ] && echo "$s $n ${i:-0}"
    done
    if [ -f "$FLOORS" ]; then
      while read -r s n i; do
        case "$s" in ''|'#'*) continue ;; esac
        [ -n "${seen[$s]:-}" ] && continue
        if [ "$prune" -eq 1 ] && [ ! -f "$ROOT/scripts/$s" ]; then echo "pruned the floor of $s" >&2; continue; fi
        echo "$s $n ${i:-0}"
      done <"$FLOORS"
    fi
  } >"$tmp"
  if [ "$rc" -ne 0 ]; then rm -f "$tmp"; exit "$rc"; fi
  mv "$tmp" "$FLOORS"; echo "wrote $FLOORS"; exit 0
fi

[ -f "$FLOORS" ] || { echo "FAIL: $FLOORS is missing (run $0 --update)"; exit 1; }
rc=0
for s in $(suites); do
  got="$(count_sites "$ROOT/scripts/$s")"
  if ! numeric "$got"; then echo "FAIL: scripts/$s: the assertion count is '$got', not a number (the guard could not read it)"; rc=1; continue; fi
  want="$(floor_of "$s")"
  if [ -z "$want" ]; then
    echo "FAIL: scripts/$s has no floor in scripts/ci/suite-floors.txt. Add the line '$s $got' (or run scripts/ci/check-suite-floors.sh --update) and commit it with the suite."
    rc=1; continue
  fi
  if ! numeric "$want"; then echo "FAIL: scripts/ci/suite-floors.txt: the floor of $s is '$want', not a number"; rc=1; continue; fi
  if [ "$got" -lt "$want" ]; then echo "FAIL: scripts/$s holds $got assertion sites, its floor is $want (a consolidation dropped cells)"; rc=1
  elif [ "$got" -gt "$want" ]; then echo "note: scripts/$s holds $got assertion sites, its floor is only $want (run scripts/ci/check-suite-floors.sh --update to raise it)"; fi
  gi="$(count_iso "$ROOT/scripts/$s")"; wi="$(iso_floor_of "$s")"
  if ! numeric "$gi"; then echo "FAIL: scripts/$s: the isolation count is '$gi', not a number"; rc=1; continue; fi
  if ! numeric "$wi"; then echo "FAIL: scripts/ci/suite-floors.txt: $s has no isolation floor (third column); run scripts/ci/check-suite-floors.sh --update"; rc=1; continue; fi
  if [ "$gi" -lt "$wi" ]; then echo "FAIL: scripts/$s names RESTACT_ISOLATION=process $gi times, its floor is $wi (a backend leg lost its isolation)"; rc=1
  elif [ "$gi" -gt "$wi" ]; then echo "note: scripts/$s names RESTACT_ISOLATION=process $gi times, its floor is only $wi (run --update to raise it)"; fi
done
while read -r s n _; do
  case "$s" in ''|'#'*) continue ;; esac
  [ -f "$ROOT/scripts/$s" ] || { echo "FAIL: suite-floors.txt names scripts/$s, which no longer exists (remove its line on purpose, or run --update --prune)"; rc=1; }
done <"$FLOORS"
[ "$rc" -eq 0 ] && echo "check-suite-floors: ok ($(suites | wc -l | tr -d ' ') suites)"
exit "$rc"
