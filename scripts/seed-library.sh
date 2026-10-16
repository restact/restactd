#!/usr/bin/env bash
# Seed the tabularasa book-library demo into a RUNNING host, entirely over the REST/ACT API
# (ADR-0056, demo/tabularasa). It:
#   1. preflights discovery for the JavaScript tier + the `presentation-verbs` feature,
#   2. PUTs the `library` object (title + a denormalized `books` index) and one
#      `library/book/<id>` object per book (real nouns, for drill-down),
#   3. deploys the presentation + data verbs as untrusted JavaScript:
#        library:homeView         (function, application/vnd.restact.ui+json) — grid of cards
#        library/book/{id}:detailView (function, UI)                          — field list
#        library:addBookView      (function, UI)                              — an add form
#        library:addBook          (action, application/json)                  — the mutation
#
# Then open the tabularasa client at http://127.0.0.1:8080/app (run `tabularasa`, not the
# stock host, so /app is served). Idempotent: re-running converges (PUT merges object data;
# a re-deploy replaces the verb source via PUT .../code).
#
# Usage: ./scripts/seed-library.sh                         (host on http://localhost:8080, or :$RESTACT_TEST_PORT)
#        RESTACT_BASE_URL=https://host ./scripts/seed-library.sh
# Data persists across restarts only when the host runs with RESTACT_DATA_DIR set.
set -euo pipefail
cd "$(dirname "$0")/.."

B="${RESTACT_BASE_URL:-http://localhost:${RESTACT_TEST_PORT:-8080}}"
V="demo/tabularasa/verbs"
# Percent-encoded media types: a literal `+` in a query value decodes to a space
# (serde_urlencoded), so `application/vnd.restact.ui+json` MUST be encoded here.
UIJSON="application%2Fvnd.restact.ui%2Bjson"
JSONCT="application%2Fjson"

# ---- 1. preflight -----------------------------------------------------------------------
echo "==> preflight: $B/.well-known/restact"
disc="$(curl -fsS "$B/.well-known/restact")" || { echo "ERROR: cannot reach the host at $B"; exit 1; }
python3 - "$disc" <<'PY'
import json, sys
d = json.loads(sys.argv[1])
svc = d.get("service", {})
feats = set(svc.get("features", []))
langs = set(svc.get("acceptedSourceLanguages", []))
missing = []
if "text/javascript" not in langs:
    missing.append("the JavaScript tier (build it: scripts/build-js-runner.sh, then restart)")
if "presentation-verbs" not in feats:
    missing.append("the 'presentation-verbs' feature (rebuild the host on this branch)")
if missing:
    print("ERROR: this host is missing:")
    for m in missing:
        print("  - " + m)
    sys.exit(1)
print("    ok: JavaScript tier + presentation-verbs advertised")
PY

# ---- 2. object data ---------------------------------------------------------------------
echo "==> seeding library objects"
python3 - "$B" <<'PY'
import json, sys, urllib.request
base = sys.argv[1]
BOOKS = [
    {"id":"dune",                 "title":"Dune",                       "author":"Frank Herbert",     "series":"Dune",         "year":"1965","pages":"412"},
    {"id":"dune-messiah",         "title":"Dune Messiah",               "author":"Frank Herbert",     "series":"Dune",         "year":"1969","pages":"256"},
    {"id":"foundation",           "title":"Foundation",                 "author":"Isaac Asimov",      "series":"Foundation",   "year":"1951","pages":"244"},
    {"id":"foundation-and-empire","title":"Foundation and Empire",      "author":"Isaac Asimov",      "series":"Foundation",   "year":"1952","pages":"247"},
    {"id":"neuromancer",          "title":"Neuromancer",                "author":"William Gibson",    "series":"Sprawl",       "year":"1984","pages":"271"},
    {"id":"left-hand-of-darkness","title":"The Left Hand of Darkness",  "author":"Ursula K. Le Guin", "series":"Hainish Cycle","year":"1969","pages":"304"},
    {"id":"wizard-of-earthsea",   "title":"A Wizard of Earthsea",       "author":"Ursula K. Le Guin", "series":"Earthsea",     "year":"1968","pages":"183"},
    {"id":"snow-crash",           "title":"Snow Crash",                 "author":"Neal Stephenson",   "series":"",             "year":"1992","pages":"480"},
]

def put(path, obj):
    body = json.dumps(obj).encode()
    req = urllib.request.Request(base + "/v1/" + path, data=body, method="PUT",
                                 headers={"Content-Type": "application/json"})
    with urllib.request.urlopen(req) as r:
        if r.status not in (200, 201, 204):
            raise SystemExit("PUT %s -> %s" % (path, r.status))

# The `library` collection object: a title + the denormalized index the collection views read.
# All property values are strings, so `books` is a JSON *string*.
put("library", {"title": "Tabula Rasa Library", "books": json.dumps(BOOKS)})
# Each book as a real noun (drill-down / detailView reads its own props). The `id` is stored
# too so config-driven verbs (detailView, rate) can build their own action routes.
for b in BOOKS:
    put("library/book/" + b["id"],
        {k: b[k] for k in ("id", "title", "author", "series", "year", "pages")})
print("    seeded 1 library + %d books" % len(BOOKS))
PY

# ---- 3. verbs ---------------------------------------------------------------------------
# deploy <verb-route> <kind> <produces-encoded> <source-file>
# exec=public: a new verb is born owner-only (ADR-0108), and these are the demo's user-facing views.
# POST creates; on 409 (already deployed) replace the source via PUT .../code (idempotent).
deploy() {
  verb="$1"; kind="$2"; produces="$3"; file="$4"
  url="$B/v1/modules?verb=${verb}&kind=${kind}&lang=text/javascript&produces=${produces}&exec=public"
  tmp="$(mktemp)"
  code="$(curl -gsS -o "$tmp" -w '%{http_code}' -X POST \
          -H 'Content-Type: text/javascript' --data-binary @"$file" "$url")"
  if [ "$code" = 201 ] || [ "$code" = 200 ]; then
    echo "    deployed  $verb"
  elif [ "$code" = 409 ]; then
    curl -gfsS -X PUT -H 'Content-Type: text/javascript' \
      --data-binary @"$file" "$B/v1/${verb}/code" >/dev/null
    echo "    updated   $verb"
  else
    echo "ERROR: deploy $verb failed (HTTP $code):"; cat "$tmp"; rm -f "$tmp"; exit 1
  fi
  rm -f "$tmp"
}

echo "==> deploying presentation + data verbs"
deploy "library:homeView"              function "$UIJSON" "$V/homeView.js"
deploy "library/book/{id}:detailView"  function "$UIJSON" "$V/detailView.js"
deploy "library:addBookView"           function "$UIJSON" "$V/addBookView.js"
deploy "library:addBook"               action   "$JSONCT" "$V/addBook.js"

echo
echo "Seeded. Open the tabularasa client:  http://127.0.0.1:${RESTACT_TEST_PORT:-8080}/app"
echo "Then run the live-change demo:        ./scripts/tabularasa-demo.sh"
