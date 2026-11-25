#!/usr/bin/env bash
# Contract test for scripts/check-wit-contract.sh (restact#374). Works on a throwaway copy of wit/:
#   a comment or blank-line edit        -> passes
#   a declaration edit                  -> fails
#   a new or removed wit file           -> fails until re-blessed
#   --update after a change             -> passes again
set -u
here="$(cd "$(dirname "$0")" && pwd)"
chk="$here/check-wit-contract.sh"
root="$(cd "$here/.." && pwd)"
tmp="$(mktemp -d "${TMPDIR:-/tmp}/check-wit-contract-selftest.XXXXXX")"
trap 'rm -rf "$tmp"' EXIT
fail=0
ok()  { echo "ok   - $1"; }
bad() { echo "FAIL - $1"; fail=1; }

[ -x "$chk" ] || { echo "FAIL - $chk is missing or not executable"; exit 1; }

mkdir "$tmp/wit"
cp "$root"/wit/*.wit "$tmp/wit/"
run() { out="$(WIT_DIR="$tmp/wit" WIT_BASELINE="$tmp/baseline" "$chk" "$@" 2>&1)"; rc=$?; }

run --update;  [ $rc -eq 0 ] && ok "bless a baseline" || bad "bless a baseline: $out"
run;           [ $rc -eq 0 ] && ok "unchanged wit/ passes" || bad "unchanged wit/ passes: $out"

printf '\n// a new comment line\n\n' >> "$tmp/wit/world.wit"
# perl, not sed: GNU's `sed -i '0,/re/...'` is a usage error on macOS, which left this case untested there.
perl -0pi -e 's{^( *[a-z].*)$}{$1  // trailing note}m' "$tmp/wit/world.wit"
grep -q '// trailing note' "$tmp/wit/world.wit" || bad "the trailing comment was not added"
run;           [ $rc -eq 0 ] && ok "comment and blank-line edits pass" || bad "comment edits pass: $out"

printf 'interface sneaky { f: func(); }\n' >> "$tmp/wit/world.wit"
run;           [ $rc -ne 0 ] && ok "a declaration edit fails" || bad "a declaration edit must fail"
case "$out" in *--update*) ok "the failure says how to re-bless";; *) bad "failure text lacks the re-bless hint: $out";; esac
run --update;  run; [ $rc -eq 0 ] && ok "re-blessed declaration passes" || bad "re-bless: $out"

printf 'interface extra { g: func(); }\n' > "$tmp/wit/extra.wit"
run;           [ $rc -ne 0 ] && ok "a new wit file fails until re-blessed" || bad "a new file must fail"
rm "$tmp/wit/extra.wit"; rm "$tmp/wit/event.wit"
run;           [ $rc -ne 0 ] && ok "a removed wit file fails" || bad "a removed file must fail"

cp "$root/wit/world.wit" "$tmp/wit/world.wit"; printf '/* block */\n' >> "$tmp/wit/world.wit"
run --update; run
[ $rc -ne 0 ] && ok "a block comment is refused even when blessed" || bad "a /* block comment must fail the gate"
cp "$root/wit/world.wit" "$tmp/wit/world.wit"; cp "$root"/wit/event.wit "$tmp/wit/"
run --update

run_missing() { out="$(WIT_DIR="$tmp/wit" WIT_BASELINE="$tmp/none" "$chk" 2>&1)"; rc=$?; }
run_missing;   [ $rc -ne 0 ] && ok "a missing baseline fails closed" || bad "missing baseline must fail"

exit $fail
