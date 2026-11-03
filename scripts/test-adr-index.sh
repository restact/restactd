#!/usr/bin/env bash
# test-adr-index.sh — fixture-driven tests for scripts/adr-index.py (ADR lint + README index).
# Each case is copied to a temp dir first, so --write never mutates a fixture.
# Run directly or via `make adr-index-test`. Exit 0 = all passed, 1 = a failure.
#
# MESSAGE CONTRACT (stable substrings every error must contain; each is asserted together with the
# `<case>/<file>:<line>:` prefix, paths relative to the cwd the script runs from):
#   unknown key | duplicate key | superseded-by (must be empty unless superseded / requires
#   non-empty) | reciprocity | nonexistent | itself | write 34, not 0034 | duplicate element |
#   inline integer list | missing frontmatter | unterminated frontmatter | summary must use |
#   blank line | exceeds 400 characters (summary) | missing required key 'summary' | invalid status |
#   missing H1 | malformed H1 | does not match filename | legacy header bullet | filename must be |
#   duplicate ADR number | use LF line endings | 400-line (warning) | 1000-line
#   (error) | marker (README markers: missing / not a whole line / repeated) | stale
# Line rule: the offending key/line when one exists; line 1 for a missing key/frontmatter/H1,
# filename, duplicate number, CRLF (first line) and a stale README. For markers: the line of the
# first extra/embedded occurrence (the repeated marker's own line for a whole-line duplicate).
set -euo pipefail

REPO_ROOT="$(cd "$(dirname "$0")/.." && pwd)"
SCRIPT="$REPO_ROOT/scripts/adr-index.py"
DATA="$REPO_ROOT/scripts/testdata/adr-index"
TMP="$(mktemp -d "${TMPDIR:-/tmp}/adr-index.XXXXXX")"
trap 'rm -rf "$TMP"' EXIT

FAILURES=0
pass() { printf 'PASS  %s\n' "$1"; }
fail() { FAILURES=$((FAILURES + 1)); printf 'FAIL  %s\n' "$1"; }

RC=0
OUT=""
# run <case> <mode> -> copies fixture to $TMP/work/<case>, sets WORK, RC, OUT (stdout+stderr)
run() {
  local c="$1" mode="$2"
  WORK="$TMP/work/$c"
  if [ ! -d "$WORK" ]; then mkdir -p "$TMP/work"; cp -r "$DATA/$c" "$WORK"; fi
  RC=0
  # run from the parent so printed paths are cwd-relative: <case>/<file>:<line>:
  OUT="$(cd "$TMP/work" && python3 "$SCRIPT" "$mode" --dir "$c" 2>&1)" || RC=$?
}
reset() { rm -rf "$TMP/work/$1"; }

expect_rc() { # label want
  if [ "$RC" -eq "$2" ]; then pass "$1: exit $2"; else fail "$1: expected exit $2, got $RC; output: $(printf '%s' "$OUT" | head -5)"; fi
}
expect_out() { # label substring
  if printf '%s' "$OUT" | grep -qF -- "$2"; then pass "$1: output names '$2'"; else fail "$1: output missing '$2'; output: $(printf '%s' "$OUT" | head -5)"; fi
}

# err_case <case> <file> <line> <msg-substring> : --check exits 1 and a single output line carries
# `<case>/<file>:<line>:` AND the message substring
err_case() {
  reset "$1"; run "$1" --check
  expect_rc "$1 ($2)" 1
  if printf '%s\n' "$OUT" | grep -- "^$(printf '%s' "$1/$2:$3:" | sed 's/[][\.*^$/]/\\&/g')" | grep -qF -- "$4"; then
    pass "$1: $2:$3: '$4'"
  else fail "$1: no '$1/$2:$3:' line containing '$4'; output: $(printf '%s' "$OUT" | head -5)"; fi
}
# ok_case <case> : --check exits 0 and prints no errors
ok_case() { reset "$1"; run "$1" --check; expect_rc "$1" 0; }
# no_out <case> <needle> : output must NOT mention needle
no_out() { if printf '%s' "$OUT" | grep -qF -- "$2"; then fail "$1: output unexpectedly mentions '$2'"; else pass "$1: output free of '$2'"; fi; }

