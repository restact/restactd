#!/usr/bin/env bash
# tabularasa-test.sh — black-box smoke for the presentation-verbs demo (ADR-0056). Builds and
# starts its OWN tabularasa host, seeds the book library, and asserts:
#   - discovery advertises the `presentation-verbs` feature;
#   - a view verb responds with Content-Type application/vnd.restact.ui+json + nosniff;
#   - the returned UI document is a valid catalog tree (known node types, no markup strings);
#   - deploying a NEW view verb makes it appear in discovery tagged role:"view" (the client
#     would render a new tab), and redeploying detailView adds a field — the live-change payoff.
#
# Requires the JavaScript runner (scripts/build-js-runner.sh); if it can't build, the suite
# exits 2 (the demo needs the JS tier). Usage: ./scripts/tabularasa-test.sh
set -euo pipefail
cd "$(dirname "$0")/.."

PASS=0; FAIL=0
ok()   { PASS=$((PASS+1)); echo "  ok   $*"; }
bad()  { FAIL=$((FAIL+1)); echo "  FAIL $*"; }
say()  { echo; echo "== $* =="; }

say "Building tabularasa + JS runner"
cargo build -p tabularasa >/dev/null 2>&1 || { echo "tabularasa build failed"; exit 2; }
./scripts/build-js-runner.sh >/dev/null 2>&1 || { echo "js-runner build failed (the demo needs the JS tier)"; exit 2; }

say "Starting host"
. ./scripts/lib/test-host.sh   # cwd is the repo root here (cd above)
test_host_kill_port "$RESTACT_TEST_PORT" tabularasa
test_host_preflight "$RESTACT_TEST_PORT" tabularasa
DATA="$(mktemp -d)"
LOG="${TMPDIR:-/tmp}/tabularasa-test.log"
RESTACT_DATA_DIR="$DATA" ./target/debug/tabularasa >"$LOG" 2>&1 &
HOST=$!
trap 'kill $HOST 2>/dev/null; rm -rf "$DATA"' EXIT
for _ in $(seq 1 3000); do curl -sf localhost:$RESTACT_TEST_PORT/healthz >/dev/null 2>&1 && break; sleep 0.1; done
curl -sf localhost:$RESTACT_TEST_PORT/healthz >/dev/null 2>&1 || { echo "host did not start; log:"; cat "$LOG"; exit 2; }
B=localhost:$RESTACT_TEST_PORT

say "Seeding the library"
RESTACT_BASE_URL="http://$B" ./scripts/seed-library.sh >/dev/null || { echo "seed failed"; cat "$LOG"; exit 2; }

say "Discovery advertises presentation-verbs + role:view"
disc="$(curl -fsS "http://$B/.well-known/restact")"
echo "$disc" | python3 -c 'import json,sys; d=json.load(sys.stdin); sys.exit(0 if "presentation-verbs" in d["service"]["features"] else 1)' \
  && ok "features includes presentation-verbs" || bad "features missing presentation-verbs"
echo "$disc" | python3 -c '
import json,sys
d=json.load(sys.stdin)
hv=[v for v in d["verbs"] if v["route"]=="library:homeView"]
sys.exit(0 if hv and hv[0]["verb"].get("role")=="view" and hv[0]["verb"].get("produces")=="application/vnd.restact.ui+json" else 1)' \
  && ok "library:homeView tagged role:view with UI produces" || bad "library:homeView not tagged role:view"

say "A view verb serves the UI media type with nosniff"
hdr="$(curl -gsS -D - -o /dev/null "http://$B/v1/library:homeView")"
echo "$hdr" | grep -iq 'content-type: *application/vnd.restact.ui+json' && ok "Content-Type is application/vnd.restact.ui+json" || bad "wrong Content-Type: $(echo "$hdr" | grep -i content-type)"
echo "$hdr" | grep -iq 'x-content-type-options: *nosniff' && ok "nosniff present" || bad "nosniff missing"

say "The UI document is a valid catalog tree"
homedoc="$(curl -gfsS "http://$B/v1/library:homeView")"
python3 - "$homedoc" <<'PY' && ok "homeView is a valid catalog page with a grid" || bad "homeView not a valid catalog tree"
import json, sys
CATALOG = {"page","section","grid","list","card","field","fieldList","table","text","badge",
           "link","action","form","stat","barChart","columns","divider","callout"}
doc = json.loads(sys.argv[1])
def walk(n):
    if isinstance(n, list):
        for x in n: walk(x)
        return
    if not isinstance(n, dict): return
    t = n.get("type")
    assert t in CATALOG, "unknown node type: %r" % t
    # crude markup guard: no string value should look like raw HTML (client escapes anyway)
    for v in n.values():
        if isinstance(v, str):
            assert "<script" not in v.lower() and "</" not in v, "markup-looking string: %r" % v
    # recurse only into child-NODE containers ('bars' holds leaf {label,value} data, not nodes)
    for key in ("blocks","items","fields","actions","badges","of"):
        if key in n: walk(n[key])
assert doc.get("type") == "page", "root is not a page"
walk(doc)
grids = [b for b in doc.get("blocks", []) if isinstance(b, dict) and b.get("type") == "grid"]
assert grids and grids[0]["items"], "no non-empty grid of book cards"
PY

