#!/usr/bin/env bash
# Offline self-test for scripts/ci/check-pins-current.sh.
#
# Contract of the script under test:
#   check-pins-current.sh [--root DIR] [--align DIR]
#     --root   checkout to read pins from (default: the repo root)
#     --align  a second checkout; also print the shared pins whose versions differ
#   Reads exact pins from DIR/mise.toml (`name = "X.Y.Z"` and `name = { version = "X.Y.Z", ... }`, skipping
#   floating ones like node = "24") and from `tool: name@X.Y.Z` lines in DIR/.github/workflows/*.yml.
#   For each pin it finds the NEWEST version past its cooldown (patch 3 days, minor 5, major 7, counted from
#   publish to "now", classified by the bump from the pin; yanked, draft and prerelease versions never count)
#   and prints one line, only when that is newer than the pin:
#       BEHIND <tool> <pin> -> <version>
#   With --align it also prints, for a tool pinned in both checkouts at different versions:
#       DIFF <tool> <this-root-version> <align-version>
#   Informational: exit 0 whether or not anything is behind. Never opens issues or PRs.
#   Offline mode: RESTACT_PINS_FIXTURES=<dir> replaces every network call with recorded registry responses,
#   crates.io/<crate>.json, npm/<pkg>.json (packument), github/<owner>__<repo>.json (releases list);
#   RESTACT_PINS_NOW=<ISO-8601 UTC> fixes the clock. In this mode no curl/gh/wget may be invoked.
# Fixtures live in scripts/fixtures/pins/ (tree-a: pnpm 12.11.2; tree-b: pnpm 12.14.0).
set -u
here="$(cd "$(dirname "$0")" && pwd)"
script="$here/check-pins-current.sh"
fx="$(cd "$here/../fixtures/pins" && pwd)"
tmp="$(mktemp -d "${TMPDIR:-/tmp}/test-pins-current.XXXXXX")"
trap 'rm -rf "$tmp"' EXIT
fail=0
ok()  { echo "ok   - $1"; }
bad() { echo "FAIL - $1"; fail=1; }

[ -x "$script" ] || { echo "FAIL - $script is missing or not executable"; exit 1; }

# Network tripwires: any of these on PATH records the call and fails.
mkdir -p "$tmp/bin"
for c in curl wget gh; do
  printf '#!/bin/sh\necho "$0 $*" >> "%s/netcall"\nexit 7\n' "$tmp" > "$tmp/bin/$c"; chmod +x "$tmp/bin/$c"
done
run() { # args...
  OUT="$(PATH="$tmp/bin:$PATH" RESTACT_PINS_FIXTURES="$fx/registry" RESTACT_PINS_NOW=2026-10-28T12:00:00Z "$script" "$@" 2>"$tmp/err")"; RC=$?
}
has()  { printf '%s\n' "$OUT" | grep -qE "$1"; }

