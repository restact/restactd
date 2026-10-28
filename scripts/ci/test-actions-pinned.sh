#!/usr/bin/env bash
# Self-test for scripts/ci/check-actions-pinned.sh.
#
# Contract of the guard under test:
#   check-actions-pinned.sh [ROOT]      ROOT defaults to the repo root.
#   Scans ROOT/.github/workflows/*.yml|yaml and ROOT/.github/actions/*/action.yml|yaml.
#   Every third-party `uses:` must be `owner/repo[/path]@<40 lowercase hex> # <version comment>`.
#   Local `./...` paths are exempt. `docker://` refs must carry an `@sha256:<64 hex>` digest.
#   Exit 0 when clean; exit 1 otherwise, printing one `file:line: <ref>` per violation. A commented-out
#   `uses:` is not a use.
# The last row runs the guard on the real tree: it fails until every third-party use is SHA-pinned.
set -u
here="$(cd "$(dirname "$0")" && pwd)"
root="$(cd "$here/../.." && pwd)"
guard="$here/check-actions-pinned.sh"
tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT
fail=0
ok()  { echo "ok   - $1"; }
bad() { echo "FAIL - $1"; fail=1; }

[ -x "$guard" ] || { echo "FAIL - $guard is missing or not executable"; exit 1; }

SHA=1e29709c0ec63babbe8f266397a465f29a825f91
n=0
# wf <uses-line...>: a fresh tree with one workflow whose steps are the given lines; sets D.
wf() {
  n=$((n+1)); D="$tmp/t$n"; mkdir -p "$D/.github/workflows"
  { printf 'name: t\non: push\njobs:\n  j:\n    runs-on: ubuntu-latest\n    steps:\n'
    for l in "$@"; do printf '      %s\n' "$l"; done; } > "$D/.github/workflows/t.yml"
}
run() { OUT="$("$guard" "$1" 2>&1)"; RC=$?; }
passes() { # label, uses-lines...
  local label="$1"; shift; wf "$@"; run "$D"
  [ "$RC" -eq 0 ] && ok "$label: accepted" || bad "$label: wanted exit 0, got $RC: $(printf '%s' "$OUT" | head -3 | tr '\n' '|')"
}
fails() { # label, needle-in-output, uses-lines...
  local label="$1" needle="$2"; shift 2; wf "$@"; run "$D"
  if [ "$RC" -ne 0 ] && printf '%s' "$OUT" | grep -qF "$needle"; then ok "$label: refused, output names $needle"
  else bad "$label: wanted non-zero naming '$needle'; rc=$RC out: $(printf '%s' "$OUT" | head -3 | tr '\n' '|')"; fi
}

passes "full SHA with version comment"   "- uses: taiki-e/install-action@$SHA # v2.87.31"
passes "SHA, subpath action"             "- uses: github/codeql-action/init@$SHA # v3.28.0"
passes "local composite path"            "- uses: ./.github/actions/rust-toolchain"
passes "docker ref with digest"          "- uses: docker://alpine:3.20@sha256:$(printf 'a%.0s' $(seq 64))"
passes "commented-out tag use ignored"   "# - uses: actions/checkout@v4" "- run: echo hi"
fails  "tag only"                        "actions/checkout@v4"        "- uses: actions/checkout@v4"
fails  "branch ref"                      "actions/cache@main"         "- uses: actions/cache@main"
fails  "short SHA"                       "actions/cache@1e29709"      "- uses: actions/cache@1e29709 # v6.1.0"
fails  "64-hex ref (not a 40-hex SHA)"   "actions/cache@"             "- uses: actions/cache@$SHA$SHA # v6.1.0"
fails  "uppercase hex"                   "actions/cache@1E29709C"     "- uses: actions/cache@1E29709C0EC63BABBE8F266397A465F29A825F91 # v6.1.0"
fails  "SHA without a version comment"   "actions/cache@$SHA"         "- uses: actions/cache@$SHA"
fails  "docker ref without digest"       "docker://alpine:3.20"       "- uses: docker://alpine:3.20"
fails  "mixed: one good, one bad"        "actions/checkout@v7"        "- uses: taiki-e/install-action@$SHA # v2.87.31" "- uses: actions/checkout@v7"
fails  "docker digest only inside a comment"   "docker://alpine:3"    "- uses: docker://alpine:3 # @sha256:$(printf 'a%.0s' $(seq 64))"
fails  "flow mapping, tag ref"                 "x/y@v4"                "- { uses: x/y@v4 }"

# Only the FIRST uses: on a line is the use; a later "uses:" in a trailing comment or a string value must
# not stand in for the real ref.
fails  "uses: repeated in the trailing comment" "evil/act@main" "- uses: evil/act@main # uses: actions/checkout@$SHA # v7.0.1"
fails  "flow mapping, uses: inside a name string" "evil/act@main" "- { uses: evil/act@main, name: \"x uses: a/b@$SHA # v1\" }"
fails  "flow mapping is refused even when pinned (use the block form)" "{ uses:" "- { uses: actions/checkout@$SHA # v7.0.1" "    }"
passes "control: pinned use, ordinary comment after the version" "- uses: actions/checkout@$SHA # v7.0.1 (see the uses docs)"

# Round 3: the guard parses the YAML, so a real `uses` hidden behind a fake one in a multi-line string, a
# quoted key or a spaced colon is still seen.
fails  "multi-line double-quoted string hides the real uses" "evil/act@main" \
  '- { name: "x' "    uses: actions/checkout@$SHA # v7.0.1\", uses: evil/act@main }"
fails  "multi-line single-quoted string hides the real uses" "evil/act@main" \
  "- { name: 'x" "    uses: actions/checkout@$SHA # v7.0.1', uses: evil/act@main }"
fails  "quoted key \"uses\"" "evil/act@main" '- "uses": evil/act@main'
fails  "space before the colon (uses :)" "evil/act@main" "- uses : evil/act@main"
fails  "unparseable workflow file is refused, file named" "t.yml" "- run: [unclosed" "  - : :"

# A composite action file is scanned too.
n=$((n+1)); D="$tmp/t$n"; mkdir -p "$D/.github/actions/x"
printf 'name: x\nruns:\n  using: composite\n  steps:\n    - uses: actions/setup-node@v7\n' > "$D/.github/actions/x/action.yml"
run "$D"
if [ "$RC" -ne 0 ] && printf '%s' "$OUT" | grep -q 'actions/x/action.yml'; then ok "composite action.yml scanned, file named"
else bad "composite action.yml tag use: wanted non-zero naming the file; rc=$RC"; fi

# The line number is reported.
wf "- run: echo a" "- uses: actions/checkout@v4"
run "$D"; printf '%s' "$OUT" | grep -qE 't\.yml:8' && ok "violation reports file:line (t.yml:8)" || bad "no file:line in output: $OUT"

# The real tree.
run "$root"
[ "$RC" -eq 0 ] && ok "this repository: every third-party use is SHA-pinned" \
  || bad "this repository has unpinned third-party uses ($(printf '%s' "$OUT" | grep -c .) output lines)"

exit "$fail"