say "Selectable live changes: apply all"
RESTACT_BASE_URL="http://$B" ./scripts/tabularasa-demo.sh apply all >/dev/null 2>&1 \
  && ok "tabularasa-demo.sh apply all ran" || bad "apply all failed"
# New views appear in discovery as role:view (new nav tabs).
disc="$(curl -fsS "http://$B/.well-known/restact")"
echo "$disc" | python3 -c 'import json,sys; d=json.load(sys.stdin); sys.exit(0 if any(v["route"]=="library:bySeriesView" and v["verb"].get("role")=="view" for v in d["verbs"]) else 1)' && ok "library:bySeriesView discovered as role:view" || bad "bySeriesView not discovered"
echo "$disc" | python3 -c 'import json,sys; d=json.load(sys.stdin); sys.exit(0 if any(v["route"]=="library:dashboardView" and v["verb"].get("role")=="view" for v in d["verbs"]) else 1)' && ok "library:dashboardView discovered as role:view" || bad "dashboardView not discovered"
# Dashboard sections toggled on (decades -> columns, authors -> table, ratings -> Top rated).
dash="$(curl -gfsS "http://$B/v1/library:dashboardView")"
python3 - "$dash" <<'PY' && ok "dashboard composes stat+barChart+columns+table incl. a Top-rated section" || bad "dashboard sections missing"
import json, sys
doc = json.loads(sys.argv[1])
def types(n, acc):
    if isinstance(n, list):
        for x in n: types(x, acc)
    elif isinstance(n, dict):
        if "type" in n: acc.add(n["type"])
        for k in ("blocks","items","of"):
            if k in n: types(n[k], acc)
    return acc
labels = [b.get("label") for b in doc.get("blocks", []) if b.get("type") == "divider"]
need = {"stat","barChart","columns","table"}
sys.exit(0 if doc.get("type")=="page" and need <= types(doc,set()) and "Top rated" in labels else 1)
PY
# Detail view picked up config-driven Pages + Rating fields and rate actions (the capability).
det="$(curl -gfsS "http://$B/v1/library/book/dune:detailView")"
python3 - "$det" <<'PY' && ok "detailView adds Pages + Rating fields and 5 rate actions" || bad "detailView config features missing"
import json, sys
doc = json.loads(sys.argv[1])
labels = [f.get("label") for b in doc.get("blocks",[]) if b.get("type")=="fieldList" for f in b.get("fields",[])]
actions = [a for b in doc.get("blocks",[]) if b.get("type")=="card" for a in (b.get("actions") or [])]
sys.exit(0 if "Pages" in labels and "Rating" in labels and len(actions)==5
         and actions[0].get("verb")=="library/book/dune:rate" else 1)
PY
# The ratings capability works: invoke the new :rate ACTION, then the rating shows.
curl -gfsS -X POST -H 'content-type: application/json' --data '{"rating":"3"}' "http://$B/v1/library/book/dune:rate" >/dev/null 2>&1 \
  && ok "the new :rate action verb accepted a rating (POST)" || bad ":rate action failed"
curl -gfsS "http://$B/v1/library/book/dune:detailView" | python3 -c '
import json,sys
d=json.load(sys.stdin)
vals=[f.get("value") for b in d.get("blocks",[]) if b.get("type")=="fieldList" for f in b.get("fields",[]) if f.get("label")=="Rating"]
sys.exit(0 if vals and "3" in vals[0] else 1)' && ok "rating persisted and shows in detail (★ 3)" || bad "rating not persisted"
# Home banner toggled on.
curl -gfsS "http://$B/v1/library:homeView" | python3 -c '
import json,sys
d=json.load(sys.stdin)
sys.exit(0 if any(b.get("type")=="callout" for b in d.get("blocks",[])) else 1)' && ok "home banner shown" || bad "home banner not shown"

say "Reversibility: revert all"
RESTACT_BASE_URL="http://$B" ./scripts/tabularasa-demo.sh revert all >/dev/null 2>&1 \
  && ok "tabularasa-demo.sh revert all ran" || bad "revert all failed"
# The new-view verbs are gone (tabs disappear); config features off again.
curl -fsS "http://$B/.well-known/restact" | python3 -c 'import json,sys; d=json.load(sys.stdin); sys.exit(1 if any(v["route"] in ("library:bySeriesView","library:dashboardView") for v in d["verbs"]) else 0)' && ok "new view verbs removed from discovery" || bad "view verbs still present after revert"
curl -gfsS "http://$B/v1/library/book/dune:detailView" | python3 -c '
import json,sys
d=json.load(sys.stdin)
labels=[f.get("label") for b in d.get("blocks",[]) if b.get("type")=="fieldList" for f in b.get("fields",[])]
sys.exit(0 if labels==["Title","Author","Series","Year"] else 1)' && ok "detailView back to its 4 base fields" || bad "detailView not reverted"
curl -gfsS "http://$B/v1/library:homeView" | python3 -c 'import json,sys; d=json.load(sys.stdin); sys.exit(1 if any(b.get("type")=="callout" for b in d.get("blocks",[])) else 0)' && ok "home banner removed" || bad "home banner still present"

say "Idempotent re-seed converges"
RESTACT_BASE_URL="http://$B" ./scripts/seed-library.sh >/dev/null && ok "second seed run succeeded" || bad "re-seed failed"

echo
echo "==== tabularasa: $PASS passed, $FAIL failed ===="
[ "$FAIL" -eq 0 ] || exit 1