# --- valid corpus -----------------------------------------------------------
reset valid-current; run valid-current --check; expect_rc "valid-current --check" 0

reset valid; run valid --check; expect_rc "valid (stale README) --check" 1
expect_out "valid (stale README) --check" "README.md"
run valid --write; expect_rc "valid --write" 0
if cmp -s "$WORK/README.md" "$DATA/valid-expected/README.md"; then
  pass "valid --write: README matches expected byte-for-byte"
else
  fail "valid --write: README differs from valid-expected/README.md: $(diff "$WORK/README.md" "$DATA/valid-expected/README.md" | head -8)"
fi
cp "$WORK/README.md" "$TMP/after-first-write.md"
run valid --write; expect_rc "valid --write (2nd run)" 0
if cmp -s "$WORK/README.md" "$TMP/after-first-write.md"; then pass "valid --write idempotent"; else fail "valid --write not idempotent"; fi
run valid --check; expect_rc "valid --check after --write" 0
for needle in "Intro text kept verbatim." "Trailing notes | kept."; do
  if grep -qF -- "$needle" "$WORK/README.md"; then pass "text outside markers preserved: $needle"; else fail "text outside markers lost: $needle"; fi
done
exp="$DATA/valid-expected/README.md"
for needle in "superseded by 0003" "amended by 0003, 0004" 'Pipe \| title' 'a \| pipe' "[0001](0001-first-decision.md)"; do
  if grep -qF -- "$needle" "$exp" && grep -qF -- "$needle" "$WORK/README.md"; then pass "generated cell: $needle"; else fail "generated cell missing: $needle"; fi
done
# the fixture must not itself be mutated by --write
if grep -qF "stale" "$DATA/valid/README.md"; then pass "fixture left unmodified"; else fail "fixture valid/README.md was mutated"; fi

# --- error cases: exit 1, path:line: + specific message ----------------------
err_case missing-frontmatter 0002-second.md 1 "missing frontmatter"
err_case unterminated-frontmatter 0002-second.md 1 "unterminated frontmatter"
err_case unknown-key 0002-second.md 3 "unknown key"
err_case duplicate-key 0002-second.md 5 "duplicate key"
err_case bad-status 0002-second.md 2 "invalid status"
err_case superseded-no-by 0002-second.md 1 "superseded-by"
err_case supersededby-on-accepted 0002-second.md 3 "must be empty unless"
err_case supersedes-recip-a 0002-second.md 3 "reciprocity"   # A supersedes B, B not superseded
err_case supersedes-recip-b 0001-first.md 3 "reciprocity"    # B superseded-by A, A lacks supersedes
err_case list-nonexistent 0002-second.md 3 "nonexistent"
err_case self-reference 0002-second.md 3 "itself"
err_case list-leading-zero 0002-second.md 3 "write 1, not 0001"
err_case list-duplicate 0002-second.md 3 "duplicate element"
err_case list-malformed 0002-x.md 3 "inline integer list"
err_case list-malformed 0003-x.md 3 "inline integer list"
err_case list-malformed 0004-x.md 3 "inline integer list"
err_case duplicate-prefix 0002-other.md 1 "duplicate ADR number"
err_case h1-mismatch 0002-second.md 6 "does not match filename"
err_case missing-h1 0002-second.md 1 "missing H1"
err_case h1-nospace 0002-second.md 6 "malformed H1"
err_case h1-doubledash 0002-second.md 6 "malformed H1"
err_case missing-status 0002-second.md 1 "missing status"
if printf '%s' "$OUT" | grep -q Traceback; then fail "missing-status: traceback in output"; else pass "missing-status: no traceback"; fi
err_case h1-doublespace 0002-second.md 6 "malformed H1"
err_case h1-trailing-space 0002-second.md 6 "malformed H1"
err_case h1-empty-title 0002-second.md 6 "malformed H1"
err_case h1-dash-title 0002-second.md 6 "malformed H1"
err_case invalid-utf8 0002-second.md 1 "not valid UTF-8"
if printf '%s' "$OUT" | grep -q Traceback; then fail "invalid-utf8: traceback in output"; else pass "invalid-utf8: no traceback"; fi
err_case missing-summary 0002-second.md 1 "missing required key 'summary'"
err_case summary-plain 0002-second.md 3 "summary must use"
err_case summary-blank-line 0002-second.md 5 "blank line"
err_case summary-too-long 0002-second.md 3 "exceeds 400 characters"
err_case summary-401 0002-second.md 3 "exceeds 400 characters"
err_case legacy-status 0002-second.md 8 "legacy header bullet"
err_case legacy-date 0002-second.md 8 "legacy header bullet"
err_case bad-filename 0002_bad.md 1 "filename must be"
err_case crlf-adr 0002-second.md 1 "use LF line endings"
err_case crlf-readme README.md 1 "use LF line endings"
err_case size-1001 0002-second.md 1 "1000-line"
err_case markers-missing README.md 1 "marker"
err_case readme-quoted-marker README.md 3 "marker"
err_case readme-duplicate-marker README.md 6 "marker"

