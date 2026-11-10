#!/usr/bin/env bash
# Self-test for scripts/check-release-gate.sh (ADR-0161 D2), the static half of the release gate:
#   (a) no Cargo profile used for release artifacts sets `debug-assertions` (a release build is one
#       without it, so a profile that sets it would switch the gate off): `release`, `dist` and every
#       other profile except dev, test and bench, in any Cargo.toml under the root, package
#       overrides included;
#   (b) with --tag (the tag path, run by scripts/release/preflight.sh), a tree holding wit/http.wit
#       refuses to be tagged while the `verb-http-handler` readiness constant
#       (VERB_HTTP_HANDLER_READY in host/src/http_verb/mod.rs) is false; without it the file is not
#       checked, because main holds it legitimately between its landing and the flip;
#   (c) a readiness constant set to true needs its bridge suite and its guide section.
# The guard derives its root from its own location, so each row copies it into a throwaway tree.
# Exit 0 clean, 1 on a violation, with the offending file and profile or path on stderr.
set -u
here="$(cd "$(dirname "$0")" && pwd)"
real="$(cd "$here/.." && pwd)"
tmp="$(mktemp -d "${TMPDIR:-/tmp}/check-release-gate-selftest.XXXXXX")"
trap 'rm -rf "$tmp"' EXIT
fail=0
ok()  { echo "ok   - $1"; }
bad() { echo "FAIL - $1"; fail=1; }
n=0
# tree <ready true|false> [with-wit]: a clean tree.
tree() {
  n=$((n+1)); D="$tmp/t$n"; mkdir -p "$D/scripts" "$D/host/src/http_verb" "$D/wit"
  cp "$here/check-release-gate.sh" "$D/scripts/" 2>/dev/null
  printf '[workspace]\nmembers = ["host"]\n\n[profile.release]\nlto = true\n\n[profile.dev]\ndebug-assertions = true\n' > "$D/Cargo.toml"
  printf 'pub(crate) const VERB_HTTP_HANDLER_READY: bool = %s;\npub(crate) const WEBHOOK_VERIFICATION_READY: bool = false;\n' "$1" > "$D/host/src/http_verb/mod.rs"
  printf 'package rest-act:plugin@0.1.0;\n' > "$D/wit/host.wit"
  [ "${2:-}" = with-wit ] && printf 'interface request {}\n' > "$D/wit/http.wit"
  return 0
}
# ready handlers|webhook: give the tree the suite and the guide section that token's constant needs.
ready() {
  mkdir -p "$D/cli/scripts/mcp" "$D/docs/guides"; : > "$D/cli/scripts/mcp/m13-http-verbs.sh"
  case "$1" in
    handlers) printf '# Authoring\n\n## HTTP verbs\n' > "$D/docs/authoring-verbs.md" ;;
    *) : > "$D/docs/guides/webhooks.md" ;;
  esac
}
run() { OUT="$("$D/scripts/check-release-gate.sh" "$@" 2>&1)"; RC=$?; }
# expect pass|fail LABEL NEEDLE
expect() {
  if [ "$1" = pass ]; then [ "$RC" -eq 0 ] && ok "$2: accepted" || bad "$2: wanted exit 0, got $RC: $OUT"
  elif [ "$RC" -ne 0 ] && { [ -z "$3" ] || printf '%s' "$OUT" | grep -qF "$3"; }; then ok "$2: refused${3:+, names $3}"
  else bad "$2: wanted non-zero naming '$3'; rc=$RC out: $OUT"; fi
}

[ -f "$here/check-release-gate.sh" ] || { bad "scripts/check-release-gate.sh does not exist"; exit 1; }

