#!/usr/bin/env bash
# Self-test of scripts/ci/check-dco.sh (restactd#896): every non-merge commit in BASE..HEAD must carry a
# Signed-off-by trailer matching its author (name and email, case-insensitive, trimmed).
#
# Interface the checker must keep: `scripts/ci/check-dco.sh BASE HEAD`. Exit 0 when every commit in
# `git rev-list --no-merges BASE..HEAD` is signed off (merges exempt; one matching trailer among several
# is enough; Dependabot's noreply author passes with its support@github.com sign-off), 1 listing each
# offender as short sha + subject plus the `git rebase --signoff` fix, 2 on a usage error or an
# unresolvable ref. Trailers are read with git's trailer parser, so a quoted body line does not count.
set -u
cd "$(dirname "$0")/../.." || exit 2
G="$PWD/scripts/ci/check-dco.sh"
pass=0; fail=0
ok()  { echo "ok   $1"; pass=$((pass + 1)); }
bad() { echo "FAIL $1"; fail=1; }
t=$(mktemp -d "${TMPDIR:-/tmp}/dco-selftest.XXXXXX"); trap 'rm -rf "$t"' EXIT

if [ ! -f "$G" ]; then
  echo "FAIL scripts/ci/check-dco.sh does not exist yet"
  echo "0 passed, 1 failed"
  exit 1
fi

export GIT_CONFIG_GLOBAL=/dev/null GIT_CONFIG_NOSYSTEM=1
export GIT_COMMITTER_NAME="Committer" GIT_COMMITTER_EMAIL="committer@example.com"
export GIT_AUTHOR_NAME="Alice Author" GIT_AUTHOR_EMAIL="alice@example.com"
r="$t/repo"
g() { git -C "$r" -c commit.gpgsign=false -c core.hooksPath=/dev/null "$@"; }
# fresh: a new repo with one base commit (BASE is its sha).
fresh() {
  rm -rf "$r"; git init -q "$r"; n=0
  g commit -q --allow-empty -m "base"
  BASE=$(g rev-parse HEAD)
}
# add MESSAGE [AUTHOR_NAME AUTHOR_EMAIL]: an empty commit with a literal message.
add() {
  n=$((n + 1))
  GIT_AUTHOR_NAME="${2:-$GIT_AUTHOR_NAME}" GIT_AUTHOR_EMAIL="${3:-$GIT_AUTHOR_EMAIL}" \
    g commit -q --allow-empty -m "$1"
}
SIGN=$'\n\nSigned-off-by: Alice Author <alice@example.com>'
# run: the checker's rc and combined output.
run() { out=$(cd "$r" && "$G" "$@" 2>&1); rc=$?; }
want() { # LABEL RC [GREP]
  if [ "$rc" != "$2" ]; then bad "$1: rc $rc, want $2: $out"; return; fi
  if [ -n "${3:-}" ] && ! printf '%s' "$out" | grep -q -- "$3"; then bad "$1: output must contain '$3': $out"; return; fi
  ok "$1 (rc $rc)"
}

# 1. All signed off.
fresh; add "one$SIGN"; add "two$SIGN"
run "$BASE" HEAD; want "all commits signed off" 0

# 2. One unsigned among signed.
fresh; add "one$SIGN"; add "unsigned subject"; bad_sha=$(g rev-parse --short HEAD); add "three$SIGN"
run "$BASE" HEAD; want "one unsigned commit" 1 "$bad_sha"
printf '%s' "$out" | grep -q "unsigned subject" || bad "unsigned: output must name the subject: $out"
printf '%s' "$out" | grep -q "rebase --signoff" || bad "unsigned: output must give the rebase --signoff fix: $out"

# 3. Sign-off email differs from the author's.
fresh; add "x"$'\n\nSigned-off-by: Alice Author <other@example.com>'
run "$BASE" HEAD; want "sign-off email differs" 1

# 3b. Sign-off name differs.
fresh; add "x"$'\n\nSigned-off-by: Bob Other <alice@example.com>'
run "$BASE" HEAD; want "sign-off name differs" 1

# 4. Case and whitespace differences still match.
fresh; add "x"$'\n\nSigned-off-by:  ALICE AUTHOR <Alice@Example.COM> '
run "$BASE" HEAD; want "case/whitespace-insensitive match" 0

# 5. Several trailers, one matching.
fresh; add "x"$'\n\nSigned-off-by: Bob Other <bob@example.com>\nSigned-off-by: Alice Author <alice@example.com>\nSigned-off-by: Carol <carol@example.com>'
run "$BASE" HEAD; want "one matching of several trailers" 0

# 6. Signed-off-by in the body, not a trailer.
fresh; add "x"$'\n\nSigned-off-by: Alice Author <alice@example.com>\n\nThis paragraph follows, so the line above is prose.'
run "$BASE" HEAD; want "sign-off quoted mid-body is not a trailer" 1

# 7. Unsigned merge commit, signed non-merge commits.
fresh; add "main side$SIGN"; side=$(g rev-parse HEAD)
g reset -q --hard "$BASE"; add "other side$SIGN"
g merge -q --no-edit --no-ff "$side" >/dev/null 2>&1 || g merge -q --no-edit "$side" >/dev/null 2>&1
[ "$(g rev-list --merges "$BASE..HEAD" | wc -l)" -ge 1 ] || bad "fixture: merge commit was not created"
run "$BASE" HEAD; want "unsigned merge commit is exempt" 0

# 8. Dependabot with its support@github.com sign-off.
DB_N="dependabot[bot]"; DB_E="49699333+dependabot[bot]@users.noreply.github.com"
fresh; add "bump foo"$'\n\nSigned-off-by: dependabot[bot] <support@github.com>' "$DB_N" "$DB_E"
run "$BASE" HEAD; want "dependabot commit with support@github.com sign-off" 0

# 9. Same name, different email: no exemption.
fresh; add "bump foo"$'\n\nSigned-off-by: dependabot[bot] <support@github.com>' "$DB_N" "impostor@example.com"
run "$BASE" HEAD; want "dependabot-named author with another email" 1

# 9b. Dependabot author without the sign-off still fails.
fresh; add "bump foo" "$DB_N" "$DB_E"
run "$BASE" HEAD; want "dependabot author without a sign-off" 1

# 10. Empty range.
fresh; add "unsigned but outside the range"
run HEAD HEAD; want "empty range" 0

# 11. Usage errors.
fresh; add "x$SIGN"
run; want "no args" 2
run "$BASE"; want "one arg" 2
run "$BASE" HEAD extra; want "three args" 2
run no-such-ref HEAD; want "unresolvable BASE" 2
run "$BASE" no-such-ref; want "unresolvable HEAD" 2

echo "$pass passed, $fail failed"
exit "$fail"
