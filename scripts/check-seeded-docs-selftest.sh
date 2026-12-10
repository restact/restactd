#!/usr/bin/env bash
# Self-test of check-seeded-docs.py: a clean fixture and the real tree pass; a listed page with no
# docs/<stem>.md, a manifest title that drifted from the page's first heading, an entry that reads another file than its page, a page
# with no heading and a page listed twice each fail and name the page; a manifest that is not JSON exits 2.
#
# Interface the gate must keep: `python3 scripts/check-seeded-docs.py [REPO_ROOT]` reads the `docs/<stem>`
# object entries of REPO_ROOT/docs/restact-seed.json (ADR-0193).
# Each listed page must exist as REPO_ROOT/docs/<stem>.md and carry the title "<first '# ' heading> — REST:ACT".
# Exit 0 clean, 1 on a defect (named on stderr), 2 on a layout error (a file that cannot be found,
# a manifest with no page entry, or a usage error).
set -u
here="$(cd "$(dirname "$0")" && pwd)"
g="$here/check-seeded-docs.py"
t="$(mktemp -d "${TMPDIR:-/tmp}/check-seeded-docs-selftest.XXXXXX")"; trap 'rm -rf "$t"' EXIT
fail=0
bad() { echo "selftest: $1" >&2; fail=1; }

[ -f "$g" ] || { echo "selftest: $g does not exist yet" >&2; exit 1; }

run() { python3 "$g" "$t" 2>"$t/err" >"$t/out"; echo $?; }
expect_fail() {
  rc=$(run)
  [ "$rc" = 1 ] || bad "$1: wanted exit 1, got $rc: $(cat "$t/err")"
  grep -q "$2" "$t/err" "$t/out" || bad "$1: output must name $2: $(cat "$t/err" "$t/out")"
}

fixture() {
  rm -rf "${t:?}/docs"
  mkdir -p "$t/docs"
  for s in README cli http-api; do printf '# Page %s\n' "$s" > "$t/docs/$s.md"; done
  cat > "$t/docs/restact-seed.json" <<'M'
{"restact_seed": 1, "entries": [
  {"object": "docs/README", "text": {"document": "README.md"}, "members": {"title": "Page README — REST:ACT"}, "optional": true},
  {"object": "docs/cli", "text": {"document": "cli.md"}, "members": {"title": "Page cli — REST:ACT"}, "optional": true},
  {"object": "docs/http-api", "text": {"document": "http-api.md"}, "members": {"title": "Page http-api — REST:ACT"}, "optional": true}
]}
M
}

fixture
rc=$(run); [ "$rc" = 0 ] || bad "clean fixture must pass, got $rc: $(cat "$t/err")"

fixture; rm "$t/docs/cli.md"
expect_fail "a listed page with no file" cli

fixture; printf '# Renamed heading\n' > "$t/docs/cli.md"
expect_fail "a title that drifted from the page's heading" cli

fixture; sed -i 's|"document": "cli.md"|"document": "other.md"|' "$t/docs/restact-seed.json"
expect_fail "an entry that reads another file than its page" cli

fixture; printf 'no heading here\n' > "$t/docs/cli.md"
expect_fail "a page with no '# ' heading" cli

fixture; sed -i '3a\  {"object": "docs/cli", "text": {"document": "cli.md"}, "members": {"title": "Page cli — REST:ACT"}, "optional": true},' "$t/docs/restact-seed.json"
expect_fail "a page listed twice" cli

fixture; echo '{"restact_seed": 1, "entries": [' > "$t/docs/restact-seed.json"
rc=$(run); [ "$rc" = 2 ] || bad "a manifest that is not JSON must exit 2, got $rc"

fixture; echo '{"restact_seed": 1, "entries": [{"verb": "x:y", "module": "x.js"}]}' > "$t/docs/restact-seed.json"
rc=$(run); [ "$rc" = 2 ] || bad "a manifest with no docs/<stem> entry must exit 2, got $rc"

fixture; rm "$t/docs/restact-seed.json"
rc=$(run); [ "$rc" = 2 ] || bad "no manifest must exit 2, got $rc"

rc=$(python3 "$g" "$t" extra >/dev/null 2>&1; echo $?); [ "$rc" = 2 ] || bad "an extra argument must exit 2, got $rc"

rc=$(python3 "$g" "$here/.." >"$t/out" 2>"$t/err"; echo $?)
[ "$rc" = 0 ] || bad "the real tree must pass, got $rc: $(cat "$t/err")"

[ "$fail" -eq 0 ] && echo "check-seeded-docs-selftest: ok"
exit "$fail"