# ---- (a) profiles ----
tree false; run; expect pass "clean tree: release without debug-assertions, dev with it"
tree false; printf '\n[profile.release]\ndebug-assertions = true\n' > "$D/Cargo.toml"; run; expect fail "release sets debug-assertions = true" "release"
tree false; printf '[profile.release]\ndebug-assertions=true\n' > "$D/Cargo.toml"; run; expect fail "no spaces around =" "release"
tree false; printf '[profile.release]\ndebug-assertions  =  true # keep\n' > "$D/Cargo.toml"; run; expect fail "a trailing comment" "release"
tree false; printf '[profile.release]\ndebug-assertions = false\n' > "$D/Cargo.toml"; run; expect pass "release sets debug-assertions = false"
tree false; printf '[profile.release]\n# debug-assertions = true\nlto = true\n' > "$D/Cargo.toml"; run; expect pass "a commented-out setting"
tree false; printf '[profile.dist]\ninherits = "release"\ndebug-assertions = true\n' > "$D/Cargo.toml"; run; expect fail "a custom profile (dist) sets it" "dist"
tree false; printf '[profile.release.package."*"]\ndebug-assertions = true\n' > "$D/Cargo.toml"; run; expect fail "a release package override sets it" "release"
tree false; printf '[profile.release.package.foo]\ndebug-assertions = true\n' > "$D/Cargo.toml"; run; expect fail "a named release package override sets it" "release"
tree false; printf '[profile.dev.package.cranelift]\ndebug-assertions = true\n[profile.test]\ndebug-assertions = true\n[profile.bench]\ndebug-assertions = true\n' > "$D/Cargo.toml"; run; expect pass "dev, test and bench may set it, package overrides included"
tree false; mkdir -p "$D/cli"; printf '[profile.release]\ndebug-assertions = true\n' > "$D/cli/Cargo.toml"; run; expect fail "a member manifest sets it" "cli/Cargo.toml"
tree false; mkdir -p "$D/examples/x"; printf '[profile.release]\ndebug-assertions = true\n' > "$D/examples/x/Cargo.toml"; run; expect fail "an excluded example manifest sets it" "examples/x/Cargo.toml"
tree false; mkdir -p "$D/target/x"; printf '[profile.release]\ndebug-assertions = true\n' > "$D/target/x/Cargo.toml"; run; expect pass "a manifest under target/ is not scanned"

# ---- (b) the tag check ----
tree false with-wit; run; expect pass "wit/http.wit with the constant false is not a CI failure"
tree false with-wit; run --tag; expect fail "tag: wit/http.wit with the constant false" "wit/http.wit"
tree true with-wit; ready handlers; run --tag; expect pass "tag: wit/http.wit with the constant true"
tree false; run --tag; expect pass "tag: no wit/http.wit, constant false"
tree true; ready handlers; run --tag; expect pass "tag: no wit/http.wit, constant true"
tree false with-wit; printf 'pub(crate) const OTHER: bool = true;\n' > "$D/host/src/http_verb/mod.rs"; run --tag
expect fail "tag: wit/http.wit and no constant to read" ""
# The webhook constant does not release wit/http.wit.
tree false with-wit; printf 'pub(crate) const VERB_HTTP_HANDLER_READY: bool = false;\npub(crate) const WEBHOOK_VERIFICATION_READY: bool = true;\n' > "$D/host/src/http_verb/mod.rs"
ready webhook; run --tag; expect fail "tag: the webhook constant true does not release verb-http-handler's WIT" "wit/http.wit"

# ---- (c) a set constant needs its suite and its guide section ----
tree true; run; expect fail "handlers constant true, no suite and no section" "m13-http-verbs.sh"
tree true; run; expect fail "handlers constant true, no section" "authoring-verbs.md"
tree true; mkdir -p "$D/cli/scripts/mcp"; : > "$D/cli/scripts/mcp/m13-http-verbs.sh"; run; expect fail "handlers constant true, a suite but no section" "authoring-verbs.md"
tree true; ready handlers; run; expect pass "handlers constant true, with its suite and its section"
tree true; ready handlers; printf '# Authoring\n\n## Request headers\n' > "$D/docs/authoring-verbs.md"; run; expect fail "an authoring guide without an HTTP section" "authoring-verbs.md"
tree false; printf 'pub(crate) const VERB_HTTP_HANDLER_READY: bool = false;\npub(crate) const WEBHOOK_VERIFICATION_READY: bool = true;\n' > "$D/host/src/http_verb/mod.rs"
run; expect fail "webhook constant true, no suite and no guide" "WEBHOOK_VERIFICATION_READY"
ready webhook; run; expect pass "webhook constant true, with its suite and its guide"

# ---- the real tree ----
OUT="$("$real/scripts/check-release-gate.sh" 2>&1)"; RC=$?
[ "$RC" -eq 0 ] && ok "the real tree passes" || bad "the real tree fails: $OUT"
OUT="$("$real/scripts/check-release-gate.sh" --tag 2>&1)"; RC=$?
# Until the flip, a tree holding wit/http.wit is correctly not taggable, so only a tree without it must pass.
if [ ! -e "$real/wit/http.wit" ]; then
  [ "$RC" -eq 0 ] && ok "the real tree passes on the tag path" || bad "the real tree fails on the tag path: $OUT"
fi

exit "$fail"
