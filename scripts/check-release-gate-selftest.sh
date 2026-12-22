#!/usr/bin/env bash
# Self-test for scripts/check-release-gate.sh: no Cargo profile used for release artifacts sets
# `debug-assertions` (it would ship the host's debug-only test seams): `release`, `dist` and every
# other profile except dev, test and bench, in any Cargo.toml under the root, package overrides
# included. The guard derives its root from its own location, so each row copies it into a throwaway tree.
# Exit 0 clean, 1 on a violation, with the offending file and profile on stderr.
set -u
here="$(cd "$(dirname "$0")" && pwd)"
real="$(cd "$here/.." && pwd)"
tmp="$(mktemp -d "${TMPDIR:-/tmp}/check-release-gate-selftest.XXXXXX")"
trap 'rm -rf "$tmp"' EXIT
fail=0
ok()  { echo "ok   - $1"; }
bad() { echo "FAIL - $1"; fail=1; }
n=0
# tree: a clean tree.
tree() {
  n=$((n+1)); D="$tmp/t$n"; mkdir -p "$D/scripts"
  cp "$here/check-release-gate.sh" "$D/scripts/" 2>/dev/null
  printf '[workspace]\nmembers = ["host"]\n\n[profile.release]\nlto = true\n\n[profile.dev]\ndebug-assertions = true\n' > "$D/Cargo.toml"
}
run() { OUT="$("$D/scripts/check-release-gate.sh" 2>&1)"; RC=$?; }
# expect pass|fail LABEL NEEDLE
expect() {
  if [ "$1" = pass ]; then [ "$RC" -eq 0 ] && ok "$2: accepted" || bad "$2: wanted exit 0, got $RC: $OUT"
  elif [ "$RC" -ne 0 ] && { [ -z "$3" ] || printf '%s' "$OUT" | grep -qF "$3"; }; then ok "$2: refused${3:+, names $3}"
  else bad "$2: wanted non-zero naming '$3'; rc=$RC out: $OUT"; fi
}

[ -f "$here/check-release-gate.sh" ] || { bad "scripts/check-release-gate.sh does not exist"; exit 1; }

tree; run; expect pass "clean tree: release without debug-assertions, dev with it"
tree; printf '\n[profile.release]\ndebug-assertions = true\n' > "$D/Cargo.toml"; run; expect fail "release sets debug-assertions = true" "release"
tree; printf '[profile.release]\ndebug-assertions=true\n' > "$D/Cargo.toml"; run; expect fail "no spaces around =" "release"
tree; printf '[profile.release]\ndebug-assertions  =  true # keep\n' > "$D/Cargo.toml"; run; expect fail "a trailing comment" "release"
tree; printf '[profile.release]\ndebug-assertions = false\n' > "$D/Cargo.toml"; run; expect pass "release sets debug-assertions = false"
tree; printf '[profile.release]\n# debug-assertions = true\nlto = true\n' > "$D/Cargo.toml"; run; expect pass "a commented-out setting"
tree; printf '[profile.dist]\ninherits = "release"\ndebug-assertions = true\n' > "$D/Cargo.toml"; run; expect fail "a custom profile (dist) sets it" "dist"
tree; printf '[profile.release.package."*"]\ndebug-assertions = true\n' > "$D/Cargo.toml"; run; expect fail "a release package override sets it" "release"
tree; printf '[profile.release.package.foo]\ndebug-assertions = true\n' > "$D/Cargo.toml"; run; expect fail "a named release package override sets it" "release"
tree; printf '[profile.dev.package.cranelift]\ndebug-assertions = true\n[profile.test]\ndebug-assertions = true\n[profile.bench]\ndebug-assertions = true\n' > "$D/Cargo.toml"; run; expect pass "dev, test and bench may set it, package overrides included"
tree; mkdir -p "$D/cli"; printf '[profile.release]\ndebug-assertions = true\n' > "$D/cli/Cargo.toml"; run; expect fail "a member manifest sets it" "cli/Cargo.toml"
tree; mkdir -p "$D/examples/x"; printf '[profile.release]\ndebug-assertions = true\n' > "$D/examples/x/Cargo.toml"; run; expect fail "an excluded example manifest sets it" "examples/x/Cargo.toml"
tree; mkdir -p "$D/target/x"; printf '[profile.release]\ndebug-assertions = true\n' > "$D/target/x/Cargo.toml"; run; expect pass "a manifest under target/ is not scanned"

# ---- the real tree ----
OUT="$("$real/scripts/check-release-gate.sh" 2>&1)"; RC=$?
[ "$RC" -eq 0 ] && ok "the real tree passes" || bad "the real tree fails: $OUT"

exit "$fail"
