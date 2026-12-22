#!/usr/bin/env bash
# Selftest for scripts/check-internal-refs.sh: each rule fires on a planted fixture in a throwaway
# git repository, the ADR-0022 file name and spec/decisions paths are exempt, bare M3/M4 pass,
# a clean fixture passes, and the docs trees, plugins/, openapi/, docs-site/src/ and the top-level
# READMEs are scanned too.
set -u
here="$(cd "$(dirname "$0")" && pwd)"
tmp="$(mktemp -d "${TMPDIR:-/tmp}/internal-refs.XXXXXX")"
trap 'rm -rf "$tmp"' EXIT
cd "$tmp" || exit 2
git init -q . && mkdir -p scripts host/src
cp "$here/check-internal-refs.sh" scripts/
fail=0
ok()  { echo "ok   - $1"; }
bad() { echo "FAIL - $1"; fail=1; }

run() { # run <content>: stage host/src/f.rs with content, run the guard; sets RC, OUT
  printf '%s\n' "$1" > host/src/f.rs
  git add -f host/src/f.rs
  OUT="$(bash scripts/check-internal-refs.sh 2>&1)"; RC=$?
}
fires() { # fires <label> <content>
  run "$2"
  if [ "$RC" -eq 1 ] && printf '%s' "$OUT" | grep -q 'host/src/f.rs:1:'; then ok "$1: refused with file:line"
  else bad "$1: wanted exit 1 naming host/src/f.rs:1; rc=$RC out=$OUT"; fi
}
passes() { # passes <label> <content>
  run "$2"
  if [ "$RC" -eq 0 ]; then ok "$1: passes"; else bad "$1: wanted exit 0; rc=$RC out=$OUT"; fi
}

passes 'clean fixture' '// nothing internal here; the M3 auth posture and M4 are fine'
fires '.superpowers path' '// see .superpowers/sdd/x/HANDOFF.md'
fires 'review-*.md file' '// see review-security.md for details'
fires 'allow marker on a comment-only token' '// see .superpowers/x.md  internal-refs:allow'
fires 'allow marker, token only in trailing comment' 'x = 1  # .superpowers/x internal-refs:allow'
passes 'allow marker on a logic line' 'skip = f.startswith(".superpowers/")  # internal-refs:allow'
fires 'brief-*.md file' '// Rule 9 (brief-B6-conversion.md): every site'
fires 'task id with letter' '// fixed in T24b.75'
fires 'task id plain' '// the T19.40 fix'
fires 'milestone task marker' '// M19 T19 follow-up'
fires 'private file name' '// mirrors ws_budgetCharge.js:300'
fires 'private repository name' '// as agent-config#10 does'
fires 'private repository issue' '// see stackumi/stackumi#690'
fires 'private repository issue, short form' '// tracked in stackumi#690'
fires 'private repository sigilverse' '// as sigilverse does'
fires 'private repository moo-code' '// the moo-code demo'
fires 'private product name' '// as stackumi does'
fires 'private product name, any case' '// the Stackumi client'
passes 'patch author address' 'From: restactd maintainers <noreply@stackumi.invalid>'
passes 'calibrated compose.wit link' '/// See https://github.com/stackumi/restact/blob/main/concepts.md §8'
fires 'private product name beside the calibrated link' '/// https://github.com/stackumi/restact/blob/main/concepts.md and stackumi'
passes 'private product name on an allowed logic line' 'FORBID = ["--", "stackumi"]  # internal-refs:allow'
passes 'the public spec repository' '// see restact/restact#30'
passes 'private repository name inside a longer word' '// my-agent-config-loader'
passes 'ADR-0022 file name' '// see 0022-review-hardening-decisions.md'
passes 'spec/decisions path' '// see spec/decisions/0035-something-review-notes.md'
fires 'review-md beside an exempt one' '// 0022-review-hardening-decisions.md and review-x.md'

# The other public trees are in scope: a planted reference in each fails with its file:line.
printf '%s\n' '// clean' > host/src/f.rs
for f in docs/guide.md spec/decisions/0001-x.md plugins/p/SKILL.md openapi/x.yaml docs-site/src/x.md \
  README.md CONTRIBUTING.md CHANGELOG.md DEMO.md; do
  mkdir -p "$(dirname "$f")"
  printf '%s\n' 'See .superpowers/sdd/x/design.md.' > "$f"
  git add -f "$f"
  OUT="$(bash scripts/check-internal-refs.sh 2>&1)"; RC=$?
  if [ "$RC" -eq 1 ] && printf '%s' "$OUT" | grep -q "$f:1:"; then ok "$f is scanned"
  else bad "$f: wanted exit 1 naming $f:1; rc=$RC out=$OUT"; fi
  git rm -q --cached "$f" && rm -f "$f"
done

exit "$fail"