# --- valid edge cases -----------------------------------------------------------
ok_case valid-indented-rule   # '  ---' inside the summary is text, not a terminator
ok_case valid-bom             # leading UTF-8 BOM stripped; '# ADR-0002: Title' accepted
ok_case valid-blank-after-summary
ok_case valid-blank-before-key
ok_case valid-dotted-slug     # 0002-ui-v0.2.md
ok_case summary-400
ok_case size-400; no_out size-400 "0002-second.md"
# 401..1000 lines: warning on stderr, exit 0
for c in size-401 size-1000; do
  reset "$c"; run "$c" --check; expect_rc "$c" 0
  if printf '%s\n' "$OUT" | grep -F -- "$c/0002-second.md:1:" | grep -qF "400-line"; then
    pass "$c: warning '$c/0002-second.md:1: ... 400-line'"
  else fail "$c: missing 400-line warning; output: $(printf '%s' "$OUT" | head -5)"; fi
done
reset size-1000; run size-1000 --check; no_out size-1000 "1000-line"

# --- README marker errors: --write must not write, README byte-identical ----------
for c in invalid-utf8 readme-quoted-marker readme-duplicate-marker markers-missing crlf-readme; do
  reset "$c"; run "$c" --write; expect_rc "$c --write" 1
  if cmp -s "$WORK/README.md" "$DATA/$c/README.md"; then pass "$c --write: README byte-identical"; else fail "$c --write modified README"; fi
done

# --- stale README: check fails, write fixes, check passes -------------------
reset stale-readme; run stale-readme --check
expect_rc "stale-readme --check" 1; expect_out "stale-readme --check" "stale-readme/README.md:1:"; expect_out "stale-readme --check" "stale"
run stale-readme --write; expect_rc "stale-readme --write" 0
run stale-readme --check; expect_rc "stale-readme --check after --write" 0

# --- --write with validation errors leaves README untouched -----------------
reset bad-status; run bad-status --write
expect_rc "bad-status --write" 1
expect_out "bad-status --write" "bad-status/0002-second.md:2:"
if cmp -s "$WORK/README.md" "$DATA/bad-status/README.md"; then pass "bad-status --write: README unchanged"; else fail "bad-status --write modified README"; fi

echo
if [ "$FAILURES" -eq 0 ]; then echo "adr-index tests: all passed"; else echo "adr-index tests: $FAILURES failure(s)"; exit 1; fi
