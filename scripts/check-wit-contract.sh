#!/usr/bin/env bash
# Guard the WIT contract (restact#374). The gate checks declarations: comment and blank-line
# edits pass it but still need a maintainer's approval (ADR-0116). Any change to a declaration, and any
# added or removed file, must be re-blessed on purpose:
#   scripts/check-wit-contract.sh --update
# Re-bless only for a change a maintainer approved. The baseline holds one sha256 per file of the text
# with `//` comments (including `///`) and blank lines stripped.
set -eu
here="$(cd "$(dirname "$0")" && pwd)"
dir="${WIT_DIR:-$here/../wit}"
base="${WIT_BASELINE:-$dir/.contract-baseline}"

digest() { # one "<sha256>  <name>" line per wit file
  for f in "$dir"/*.wit; do
    printf '%s  %s\n' "$(sed -e 's,//.*$,,' -e 's/[[:space:]]*$//' "$f" | sed -e '/^[[:space:]]*$/d' | sha256sum | cut -d' ' -f1)" "$(basename "$f")"
  done
}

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
  echo "ERROR: the WIT declarations changed (see the diff above). Comment edits pass this gate but every wit/ change needs a maintainer's approval (ADR-0116)."
  echo "       Re-bless only a declaration change a maintainer approved, with: scripts/check-wit-contract.sh --update"
  exit 1
fi
