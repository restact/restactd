#!/usr/bin/env bash
# Guard the WIT contract (restact#374, ADR-0116). Three checks, in order:
#   1. Declarations: comment and blank-line edits pass this one, any declaration change, added or
#      removed file fails until re-blessed on purpose with `scripts/check-wit-contract.sh --update`
#      (the baseline holds one sha256 per file of the text with `//` comments and blank lines stripped).
#   2. The ADR-0116 adoption line must name a final release ("Adoption: `vX.Y.Z`."), with the WIT digest on the line under it.
#   3. The byte freeze: scripts/wit-freeze.lock holds the raw sha256 of wit/world.wit, host/wit/world.wit
#      and sdk/rust/wit/world.wit; any byte change in any copy fails, comments and whitespace included.
# The freeze step, at the 0.1.0 tag (the first tag without `-rc`), fills in the WIT digest and runs `scripts/check-wit-contract.sh --freeze` to write the
# lock. Until then checks 2 and 3 fail on purpose, which is the merge guard for the freeze change.
# Overrides: WIT_DIR, WIT_BASELINE, WIT_ADR (the ADR file), WIT_FREEZE_LOCK, WIT_FREEZE_ROOT (the root the
# lock's repo-relative paths resolve against, default the repo root).
set -eu
here="$(cd "$(dirname "$0")" && pwd)"
dir="${WIT_DIR:-$here/../wit}"
base="${WIT_BASELINE:-$dir/.contract-baseline}"
repo="$(cd "$here/.." && pwd)"
adr="${WIT_ADR:-$repo/spec/decisions/0116-wit-freeze-scope.md}"
lock="${WIT_FREEZE_LOCK:-$here/wit-freeze.lock}"
froot="${WIT_FREEZE_ROOT:-$repo}"
frozen="wit/world.wit host/wit/world.wit sdk/rust/wit/world.wit"

sha256() { # raw sha256 of a file, on GNU and macOS
  if command -v sha256sum >/dev/null 2>&1; then sha256sum "$1" | cut -d' ' -f1; else shasum -a 256 "$1" | cut -d' ' -f1; fi
}

sha256stdin() { # raw sha256 of stdin
  if command -v sha256sum >/dev/null 2>&1; then sha256sum | cut -d' ' -f1; else shasum -a 256 | cut -d' ' -f1; fi
}

