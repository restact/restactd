#!/usr/bin/env bash
# discover.sh — fetch and summarize a REST:ACT server's discovery document.
#
#   discover.sh <base-url>          # summary (needs python3; falls back to raw)
#   discover.sh <base-url> --raw    # the raw JSON
#
# Exit: 0 ok, 1 unreachable / not a REST:ACT server.
set -euo pipefail

BASE="${1:?usage: discover.sh <base-url> [--raw]}"
BASE="${BASE%/}"
MODE="${2:-}"

if ! doc="$(curl -fsS --max-time 15 "$BASE/.well-known/restact")"; then
  echo "error: no discovery document at $BASE/.well-known/restact — not reachable, or not a REST:ACT server" >&2
  exit 1
fi

if [ "$MODE" = "--raw" ] || ! command -v python3 >/dev/null 2>&1; then
  printf '%s\n' "$doc"
  exit 0
fi

tmp="$(mktemp)"
trap 'rm -f "$tmp"' EXIT
printf '%s' "$doc" >"$tmp"

python3 - "$tmp" <<'PY'
import json, sys

with open(sys.argv[1]) as fh:
    doc = json.load(fh)
svc = doc.get("service", {})
verbs = doc.get("verbs", [])

print(f'service version        : {svc.get("version")}')
print(f'consistency            : {svc.get("consistency")}')
print(f'objectBinding          : {svc.get("objectBinding")}')
print(f'accessorDispatch       : {svc.get("accessorDispatch")}')
print(f'lifecycleHooks         : {svc.get("lifecycleHooks")}')
print(f'acceptedSourceLanguages: {", ".join(svc.get("acceptedSourceLanguages", []))}')
feats = sorted(svc.get("features", []))
print(f"features ({len(feats)}):")
for f in feats:
    print(f"  - {f}")
print(f"verbs ({len(verbs)}):")
for entry in verbs[:40]:
    v = entry.get("verb", {})
    lang = v.get("sourceMediaType", "")
    extra = f" [{lang}]" if lang and lang != "application/wasm" else ""
    print(f'  - {entry.get("route")} ({v.get("kind", "?")}, {v.get("binding", "?")}){extra}')
if len(verbs) > 40:
    print(f"  … and {len(verbs) - 40} more (use --raw for the full document)")
PY
