#!/usr/bin/env bash
# seed-template.sh — an ANNOTATED SKELETON for seeding a REST:ACT application over plain HTTP.
# Adapted from a real seed script; all app-specific names are placeholders. COPY this into
# your app, then fill in the object model, the verb list, and the property ACLs. Nothing here
# is host code — it is all the documented REST:ACT surface: POST /v1/modules (deploy verbs),
# PUT /v1/<obj> (the data plane / nouns), PUT /v1/<obj>:<verb>/props (declared property ACLs),
# and minted HS256 bearer tokens.
#
# It is shellcheck-clean and `bash -n`-valid, but it is a TEMPLATE — the deploy calls reference
# verb source files ($VERBS/*.js) you must supply. Run preflight.sh first (see below).
set -euo pipefail

B="${APP_BASE:-http://127.0.0.1:8080}"          # host base URL (no trailing /v1)
SECRET="${RESTACT_JWT_SECRET:-replace-with-at-least-32-random-bytes}"  # MUST match the host's RESTACT_JWT_SECRET
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
VERBS="$ROOT/verbs"                             # directory of your *.js / *.py / *.wasm verbs
LIB="$VERBS/_lib.js"                            # shared JS helpers, concatenated ahead of each verb

# ---- 0. preflight: fail fast if the host lacks a required feature/language ------------------
# (Ship preflight.sh from this skill's scripts/ dir alongside the seed, or inline the check.)
"$ROOT/scripts/preflight.sh" "$B" \
	--require schedules --require runs-as-owner \
	--require-lang text/javascript

# ---- token minting (HS256) -----------------------------------------------------------------
b64url() { openssl base64 -A | tr '+/' '-_' | tr -d '='; }
# mint <subject> [rolesJSON] — a bearer whose `roles` the host maps to Principal.roles.
mint() {
	subject="$1"
	roles="${2:-}"
	exp=$(($(date +%s) + 86400))
	header="$(printf '%s' '{"alg":"HS256","typ":"JWT"}' | b64url)"
	if [ -n "$roles" ]; then
		claims="{\"sub\":\"$subject\",\"roles\":$roles,\"exp\":$exp}"
	else
		claims="{\"sub\":\"$subject\",\"exp\":$exp}"
	fi
	payload="$(printf '%s' "$claims" | b64url)"
	sig="$(printf '%s' "$header.$payload" | openssl dgst -sha256 -hmac "$SECRET" -binary | b64url)"
	printf '%s.%s.%s' "$header" "$payload" "$sig"
}
# mint_g <subject> <groupsJSON> — a bearer carrying a `groups` claim (for the group: matcher).
mint_g() {
	subject="$1"
	groups="$2"
	exp=$(($(date +%s) + 86400))
	header="$(printf '%s' '{"alg":"HS256","typ":"JWT"}' | b64url)"
	claims="{\"sub\":\"$subject\",\"groups\":$groups,\"exp\":$exp}"
	payload="$(printf '%s' "$claims" | b64url)"
	sig="$(printf '%s' "$header.$payload" | openssl dgst -sha256 -hmac "$SECRET" -binary | b64url)"
	printf '%s.%s.%s' "$header" "$payload" "$sig"
}

ADMIN="$(mint admin '["admin"]')"   # the seeding principal — owns everything the seed creates

# ---- wait for the host ---------------------------------------------------------------------
printf '==> waiting for host at %s\n' "$B"
for _ in $(seq 1 100); do curl -sf "$B/healthz" >/dev/null 2>&1 && break; sleep 0.2; done
curl -sf "$B/healthz" >/dev/null || { printf 'host not responding at %s\n' "$B" >&2; exit 1; }

# ---- helpers -------------------------------------------------------------------------------
# put_obj <token> <path> <json> — create/update an object on the data plane (idempotent).
put_obj() {
	tok="$1"; path="$2"; json="$3"
	code="$(curl -s -o /dev/null -w '%{http_code}' -X PUT \
		-H 'Content-Type: application/json' -H "Authorization: Bearer $tok" \
		--data-binary "$json" "$B/v1/$path")"
	case "$code" in
	200 | 204) : ;;
	*) printf '    WARN PUT /v1/%s -> %s\n' "$path" "$code" >&2 ;;
	esac
}

# enc_route <route> — URL-encode { } so curl does not glob-expand {id}.
enc_route() { r="$1"; r="${r//\{/%7B}"; r="${r//\}/%7D}"; printf '%s' "$r"; }

# VERBS ARE BORN PRIVATE (ADR-0108, feature `verb-private-default`): a verb POSTed to /v1/modules gets
# read/execute/write = owner (here: $ADMIN). On an auth host every other user then gets 403. So each
# deploy below states its choice in extra-query: `exec=public` for a verb the app's users must call
# (sets execute only; read and write stay owner), no `exec` for an admin-only verb. Finer grants:
# PUT /v1/<route>/policy. An owner re-deploy keeps the policy, so a re-seed does not reset it.
# deploy_js <route> <kind> <base> [extra-query] — source = _lib.js + verbs/<base>.js.
deploy_js() {
	route="$1"; kind="$2"; base="$3"; extra="${4:-}"
	enc="$(enc_route "$route")"
	q="verb=${enc}&kind=${kind}&lang=text/javascript"
	[ -n "$extra" ] && q="${q}&${extra}"
	body="$(cat "$LIB" "$VERBS/${base}.js")"     # LIB FIRST — the concat "module system"
	code="$(curl -s -o /dev/null -w '%{http_code}' -X POST \
		-H 'Content-Type: text/javascript' -H "Authorization: Bearer $ADMIN" \
		--data-binary "$body" "$B/v1/modules?${q}")"
	printf '    %-28s %-8s -> %s\n' "$route" "$kind" "$code"
	case "$code" in 200 | 201) : ;; *) printf 'deploy %s failed (%s)\n' "$route" "$code" >&2; return 1 ;; esac
}

