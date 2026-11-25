#!/usr/bin/env bash
# verify-discovery.sh — validate a LIVE server's discovery document against the
# vendored x-restact extension schema (references/check_discovery.py).
#
#   verify-discovery.sh <base-url>     (the base may carry a path, e.g. https://h.example/restact)
#
# Requires python3 with `jsonschema` >= 4.18 (pip install jsonschema).
# Exit: 0 valid, 1 invalid/unreachable, 2 skipped (missing python3/jsonschema).
set -euo pipefail

BASE="${1:?usage: verify-discovery.sh <base-url>}"
BASE="${BASE%/}"   # the path is appended as text, so a prefix survives
DIR="$(cd "$(dirname "$0")" && pwd)"
CHECKER="$DIR/../references/check_discovery.py"

if ! command -v python3 >/dev/null 2>&1; then
  echo "skip: python3 not found — cannot validate the discovery document" >&2
  exit 2
fi
if ! python3 -c 'import jsonschema, referencing' >/dev/null 2>&1; then
  echo "skip: python packages missing — pip install 'jsonschema>=4.18'" >&2
  exit 2
fi

curl -fsS --max-time 15 "$BASE/.well-known/restact" | python3 "$CHECKER"