digest() { # one "<sha256>  <name>" line per wit file
  for f in "$dir"/*.wit; do
    printf '%s  %s\n' "$(sed -e 's,//.*$,,' -e 's/[[:space:]]*$//' "$f" | sed -e '/^[[:space:]]*$/d' | sha256stdin)" "$(basename "$f")"
  done
}

if [ "${1:-}" = "--freeze" ]; then
  # The lock is written once, at adoption, over the PENDING placeholder; it is never re-frozen.
  if [ ! -f "$lock" ]; then
    echo "ERROR: --freeze refused: the freeze lock $lock is missing. The lock is written once, at adoption, by --freeze over the PENDING placeholder; restore it from git."
    exit 1
  fi
  if [ "$(wc -l < "$lock" | tr -d ' ')" != 1 ] || ! grep -qE '^PENDING:' "$lock"; then
    echo "ERROR: --freeze refused: $lock is not the PENDING placeholder, so world.wit is already frozen (ADR-0116). Restore the lock from git; never re-freeze an edited world.wit."
    exit 1
  fi
  pkg="$(cd "$froot/wit" && export LC_ALL=C && for f in *.wit; do printf '%s  %s\n' "$(sha256 "$f")" "$f"; done | sha256stdin)"
  if ! grep -qxF "WIT digest: \`$pkg\`." "$adr"; then
    echo "ERROR: --freeze refused: $adr must say \"WIT digest: \`$pkg\`.\" under its adoption line; the lock was not written."
    exit 1
  fi
  out=""
  for f in $frozen; do
    h="$(sha256 "$froot/$f" 2>/dev/null)" && [ -n "$h" ] || { echo "ERROR: --freeze refused: cannot hash $froot/$f; the lock was not written."; exit 1; }
    out="$out$h  $f
"
  done
  printf '%s' "$out" > "$lock"
  echo "froze 3 world.wit file(s) into $lock"
  exit 0
fi

# A block comment would defeat the `//` strip (declarations could hide inside one), so refuse it.
if grep -n '/\*' "$dir"/*.wit; then
  echo "ERROR: block comments (/* */) are not allowed in wit/*.wit; use // comments"
  exit 1
fi

if [ "${1:-}" = "--update" ]; then
  digest > "$base"
  echo "blessed $(wc -l < "$base" | tr -d ' ') wit file(s) into $base"
  exit 0
fi

[ -f "$base" ] || { echo "ERROR: $base is missing; bless the contract with: scripts/check-wit-contract.sh --update"; exit 1; }
if diff -u "$base" <(digest); then
  echo "WIT contract unchanged ($(wc -l < "$base" | tr -d ' ') files; comments and blank lines ignored)"
else
  echo "ERROR: the WIT declarations changed (see the diff above). Comment edits pass this check but every wit/ change needs a maintainer's approval (ADR-0116)."
  echo "       Re-bless only a declaration change a maintainer approved, with: scripts/check-wit-contract.sh --update"
  exit 1
fi

# ---- adoption line ----
freezemsg="Until the freeze step runs this gate fails on purpose (the merge guard), so the freeze change cannot merge before the 0.1.0 tag. The freeze step fills in the WIT digest under the ADR-0116 adoption line and runs: scripts/check-wit-contract.sh --freeze"
two="$(grep -A1 -E '^Adoption: ' "$adr" 2>/dev/null | head -2 || true)"
line="$(printf '%s\n' "$two" | sed -n 1p)"; next="$(printf '%s\n' "$two" | sed -n 2p)"
if ! printf '%s\n' "$line" | grep -qE '^Adoption: `v[0-9]+\.[0-9]+\.[0-9]+`\.$'; then
  echo "ERROR: the adoption line in $adr is \"$line\", not \"Adoption: \`vX.Y.Z\`.\" with a final release. $freezemsg"
  exit 1
fi
if ! printf '%s\n' "$next" | grep -qE '^WIT digest: `[0-9a-f]{64}`\.$'; then
  echo "ERROR: the line under the adoption line in $adr is \"$next\", not \"WIT digest: \`<64 hex digits>\`.\". $freezemsg"
  exit 1
fi
d="${line#Adoption: }"; d="${d%.}"

# ---- byte freeze ----
[ -f "$lock" ] || { echo "ERROR: the freeze lock $lock is missing. The lock is written once, at adoption, by --freeze over the PENDING placeholder; after that, restore it from git."; exit 1; }
if grep -q '^PENDING:' "$lock"; then
  echo "ERROR: the freeze lock $lock still holds the PENDING placeholder. The lock is written once, at adoption, by: scripts/check-wit-contract.sh --freeze"
  exit 1
fi
if grep -qvE '^[0-9a-f]{64}  [^ ]+$' "$lock" || [ ! -s "$lock" ]; then
  echo "ERROR: the freeze lock $lock is malformed; restore it from git (it is written once, at adoption, by --freeze)."
  exit 1
fi
rc=0
for f in $frozen; do
  want="$(grep -E "^[0-9a-f]{64}  $f\$" "$lock" | head -1 | cut -c1-64 || true)"
  if [ -z "$want" ]; then echo "ERROR: $lock does not list $f; restore the lock from git."; rc=1; continue; fi
  if [ ! -f "$froot/$f" ] || [ "$(sha256 "$froot/$f")" != "$want" ]; then
    echo "ERROR: $f changed: world.wit is frozen (ADR-0116); not even a comment or whitespace edit is allowed. An addition is a new function on an interface outside world.wit, a new interface, or a new file, behind a feature token; a breaking change needs a new package version."
    rc=1
  fi
done
[ "$rc" -eq 0 ] || exit 1
echo "WIT byte freeze holds (3 world.wit copies match $lock; adoption $d)"