# deploy_py <route> <kind> <base> [extra-query] — a Python source verb (no _lib concat shown; add if needed).
deploy_py() {
	route="$1"; kind="$2"; base="$3"; extra="${4:-}"
	enc="$(enc_route "$route")"
	q="verb=${enc}&kind=${kind}&lang=text/x-python"
	[ -n "$extra" ] && q="${q}&${extra}"
	code="$(curl -s -o /dev/null -w '%{http_code}' -X POST \
		-H 'Content-Type: text/x-python' -H "Authorization: Bearer $ADMIN" \
		--data-binary "@$VERBS/${base}.py" "$B/v1/modules?${q}")"
	printf '    %-28s %-8s -> %s (python)\n' "$route" "$kind" "$code"
	case "$code" in 200 | 201) : ;; *) printf 'deploy %s failed (%s)\n' "$route" "$code" >&2; return 1 ;; esac
}

# deploy_wasm <route> <kind> <file.wasm> [extra-query] — a compiled component verb.
deploy_wasm() {
	route="$1"; kind="$2"; file="$3"; extra="${4:-}"
	enc="$(enc_route "$route")"
	q="verb=${enc}&kind=${kind}"
	[ -n "$extra" ] && q="${q}&${extra}"
	code="$(curl -s -o /dev/null -w '%{http_code}' -X POST \
		-H 'Content-Type: application/wasm' -H "Authorization: Bearer $ADMIN" \
		--data-binary "@$file" "$B/v1/modules?${q}")"
	printf '    %-28s %-8s -> %s (wasm)\n' "$route" "$kind" "$code"
	case "$code" in 200 | 201) : ;; *) printf 'deploy %s failed (%s)\n' "$route" "$code" >&2; return 1 ;; esac
}

# set_props <route> <props-json> — declare a verb's data-property ACLs.
set_props() {
	route="$1"; props="$2"
	code="$(curl -s -o /dev/null -w '%{http_code}' -X PUT \
		-H 'Content-Type: application/json' -H "Authorization: Bearer $ADMIN" \
		--data-binary "$props" "$B/v1/$route/props")"
	printf '    props %-24s -> %s\n' "$route" "$code"
}

# ============================================================================================
# 1. CREATE OBJECTS OWNER-FIRST (strict-binding-safe: verbs bind only to existing owned objects)
# ============================================================================================
printf '==> creating prototype + system objects (PUT, admin-owned)\n'
put_obj "$ADMIN" app         '{"name":"app","class":"prototype"}'      # collection root
put_obj "$ADMIN" app/widget  '{"name":"widget","class":"prototype"}'  # a subtree prototype
put_obj "$ADMIN" system      '{"name":"system","class":"system"}'     # a fixed system object
# ...then every concrete per-object noun the app needs, BEFORE the verbs that bind to them:
put_obj "$ADMIN" app/widget/1001 '{"name":"first widget"}'

# ============================================================================================
# 2. BIND VERBS (generic base on the collection is inherited; specific overrides by depth)
# ============================================================================================
printf '==> deploying verbs (POST /v1/modules)\n'
# Each line states its ADR-0108 choice: exec=public = every user of the app may call it.
deploy_js  'app:view'            function view                     'exec=public'  # generic: every object under app
deploy_js  'app/widget:view'     function view-widget             'exec=public'  # override for widgets
deploy_js  'app/widget:bump'     action   bump 'calls=system:log&exec=public&runs_as=owner'  # composes; owner-run so it may bump the owner's counter (ADR-0112)
deploy_wasm 'app/{id}:render'    function "$VERBS/render.wasm"     'exec=public'  # a compiled function verb
deploy_py  'system:report'       function report                                  # admin-only: stays owner-only (no exec)
# runs_as=owner (setuid-style): the verb executes with its OWNER's authority (ADR-0044).
# exec=public here lets any caller trigger it; the owner's authority still does the work.
deploy_js  'system:allocate'     action   allocate 'runs_as=owner&exec=public'

# ============================================================================================
# 3. SET PROPERTY ACLS + OBJECT $policy (AFTER the carrier verbs exist)
# ============================================================================================
printf '==> declaring property ACLs\n'
# A property ACL only NARROWS the object's own policy (ADR-0112): a non-owner's write needs the
# object's `write` grant AND the ACL. `views` is bumped by `app/widget:bump` (runs_as=owner above
# would be the way to let any caller trigger it); `secret`'s admins also need the object grant.
set_props 'app/widget:view' '[
  {"name":"views","acl":{"read":["public"],"write":["public"]}},
  {"name":"secret","acl":{"read":["role:admin"],"write":["role:admin"]}}
]'
# An object $policy write REPLACES that dimension's list — keep every matcher you still want.
# shellcheck disable=SC2016  # $policy is a literal JSON key, not a shell variable.
put_obj "$ADMIN" app/widget/1001 '{"$policy":{"write":["owner","group:builders"]}}'

# ============================================================================================
# 4. REGISTER SCHEDULES / SUBSCRIPTIONS (idempotent: delete existing owner-scoped regs first)
# ============================================================================================
printf '==> (re)registering schedules/subscriptions\n'
# Delete this principal's existing registrations by id so a re-seed does not duplicate them,
# then POST /v1/schedules and /v1/subscriptions. (Enumerate ids via GET /v1/schedules etc.)

printf '==> done.\n'
