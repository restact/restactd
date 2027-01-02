#!/usr/bin/env bash
# Contract test for scripts/check-wit-contract.sh (restact#374). Works on a throwaway copy of wit/:
#   a comment or blank-line edit        -> passes
#   a declaration edit                  -> fails
#   a new or removed wit file           -> fails until re-blessed
#   --update after a change             -> passes again
# Byte-freeze (ADR-0116 adoption), driven by these overrides so the real tree never matters:
#   WIT_ADR=<file>          the ADR whose `Adoption:` line is checked
#   WIT_FREEZE_LOCK=<file>  the lock (default scripts/wit-freeze.lock)
#   WIT_FREEZE_ROOT=<dir>   the root the lock's repo-relative paths resolve against (default the repo root)
#   adoption placeholder / "not yet"    -> fails, naming the freeze step
#   missing or placeholder lock         -> fails
#   any byte change in any of the three world.wit copies -> fails, naming the file
#   --freeze then the check             -> passes; the lock lists exactly the three paths
#   an adoption line that is not a final release (a candidate, a date, no backticks) -> fails
#   no WIT digest on the line under it  -> fails
#   --freeze over a real lock, with no lock, or with a missing copy -> refused, lock unchanged
set -u
here="$(cd "$(dirname "$0")" && pwd)"
chk="$here/check-wit-contract.sh"
root="$(cd "$here/.." && pwd)"
tmp="$(mktemp -d "${TMPDIR:-/tmp}/check-wit-contract-selftest.XXXXXX")"
trap 'rm -rf "$tmp"' EXIT
fail=0
sha() { if command -v sha256sum >/dev/null 2>&1; then sha256sum | cut -d' ' -f1; else shasum -a 256 | cut -d' ' -f1; fi; }
ph='PENDING: run scripts/check-wit-contract.sh --freeze at the 0.1.0 tag (ADR-0116)'
ok()  { echo "ok   - $1"; }
bad() { echo "FAIL - $1"; fail=1; }

[ -x "$chk" ] || { echo "FAIL - $chk is missing or not executable"; exit 1; }

