#!/usr/bin/env bash
# Guard: the public code and docs trees carry no reference to downstream or internal material (restact#472).
#
# Fails, listing file:line, on:
#   1. a `.superpowers/` path;
#   2. a `review-*.md` or `brief-*.md` file name (the real ADR 0022-review-hardening-decisions.md and any
#      spec/decisions/NNNN- path are exempt);
#   3. a downstream task id: T, digits, an optional letter, a dot, digits (T24b.75, T19.40);
#   4. a downstream milestone marker written `M<digits> T<digits>` (M19 T19.40);
#   5. a private downstream file name from PRIVATE_FILES below;
#   6. a private repository name from PRIVATE_REPOS below;
#   7. the private downstream product, stackumi, by name in any case. Two pinned strings are exempt:
#      the `noreply@stackumi.invalid` author address in the vendored QuickJS patch headers, and the
#      old-org concepts.md link in the compose.wit doc comment (and the bindings generated from it),
#      which the wasm-runner calibration fingerprints. Point that link at restact/restact, and drop
#      its exemption here, at the next calibration re-run.
# A line carrying the marker `internal-refs:allow` passes only when the token sits in its code, not in its
# trailing comment (e.g. a path the code itself skips).
# Bare milestone ids (M4, M8) are not matched: M3 is a public term (the M3 auth posture).
#
# Only tracked files count (git grep). Run from the repository root, or from any git repo that
# carries this script's scope (the selftest runs it against a throwaway repository).
set -u -o pipefail

# Private downstream file names (one array; extend here). Source: restact#472 comments.
PRIVATE_FILES=(
  'ws_budgetCharge\.js'
)
# Private repository names, matched as whole hyphenated words (one array; extend here).
PRIVATE_REPOS=(
  'agent-config'
  'stackumi/stackumi'
  'stackumi#[0-9]+'   # the same repository's issues, written short
  'sigilverse'
  'moo-code'
)

# The public trees, and the top-level files a reader opens first. The agent files (CLAUDE.md, AGENTS.md,
# .claude/) are left out: they leave the public tree before release.
SCOPE=(host cli conformance scripts sdk examples wit docs spec/decisions plugins openapi docs-site/src
  README.md CONTRIBUTING.md SECURITY.md CODE_OF_CONDUCT.md CHANGELOG.md DEMO.md)
EXCLUDES=(':(exclude,glob)**/target/**' ':(exclude)scripts/check-internal-refs.sh' ':(exclude)scripts/check-internal-refs-selftest.sh')

cd "$(git rev-parse --show-toplevel)" || exit 2

fail=0
# grep_scope <PCRE>: tracked lines in scope matching PCRE; exits 2 on a git grep error (fail closed).
grep_scope() {
  local out rc
  out="$(git grep -nIP -e "$1" -- "${SCOPE[@]}" "${EXCLUDES[@]}")"; rc=$?
  if [ "$rc" -gt 1 ]; then echo "check-internal-refs: git grep failed ($rc)" >&2; exit 2; fi
  printf '%s' "$out"
}
# allow_filter <PCRE>: drop a line carrying `internal-refs:allow` only when the token is still there once the
# trailing comment (from the last `#` or `//`) is cut off, i.e. the token is code, not comment text.
allow_filter() {
  PAT="$1" perl -ne 'chomp; my $l = $_; my $p = $ENV{PAT};
    if ($l =~ /internal-refs:allow/) { (my $code = $l) =~ s{(?:\s#|//)(?!.*(?:\s#|//)).*$}{}; next if $code =~ /$p/; }
    print "$l\n";'
}
# scan <rule label> <PCRE>
scan() {
  local label="$1" pat="$2" out
  out="$(grep_scope "$pat" | allow_filter "$pat")" || exit 2
  if [ -n "$out" ]; then
    printf '%s\n' "$out" | sed "s|^|[$label] |"
    fail=1
  fi
}

scan 'superpowers' '\.superpowers/'

# Rule 2: drop the exempt tokens from each line, then test what remains.
rule2="$(grep_scope '(review|brief)-[A-Za-z0-9_.-]*\.md' \
  | perl -ne 'my $l=$_; $l =~ s{spec/decisions/[0-9]{4}-[A-Za-z0-9_.-]*}{}g; $l =~ s{0022-review-hardening-decisions\.md}{}g;
              print if $l =~ /(review|brief)-[A-Za-z0-9_.-]*\.md/' \
  | sed 's|^|[review-md] |')" || exit 2
if [ -n "$rule2" ]; then printf '%s\n' "$rule2"; fail=1; fi

scan 'task-id' '(?<![A-Za-z0-9_])T[0-9]+[a-z]?\.[0-9]+'
scan 'milestone-task' '(?<![A-Za-z0-9_])M[0-9]+ T[0-9]+'
for f in "${PRIVATE_FILES[@]}"; do scan 'private-file' "$f"; done
for r in "${PRIVATE_REPOS[@]}"; do scan 'private-repo' "(?<![A-Za-z0-9_-])$r(?![A-Za-z0-9_-])"; done

# Rule 7: drop the exempt patch author address from each line, then test what remains.
product='(?i)(?<![a-z0-9_-])stackumi(?![a-z0-9_-])'
rule7="$(grep_scope "$product" | allow_filter "$product" \
  | perl -ne 'my $l=$_; $l =~ s{noreply\@stackumi\.invalid}{}gi; $l =~ s{github\.com/stackumi/restact/blob/main/concepts\.md}{}g; print if $l =~ /(?<![a-z0-9_-])stackumi(?![a-z0-9_-])/i' \
  | sed 's|^|[private-product] |')" || exit 2
if [ -n "$rule7" ]; then printf '%s\n' "$rule7"; fail=1; fi

if [ "$fail" -ne 0 ]; then
  echo "check-internal-refs: internal references in public code or docs (restact#472); reword them" >&2
  exit 1
fi
echo "check-internal-refs: clean"
