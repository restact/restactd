#!/usr/bin/env bash
# Every `make <target>` a workflow runs names a target the Makefile has (restact#485 T11, r2 finding 1).
# A deleted target left in ci.yml turned the static job red on the first run; `make -n` resolves the
# target without running it. Self-checked: a workflow naming a missing target must be refused.
#   ci-make-targets-test.sh [WORKFLOWS_DIR]      default .github/workflows
set -u
export LC_ALL=C
SELF="$(cd "$(dirname "$0")" && pwd)/$(basename "$0")"
cd "$(dirname "$0")/../.." || exit 2

pass=0; fail=0
ok()  { pass=$((pass + 1)); printf 'ok   %s\n' "$1"; }
bad() { fail=$((fail + 1)); printf 'FAIL %s\n' "$1"; [ -n "${2:-}" ] && printf '     %s\n' "$2"; }

# targets_of FILE : every word after `make` on a line that starts a make command, flags and VAR=x skipped.
targets_of() {
  sed -nE 's/^[[:space:]]*(-[[:space:]]+)?(run:[[:space:]]+)?make[[:space:]]+(.*)$/\3/p' "$1" |
    sed 's/[#;&|].*$//' | tr ' ' '\n' | sed -E '/^$/d; /^-/d; /=/d; /^\$/d'
}

# Build the set of Makefile targets once (instead of spawning `make -n` per target).
DEFINED_TARGETS="$(make -qp 2>/dev/null | awk -F: '/^[A-Za-z0-9_.-]+:/ && $1 !~ /^\./ {print $1}' | sort -u)"
has_target() {
  printf '%s\n' "$DEFINED_TARGETS" | grep -qxF -- "$1" || make -n "$1" >/dev/null 2>&1
}

check_dir() { # check_dir DIR : prints one line per missing target
  local f t
  for f in "$1"/*.yml; do
    [ -f "$f" ] || continue
    for t in $(targets_of "$f" | sort -u); do
      has_target "$t" || printf '%s: make %s\n' "$(basename "$f")" "$t"
    done
  done
}

DIR="${1:-.github/workflows}"
miss="$(check_dir "$DIR")"
if [ -z "$miss" ]; then ok "every make target a workflow runs exists in the Makefile"; else bad "a workflow runs a make target the Makefile lacks" "$miss"; fi

TMP="$(mktemp -d "${TMPDIR:-/tmp}/ci-make-targets.XXXXXX")"
trap 'rm -rf "$TMP"' EXIT
if [ $# -eq 0 ]; then   # the argument is honoured: a directory holding a missing target is refused (no recursion below)
  mkdir "$TMP/d"; printf 'jobs:\n  a:\n    steps:\n      - run: make no-such-target-r3\n' > "$TMP/d/w.yml"
  if bash "$SELF" "$TMP/d" >/dev/null 2>&1; then bad "WORKFLOWS_DIR is honoured: a directory with a missing target is refused"; else ok "WORKFLOWS_DIR is honoured: a directory with a missing target is refused"; fi
fi
printf 'jobs:\n  a:\n    steps:\n      - name: x\n        run: make check-version\n      - run: make no-such-target-r2\n' > "$TMP/w.yml"
m2="$(check_dir "$TMP")"
case "$m2" in *"make no-such-target-r2"*) ok "a missing target is refused" ;; *) bad "a missing target is refused" "reported: ${m2:-nothing}" ;; esac
case "$m2" in *"make check-version"*) bad "an existing target is not refused" "$m2" ;; *) ok "an existing target is not refused" ;; esac

printf '\n%d passed, %d failed\n' "$pass" "$fail"
[ "$fail" -eq 0 ]
