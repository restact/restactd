#!/usr/bin/env bash
# Self-test of check-seeded-docs.py: a clean fixture and the real tree pass; a listed page with no
# docs/<stem>.md, an extra row in site/docs.html and a seed-docs.sh loop that differs each fail and
# name the page.
#
# Interface the gate must keep: `python3 scripts/check-seeded-docs.py [REPO_ROOT]` reads SEEDED_DOCS
# from REPO_ROOT/host/src/bootstrap.rs, the DOCS rows of REPO_ROOT/site/docs.html and the `for ... in`
# list of REPO_ROOT/scripts/seed-docs.sh. Exit 0 clean, 1 on a defect (named on stderr), 2 on a
# layout error (a file or list that cannot be found, an empty list, or a usage error).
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
  rm -rf "${t:?}/host" "$t/docs" "$t/site" "$t/scripts"
  mkdir -p "$t/host/src" "$t/docs" "$t/site" "$t/scripts"
  printf '%s\n' 'pub(crate) const SEEDED_DOCS: &[&str] = &["README", "cli", "http-api"];' > "$t/host/src/bootstrap.rs"
  for s in README cli http-api; do echo "# $s" > "$t/docs/$s.md"; done
  cat > "$t/site/docs.html" <<'H'
    const DOCS = [
      ["README", "Overview", "d"],
      ["cli",
       "CLI", "d"],
      ["http-api", "HTTP API", "d"],
    ];
H
  cat > "$t/scripts/seed-docs.sh" <<'S'
for name in README cli http-api; do
  :
done
S
}

fixture
rc=$(run); [ "$rc" = 0 ] || bad "clean fixture must pass, got $rc: $(cat "$t/err")"

fixture; rm "$t/docs/cli.md"
expect_fail "a listed page with no file" cli

fixture; sed -i 's|\["http-api", "HTTP API", "d"\],|["http-api", "HTTP API", "d"], ["extra-page", "X", "d"],|' "$t/site/docs.html"
expect_fail "an extra row in site/docs.html" extra-page

fixture; sed -i 's|^for name in .*; do|for name in README cli http-api stray; do|' "$t/scripts/seed-docs.sh"
expect_fail "a seed-docs.sh loop that differs" stray

fixture; sed -i 's|^for name in .*; do|for name in README cli; do|' "$t/scripts/seed-docs.sh"
expect_fail "a seed-docs.sh loop missing a page" http-api

fixture; echo 'fn main() {}' > "$t/host/src/bootstrap.rs"
rc=$(run); [ "$rc" = 2 ] || bad "no SEEDED_DOCS must exit 2, got $rc"

fixture
printf '%s\n' 'pub(crate) const SEEDED_DOCS: &[&str] = &[];' > "$t/host/src/bootstrap.rs"
printf '    const DOCS = [\n    ];\n' > "$t/site/docs.html"
sed -i 's|^for name in .*; do|for name in ; do|' "$t/scripts/seed-docs.sh"
rc=$(run); [ "$rc" = 2 ] || bad "an empty SEEDED_DOCS must exit 2, not pass vacuously; got $rc"

rc=$(python3 "$g" "$t" extra >/dev/null 2>&1; echo $?); [ "$rc" = 2 ] || bad "an extra argument must exit 2, got $rc"

rc=$(python3 "$g" "$here/.." >"$t/out" 2>"$t/err"; echo $?)
[ "$rc" = 0 ] || bad "the real tree must pass, got $rc: $(cat "$t/err")"

[ "$fail" -eq 0 ] && echo "check-seeded-docs-selftest: ok"
exit "$fail"
