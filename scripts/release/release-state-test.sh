#!/usr/bin/env bash
# Tests for scripts/release/release-state.sh (restact#485 T11, r2 finding 2).
#
#   release-state.sh [--require-draft] TAG        needs GH_REPO and GH_TOKEN in the environment (as gh does)
#   Asks `gh release view TAG --json isDraft`.
#     release not found     prints `absent`, exit 0       (--require-draft: exit 1)
#     found, isDraft true   prints `draft`, exit 0
#     found, isDraft false  exit 1, `release-state: <TAG> is already published`
#     any other error       exit 1, `release-state: ...` with gh's own message (never read as "absent")
#   A re-run must never touch a published release. Usage error: exit 2.
set -u
export LC_ALL=C
HERE="$(cd "$(dirname "$0")" && pwd)"
TMP="$(mktemp -d "${TMPDIR:-/tmp}/release-state-test.XXXXXX")"
trap 'rm -rf "$TMP"' EXIT
pass=0; fail=0
ok()  { pass=$((pass + 1)); printf 'ok   %s\n' "$1"; }
bad() { fail=$((fail + 1)); printf 'FAIL %s\n' "$1"; [ -n "${2:-}" ] && printf '     %s\n' "$2"; }

S="$HERE/release-state.sh"
if [ ! -x "$S" ]; then
  bad "scripts/release/release-state.sh exists and is executable"
  printf '\n%d passed, %d failed\n' "$pass" "$fail"; exit 1
fi

mkdir "$TMP/bin"
# A fake gh: MODE picks the answer; it logs its arguments.
cat > "$TMP/bin/gh" <<'GH'
#!/usr/bin/env bash
printf '%s\n' "$*" >> "$FAKE_LOG"
case "$MODE" in
  draft)     echo '{"isDraft":true}' ;;
  published) echo '{"isDraft":false}' ;;
  notfound)  echo 'release not found' >&2; exit 1 ;;
  ratelimit) echo 'HTTP 403: API rate limit exceeded' >&2; exit 1 ;;
  network)   echo 'error connecting to api.github.com' >&2; exit 1 ;;
  garbage)   echo 'not json' ;;
  empty)     : ;;
esac
GH
chmod +x "$TMP/bin/gh"

run() { # run MODE ARGS... : sets OUT ERR RC
  local mode="$1"; shift
  OUT="$(PATH="$TMP/bin:$PATH" MODE="$mode" FAKE_LOG="$TMP/log" GH_REPO=o/r GH_TOKEN=t "$S" "$@" 2>"$TMP/err")"; RC=$?
  ERR="$(cat "$TMP/err")"
}

run notfound v1.0.0
[ "$RC" -eq 0 ] && [ "$OUT" = absent ] && ok "not found: absent, exit 0" || bad "not found: absent, exit 0" "rc=$RC out=$OUT err=$ERR"
run draft v1.0.0
[ "$RC" -eq 0 ] && [ "$OUT" = draft ] && ok "a draft: draft, exit 0" || bad "a draft: draft, exit 0" "rc=$RC out=$OUT err=$ERR"
run published v1.0.0
[ "$RC" -eq 1 ] && [ -z "$OUT" ] && case "$ERR" in *"release-state: v1.0.0 is already published"*) true ;; *) false ;; esac && ok "published: exit 1, already published" || bad "published: exit 1, already published" "rc=$RC out=$OUT err=$ERR"
for m in ratelimit network garbage empty; do
  run "$m" v1.0.0
  if [ "$RC" -eq 1 ] && [ -z "$OUT" ] && [ -n "$ERR" ] && [ "$OUT" != absent ]; then ok "other error ($m): exit 1, never read as absent"; else bad "other error ($m): exit 1, never read as absent" "rc=$RC out=$OUT err=$ERR"; fi
done
run ratelimit v1.0.0
case "$ERR" in *"rate limit"*) ok "an API error surfaces gh's own message" ;; *) bad "an API error surfaces gh's own message" "$ERR" ;; esac
run draft --require-draft v1.0.0
[ "$RC" -eq 0 ] && [ "$OUT" = draft ] && ok "--require-draft: a draft passes" || bad "--require-draft: a draft passes" "rc=$RC out=$OUT err=$ERR"
for m in notfound published ratelimit; do
  run "$m" --require-draft v1.0.0
  [ "$RC" -eq 1 ] && [ -z "$OUT" ] && ok "--require-draft ($m): exit 1" || bad "--require-draft ($m): exit 1" "rc=$RC out=$OUT err=$ERR"
done
: > "$TMP/log"; run draft v1.0.0
grep -q 'release view v1.0.0 --json isDraft' "$TMP/log" && ok "asks gh release view TAG --json isDraft" || bad "asks gh release view TAG --json isDraft" "$(cat "$TMP/log")"
run draft; [ "$RC" -eq 2 ] && ok "no tag: usage, exit 2" || bad "no tag: usage, exit 2" "rc=$RC"
run draft --bogus v1.0.0; [ "$RC" -eq 2 ] && ok "an unknown flag: usage, exit 2" || bad "an unknown flag: usage, exit 2" "rc=$RC"
run draft 'v1; rm'; [ "$RC" -eq 2 ] && ok "a malformed tag: usage, exit 2" || bad "a malformed tag: usage, exit 2" "rc=$RC"

printf '\n%d passed, %d failed\n' "$pass" "$fail"
[ "$fail" -eq 0 ]