run --root "$fx/tree-a"
[ "$RC" -eq 0 ] && ok "exit 0 even though pins are behind (informational)" || bad "wanted exit 0, got $RC: $(head -3 "$tmp/err")"
has '^BEHIND pnpm 12\.11\.2 -> 12\.14\.0$' && ok "pnpm: newest past-cooldown minor 12.14.0 reported" || bad "pnpm line missing/wrong: $OUT"
# Tiers are told apart by age: a 4-day-old version is past the patch tier (3) but inside the minor (5) and major (7) ones.
printf '%s\n' "$OUT" | grep -q '12\.15\.0' && bad "12.15.0 (minor, 4 days old) is inside the 5-day minor cooldown and must not be reported" || ok "pnpm: 12.15.0 (4 days) inside the 5-day minor cooldown not reported"
printf '%s\n' "$OUT" | grep -q '13\.0\.0'  && bad "13.0.0 (major, 6 days old) is inside the 7-day cooldown and must not be reported" || ok "pnpm: 13.0.0 (6 days) inside the 7-day major cooldown not reported"
has '^BEHIND cargo-component 0\.21\.1 -> 0\.21\.2$' && ok "cargo-component (workflow tool: pin): patch 4 days old, past the 3-day patch tier, reported" || bad "cargo-component line missing/wrong (a 4-day-old patch must be reported): $OUT"
printf '%s\n' "$OUT" | grep -qE 'cargo-deny' && bad "cargo-deny: 0.19.9 is 1 day old and 0.19.10 is yanked; nothing may be reported: $OUT" || ok "cargo-deny: in-cooldown patch and yanked version not reported"
has '^BEHIND cargo-nextest 0\.9\.148 -> 0\.9\.150$' && ok "cargo-nextest: an aqua:owner/repo/name key in mise.toml is looked up as cargo-nextest" || bad "cargo-nextest line missing/wrong (backend key not mapped to its tool name): $OUT"
printf '%s\n' "$OUT" | grep -qE 'gitleaks|8\.31' && bad "gitleaks pin equals the newest release (the rc is a prerelease): must be clean: $OUT" || ok "gitleaks: equal pin clean, prerelease ignored"
# cargo-about is pinned under a github backend key with a mixed-case owner; it is looked up on crates.io as cargo-about.
has '^BEHIND cargo-about 0\.9\.1 -> 0\.9\.2$' && ok "cargo-about (github:EmbarkStudios/cargo-about key): newest past-cooldown patch 0.9.2 reported" || bad "cargo-about line missing/wrong: $OUT"
printf '%s\n' "$OUT" | grep -q '0\.9\.3' && bad "cargo-about 0.9.3 is 1 day old, inside the patch cooldown: $OUT" || ok "cargo-about: in-cooldown 0.9.3 not reported"
printf '%s\n' "$OUT" | grep -qE 'shellcheck' && bad "shellcheck is current: $OUT" || ok "shellcheck: current pin clean"
printf '%s\n' "$OUT" | grep -qE '^node|node ' && bad "node = \"24\" is floating, not an exact pin: $OUT" || ok "floating node pin skipped"
printf '%s\n' "$OUT" | grep -q '^DIFF' && bad "DIFF lines without --align: $OUT" || ok "no DIFF lines without --align"
[ ! -e "$tmp/netcall" ] && ok "offline: no curl/wget/gh invoked" || bad "network tool invoked: $(cat "$tmp/netcall")"

run --root "$fx/tree-b"
printf '%s\n' "$OUT" | grep -q 'pnpm' && bad "tree-b pins pnpm 12.14.0 == newest eligible; must be clean: $OUT" || ok "equal pnpm pin clean"

run --root "$fx/tree-a" --align "$fx/tree-b"
has '^DIFF cargo-about 0\.9\.1 0\.9\.2$' && ok "--align: a github-backend pin is compared under its tool name" || bad "DIFF cargo-about line missing/wrong: $OUT"
has '^DIFF pnpm 12\.11\.2 12\.14\.0$' && ok "--align: differing shared pin printed (pnpm)" || bad "DIFF pnpm line missing/wrong: $OUT"
printf '%s\n' "$OUT" | grep -E '^DIFF' | grep -qE 'gitleaks|shellcheck|cargo-deny|cargo-component' && bad "--align printed an agreeing pin as DIFF: $OUT" || ok "--align: agreeing pins not printed"
has '^BEHIND pnpm' && ok "--align still prints BEHIND lines" || bad "BEHIND lost under --align: $OUT"

run --root "$fx/tree-a" --align "$tmp/does-not-exist"
[ "$RC" -ne 0 ] && ok "--align with a missing directory: usage error, non-zero" || bad "missing --align dir must fail, got exit 0"

# A failed registry lookup is reported on STDOUT, so the report file (and the tracking issue) can tell
# "nothing is behind" from "could not check". tree-c pins a tool with no recorded registry response.
run --root "$fx/tree-c"
[ "$RC" -eq 0 ] && ok "a failed lookup still exits 0" || bad "failed lookup: wanted exit 0, got $RC"
has '^SKIPPED cargo-no-such-tool .+' && ok "failed lookup prints 'SKIPPED <tool> <reason>' on stdout" || bad "no SKIPPED line on stdout for the failed lookup; stdout: [$OUT] stderr: $(head -2 "$tmp/err" | tr '\n' '|')"
has '^SKIPPED gitleaks' && bad "gitleaks lookup succeeded and must not be SKIPPED: $OUT" || ok "a pin whose lookup succeeded is not SKIPPED"

exit "$fail"
