#!/usr/bin/env bash
# Seed the project's docs into a RUNNING host entirely over the REST:ACT API
# (the dogfooding path; the host can also do this at startup via bootstrap_docs).
# For each page in the list below it PUTs the markdown as object data at /v1/docs/<name>, then
# uploads the markdown renderer on docs:renderHTML. Afterwards:
#   GET /v1/docs/architecture            -> {"document": "...", "title": "..."}
#   GET /v1/docs/architecture:renderHTML -> text/html (rendered by the verb)
#
# Usage: ./scripts/seed-docs.sh            (host on http://localhost:8080, or :$RESTACT_TEST_PORT)
#        RESTACT_BASE_URL=https://host ./scripts/seed-docs.sh
# Note: data persists across restarts only when the host runs with
# RESTACT_DATA_DIR set; otherwise re-run after each restart.
set -euo pipefail
cd "$(dirname "$0")/.."

B="${RESTACT_BASE_URL:-http://localhost:${RESTACT_TEST_PORT:-8080}}"
RH="examples/render-html/target/wasm32-wasip1/release/render_html.wasm"

if [ ! -f "$RH" ]; then
  echo "==> renderer not built; building examples/render-html"
  ( cd examples/render-html && cargo component build --release )
fi

echo "==> deploying docs:renderHTML (function, produces=text/html)"
curl -fsS -X POST --data-binary @"$RH" \
  "$B/v1/modules?verb=docs:renderHTML&kind=function&produces=text/html&exec=public" >/dev/null
echo "    deployed"

# The pages seeded: the same list as SEEDED_DOCS in host/src/bootstrap.rs, which is the
# source of truth (a test fails when they differ). Other docs/*.md files are never seeded.
for name in README architecture authoring-verbs building-applications cli configuration development http-api; do
  f="docs/$name.md"
  [ -f "$f" ] || continue
  # JSON-encode the markdown + a title (first H1, else the file stem) and PUT it.
  python3 - "$f" "$name" "$B" <<'PY'
import json, sys, urllib.request
path, name, base = sys.argv[1:4]
md = open(path, encoding="utf-8").read()
title = next((l[2:].strip() + " — REST:ACT" for l in md.splitlines() if l.startswith("# ")),
             name + " — REST:ACT")
body = json.dumps({"document": md, "title": title}).encode()
req = urllib.request.Request(f"{base}/v1/docs/{name}", data=body, method="PUT",
                             headers={"Content-Type": "application/json"})
urllib.request.urlopen(req)
print(f"    seeded docs/{name}")
PY
done

echo "==> done. Try: $B/v1/docs/architecture  and  $B/docs.html (with RESTACT_BUILTIN_SITE=1)"
