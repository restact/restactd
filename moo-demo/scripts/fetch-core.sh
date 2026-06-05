#!/usr/bin/env bash
# Fetch the LambdaCore database used to seed the REST/ACT MOO demo.
# The DB is a build input, not committed (see moo-demo/.gitignore + core/README.md).
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
OUT="$ROOT/core/LambdaCore.db"
URL="https://raw.githubusercontent.com/SevenEcks/LambdaMOO/master/LambdaCore-latest.db"
WANT_SHA="e453a0d4f837db9969e2fa00250c3a58aafcf0d843d96495c1dd81924ebf4747"

mkdir -p "$ROOT/core"
if [ -f "$OUT" ] && shasum -a 256 "$OUT" | grep -q "$WANT_SHA"; then
  echo "core DB already present + verified: $OUT"
  exit 0
fi

echo "fetching LambdaCore.db from $URL ..."
curl -sSL -o "$OUT" "$URL"

head -1 "$OUT" | grep -q "LambdaMOO Database" || {
  echo "ERROR: downloaded file is not a LambdaMOO database (got: $(head -c 60 "$OUT"))" >&2
  exit 1
}
GOT_SHA="$(shasum -a 256 "$OUT" | cut -d' ' -f1)"
echo "fetched $(stat -f%z "$OUT") bytes, sha256=$GOT_SHA"
[ "$GOT_SHA" = "$WANT_SHA" ] || echo "WARN: sha256 differs from recorded ($WANT_SHA) — mirror may have updated."
echo "ok: $OUT"
