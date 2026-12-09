#!/usr/bin/env bash
# Guard: every STATIC_GATES entry in the Makefile has a step in the ci.yml `static` job, so
# `make ci-static` and CI cannot drift apart. A gate counts as covered when a `run:` script of a
# step under jobs.static.steps invokes `make` with that gate's name as one of its targets. The gate
# list comes from make itself (so `+=` and line continuations count); the steps come from PyYAML
# (so a step name, a comment or another job's step does not count).
# Usage: check-static-gates.sh [MAKEFILE [CI_YML]]. Exit 1, listing each uncovered gate.
set -euo pipefail
here="$(cd "$(dirname "$0")" && pwd)"
cd "$here/../.."
mk="${1:-Makefile}"
ci="${2:-.github/workflows/ci.yml}"

# Gates CI runs as the raw command instead of through make. Each needs its reason; a gate listed
# here that is no longer in STATIC_GATES is itself an error.
raw_ok=(
  openapi-validate  # the step installs the pinned requirements and runs openapi/scripts/validate.py
  js-test           # the step runs `node --test site/play.test.mjs site/reference.test.mjs` directly
)

gates=$(make -s --no-print-directory -f "$mk" --eval 'print-static-gates: ; @echo $(STATIC_GATES)' print-static-gates)
[ -n "$gates" ] || { echo "check-static-gates: STATIC_GATES is empty or missing in $mk" >&2; exit 2; }

runs=$(python3 -I "$here/static_job_runs.py" "$ci" | tr '\0' '\n')
# Words of every `make ...` command in a static-job run script (comments dropped).
covered=$(sed -E 's/[[:space:]]#.*$//; /^[[:space:]]*#/d' <<<"$runs" \
  | grep -E '(^|[[:space:]])make[[:space:]]' | sed -E 's/.*(^|[[:space:]])make[[:space:]]+//' | tr -s ' ' '\n')

bad=0
for g in $gates; do
  skip=0
  for r in "${raw_ok[@]}"; do [ "$r" = "$g" ] && skip=1; done
  [ "$skip" = 1 ] && continue
  if ! grep -qxF -- "$g" <<<"$covered"; then
    echo "check-static-gates: STATIC_GATES entry '$g' has no 'make $g' step in the static job of $ci" >&2
    bad=1
  fi
done
for r in "${raw_ok[@]}"; do
  case " $gates " in *" $r "*) ;; *) echo "check-static-gates: raw_ok entry '$r' is not in STATIC_GATES" >&2; bad=1 ;; esac
done
[ "$bad" = 0 ] && echo "check-static-gates: ok"
exit "$bad"