mkdir "$tmp/wit"
cp "$root"/wit/*.wit "$tmp/wit/"
# The declaration cases below run with an ADR that names the release and a lock matching a pristine tree copy, so the
# freeze checks stay out of their way (a later byte edit to $tmp/wit does not touch the frozen root).
three="wit/world.wit host/wit/world.wit sdk/rust/wit/world.wit"
mkroot() { # mkroot DIR: a pristine copy of the three world.wit files
  for f in $three; do mkdir -p "$1/$(dirname "$f")"; cp "$root/$f" "$1/$f"; done
}
mkroot "$tmp/froot"
# The digest of the frozen root's package, as notes.sh prints it.
digest_of() { (cd "$1/wit" && for f in *.wit; do printf '%s  %s\n' "$(sha < "$f")" "$f"; done) | sha; }
dg="$(digest_of "$tmp/froot")"
goodadr() { printf '# ADR\n\nAdoption: `v0.1.0`.\nWIT digest: `%s`.\n' "$dg" > "$1"; }
goodadr "$tmp/adr-good.md"
printf '%s\n' "$ph" > "$tmp/lock"
WIT_FREEZE_ROOT="$tmp/froot" WIT_FREEZE_LOCK="$tmp/lock" WIT_ADR="$tmp/adr-good.md" "$chk" --freeze >/dev/null 2>&1
run() { out="$(WIT_DIR="$tmp/wit" WIT_BASELINE="$tmp/baseline" WIT_FREEZE_ROOT="$tmp/froot" WIT_FREEZE_LOCK="$tmp/lock" WIT_ADR="$tmp/adr-good.md" "$chk" "$@" 2>&1)"; rc=$?; }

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

# ---- byte-freeze and adoption line ----
# fr [args]: run the gate against a fresh frozen root ($tmp/fr), lock ($tmp/fr.lock) and ADR ($adr).
adr="$tmp/adr.md"
fr() { out="$(WIT_DIR="$tmp/wit" WIT_BASELINE="$tmp/baseline" WIT_FREEZE_ROOT="$tmp/fr" WIT_FREEZE_LOCK="$tmp/fr.lock" WIT_ADR="$adr" "$chk" "$@" 2>&1)"; rc=$?; }
fresh() { rm -rf "$tmp/fr" "$tmp/fr.lock"; mkroot "$tmp/fr"; goodadr "$adr"; printf '%s\n' "$ph" > "$tmp/fr.lock"; fr --freeze; }
# frd: like fr, but the declaration check reads the frozen root's own wit/ (one file feeds both checks).
frd() { out="$(WIT_DIR="$tmp/fr/wit" WIT_BASELINE="$tmp/fr.base" WIT_FREEZE_ROOT="$tmp/fr" WIT_FREEZE_LOCK="$tmp/fr.lock" WIT_ADR="$adr" "$chk" "$@" 2>&1)"; rc=$?; }
setadr() { printf '# ADR\n\nAdoption: %s\nWIT digest: `%s`.\n' "$1" "$dg" > "$adr"; }
want() { # want DESC PATTERN: the last run failed and its text matches
  [ $rc -ne 0 ] && printf '%s' "$out" | grep -qiE "$2" && ok "$1" || bad "$1 (rc=$rc): $out"
}

fresh
fr; [ $rc -eq 0 ] && ok "an adoption line that names the release, with a matching lock, passes" || bad "adoption release + matching lock must pass: $out"
[ "$(wc -l < "$tmp/fr.lock" | tr -d ' ')" = 3 ] && ok "--freeze writes exactly three lines" || bad "lock must have three lines: $(cat "$tmp/fr.lock")"
for f in $three; do
  grep -qE "^[0-9a-f]{64}  $f\$" "$tmp/fr.lock" && ok "lock lists $f with its sha256" || bad "lock lacks $f: $(cat "$tmp/fr.lock")"
done
[ "$(cut -c1-64 "$tmp/fr.lock" | head -1)" = "$(sha < "$tmp/fr/wit/world.wit")" ] && ok "lock hash is the file's raw sha256" || bad "lock hash is not the raw sha256 of wit/world.wit"

printf '# ADR\n\nAdoption: not yet. The date goes here when it happens.\n' > "$adr"; fr
want "the old \"not yet\" adoption line fails, naming the freeze step" 'freeze step runs this gate fails on purpose'
printf '# ADR\n\nno adoption line at all\n' > "$adr"; fr
[ $rc -ne 0 ] && ok "a missing adoption line fails" || bad "a missing Adoption line must fail"

fresh; printf '%s\n' "$ph" > "$tmp/fr.lock"; fr
want "a placeholder lock fails, naming --freeze" 'still holds the PENDING placeholder.*--freeze'
fresh; rm "$tmp/fr.lock"; fr
want "a missing lock fails" 'freeze lock .* is missing'

# One character inside an existing // comment of wit/world.wit: the declaration check passes, the byte check fails.
fresh; frd --update
awk '!d && /\/\/ [a-z]/ {i=index($0,"// ")+3; $0=substr($0,1,i-1) (substr($0,i,1)=="Z"?"Y":"Z") substr($0,i+1); d=1} {print}' "$tmp/fr/wit/world.wit" > "$tmp/w.tmp" && mv "$tmp/w.tmp" "$tmp/fr/wit/world.wit"
cmp -s "$tmp/fr/wit/world.wit" "$root/wit/world.wit" && bad "the one-character comment edit changed nothing"
frd
want "a one-character edit inside a // comment fails (declarations unchanged), naming the file and the freeze" 'ERROR: wit/world\.wit changed: world\.wit is frozen'
case "$out" in *"declarations changed"*) bad "the comment edit must pass the declaration check";; *) ok "the comment edit passes the declaration check";; esac
fresh; awk 'NR==1 {print $0 " "; next} {print}' "$tmp/fr/wit/world.wit" > "$tmp/w.tmp" && mv "$tmp/w.tmp" "$tmp/fr/wit/world.wit"; fr
want "a trailing-whitespace edit to wit/world.wit fails" 'ERROR: wit/world\.wit changed'
fresh; printf '// edit\n' >> "$tmp/fr/host/wit/world.wit"; fr
want "an edit to only host/wit/world.wit fails, naming that copy" 'ERROR: host/wit/world\.wit changed'
fresh; printf '// edit\n' >> "$tmp/fr/sdk/rust/wit/world.wit"; fr
want "an edit to only sdk/rust/wit/world.wit fails, naming that copy" 'ERROR: sdk/rust/wit/world\.wit changed'

# The adoption line names a final release, and the line under it holds the WIT digest.
fresh
for a in '2026-12-31' '`v0.1.0-rc.4`.' 'v0.1.0.' '`v0.1.0`' '`0.1.0`.' '`v0.1`.' '`v0.1.0`. 2026-12-31'; do
  setadr "$a"; fr; want "adoption line '$a' fails, naming the release form" 'not .Adoption: .vX\.Y\.Z'
done
setadr '`v1.0.0`.'; fr; [ $rc -eq 0 ] && ok "another final release passes" || bad "Adoption: v1.0.0 must pass: $out"
for l in 'WIT digest: <the digest at the v0.1.0 tag>.' 'WIT digest: `abc`.' ''; do
  printf '# ADR\n\nAdoption: `v0.1.0`.\n%s\n' "$l" > "$adr"; fr
  want "digest line '$l' fails, naming the line" 'WIT digest'
done
printf '# ADR\n\nAdoption: `v0.1.0`.\n\nWIT digest: `%s`.\n' "$dg" > "$adr"; fr
want "a digest that is not on the next line fails" 'WIT digest'

# --freeze is once-only, over the placeholder, and all-or-nothing.
fresh; cp "$tmp/fr.lock" "$tmp/lock.keep"; fr --freeze
[ $rc -ne 0 ] && cmp -s "$tmp/fr.lock" "$tmp/lock.keep" && ok "--freeze over a real lock is refused and leaves it unchanged" || bad "re-freeze must be refused (rc=$rc): $out"
fresh; printf '// edit\n' >> "$tmp/fr/wit/world.wit"; fr --freeze
[ $rc -ne 0 ] && ok "re-freezing an edited world.wit is refused" || bad "re-freeze after edit must fail"
fresh; printf '%s\n' "$ph" > "$tmp/fr.lock"; good="$dg"; dg="$(printf '%064d' 0)"; setadr '`v0.1.0`.'; dg="$good"; fr --freeze
want "--freeze with a digest that is not the package's is refused, naming the digest" "WIT digest.*$good"
[ "$(cat "$tmp/fr.lock")" = "$ph" ] && ok "that refusal leaves the placeholder" || bad "a digest mismatch must not write the lock"
fresh; rm "$tmp/fr.lock"; fr --freeze
[ $rc -ne 0 ] && [ ! -e "$tmp/fr.lock" ] && ok "--freeze with no lock is refused" || bad "--freeze with no lock must be refused: $out"
fresh; printf '%s\n' "$ph" > "$tmp/fr.lock"; rm "$tmp/fr/host/wit/world.wit"; fr --freeze
[ $rc -ne 0 ] && [ "$(cat "$tmp/fr.lock")" = "$ph" ] && ok "--freeze with a missing copy fails without writing the lock" || bad "--freeze with a missing copy must fail and keep the placeholder: $out"

fresh; fr; [ $rc -eq 0 ] && ok "--freeze then the check passes" || bad "freeze then check: $out"

exit $fail
